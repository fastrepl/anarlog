#![cfg(not(target_os = "windows"))]

mod cloud;
#[cfg(debug_assertions)]
mod journey;
mod platform;
mod scenarios;
mod tree;

use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use desktop_gpui::{application::ApplicationView, workspace::navigation::Route};
use desktop_runtime::{Profile, Reply, RuntimeHandle, RuntimeState, ServiceError, Startup};
use gpui::{
    AnyWindowHandle, AppContext as _, Application, ApplicationHandle, Bounds, WindowBounds,
    WindowHandle, WindowOptions, accesskit, point, px, size,
};
use platform::A11yPlatform;
use tree::Tree;

pub(crate) static CAPTURE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct Harness {
    pub platform: Rc<A11yPlatform>,
    pub app: ApplicationHandle,
    pub runtime: RuntimeHandle,
    pub window: WindowHandle<ApplicationView>,
    _profile: tempfile::TempDir,
}

impl Harness {
    pub fn start() -> Self {
        Self::start_with_fixtures(true)
    }

    pub fn start_with_star_prompt() -> Self {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        prepare(&runtime, true);
        let reply = runtime
            .submit(|services| async move {
                sqlx::query("DELETE FROM app_settings WHERE id = 'github_star_prompt_answered'")
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
        let app = Self::open_main(profile, runtime, ready, |_| {});
        app.until("the star prompt", |tree| {
            tree.try_find(gpui::Role::Button, "Dismiss").map(|_| ())
        });
        app
    }

    fn start_with_fixtures(fixtures: bool) -> Self {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        prepare(&runtime, fixtures);
        Self::open_main(profile, runtime, ready, |_| {})
    }

    #[cfg(debug_assertions)]
    pub fn held_startup() -> (
        Self,
        futures::channel::oneshot::Sender<desktop_runtime::Result<()>>,
    ) {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        prepare(&runtime, true);
        let (release, held) = futures::channel::oneshot::channel();
        let held = std::sync::Mutex::new(Some(held));
        let app = Self::open_main(profile, runtime, ready, |cx| {
            cx.set_global(desktop_gpui::application::HeldStartup(held))
        });
        (app, release)
    }

    #[cfg(debug_assertions)]
    pub fn first_frame(launch: impl FnOnce(&RuntimeHandle, &mut gpui::App)) -> (Self, Tree) {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        prepare(&runtime, true);
        let harness = Self::open_window(profile, runtime, ready, launch);
        let tree = {
            let state = harness.platform.window(harness.window.into());
            let state = state.borrow();
            Tree::new(
                state
                    .tree
                    .as_ref()
                    .expect("the first frame's accessibility tree"),
            )
        };
        (harness, tree)
    }

    pub fn refused() -> Self {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let base = profile.path().join("base");
        let custom = profile.path().join("vault");
        std::fs::create_dir_all(custom.join("sessions")).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("global.json"),
            serde_json::json!({ "vault_path": custom }).to_string(),
        )
        .unwrap();
        let (runtime, ready) = RuntimeHandle::start_with(
            Profile {
                database: base.join("app.db"),
            },
            Startup::shipping(base, "com.hyprnote.staging"),
        )
        .unwrap();
        let mut state = runtime.state();
        while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        Self::open_main(profile, runtime, ready, |_| {})
    }

    pub fn unopenable() -> Self {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let database = profile.path().join("library.sqlite");
        std::fs::create_dir(&database).unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile { database }).unwrap();
        Self::open_main(profile, runtime, ready, |_| {})
    }

    pub fn in_use(locale: &str) -> Self {
        desktop_gpui::platform::os::go_headless();
        let profile = tempfile::tempdir().unwrap();
        let held = std::fs::File::create(profile.path().join("library.sqlite.gpui.lock")).unwrap();
        held.try_lock().unwrap();
        let (runtime, ready) = desktop_gpui::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        Self::open_main(profile, runtime, ready, |cx| {
            desktop_gpui::i18n::set_locale(locale, cx);
        })
    }

    fn open_main(
        profile: tempfile::TempDir,
        runtime: RuntimeHandle,
        ready: Reply<()>,
        setup: impl FnOnce(&mut gpui::App),
    ) -> Self {
        let harness = Self::open_window(profile, runtime, ready, |_, cx| setup(cx));
        harness.settle();
        harness
    }

    fn open_window(
        profile: tempfile::TempDir,
        runtime: RuntimeHandle,
        ready: Reply<()>,
        launch: impl FnOnce(&RuntimeHandle, &mut gpui::App),
    ) -> Self {
        let platform = A11yPlatform::new();
        platform.dispatcher.allow_parking();
        let app = Application::with_platform(platform.clone())
            .with_assets(desktop_gpui::workspace::assets::Assets)
            .run_embedded(|_| {});
        app.update(|cx| {
            use desktop_gpui::{
                meeting::upload::FilesGlobal, product, ui::theme::UiFonts, workspace::task,
            };
            UiFonts::init(cx);
            cx.bind_keys(desktop_gpui::native_events::workspace_bindings(cx));
            cx.set_global(product::local::imports::InstalledAppsOverride(Arc::new(
                NoApps,
            )));
            cx.set_global(product::ticket::RemindersOverride(Arc::new(Reminders)));
            cx.set_global(task::GithubOverride(Arc::new(NoGithub)));
            cx.set_global(FilesGlobal(Rc::new(NoFiles)));
            #[cfg(debug_assertions)]
            cx.set_global(desktop_gpui::meeting::capture::TestCapture {
                audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            });
            launch(&runtime, cx);
        });
        let window = app.update(|cx| {
            let runtime = runtime.clone();
            let profile = profile.path().to_path_buf();
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(910.), px(600.)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| {
                        ApplicationView::new(
                            runtime,
                            ready,
                            desktop_gpui::launch::Storage {
                                channel: None,
                                root: profile.clone(),
                                database_dir: profile.clone(),
                                pointer: Some(profile.with_extension("storage.json")),
                            },
                            window,
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        Self {
            platform,
            app,
            runtime,
            window,
            _profile: profile,
        }
    }

    pub fn settle(&self) {
        self.draw();
        for _ in 0..20 {
            self.platform
                .dispatcher
                .advance_clock(Duration::from_millis(50));
            self.tick();
        }
        let started = Instant::now();
        let mut answered = self.runtime.metrics().completed;
        let mut last_answer = started;
        while started.elapsed() < Duration::from_secs(10)
            && last_answer.elapsed() < Duration::from_secs(1)
        {
            let metrics = self.runtime.metrics();
            if metrics.completed >= metrics.accepted {
                break;
            }
            if metrics.completed != answered {
                answered = metrics.completed;
                last_answer = Instant::now();
            }
            self.tick();
        }
    }

    fn tick(&self) {
        self.platform.dispatcher.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
        self.app.update(|cx| {
            self.window
                .update(cx, |view, _, cx| view.native_tick(cx))
                .unwrap()
        });
        self.draw();
    }

    fn draw(&self) {
        self.draw_window(self.window.into());
    }

    fn draw_window(&self, window: AnyWindowHandle) {
        self.app.update(|cx| {
            cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        });
        self.platform.dispatcher.run_until_parked();
    }

    pub fn tree(&self) -> Tree {
        self.window_tree(self.window.into())
    }

    pub fn window_tree(&self, window: AnyWindowHandle) -> Tree {
        self.draw_window(window);
        self.draw_window(window);
        self.drawn_tree(window)
    }

    pub fn next_frame(&self, change: impl FnOnce(&mut gpui::App)) -> Tree {
        self.app.update(change);
        self.draw();
        self.drawn_tree(self.window.into())
    }

    fn drawn_tree(&self, window: AnyWindowHandle) -> Tree {
        let state = self.platform.window(window);
        let state = state.borrow();
        Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    }

    pub fn open(&self, route: Route) {
        self.app.update(|cx| {
            self.window
                .update(cx, |root, _, cx| {
                    root.workspace()
                        .clone()
                        .update(cx, |workspace, cx| workspace.open_route(route, false, cx))
                })
                .unwrap()
        });
        self.settle();
    }

    pub fn chat(
        &self,
        action: impl FnOnce(
            &mut desktop_gpui::chat::ChatView,
            &mut gpui::Window,
            &mut gpui::Context<desktop_gpui::chat::ChatView>,
        ),
    ) {
        self.app.update(|cx| {
            self.window
                .update(cx, |root, window, cx| {
                    let chat = root.workspace().read(cx).chat().clone();
                    chat.update(cx, |chat, cx| action(chat, window, cx))
                })
                .unwrap()
        });
        self.settle();
    }

    pub fn until<T>(&self, what: &str, found: impl Fn(&Tree) -> Option<T>) -> T {
        for _ in 0..50 {
            if let Some(value) = found(&self.tree()) {
                return value;
            }
            self.settle();
        }
        panic!("never saw {what}:\n{}", self.tree().outline());
    }

    pub fn press(&self, node: accesskit::NodeId) {
        self.act(node, accesskit::Action::Click, None);
    }

    pub fn set_value(&self, node: accesskit::NodeId, value: &str) {
        self.act(
            node,
            accesskit::Action::SetValue,
            Some(accesskit::ActionData::Value(value.into())),
        );
    }

    fn act(
        &self,
        node: accesskit::NodeId,
        action: accesskit::Action,
        data: Option<accesskit::ActionData>,
    ) {
        let state = self.platform.window(self.window.into());
        let state = state.borrow();
        let callbacks = state.callbacks.as_ref().unwrap();
        (callbacks.action)(accesskit::ActionRequest {
            action,
            target_tree: accesskit::TreeId::ROOT,
            target_node: node,
            data,
        });
        drop(state);
        self.settle();
    }

    pub fn focus(&self, node: accesskit::NodeId) {
        let state = self.platform.window(self.window.into());
        let state = state.borrow();
        let callbacks = state.callbacks.as_ref().unwrap();
        (callbacks.action)(accesskit::ActionRequest {
            action: accesskit::Action::Focus,
            target_tree: accesskit::TreeId::ROOT,
            target_node: node,
            data: None,
        });
        drop(state);
        self.settle();
    }

    pub fn scroll(&self, y: f32) {
        self.scroll_at(point(px(600.), px(300.)), y);
    }

    pub fn scroll_at(&self, position: gpui::Point<gpui::Pixels>, y: f32) {
        let window: AnyWindowHandle = self.window.into();
        self.app.update(|cx| {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(
                    gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                        position,
                        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(y))),
                        modifiers: gpui::Modifiers::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: gpui::ScrollSource::Pointer,
                    }),
                    cx,
                );
            })
            .unwrap()
        });
        self.platform.dispatcher.run_until_parked();
        self.settle();
    }

    pub fn keys(&self, keys: &[&'static str]) {
        self.keys_without_waiting(keys);
        self.settle();
    }

    pub fn keys_without_waiting(&self, keys: &[&'static str]) {
        let window: AnyWindowHandle = self.window.into();
        for key in keys {
            self.app.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    let stroke =
                        gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
                    window.dispatch_keystroke(stroke, cx);
                })
                .unwrap()
            });
            self.platform.dispatcher.run_until_parked();
        }
    }

    pub fn compose(&self, marked: Option<&str>) {
        self.draw();
        let state = self.platform.window(self.window.into());
        let mut input = state.borrow_mut().input_handler.take().unwrap();
        match marked {
            Some(text) => input.replace_and_mark_text_in_range(None, text, None),
            None => input.unmark_text(),
        }
        self.settle();
    }

    pub fn key_press(&self, key: &'static str) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        self.key_events([
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }),
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
        ]);
    }

    pub fn key_down(&self, key: &'static str, held: &[bool]) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        self.key_events(held.iter().map(|is_held| {
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: *is_held,
                prefer_character_input: false,
            })
        }));
    }

    pub fn key_up(&self, key: &'static str) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        self.key_events([gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke })]);
    }

    fn key_events(&self, events: impl IntoIterator<Item = gpui::PlatformInput>) {
        let window: AnyWindowHandle = self.window.into();
        self.app.update(|cx| {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                for event in events {
                    window.dispatch_event(event, cx);
                }
            })
            .unwrap()
        });
        self.platform.dispatcher.run_until_parked();
        self.settle();
    }

    pub fn double_click(&self, position: gpui::Point<gpui::Pixels>) {
        let modifiers = gpui::Modifiers::default();
        self.pointer([gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        })]);
        for click_count in [1, 2] {
            self.pointer([
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position,
                    modifiers,
                    click_count,
                    first_mouse: false,
                }),
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: gpui::MouseButton::Left,
                    position,
                    modifiers,
                    click_count,
                }),
            ]);
        }
    }

    #[cfg(target_os = "macos")]
    pub fn title_bar_double_clicks(&self) -> usize {
        self.platform
            .windows
            .borrow()
            .iter()
            .map(|(_, state)| state.borrow().title_bar_double_clicks)
            .sum()
    }

    pub fn click(&self, position: gpui::Point<gpui::Pixels>) {
        let modifiers = gpui::Modifiers::default();
        self.pointer([
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }),
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
            }),
        ]);
    }

    pub fn drag(&self, from: gpui::Point<gpui::Pixels>, to: gpui::Point<gpui::Pixels>) {
        let motion = |position| {
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position,
                pressed_button: Some(gpui::MouseButton::Left),
                ..Default::default()
            })
        };
        self.hover(from);
        self.pointer([
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position: from,
                click_count: 1,
                ..Default::default()
            }),
            motion(from - point(px(10.), px(0.))),
            motion(to),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position: to,
                click_count: 1,
                ..Default::default()
            }),
        ]);
    }

    pub fn right_click(&self, position: gpui::Point<gpui::Pixels>) {
        let modifiers = gpui::Modifiers::default();
        self.pointer([
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }),
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
            }),
        ]);
    }

    pub fn hover(&self, position: gpui::Point<gpui::Pixels>) {
        self.pointer([gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers: gpui::Modifiers::default(),
        })]);
    }

    pub fn wheel(&self, position: gpui::Point<gpui::Pixels>, y: f32) {
        self.pointer([gpui::PlatformInput::Scroll(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(y))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        })]);
    }

    fn pointer(&self, events: impl IntoIterator<Item = gpui::PlatformInput>) {
        let window: AnyWindowHandle = self.window.into();
        for event in events {
            self.app.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.dispatch_event(event, cx);
                })
                .unwrap()
            });
            self.platform.dispatcher.run_until_parked();
        }
        self.settle();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        use desktop_gpui::meeting::{
            MeetingServices, capture::CaptureEvent, host, live::LiveState,
        };
        use futures::StreamExt as _;

        if std::thread::panicking() {
            return;
        }
        let recorder = self.app.update(|cx| {
            let services = cx.try_global::<MeetingServices>()?.clone();
            let (changed, changes) = futures::channel::mpsc::unbounded();
            let watch = cx.subscribe(&LiveState::global(cx)?, move |_, _: &CaptureEvent, _| {
                changed.unbounded_send(()).ok();
            });
            Some((services, changes, watch, cx.foreground_executor().clone()))
        });
        let Some((services, mut changes, _watch, executor)) = recorder else {
            return;
        };
        let unfinished = services.capture.active_probe();
        let finished = async {
            host::acknowledged(host::stop(&services)).await.ok();
            while unfinished() {
                changes.next().await.expect("recording events ended early");
            }
        };
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let _entered = tokio.enter();
        executor
            .block_test(tokio::time::timeout(Duration::from_secs(30), finished))
            .expect("the recording never finished");
    }
}

fn prepare(runtime: &RuntimeHandle, fixtures: bool) {
    let mut state = runtime.state();
    while !matches!(
        *state.borrow_and_update(),
        desktop_runtime::RuntimeState::Ready
    ) {
        futures::executor::block_on(state.changed()).unwrap();
    }
    let scripts = if fixtures {
        screen_fixtures()
    } else {
        Vec::new()
    };
    let reply = runtime
        .submit(move |services| async move {
            let failed = |error: sqlx::Error| ServiceError::Failed(error.to_string().into());
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                .bind(desktop_gpui::product::onboarding::NEEDED_KEY)
                .execute(services.db.pool())
                .await
                .map_err(failed)?;
            sqlx::query(
                "INSERT INTO app_settings (id, value_json) VALUES ('github_star_prompt_answered', 'true')",
            )
            .execute(services.db.pool())
            .await
            .map_err(failed)?;
            for script in scripts {
                sqlx::raw_sql(sqlx::AssertSqlSafe(script))
                    .execute(services.db.pool())
                    .await
                    .map_err(failed)?;
            }
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
}

fn screen_fixtures() -> Vec<String> {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/screens");
    let mut files = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
        .collect::<Vec<_>>();
    files.sort();
    files
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

struct NoFiles;

impl desktop_gpui::meeting::upload::Files for NoFiles {
    fn pick(
        &self,
        _: desktop_gpui::platform::dialogs::Picker,
        _: &mut gpui::App,
    ) -> futures::future::LocalBoxFuture<'static, desktop_runtime::Result<Option<std::path::PathBuf>>>
    {
        Box::pin(async { Ok(None) })
    }

    fn open_folder(&self, _: &std::path::Path, _: &mut gpui::App) {}
}

struct NoApps;

impl desktop_gpui::product::local::imports::InstalledApps for NoApps {
    fn list(
        &self,
    ) -> desktop_runtime::Result<Vec<desktop_gpui::product::local::imports::InstalledApp>> {
        Ok(Vec::new())
    }
}

struct Reminders;

impl desktop_gpui::product::ticket::Reminders for Reminders {
    fn status(&self) -> desktop_gpui::product::ticket::Access {
        desktop_gpui::product::ticket::Access::NotDetermined
    }

    fn request(&self) -> desktop_gpui::product::ticket::Access {
        self.status()
    }
}

struct NoGithub;

impl desktop_gpui::workspace::task::Github for NoGithub {
    fn get(
        &self,
        _: String,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>> {
        Box::pin(async { Err(ServiceError::Unsupported("no network in tests".into())) })
    }
}
