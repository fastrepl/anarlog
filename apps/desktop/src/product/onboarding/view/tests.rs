use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};

use desktop_runtime::{Profile, Result};
use futures::{channel::oneshot, future::BoxFuture};
use gpui::{Role, px, size};

use super::*;
use crate::{
    platform::permissions::{ACCESSIBILITY_PANE, NOT_REQUESTED, accessibility_pane},
    product::{
        local::PERMISSION_ALLOWED,
        services::{Panel, Row},
    },
    ui::a11y::TestA11yWindow,
};

struct FinishFails(AtomicUsize);

impl ProductServices for FinishFails {
    fn load(&self, _: Surface, _: Request) -> BoxFuture<'static, Result<Panel>> {
        Box::pin(async { Err(ServiceError::Busy) })
    }

    fn perform(
        &self,
        _: Surface,
        _: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        assert_eq!(mutation.operation.action, Action::CompleteOnboarding);
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(ServiceError::Busy) })
    }
}

#[derive(Default)]
struct Requests {
    grants: Mutex<HashSet<Permission>>,
    performed: Mutex<Vec<Action>>,
}

impl ProductServices for Requests {
    fn load(&self, _: Surface, request: Request) -> BoxFuture<'static, Result<Panel>> {
        let grants = self.grants.lock().unwrap();
        let rows = [
            Permission::Microphone,
            Permission::SystemAudio,
            Permission::Accessibility,
        ]
        .map(|permission| Row {
            id: permission.id().into(),
            title: permission.id().into(),
            detail: if grants.contains(&permission) {
                PERMISSION_ALLOWED
            } else {
                NOT_REQUESTED
            }
            .into(),
        });
        Box::pin(async move {
            Ok(Panel {
                scope: request.scope,
                status: "".into(),
                rows: rows.into(),
                fields: Arc::from([]),
                operations: Arc::from([]),
                permissions_ready: false,
            })
        })
    }

    fn perform(
        &self,
        _: Surface,
        _: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        self.performed
            .lock()
            .unwrap()
            .push(mutation.operation.action);
        Box::pin(std::future::pending())
    }
}

struct Permissions {
    grants: Mutex<HashSet<Permission>>,
    settings: mpsc::Sender<Arc<str>>,
    busy: AtomicBool,
    microphone_prompt: Mutex<Option<oneshot::Receiver<()>>>,
}

impl ProductServices for Permissions {
    fn load(&self, surface: Surface, request: Request) -> BoxFuture<'static, Result<Panel>> {
        assert_eq!(surface, Surface::Permissions);
        if self.busy.load(Ordering::Relaxed) {
            return Box::pin(async { Err(ServiceError::Busy) });
        }
        let grants = self.grants.lock().unwrap();
        let rows = [
            Permission::Microphone,
            Permission::SystemAudio,
            Permission::Accessibility,
        ]
        .map(|permission| Row {
            id: permission.id().into(),
            title: permission.id().into(),
            detail: if grants.contains(&permission) {
                PERMISSION_ALLOWED
            } else if permission == Permission::Microphone {
                NOT_REQUESTED
            } else {
                "Denied in System Settings"
            }
            .into(),
        });
        Box::pin(async move {
            Ok(Panel {
                scope: request.scope,
                status: "".into(),
                rows: rows.into(),
                fields: Arc::from([]),
                operations: Arc::from([]),
                permissions_ready: false,
            })
        })
    }

    fn perform(
        &self,
        surface: Surface,
        _: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        assert_eq!(surface, Surface::Permissions);
        let target = mutation.operation.target_id.unwrap();
        match mutation.operation.action {
            Action::RequestPermission if &*target == "microphone" => {
                let prompt = self.microphone_prompt.lock().unwrap().take().unwrap();
                Box::pin(async move {
                    prompt.await.unwrap();
                    Ok(Outcome::Refresh)
                })
            }
            Action::RequestPermission => {
                assert_eq!(&*target, "accessibility");
                if self.busy.load(Ordering::Relaxed) {
                    return Box::pin(async { Err(ServiceError::Busy) });
                }
                Box::pin(async { Err(ServiceError::Failed("Not trusted".into())) })
            }
            Action::OpenPermissionSettings => {
                self.settings.send(target).unwrap();
                Box::pin(async { Ok(Outcome::Refresh) })
            }
            action => panic!("unexpected permission action: {action:?}"),
        }
    }
}

#[test]
fn meeting_activity_retries_name_the_running_macos_privacy_pane() {
    for (version, pane) in [
        ("26.4", "Accessibility"),
        ("27.2.1", "Device Control and Data Access"),
        ("27.3", "System & App Protection Override"),
    ] {
        assert_eq!(
            sections::settings_label(accessibility_pane(version), "en").0,
            format!("Open {pane} in System Settings")
        );
    }
}

#[test]
fn settings_retry_keeps_the_pane_in_the_fallback_language() {
    let (label, locale) = sections::settings_label("Microphone", "es");
    assert!(label.contains(crate::i18n::t_static(locale, "Microphone")));
}

#[test]
fn settings_retry_translates_the_pane_with_the_button() {
    for locale in ["ko", "ja"] {
        for pane in [
            "Microphone",
            "System Audio",
            accessibility_pane("26.4"),
            accessibility_pane("27.2.1"),
            accessibility_pane("27.3"),
        ] {
            let (label, resolved) = sections::settings_label(pane, locale);
            assert_eq!(resolved, locale);
            assert!(!label.contains(pane), "{label}");
            assert!(
                label.contains(&*crate::i18n::t_for(locale, pane)),
                "{label}"
            );
        }
    }
}

#[test]
fn untrusted_accessibility_opens_settings_and_advances_when_granted() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let (settings, opened) = mpsc::channel();
    let (allow, prompt) = oneshot::channel();
    let services = Arc::new(Permissions {
        grants: Mutex::default(),
        settings,
        busy: AtomicBool::new(false),
        microphone_prompt: Mutex::new(Some(prompt)),
    });
    let window = TestA11yWindow::open(
        size(px(910.), px(600.)),
        |cx| {
            cx.set_global(crate::i18n::LocaleState::default());
            cx.set_global(OnboardingPreview::default());
        },
        {
            let services = services.clone();
            let runtime = runtime.clone();
            move |window, cx| OnboardingView::new(services, None, runtime, window, cx)
        },
    );
    window.update_view(|view, _, cx| {
        view.steps = steps(true);
        view.current = Step::Permissions;
        view.live = true;
        view.refresh_permissions(cx);
    });
    let poll = || {
        window.platform.dispatcher.advance_clock(PERMISSION_POLL);
        window.platform.dispatcher.run_until_parked();
    };
    let press = |name| window.press(window.draw_tree().find(Role::Button, name).id);
    let skip = "Continue without Accessibility";
    assert!(window.draw_tree().try_find(Role::Button, skip).is_none());
    press("Open System Audio in System Settings");
    assert_eq!(&*opened.try_recv().unwrap(), "system_audio");
    services
        .grants
        .lock()
        .unwrap()
        .insert(Permission::SystemAudio);
    let microphone = "Help Anarlog listen to you";
    press(microphone);
    poll();
    window.draw_tree().find(Role::Button, microphone);
    assert!(window.draw_tree().try_find(Role::Button, skip).is_none());
    services
        .grants
        .lock()
        .unwrap()
        .insert(Permission::Microphone);
    allow.send(()).unwrap();
    window.platform.dispatcher.run_until_parked();
    let audio_only = window.draw_tree();
    audio_only.find(Role::Heading, "Start with permissions");
    assert!(audio_only.try_find(Role::Button, skip).is_none());
    let accessibility = "Help Anarlog read meeting activity";
    services.busy.store(true, Ordering::Relaxed);
    press(accessibility);
    assert!(opened.try_recv().is_err());
    services.busy.store(false, Ordering::Relaxed);
    poll();
    press(accessibility);
    assert_eq!(&*opened.try_recv().unwrap(), "accessibility");
    let retry = format!("Open {} in System Settings", *ACCESSIBILITY_PANE);
    press(&retry);
    assert_eq!(&*opened.try_recv().unwrap(), "accessibility");
    assert!(
        window
            .draw_tree()
            .try_find(Role::Heading, "Create account")
            .is_none()
    );
    services.busy.store(true, Ordering::Relaxed);
    poll();
    services.busy.store(false, Ordering::Relaxed);
    services
        .grants
        .lock()
        .unwrap()
        .insert(Permission::Accessibility);
    poll();
    window.draw_tree().find(Role::Heading, "Create account");

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

fn permissions_window(
    runtime: &RuntimeHandle,
    width: f32,
    height: f32,
) -> TestA11yWindow<OnboardingView> {
    let runtime = runtime.clone();
    TestA11yWindow::open(
        size(px(width), px(height)),
        |cx| {
            cx.set_global(crate::i18n::LocaleState::default());
            cx.set_global(OnboardingPreview {
                step: Some(Step::Permissions),
                state: State {
                    system_audio: Access::Denied,
                    ..State::default()
                },
            });
        },
        move |window, cx| {
            let mut view = OnboardingView::new(
                Arc::new(crate::product::services::UnavailableServices),
                None,
                runtime,
                window,
                cx,
            );
            view.steps = steps(true);
            view
        },
    )
}

#[test]
fn a_long_permission_action_wraps_instead_of_losing_the_pane_name() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let height = |width| {
        permissions_window(&runtime, width, 600.)
            .draw_tree()
            .find(Role::Button, "Open System Audio in System Settings")
            .raw()
            .bounds()
            .unwrap()
            .height()
    };
    assert!(height(300.) > height(910.));

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn a_long_welcome_title_wraps_instead_of_leaving_the_window() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let steps_top = |width| {
        permissions_window(&runtime, width, 600.)
            .draw_tree()
            .find(Role::Heading, "Start with permissions")
            .raw()
            .bounds()
            .unwrap()
            .y0
    };
    assert!(steps_top(300.) > steps_top(910.));

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn a_long_trial_offer_wraps_instead_of_leaving_the_window() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let offer = |width| {
        let window = permissions_window(&runtime, width, 600.);
        window.update_view(|view, _, _| {
            view.current = Step::Login;
            view.state.signed_in = true;
            view.state.trial = Some(TrialPhase::Choose { email: None });
        });
        let tree = window.draw_tree();
        let bounds = |role, label| tree.find(role, label).raw().bounds().unwrap();
        let card =
            bounds(Role::Button, "Use work email").y0 - bounds(Role::Heading, "Create account").y1;
        (card, bounds(Role::Button, "Keep 7 days").x1)
    };
    let (wide, _) = offer(910.);
    let (narrow, keep_edge) = offer(300.);
    assert!(narrow > wide);
    assert!(keep_edge <= 300.);

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn a_long_community_line_wraps_instead_of_leaving_the_window() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let height = |width| {
        let window = permissions_window(&runtime, width, 600.);
        window.set_locale("de");
        window.update_view(|view, _, _| view.current = Step::Final);
        window
            .draw_tree()
            .find(Role::Heading, "Startklar")
            .raw()
            .bounds()
            .unwrap()
            .height()
    };
    assert!(height(300.) > height(500.));

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn enter_on_open_anarlog_submits_once_and_keeps_focus_to_retry_a_failure() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let window = permissions_window(&runtime, 500., 500.);
    let services = Arc::new(FinishFails(AtomicUsize::new(0)));
    window.update_view(|view, window, cx| {
        view.services = services.clone();
        view.current = Step::Final;
        view.live = true;
        view.finish_focus.focus(window, cx);
    });
    let enter = gpui::Keystroke::parse("enter").unwrap();
    let press_twice = || {
        window.draw_tree();
        window.app.update(|cx| {
            use gpui::AppContext as _;
            cx.update_window(window.window.into(), |_, window, cx| {
                for _ in 0..2 {
                    let keystroke = enter.clone();
                    window.dispatch_event(
                        gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                            keystroke: keystroke.clone(),
                            is_held: false,
                            prefer_character_input: false,
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                        cx,
                    );
                }
            })
            .unwrap()
        });
        window.platform.dispatcher.run_until_parked();
    };
    for submitted in 1..=2 {
        press_twice();
        assert_eq!(services.0.load(Ordering::Relaxed), submitted);
        assert!(window.update_view(|view, _, _| view.state.finish_failed));
        assert_eq!(window.draw_tree().focused().label(), "Open Anarlog");
    }

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

struct FinishReplies(Mutex<mpsc::Receiver<oneshot::Receiver<Result<Outcome>>>>);

impl ProductServices for FinishReplies {
    fn load(&self, _: Surface, _: Request) -> BoxFuture<'static, Result<Panel>> {
        Box::pin(async { Err(ServiceError::Busy) })
    }

    fn perform(&self, _: Surface, _: Request, _: Mutation) -> BoxFuture<'static, Result<Outcome>> {
        let reply = self.0.lock().unwrap().try_recv().unwrap();
        Box::pin(async move { reply.await.unwrap() })
    }
}

#[test]
fn each_failed_attempt_to_open_anarlog_is_announced_until_the_next_one_starts() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let window = permissions_window(&runtime, 500., 500.);
    let (replies, received) = mpsc::channel();
    let services = Arc::new(FinishReplies(Mutex::new(received)));
    window.update_view(|view, _, _| {
        view.services = services;
        view.current = Step::Final;
        view.live = true;
    });
    let alert = || {
        window
            .draw_tree()
            .root()
            .items(Role::Alert)
            .first()
            .map(|alert| (alert.id, alert.label().to_owned()))
    };
    let press = || {
        let open = window.draw_tree().find(Role::Button, "Open Anarlog").id;
        window.press(open);
    };
    let attempt = || {
        let (reply, waiting) = oneshot::channel();
        replies.send(waiting).unwrap();
        press();
        press();
        let tree = window.draw_tree();
        assert!(tree.find(Role::Button, "Open Anarlog").disabled());
        assert!(tree.root().items(Role::Alert).is_empty());
        reply
    };
    let failure = || Err(ServiceError::Failed("synthetic detail".into()));

    assert_eq!(alert(), None);
    attempt().send(failure()).unwrap();
    window.platform.dispatcher.run_until_parked();
    let (first, text) = alert().unwrap();
    assert_eq!(text, "Couldn't open Anarlog. Please try again.");
    assert!(
        !window
            .draw_tree()
            .find(Role::Button, "Open Anarlog")
            .disabled()
    );

    let (reply, waiting) = oneshot::channel();
    replies.send(waiting).unwrap();
    reply.send(failure()).unwrap();
    press();
    let (second, repeated) = alert().unwrap();
    assert_eq!(repeated, text);
    assert_ne!(first, second);

    attempt()
        .send(Ok(Outcome::OpenSession("welcome".to_owned().into())))
        .unwrap();
    window.platform.dispatcher.run_until_parked();
    assert_eq!(alert(), None);

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn keyboard_requests_wait_for_a_press_and_never_carry_into_the_next_step() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let window = permissions_window(&runtime, 910., 600.);
    let services = Arc::new(Requests::default());
    window.update_view(|view, _, cx| {
        view.services = services.clone();
        view.state = State::default();
        view.live = true;
        view.refresh_permissions(cx);
    });
    let focused = || {
        let tree = window.draw_tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let tab = || {
        window.draw_tree();
        window.update_view(|_, window, cx| window.focus_next(cx));
        focused()
    };
    let enter = || {
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        for event in [
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }),
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
        ] {
            window.app.update(|cx| {
                use gpui::AppContext as _;
                cx.update_window(window.window.into(), |_, window, cx| {
                    window.dispatch_event(event, cx)
                })
                .unwrap()
            });
        }
        window.platform.dispatcher.run_until_parked();
    };
    let requested = || std::mem::take(&mut *services.performed.lock().unwrap());
    let grant = |permissions: &[Permission]| {
        services.grants.lock().unwrap().extend(permissions);
        window.platform.dispatcher.advance_clock(PERMISSION_POLL);
        window.platform.dispatcher.run_until_parked();
    };

    assert_eq!(tab(), button("Mute"));
    let microphone = button("Help Anarlog listen to you");
    assert_eq!(tab(), microphone);
    assert_eq!(tab(), button("Help Anarlog listen to others"));
    assert_eq!(tab(), button("Help Anarlog read meeting activity"));
    assert_eq!(requested(), []);
    window.update_view(|_, window, cx| window.focus_prev(cx));
    window.update_view(|_, window, cx| window.focus_prev(cx));
    enter();
    enter();
    assert_eq!(requested(), [Action::RequestPermission]);
    assert_eq!(focused(), microphone);

    grant(&[Permission::SystemAudio]);
    assert_eq!(tab(), button("Help Anarlog read meeting activity"));
    grant(&[Permission::Microphone, Permission::Accessibility]);
    assert_eq!(focused(), (Role::Heading, "Create account".to_owned()));
    enter();
    assert_eq!(requested(), []);

    assert_eq!(tab(), button("Skip"));
    assert_eq!(tab(), button("Get started"));
    enter();
    enter();
    assert_eq!(requested(), [Action::SignIn]);
    assert_eq!(focused(), button("Get started"));

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn the_next_step_scrolls_to_the_top_of_a_short_window() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let window = permissions_window(&runtime, 500., 150.);
    let top = |title| {
        window
            .draw_tree()
            .find(Role::Heading, title)
            .raw()
            .bounds()
            .unwrap()
            .y0
    };
    window.draw_tree();
    window.update_view(|view, _, cx| view.go_to(Step::Login, cx));
    window.platform.dispatcher.advance_clock(SCROLL_DELAY);
    window.platform.dispatcher.run_until_parked();
    assert_eq!(top("Create account"), 48.);

    futures::executor::block_on(runtime.shutdown()).unwrap();
}

#[test]
fn onboarding_still_opens_the_app_after_signing_in() {
    use crate::product::{LaneContext, ProductPane, ProductRoute};

    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    let window = TestA11yWindow::open(
        size(px(910.), px(600.)),
        |cx| {
            cx.set_global(crate::i18n::LocaleState::default());
            cx.set_global(OnboardingPreview::default());
        },
        move |window, cx| {
            ProductPane::with_services(
                context,
                ProductRoute::Onboarding,
                Arc::new(crate::product::services::UnavailableServices),
                None,
                Scope::default(),
                window,
                cx,
            )
        },
    );
    let (opened, opens) = mpsc::channel();
    let _subscription = window.update_view(|_, _, cx| {
        cx.subscribe(&cx.entity(), move |_, _, event: &ProductEvent, _| {
            if let ProductEvent::OpenSession(session) = event {
                opened.send(session.0.clone()).unwrap();
            }
        })
    });
    window.update_view(|pane, _, cx| {
        pane.set_scope(
            Scope {
                account_id: Some("ada".into()),
                ..Scope::default()
            },
            cx,
        );
        pane.onboarding.clone().unwrap().update(cx, |_, cx| {
            cx.emit(ProductEvent::OpenSession("welcome".to_owned().into()))
        });
    });
    assert_eq!(&*opens.try_recv().unwrap(), "welcome");

    futures::executor::block_on(runtime.shutdown()).unwrap();
}
