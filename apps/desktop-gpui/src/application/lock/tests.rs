use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use futures::channel::oneshot;
use gpui::TestAppContext;

use super::*;

/// Device authentication whose prompts the test answers one by one.
#[derive(Clone, Default)]
struct FakeAuth(Arc<Mutex<VecDeque<oneshot::Sender<bool>>>>);

impl FakeAuth {
    fn prompts(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn answer(&self, approved: bool, cx: &mut TestAppContext) {
        let prompt = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a prompt is open");
        let _ = prompt.send(approved);
        cx.run_until_parked();
    }
}

impl device_auth::DeviceAuth for FakeAuth {
    fn available(&self) -> bool {
        true
    }

    fn authenticate(&self, _: &str) -> oneshot::Receiver<bool> {
        let (sender, receiver) = oneshot::channel();
        self.0.lock().unwrap().push_back(sender);
        receiver
    }
}

fn install_fake(enabled: bool, locked_notes: &[&str], cx: &mut TestAppContext) -> FakeAuth {
    let auth = FakeAuth::default();
    cx.update(|cx| {
        cx.set_global(device_auth::Installed(Arc::new(auth.clone())));
        cx.set_global(AppLock {
            available: true,
            locked_notes: Some(
                locked_notes
                    .iter()
                    .map(|id| SessionId((*id).into()))
                    .collect(),
            ),
            ..Default::default()
        });
        set_enabled(Some(enabled), cx);
    });
    cx.run_until_parked();
    auth
}

#[gpui::test]
fn hiding_the_main_window_relocks_and_a_stale_prompt_cannot_unlock(cx: &mut TestAppContext) {
    let auth = install_fake(true, &["s-locked"], cx);
    let note = SessionId("s-locked".into());
    // The launch prompt opens by itself.
    assert_eq!(auth.prompts(), 1);
    auth.answer(true, cx);
    cx.update(|cx| {
        assert!(!app_locked(cx));
        reveal_note(note.clone(), cx).detach();
    });
    auth.answer(true, cx);
    cx.read(|cx| assert_eq!(note_access(&note, cx), NoteAccess::Open));

    // Hiding locks without prompting and hides revealed notes again.
    cx.update(main_hidden);
    cx.read(|cx| {
        assert!(app_locked(cx));
        assert_eq!(note_access(&note, cx), NoteAccess::Locked);
    });
    assert_eq!(auth.prompts(), 0);

    // Showing prompts; hiding before it is answered makes that answer worthless, and the
    // next show prompts again once it settles.
    cx.update(main_shown);
    assert_eq!(auth.prompts(), 1);
    cx.update(main_hidden);
    cx.update(main_shown);
    auth.answer(true, cx);
    cx.read(|cx| assert!(app_locked(cx)));
    assert_eq!(auth.prompts(), 1);
    auth.answer(true, cx);
    cx.read(|cx| assert!(!app_locked(cx)));
}

#[gpui::test]
fn locked_notes_stay_hidden_until_the_owner_authenticates(cx: &mut TestAppContext) {
    let auth = install_fake(false, &["s-locked"], cx);
    let note = SessionId("s-locked".into());
    // Without "Lock app" nothing prompts at launch, but the locked note is still gated.
    assert_eq!(auth.prompts(), 0);
    cx.read(|cx| {
        assert!(!app_locked(cx));
        assert_eq!(note_access(&note, cx), NoteAccess::Locked);
        assert_eq!(
            note_access(&SessionId("s-open".into()), cx),
            NoteAccess::Open
        );
    });

    let declined = cx.update(|cx| reveal_note(note.clone(), cx));
    auth.answer(false, cx);
    assert!(!futures::executor::block_on(declined));
    cx.read(|cx| assert_eq!(note_access(&note, cx), NoteAccess::Locked));

    let approved = cx.update(|cx| reveal_note(note.clone(), cx));
    auth.answer(true, cx);
    assert!(futures::executor::block_on(approved));
    cx.read(|cx| assert_eq!(note_access(&note, cx), NoteAccess::Open));
}

#[gpui::test]
fn the_lock_setting_loads_when_the_library_opens_after_the_window(cx: &mut TestAppContext) {
    use desktop_runtime::Profile;
    use futures::executor::block_on;

    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
    block_on(ready.receive()).unwrap();
    let stored = block_on(async {
        let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
        let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
        watch.unsubscribe().await.unwrap();
        snapshot
    });
    let base = stored["lock_app"].clone();
    block_on(
        settings::save(&runtime, "lock_app".into(), base, Value::Bool(true))
            .unwrap()
            .receive(),
    )
    .unwrap();
    block_on(runtime.shutdown()).unwrap();

    // The main window installs the lock while the runtime is still opening the library.
    let (runtime, _ready) = RuntimeHandle::start(profile).unwrap();
    let auth = FakeAuth::default();
    cx.update(|cx| {
        cx.set_global(device_auth::Installed(Arc::new(auth.clone())));
        cx.set_global(AppLock {
            available: true,
            ..Default::default()
        });
        watch(&runtime, cx);
    });
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.read(|cx| app_locked(cx) && note_lock_known(cx)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    cx.read(|cx| {
        assert!(app_locked(cx), "the library must stay locked");
        assert!(note_lock_known(cx), "note locks must load");
    });
    block_on(runtime.shutdown()).unwrap();
}

/// A watch whose first read failed reported the error and then applied the empty rows as a
/// read, so `locked_notes` became empty and every locked note opened without authentication.
#[gpui::test]
fn a_failed_locked_notes_read_is_never_applied_as_rows(cx: &mut TestAppContext) {
    use std::{cell::RefCell, rc::Rc};

    use desktop_runtime::Profile;
    use futures::executor::block_on;

    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    // The subscription succeeds; its first read fails.
    let results = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        let results = results.clone();
        follow(
            &runtime,
            |runtime| runtime.watch_query("SELECT ids FROM missing_table".into(), vec![]),
            cx,
            move |rows, _| results.borrow_mut().push(rows.is_ok()),
        );
    });
    for _ in 0..400 {
        cx.run_until_parked();
        if !results.borrow().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    cx.run_until_parked();
    assert_eq!(*results.borrow(), [false]);
    block_on(runtime.shutdown()).unwrap();
}

struct LockedAppFixture {
    _profile: tempfile::TempDir,
    runtime: RuntimeHandle,
    session_id: SessionId,
    auth: FakeAuth,
    main_window: gpui::AnyWindowHandle,
    app_entity: gpui::Entity<crate::application::ApplicationView>,
}

fn wait_until(cx: &mut TestAppContext, mut pred: impl FnMut(&mut TestAppContext) -> bool) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(10);
    while !pred(cx) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for app lock test condition"
        );
        cx.executor().advance_clock(Duration::from_millis(5));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn start_locked_app(cx: &mut TestAppContext) -> LockedAppFixture {
    use desktop_runtime::{Profile, RuntimeState, ServiceError};
    use futures::executor::block_on;
    use serde_json::json;

    crate::platform::os::go_headless();
    cx.executor().allow_parking();

    let profile = tempfile::tempdir().unwrap();
    let (runtime, ready) = crate::runtime_bridge::start(Profile {
        database: profile.path().join("library.sqlite"),
    })
    .unwrap();
    let mut state = runtime.state();
    while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
        block_on(state.changed()).unwrap();
    }
    let created = block_on(runtime.create_note("Locked note".into()).unwrap().receive()).unwrap();
    let session_id = created.summary.id;
    let summary_sid = session_id.0.clone();
    let summary_body = json!({
        "type": "doc",
        "content": [
            {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Locked note"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Private summary"}]}
        ]
    })
    .to_string();
    block_on(
        runtime
            .submit(move |services| async move {
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                    .bind(crate::product::onboarding::NEEDED_KEY)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                sqlx::query(
                    "INSERT INTO app_settings (id, value_json) VALUES ('lock_app', 'true')
                     ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
                )
                .execute(services.db.pool())
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET locked = 1 WHERE id = ?".into(),
                        vec![json!(summary_sid.clone())],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                services
                    .executor
                    .execute(
                        "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                         VALUES ('locked-summary', ?, 'summary', '', 'prosemirror_json', ?, 0)"
                            .into(),
                        vec![json!(summary_sid), json!(summary_body)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();

    let auth = FakeAuth::default();
    cx.update(|cx| {
        crate::ui::theme::UiFonts::init(cx);
        cx.set_global(device_auth::Installed(Arc::new(auth.clone())));
    });
    let root_path = profile.path().to_path_buf();
    let rt = runtime.clone();
    let window = cx.add_window(|window, cx| {
        crate::application::ApplicationView::new(
            rt,
            ready,
            crate::launch::Storage {
                channel: None,
                root: root_path.clone(),
                database_dir: root_path.clone(),
                pointer: Some(root_path.join("storage.json")),
            },
            window,
            cx,
        )
    });
    let main_window: gpui::AnyWindowHandle = window.into();
    let app_entity = window.update(cx, |_, _, cx| cx.entity()).unwrap();

    wait_until(cx, |cx| {
        cx.read(|cx| app_locked(cx) && note_lock_known(cx) && app_entity.read(cx).native_ready())
            && auth.prompts() == 1
    });
    auth.answer(true, cx);
    cx.read(|cx| {
        assert!(!app_locked(cx));
        assert_eq!(note_access(&session_id, cx), NoteAccess::Locked);
    });

    LockedAppFixture {
        _profile: profile,
        runtime,
        session_id,
        auth,
        main_window,
        app_entity,
    }
}

#[gpui::test]
fn workspace_shortcuts_work_after_unlocking_app_over_a_locked_note(cx: &mut TestAppContext) {
    use futures::executor::block_on;
    use gpui::Focusable;

    let fixture = start_locked_app(cx);
    let session_id = fixture.session_id.clone();
    let main_window = fixture.main_window;
    let app_entity = fixture.app_entity.clone();

    // Open and reveal the locked note, then focus its summary editor.
    cx.update(|cx| {
        app_entity.update(cx, |app, cx| {
            app.workspace().update(cx, |workspace, cx| {
                workspace.open_route(
                    crate::workspace::navigation::Route::Session(session_id.clone()),
                    false,
                    cx,
                );
            });
        });
    });
    let revealed = cx.update(|cx| reveal_note(session_id.clone(), cx));
    fixture.auth.answer(true, cx);
    assert!(block_on(revealed));
    cx.read(|cx| assert_eq!(note_access(&session_id, cx), NoteAccess::Open));

    wait_until(cx, |cx| {
        let _ = cx
            .update(|cx| cx.update_window(main_window, |_, window, cx| window.draw(cx).clear(cx)));
        cx.read(|cx| {
            app_entity
                .read(cx)
                .workspace()
                .read(cx)
                .note()
                .read(cx)
                .summary_editors()
                .first()
                .is_some_and(|editor| editor.read(cx).is_loaded())
        })
    });

    let summary_focus = cx.read(|cx| {
        app_entity
            .read(cx)
            .workspace()
            .read(cx)
            .note()
            .read(cx)
            .summary_editors()[0]
            .focus_handle(cx)
    });
    let workspace_focus = cx.read(|cx| app_entity.read(cx).workspace().focus_handle(cx));
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, cx| {
            summary_focus.focus(window, cx);
            window.draw(cx).clear(cx);
            assert!(summary_focus.is_focused(window));
            assert!(summary_focus.is_rendered(window));
        })
        .unwrap();
    });
    cx.run_until_parked();

    let sidebar_shortcut = if cfg!(target_os = "macos") {
        "cmd-\\"
    } else {
        "ctrl-\\"
    };
    let dispatch_shortcut = |cx: &mut TestAppContext| -> gpui::DispatchEventResult {
        let keystroke = gpui::Keystroke::parse(sidebar_shortcut).unwrap();
        cx.update(|cx| {
            cx.update_window(main_window, |_, window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                        keystroke,
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                )
            })
            .unwrap()
        })
    };
    let sidebar_expanded = |cx: &mut TestAppContext| {
        cx.read(|cx| app_entity.read(cx).workspace().read(cx).sidebar_expanded())
    };
    let sidebar_before = sidebar_expanded(cx);

    // Hiding the main window locks the app and revokes the note reveal. While the lock screen is
    // visible, the hidden workspace must not take focus or handle shortcuts.
    cx.update(main_hidden);
    cx.read(|cx| {
        assert!(app_locked(cx));
        assert_eq!(note_access(&session_id, cx), NoteAccess::Locked);
    });
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
    });
    cx.run_until_parked();
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, _| {
            assert!(
                !workspace_focus.is_focused(window),
                "hidden workspace must not be focused while app lock screen is visible"
            );
            assert!(!workspace_focus.is_rendered(window));
        })
        .unwrap();
    });
    let _ = dispatch_shortcut(cx);
    assert_eq!(
        sidebar_expanded(cx),
        sidebar_before,
        "workspace shortcuts must not act while app lock screen is visible"
    );

    // Reopening and authenticating for the app only leaves the note behind its note lock screen.
    // Workspace shortcuts must work immediately without requiring a manual click to refocus.
    cx.update(main_shown);
    fixture.auth.answer(true, cx);
    cx.read(|cx| {
        assert!(!app_locked(cx));
        assert_eq!(note_access(&session_id, cx), NoteAccess::Locked);
    });
    assert!(
        !dispatch_shortcut(cx).propagate,
        "workspace shortcut must be handled immediately after unlocking the app over a locked note"
    );
    assert_ne!(
        sidebar_expanded(cx),
        sidebar_before,
        "sidebar shortcut must toggle the workspace immediately after app unlock"
    );
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, _| {
            assert!(
                !summary_focus.is_rendered(window),
                "locked note editor must remain hidden behind its note lock screen"
            );
        })
        .unwrap();
    });

    let _ = block_on(fixture.runtime.shutdown());
}

#[gpui::test]
fn settings_search_regains_focus_after_unlocking_app(cx: &mut TestAppContext) {
    use futures::executor::block_on;
    use gpui::Focusable;

    let fixture = start_locked_app(cx);
    let main_window = fixture.main_window;
    let app_entity = fixture.app_entity.clone();

    cx.update(|cx| {
        cx.update_window(main_window, |_, window, cx| {
            app_entity.update(cx, |app, cx| {
                app.open_product(crate::contracts::ProductRoute::Settings, window, cx);
            });
            window.draw(cx).clear(cx);
        })
        .unwrap();
    });
    cx.run_until_parked();

    let search = cx.read(|cx| {
        app_entity
            .read(cx)
            .product
            .as_ref()
            .expect("settings product pane must be open")
            .read(cx)
            .search()
            .clone()
    });
    let search_focus = cx.read(|cx| search.focus_handle(cx));
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, cx| {
            search_focus.focus(window, cx);
            window.draw(cx).clear(cx);
            assert!(search_focus.is_focused(window));
            assert!(search_focus.is_rendered(window));
        })
        .unwrap();
    });
    cx.simulate_keystrokes(main_window, "a u d");
    cx.read(|cx| assert_eq!(search.read(cx).buffer.text, "aud"));

    // Locking hides Settings and blurs focus so typing cannot reach the hidden search input.
    cx.update(main_hidden);
    cx.read(|cx| assert!(app_locked(cx)));
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
    });
    cx.run_until_parked();
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, _| {
            assert!(!search_focus.is_focused(window));
            assert!(!search_focus.is_rendered(window));
        })
        .unwrap();
    });
    cx.simulate_keystrokes(main_window, "x");
    cx.read(|cx| assert_eq!(search.read(cx).buffer.text, "aud"));

    // Unlocking restores Settings search focus so typing extends the query without refocusing.
    cx.update(main_shown);
    fixture.auth.answer(true, cx);
    cx.read(|cx| assert!(!app_locked(cx)));
    cx.update(|cx| {
        cx.update_window(main_window, |_, window, _| {
            assert!(
                search_focus.is_focused(window),
                "settings search must regain focus after unlocking the app"
            );
            assert!(search_focus.is_rendered(window));
        })
        .unwrap();
    });
    cx.simulate_keystrokes(main_window, "i o");
    cx.read(|cx| assert_eq!(search.read(cx).buffer.text, "audio"));

    let _ = block_on(fixture.runtime.shutdown());
}
