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
    // Without the app lock nothing prompts at launch, but the locked note is still gated.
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
    let (loaded, settled) = oneshot::channel();
    let _observation = cx.update(|cx| {
        let mut loaded = Some(loaded);
        let mut check = move |cx: &mut App| {
            if app_locked(cx)
                && note_lock_known(cx)
                && let Some(loaded) = loaded.take()
            {
                let _ = loaded.send(());
            }
        };
        check(cx);
        cx.observe_global::<AppLock>(check)
    });
    cx.foreground_executor().block_test(settled).unwrap();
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
        cx.bind_keys(crate::native_events::workspace_bindings(cx));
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

#[test]
fn revealing_locked_note_resumes_deferred_recovery_and_unblocks_recording() {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use desktop_runtime::{CancellationToken, Profile};
    use futures::executor::block_on;
    use gpui::{Entity, Role, size};
    use serde_json::json;

    use crate::{
        application::toasts::{self, Toasts},
        meeting::{
            MeetingServices,
            capture::{CAPTURE_TEST_LOCK, CaptureConfig, CaptureService, StartResolver},
            config::{CloudAccess, ProviderServices},
            model::Retention,
            playback::Playback,
            recovery,
            retention::session_directory,
            store::TranscriptStore,
        },
        ui::a11y::TestA11yWindow,
    };

    struct TestStorage(PathBuf);
    impl anlg_storage::StorageRuntime for TestStorage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
    }

    struct ToastHost {
        toasts: Entity<Toasts>,
    }
    impl gpui::Render for ToastHost {
        fn render(
            &mut self,
            _: &mut Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            div().size_full().child(self.toasts.clone())
        }
    }

    fn silent_chunk(path: &std::path::Path) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..3_200 {
            writer.write_sample(0i16).unwrap();
        }
        writer.finalize().unwrap();
    }

    let _capture_lock = block_on(CAPTURE_TEST_LOCK.lock());

    // Minimal local HTTP batch STT server for deferred recovery.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_thread = server_stop.clone();
    let server_thread = std::thread::spawn(move || {
        while !server_stop_thread.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut data = Vec::new();
            let mut buffer = [0u8; 8192];
            let headers = loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break None,
                    Ok(count) => {
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                    }
                }
            };
            let Some(headers) = headers else { continue };
            let header = String::from_utf8_lossy(&data[..headers]);
            let length = header
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while data.len() < headers + length {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => data.extend_from_slice(&buffer[..count]),
                }
            }
            let body = json!({
                "metadata": {},
                "results": {
                    "channels": [{
                        "alternatives": [{
                            "transcript": "unlocked recovery",
                            "confidence": 1.0,
                            "words": [
                                {"word": "unlocked", "start": 0.0, "end": 0.1, "confidence": 1.0, "speaker": 0},
                                {"word": "recovery", "start": 0.1, "end": 0.2, "confidence": 1.0, "speaker": 0}
                            ]
                        }]
                    }]
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let tempdir = tempfile::tempdir().unwrap();
    let vault = tempdir.path().to_path_buf();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: vault.join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();

    let sql = |query: &str, params: Vec<Value>| {
        let query = query.to_owned();
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(query, params)
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        block_on(reply.receive()).unwrap()
    };

    sql(
        "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES
            ('current_stt_provider', '\"deepgram\"'),
            ('current_stt_model', '\"nova-3\"'),
            ('spoken_languages', '\"[\\\"en\\\"]\"'),
            ('ai_provider:stt:deepgram', ?)",
        vec![json!(json!({"base_url": server_url}).to_string())],
    );

    let ok_session = block_on(
        runtime
            .create_note("Locked Recoverable".into())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .summary
    .id;
    let fail_session = block_on(
        runtime
            .create_note("Locked Unrecoverable".into())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .summary
    .id;
    let ok_transcript = uuid::Uuid::new_v4().to_string();
    let fail_transcript = uuid::Uuid::new_v4().to_string();
    let started_ms: i64 = 1_764_149_234_123;
    for (session, transcript) in [
        (&ok_session, &ok_transcript),
        (&fail_session, &fail_transcript),
    ] {
        sql(
            "UPDATE sessions SET locked = 1 WHERE id = ?",
            vec![json!(session)],
        );
        sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)",
            vec![json!(transcript), json!(session), json!(started_ms)],
        );
        sql(
            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)",
            vec![
                json!(format!("capture_lifecycle_pending:{}", session.0)),
                json!(
                    json!({
                        "version": 1,
                        "sessionId": session,
                        "transcriptId": transcript,
                        "retainAudio": true,
                        "startedAt": started_ms,
                    })
                    .to_string()
                ),
            ],
        );
    }

    let ok_dir = session_directory(&vault, &ok_session).unwrap();
    let ok_chunk = ok_dir
        .join("audio-recovery")
        .join(format!("{started_ms}-0-1000-0.mp3"));
    std::fs::create_dir_all(ok_chunk.parent().unwrap()).unwrap();
    silent_chunk(&ok_chunk);

    let fail_dir = session_directory(&vault, &fail_session).unwrap();
    let fail_partial = fail_dir
        .join("audio-recovery")
        .join(format!("{started_ms}-0-0.part"));
    std::fs::create_dir_all(fail_partial.parent().unwrap()).unwrap();
    std::fs::write(&fail_partial, b"unreadable-audio").unwrap();

    let providers = ProviderServices {
        runtime: runtime.clone(),
        api_url: server_url.clone(),
        cloud: Arc::new(|| {
            Box::pin(async {
                Ok(CloudAccess {
                    access_token: "fixture-token".into(),
                    user_id: "fixture-owner".into(),
                    is_paid: true,
                })
            })
        }),
        local: {
            let url = server_url.clone();
            Arc::new(move |_| {
                let url = url.clone();
                Box::pin(async move { Ok(url) })
            })
        },
        on_device: Arc::new(|| Box::pin(async { Default::default() })),
        secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
        secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        subscription_coordinator: Default::default(),
        antigravity: None,
    };

    let start_resolver: StartResolver = {
        let recovery = providers.recovery_resolver();
        Arc::new(move |session| {
            let recovery = recovery.clone();
            Box::pin(async move {
                Ok(CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: Retention::Forever,
                    memo: String::new(),
                    recovery: Some(recovery),
                    setup: None,
                    substituted: None,
                })
            })
        })
    };
    let capture = CaptureService::spawn(
        runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(TestStorage(vault.clone())),
        start_resolver,
    )
    .unwrap();

    // Startup recovery defers both locked notes without emitting errors.
    let startup_reports = block_on(
        runtime
            .service({
                let runtime = runtime.clone();
                let vault = vault.clone();
                let activities = capture.activities.clone();
                let resolver = providers.recovery_resolver();
                move |_| async move {
                    recovery::recover_startup(&runtime, vault, activities, resolver).await
                }
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert!(startup_reports.is_empty());

    let auth = FakeAuth::default();
    let meeting_services = MeetingServices {
        capture: capture.clone(),
        playback: Playback::spawn().unwrap(),
        vault: vault.clone(),
    };
    let locked_set: HashSet<SessionId> = [ok_session.clone(), fail_session.clone()]
        .into_iter()
        .collect();
    let window = TestA11yWindow::open(
        size(px(800.), px(600.)),
        {
            let auth = auth.clone();
            let runtime = runtime.clone();
            let meeting_services = meeting_services.clone();
            let providers = providers.clone();
            move |cx| {
                cx.set_global(crate::i18n::LocaleState::default());
                cx.set_global(device_auth::Installed(Arc::new(auth)));
                cx.set_global(meeting_services);
                cx.set_global(providers);
                cx.set_global(AppLock {
                    runtime: Some(runtime),
                    available: true,
                    enabled: Some(false),
                    locked_notes: Some(locked_set),
                    ..Default::default()
                });
            }
        },
        |_, cx| ToastHost {
            toasts: toasts::install(cx),
        },
    );

    let answer_auth = |approved: bool| {
        let prompt = auth
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("an auth prompt is open");
        let _ = prompt.send(approved);
        window.platform.dispatcher.run_until_parked();
    };

    let wait_until = |done: &dyn Fn() -> bool| {
        for _ in 0..1000 {
            window.platform.dispatcher.run_until_parked();
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for deferred locked-note recovery");
    };

    let has_marker = |session: &SessionId| {
        !sql(
            "SELECT id FROM app_settings WHERE id = ?",
            vec![json!(format!("capture_lifecycle_pending:{}", session.0))],
        )
        .is_empty()
    };

    // Recovery and Discard delete the marker before they drop the note's activity lease, which
    // Record needs.
    let settled = |session: &SessionId| {
        !has_marker(session) && capture.activities.acquire(session.clone()).is_ok()
    };

    let stop_capture = || {
        let _ = block_on(capture.stop().unwrap());
        for _ in 0..200 {
            if matches!(
                capture.take_update(u64::MAX).phase,
                Phase::Idle | Phase::Failed
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // 1. Revealing a recoverable locked note resumes recovery, clears the marker, and unblocks Record.
    let reveal_ok = window.app.update(|cx| reveal_note(ok_session.clone(), cx));
    answer_auth(true);
    assert!(block_on(reveal_ok));
    wait_until(&|| settled(&ok_session));
    assert!(!ok_chunk.exists());
    let loaded = block_on(
        TranscriptStore(runtime.clone())
            .load(ok_session.clone(), CancellationToken::new())
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert!(
        loaded
            .transcripts
            .iter()
            .any(|t| t.words.iter().any(|w| w.text.trim() == "unlocked")),
        "deferred recovery must recover words into the revealed locked note"
    );
    block_on(capture.start(ok_session.clone()).unwrap())
        .unwrap()
        .expect("recording must succeed after deferred locked-note recovery completes");
    stop_capture();

    // 2. Revealing an unrecoverable locked note offers a non-dismissible Discard toast; discarding
    // clears the marker and unblocks recording.
    let reveal_fail = window
        .app
        .update(|cx| reveal_note(fail_session.clone(), cx));
    answer_auth(true);
    assert!(block_on(reveal_fail));
    wait_until(&|| {
        window
            .draw_tree()
            .try_find(Role::Button, "Discard")
            .is_some()
    });
    let tree = window.draw_tree();
    assert!(tree.try_find(Role::Button, "Dismiss").is_none());
    let discard = tree.find(Role::Button, "Discard");
    assert!(
        has_marker(&fail_session),
        "marker must remain until user chooses Discard"
    );
    assert!(
        fail_partial.exists(),
        "unreadable partial must remain until user chooses Discard"
    );
    window.press(discard.id);
    wait_until(&|| settled(&fail_session));
    assert!(!fail_partial.exists());
    block_on(capture.start(fail_session.clone()).unwrap())
        .unwrap()
        .expect("recording must succeed after discarding failed locked-note recovery");
    stop_capture();

    drop(window);
    drop(meeting_services);
    drop(capture);
    block_on(runtime.shutdown()).unwrap();
    access::close(&ok_session.0);
    access::close(&fail_session.0);
    server_stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}

#[test]
fn permanent_unlock_keeps_discard_toast_across_app_relock() {
    use std::{path::PathBuf, time::Duration};

    use desktop_runtime::Profile;
    use futures::executor::block_on;
    use gpui::{Entity, Role, size};
    use serde_json::json;

    use crate::{
        application::toasts::{self, Toasts},
        meeting::{
            MeetingServices,
            capture::{CAPTURE_TEST_LOCK, CaptureConfig, CaptureService, StartResolver},
            config::{CloudAccess, ProviderServices},
            model::Retention,
            playback::Playback,
            retention::session_directory,
            store::TranscriptStore,
        },
        ui::a11y::TestA11yWindow,
    };

    struct TestStorage(PathBuf);
    impl anlg_storage::StorageRuntime for TestStorage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
    }

    struct ToastHost {
        toasts: Entity<Toasts>,
    }
    impl gpui::Render for ToastHost {
        fn render(
            &mut self,
            _: &mut Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            div().size_full().child(self.toasts.clone())
        }
    }

    let _capture_lock = block_on(CAPTURE_TEST_LOCK.lock());
    let tempdir = tempfile::tempdir().unwrap();
    let vault = tempdir.path().to_path_buf();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: vault.join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();

    let sql = |query: &str, params: Vec<Value>| {
        let query = query.to_owned();
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(query, params)
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        block_on(reply.receive()).unwrap()
    };

    let permanent_session = block_on(
        runtime
            .create_note("Permanently Unlocked".into())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .summary
    .id;
    let revealed_session = block_on(
        runtime
            .create_note("Temporarily Revealed".into())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .summary
    .id;
    let started_ms: i64 = 1_764_149_234_123;
    for session in [&permanent_session, &revealed_session] {
        let transcript = uuid::Uuid::new_v4().to_string();
        sql(
            "UPDATE sessions SET locked = 1 WHERE id = ?",
            vec![json!(session)],
        );
        sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)",
            vec![json!(transcript), json!(session), json!(started_ms)],
        );
        sql(
            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)",
            vec![
                json!(format!("capture_lifecycle_pending:{}", session.0)),
                json!(
                    json!({
                        "version": 1,
                        "sessionId": session,
                        "transcriptId": transcript,
                        "retainAudio": true,
                        "startedAt": started_ms,
                    })
                    .to_string()
                ),
            ],
        );
        let partial = session_directory(&vault, session)
            .unwrap()
            .join("audio-recovery")
            .join(format!("{started_ms}-0-0.part"));
        std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
        std::fs::write(&partial, b"unreadable-audio").unwrap();
    }

    let providers = ProviderServices {
        runtime: runtime.clone(),
        api_url: "http://127.0.0.1:1".into(),
        cloud: Arc::new(|| {
            Box::pin(async {
                Ok(CloudAccess {
                    access_token: "fixture-token".into(),
                    user_id: "fixture-owner".into(),
                    is_paid: true,
                })
            })
        }),
        local: Arc::new(|_| Box::pin(async { Ok("http://127.0.0.1:1".into()) })),
        on_device: Arc::new(|| Box::pin(async { Default::default() })),
        secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
        secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        subscription_coordinator: Default::default(),
        antigravity: None,
    };
    let start_resolver: StartResolver = {
        let recovery = providers.recovery_resolver();
        Arc::new(move |session| {
            let recovery = recovery.clone();
            Box::pin(async move {
                Ok(CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: Retention::Forever,
                    memo: String::new(),
                    recovery: Some(recovery),
                    setup: None,
                    substituted: None,
                })
            })
        })
    };
    let capture = CaptureService::spawn(
        runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(TestStorage(vault.clone())),
        start_resolver,
    )
    .unwrap();
    let auth = FakeAuth::default();
    let meeting_services = MeetingServices {
        capture: capture.clone(),
        playback: Playback::spawn().unwrap(),
        vault: vault.clone(),
    };
    let locked_set: HashSet<SessionId> = [permanent_session.clone(), revealed_session.clone()]
        .into_iter()
        .collect();
    let window = TestA11yWindow::open(
        size(px(800.), px(600.)),
        {
            let auth = auth.clone();
            let runtime = runtime.clone();
            let meeting_services = meeting_services.clone();
            let providers = providers.clone();
            move |cx| {
                cx.set_global(crate::i18n::LocaleState::default());
                cx.set_global(device_auth::Installed(Arc::new(auth)));
                cx.set_global(meeting_services);
                cx.set_global(providers);
                cx.set_global(AppLock {
                    runtime: Some(runtime),
                    available: true,
                    enabled: Some(true),
                    gate: Gate::Unlocked,
                    locked_notes: Some(locked_set),
                    ..Default::default()
                });
            }
        },
        |_, cx| ToastHost {
            toasts: toasts::install(cx),
        },
    );

    let answer_auth = |approved: bool| {
        let prompt = auth
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("an auth prompt is open");
        let _ = prompt.send(approved);
        window.platform.dispatcher.run_until_parked();
    };
    let status_count = || {
        window
            .draw_tree()
            .all()
            .into_iter()
            .filter(|node| node.role() == Role::Status)
            .count()
    };
    let wait_until = |done: &dyn Fn() -> bool| {
        for _ in 0..1000 {
            window.platform.dispatcher.run_until_parked();
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for app relock recovery toast state");
    };
    let has_marker = |session: &SessionId| {
        !sql(
            "SELECT id FROM app_settings WHERE id = ?",
            vec![json!(format!("capture_lifecycle_pending:{}", session.0))],
        )
        .is_empty()
    };

    // Permanently unlock the first note and temporarily reveal the second note.
    sql(
        "UPDATE sessions SET locked = 0 WHERE id = ?",
        vec![json!(permanent_session)],
    );
    window
        .app
        .update(|cx| note_lock_changed(permanent_session.clone(), false, cx));
    wait_until(&|| {
        status_count() == 1
            && window
                .draw_tree()
                .try_find(Role::Button, "Discard")
                .is_some()
    });

    let reveal = window
        .app
        .update(|cx| reveal_note(revealed_session.clone(), cx));
    answer_auth(true);
    assert!(block_on(reveal));
    wait_until(&|| status_count() == 2);

    // Relocking and reopening the app dismisses only the temporarily revealed locked note's
    // Discard toast, keeping the permanently unlocked note's Discard action available.
    window.app.update(lock_app);
    let unlock = window.app.update(unlock_app);
    answer_auth(true);
    assert!(block_on(unlock));
    window.app.update(|cx| {
        assert_eq!(note_access(&permanent_session, cx), NoteAccess::Open);
        assert_eq!(note_access(&revealed_session, cx), NoteAccess::Locked);
    });
    std::thread::sleep(Duration::from_millis(100));
    window
        .platform
        .dispatcher
        .advance_clock(Duration::from_millis(150));
    wait_until(&|| {
        status_count() == 1
            && window
                .draw_tree()
                .try_find(Role::Button, "Discard")
                .is_some()
    });

    // Clicking the surviving Discard button clears the permanently unlocked note's marker so
    // transcript clearing succeeds, while leaving the relocked note's marker intact.
    let discard_id = window.draw_tree().find(Role::Button, "Discard").id;
    window.press(discard_id);
    wait_until(&|| !has_marker(&permanent_session));
    assert!(has_marker(&revealed_session));
    block_on(
        TranscriptStore(runtime.clone())
            .clear(permanent_session.clone())
            .unwrap()
            .receive(),
    )
    .expect("clearing transcript must succeed after discarding the permanently unlocked note");

    drop(window);
    drop(meeting_services);
    drop(capture);
    block_on(runtime.shutdown()).unwrap();
    access::close(&permanent_session.0);
    access::close(&revealed_session.0);
}

/// A stored `lock_app` this build cannot read, such as one a newer version wrote, decoded as
/// the default and turned the lock off.
#[test]
fn an_unreadable_lock_value_keeps_the_app_locked() {
    let row = |id: &str, value: &str| serde_json::json!({ "id": id, "value_json": value, "oversized": 0, "source_rank": 0 });
    let legacy = |value: &str| row("legacy_settings_document", value);
    assert!(lock_setting(&[row("lock_app", r#"{"enabled":false}"#)]));
    assert!(lock_setting(&[legacy(r#"{"general":{"lock_app":"no"}}"#)]));
    assert!(lock_setting(&[legacy("{")]));
    assert!(!lock_setting(&[row("lock_app", "false"), legacy("{")]));
    assert!(!lock_setting(&[legacy(r#"{"general":{}}"#)]));
    let main = row("legacy_main_values_document", "{");
    assert!(!lock_setting(&[
        legacy(r#"{"general":{"lock_app":false}}"#),
        main
    ]));
    let oversized = |id: &str| serde_json::json!({ "id": id, "value_json": null, "oversized": 1, "source_rank": 0 });
    assert!(lock_setting(&[oversized("lock_app")]));
    assert!(!lock_setting(&[
        row("lock_app", "false"),
        oversized("legacy_main_values_document")
    ]));
}

/// An unread setting opened the gate when device auth was unavailable, and a library that
/// closed before the lock read it counted the setting as off, though notes may have been read.
#[gpui::test]
fn a_library_closed_before_the_lock_reads_it_keeps_the_gate_closed(cx: &mut TestAppContext) {
    use futures::executor::block_on;

    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    block_on(runtime.shutdown()).unwrap();
    cx.update(|cx| {
        cx.set_global(AppLock::default());
        watch(&runtime, cx);
    });
    // The runtime is already closed, so the watch reports `Closed` on its first poll.
    cx.run_until_parked();
    assert!(cx.read(is_gated));
}

/// Turning the lock on waited for the settings watch to read the write back, so a failed read
/// left the app open, and a read from before the write could turn it off again. A failed turn-on
/// restores the setting as last read, and a later turn-off lets the next read apply.
#[gpui::test]
fn turning_the_lock_on_holds_until_the_setting_is_read_back(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(device_auth::Installed(Arc::new(FakeAuth::default())));
        cx.set_global(AppLock {
            available: true,
            enabled: Some(false),
            ..Default::default()
        });
        turn_on(cx);
        assert!(app_locked(cx));
        set_enabled(Some(false), cx);
        assert!(
            app_locked(cx),
            "a read from before the write must not turn it off"
        );
        set_enabled(Some(true), cx);
        set_enabled(Some(false), cx);
        assert!(!app_locked(cx), "once read back, turning it off applies");
        turn_on(cx);
        save_failed(&Value::Bool(false), cx);
        assert!(
            app_locked(cx),
            "a failed older turn-off must not undo a newer turn-on"
        );
        save_failed(&Value::Bool(true), cx);
        assert!(
            !app_locked(cx),
            "a failed turn-on restores the setting as last read"
        );
        turn_on(cx);
        cancel_turn_on(cx);
        set_enabled(Some(false), cx);
        assert!(
            !app_locked(cx),
            "after a later turn-off the next read applies"
        );
    });
}

/// Turning the lock off while its turn-on was still saving queued the turn-off behind that write.
/// When the turn-on then failed, both were dropped and the setting stayed off, but the app
/// stayed locked until some other setting changed.
#[gpui::test]
fn a_failed_turn_on_cancelled_while_saving_restores_the_stored_setting(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(device_auth::Installed(Arc::new(FakeAuth::default())));
        cx.set_global(AppLock {
            available: true,
            ..Default::default()
        });
        set_enabled(Some(false), cx);
        turn_on(cx);
        cancel_turn_on(cx);
        assert!(
            app_locked(cx),
            "turning it off applies once it is read back"
        );
        save_failed(&Value::Bool(true), cx);
        assert!(
            !app_locked(cx),
            "the failed turn-on restores the stored off"
        );
    });
}

/// An unreadable setting acts as on: locked where device auth can unlock it, and as open as a
/// stored on where it cannot.
#[gpui::test]
fn an_unreadable_lock_value_acts_as_on_with_and_without_device_auth(cx: &mut TestAppContext) {
    let row = |value: &str| serde_json::json!({ "id": "lock_app", "value_json": value, "oversized": 0, "source_rank": 0 });
    cx.update(|cx| {
        cx.set_global(device_auth::Installed(Arc::new(FakeAuth::default())));
        for available in [true, false] {
            let gated = |value: &str, cx: &mut App| {
                cx.set_global(AppLock {
                    available,
                    ..Default::default()
                });
                set_enabled(Some(lock_setting(&[row(value)])), cx);
                is_gated(cx)
            };
            assert_eq!(gated("1", cx), gated("true", cx));
            assert_eq!(gated("1", cx), available);
        }
    });
}

/// A note kept open because it was still recording when the app locked closed only when the app
/// saw that capture end. When a newer recording started before the app saw the end, the locked
/// note stayed open to meeting writes.
#[gpui::test]
fn a_note_relocks_once_its_capture_ends_even_if_a_newer_one_started(cx: &mut TestAppContext) {
    use std::{path::PathBuf, time::Duration};

    use desktop_runtime::Profile;
    use futures::executor::block_on;

    use crate::meeting::{
        MeetingServices,
        capture::{CAPTURE_TEST_LOCK, CaptureConfig, CaptureService, StartResolver},
        model::Retention,
        playback::Playback,
    };

    struct TestStorage(PathBuf);
    impl anlg_storage::StorageRuntime for TestStorage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
    }

    cx.executor().allow_parking();
    let _capture_lock = block_on(CAPTURE_TEST_LOCK.lock());
    let tempdir = tempfile::tempdir().unwrap();
    let vault = tempdir.path().to_path_buf();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: vault.join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let note = |title: &str| {
        block_on(runtime.create_note(title.into()).unwrap().receive())
            .unwrap()
            .summary
            .id
    };
    let (earlier, newer) = (note("Earlier"), note("Newer"));
    let start_resolver: StartResolver = Arc::new(|session| {
        Box::pin(async move {
            Ok(CaptureConfig {
                params: anlg_listener_core::actors::SessionParams {
                    session_id: session.0.to_string(),
                    retain_audio: Some(true),
                    languages: Vec::new(),
                    onboarding: false,
                    transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                    model: "fixture-batch".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: String::new(),
                    keywords: Vec::new(),
                    mic_device: None,
                    participant_human_ids: Vec::new(),
                    self_human_id: None,
                    speaker_assignments: Vec::new(),
                    capture_started_at_ms: None,
                    preserve_existing_archive: false,
                },
                provider: "fixture".into(),
                retention: Retention::Forever,
                memo: String::new(),
                recovery: None,
                setup: None,
                substituted: None,
            })
        })
    });
    let capture = CaptureService::spawn(
        runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(TestStorage(vault.clone())),
        start_resolver,
    )
    .unwrap();
    let settle = |done: &dyn Fn(&CaptureService) -> bool| {
        for _ in 0..500 {
            if done(&capture) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for the capture");
    };
    let records = |session: &SessionId| {
        block_on(capture.start(session.clone()).unwrap())
            .unwrap()
            .unwrap();
        settle(&|capture| {
            let update = capture.take_update(u64::MAX);
            update.session.as_ref() == Some(session) && update.phase == Phase::Listening
        });
    };
    let stops = || {
        let _ = block_on(capture.stop().unwrap());
        settle(&|capture| {
            matches!(
                capture.take_update(u64::MAX).phase,
                Phase::Idle | Phase::Failed
            ) && capture.saving_in_background().is_empty()
        });
    };
    let open = |session: &SessionId| access::param().as_str().unwrap().contains(&*session.0);

    let auth = install_fake(false, &[&earlier.0], cx);
    cx.update(|cx| {
        cx.set_global(MeetingServices {
            capture: capture.clone(),
            playback: Playback::spawn().unwrap(),
            vault: vault.clone(),
        });
        reveal_note(earlier.clone(), cx).detach();
    });
    auth.answer(true, cx);
    records(&earlier);
    cx.update(lock_app);
    assert!(
        open(&earlier),
        "a recording note keeps writing after the app locks"
    );

    // The earlier capture ends and a newer one starts before the app sees the end.
    stops();
    records(&newer);
    stops();
    cx.update(|cx| capture_ended(&newer, cx));
    cx.read(|cx| assert_eq!(note_access(&earlier, cx), NoteAccess::Locked));
    assert!(
        !open(&earlier),
        "a locked note whose capture ended must close to meeting writes"
    );

    // The capture worker must stop before the next capture test takes the lock.
    drop(cx.update(|cx| cx.remove_global::<MeetingServices>()));
    drop(capture);
    block_on(runtime.shutdown()).unwrap();
    access::close(&earlier.0);
    access::close(&newer.0);
}

/// Every transition of the gate, the open prompt and a turn-on: a hide locks only while the
/// lock applies, a prompt answered after the app locked again opens nothing, a second prompt is
/// refused while one is open, and a turn-on holds against reads of off until it is read back
/// or released.
#[test]
fn lock_transition_table() {
    use Event::{Answered, CancelTurnOn, Hidden, Lock, Read, SaveFailed, Shown};
    type State = (Gate, Option<Prompt>, Option<TurnOn>, Option<bool>, bool);
    let held = Some(TurnOn::Held);
    let released = Some(TurnOn::Released);
    let note = SessionId("s-note".into());
    let reveal = Some(Prompt::Reveal(note.clone()));
    let (on, off) = (Some(true), Some(false));
    let (due, locked, unlocked) = (Gate::Due, Gate::Locked, Gate::Unlocked);
    let rows: Vec<(State, Event, State, bool)> = vec![
        (
            (due, None, None, None, false),
            Read(on),
            (due, None, None, on, false),
            false,
        ),
        (
            (due, None, held, on, false),
            Read(off),
            (due, None, held, off, false),
            false,
        ),
        (
            (due, None, held, off, false),
            Read(on),
            (due, None, None, on, false),
            false,
        ),
        (
            (due, None, released, on, false),
            Read(off),
            (due, None, None, off, false),
            false,
        ),
        (
            (due, None, released, off, false),
            Read(None),
            (due, None, released, off, false),
            false,
        ),
        (
            (due, None, None, None, false),
            Event::TurnOn,
            (due, None, held, on, false),
            false,
        ),
        (
            (due, None, released, off, false),
            Event::TurnOn,
            (due, None, held, off, false),
            false,
        ),
        (
            (due, None, held, off, false),
            CancelTurnOn,
            (due, None, released, off, false),
            false,
        ),
        (
            (due, None, None, off, false),
            CancelTurnOn,
            (due, None, None, off, false),
            false,
        ),
        (
            (due, None, released, off, false),
            SaveFailed,
            (due, None, None, off, false),
            false,
        ),
        (
            (unlocked, reveal.clone(), None, on, false),
            Lock,
            (locked, Some(Prompt::Stale), None, on, false),
            false,
        ),
        (
            (due, Some(Prompt::Unlock), None, on, false),
            Lock,
            (due, Some(Prompt::Stale), None, on, false),
            false,
        ),
        (
            (unlocked, Some(Prompt::Confirm), None, on, false),
            Lock,
            (locked, Some(Prompt::Confirm), None, on, false),
            false,
        ),
        (
            (unlocked, None, None, on, false),
            Hidden,
            (locked, None, None, on, true),
            true,
        ),
        (
            (due, None, None, on, false),
            Hidden,
            (locked, None, None, on, true),
            true,
        ),
        (
            (locked, None, None, on, true),
            Hidden,
            (locked, None, None, on, true),
            false,
        ),
        (
            (unlocked, None, None, off, false),
            Hidden,
            (unlocked, None, None, off, true),
            false,
        ),
        (
            (locked, Some(Prompt::Stale), None, on, true),
            Shown,
            (due, Some(Prompt::Stale), None, on, false),
            false,
        ),
        (
            (unlocked, None, None, on, true),
            Shown,
            (unlocked, None, None, on, false),
            false,
        ),
        (
            (locked, None, None, off, true),
            Shown,
            (locked, None, None, off, false),
            false,
        ),
        (
            (due, None, None, on, false),
            Event::Prompt(Prompt::Unlock),
            (locked, Some(Prompt::Unlock), None, on, false),
            true,
        ),
        (
            (due, None, None, on, false),
            Event::Prompt(Prompt::Confirm),
            (due, Some(Prompt::Confirm), None, on, false),
            true,
        ),
        (
            (locked, Some(Prompt::Stale), None, on, false),
            Event::Prompt(Prompt::Unlock),
            (locked, Some(Prompt::Stale), None, on, false),
            false,
        ),
        (
            (locked, Some(Prompt::Unlock), None, on, false),
            Answered(true),
            (unlocked, None, None, on, false),
            true,
        ),
        (
            (locked, Some(Prompt::Unlock), None, on, false),
            Answered(false),
            (locked, None, None, on, false),
            false,
        ),
        (
            (due, Some(Prompt::Stale), None, on, false),
            Answered(true),
            (due, None, None, on, false),
            false,
        ),
        (
            (unlocked, Some(Prompt::Confirm), None, on, false),
            Answered(true),
            (unlocked, None, None, on, false),
            true,
        ),
        (
            (unlocked, Some(Prompt::Confirm), None, on, false),
            Answered(false),
            (unlocked, None, None, on, false),
            false,
        ),
        (
            (unlocked, reveal, None, on, false),
            Answered(true),
            (unlocked, None, None, on, false),
            true,
        ),
        (
            (locked, None, None, on, false),
            Answered(true),
            (locked, None, None, on, false),
            false,
        ),
    ];
    for (row, (before, event, after, returned)) in rows.into_iter().enumerate() {
        let (gate, prompt, turn_on, enabled, hidden) = before;
        let mut lock = AppLock {
            available: true,
            enabled,
            turn_on,
            gate,
            prompt,
            hidden,
            ..Default::default()
        };
        assert_eq!(lock.on(event), returned, "row {row}");
        let state = (
            lock.gate,
            lock.prompt.clone(),
            lock.turn_on,
            lock.enabled,
            lock.hidden,
        );
        assert_eq!(state, after, "row {row}");
    }
    let mut lock = AppLock {
        prompt: Some(Prompt::Reveal(note.clone())),
        ..Default::default()
    };
    assert!(lock.on(Answered(true)));
    assert!(
        lock.revealed.contains(&note),
        "an approved reveal opens its note"
    );
}

/// A reveal still waiting for its answer when the main window hid must not open the note: the
/// relock makes that answer worthless, and unlocking the app afterwards leaves the note locked.
#[gpui::test]
fn a_reveal_answered_after_the_app_relocked_leaves_the_note_locked(cx: &mut TestAppContext) {
    let auth = install_fake(true, &["s-locked"], cx);
    let note = SessionId("s-locked".into());
    auth.answer(true, cx);
    let reveal = cx.update(|cx| reveal_note(note.clone(), cx));
    assert_eq!(auth.prompts(), 1);

    cx.update(main_hidden);
    cx.update(main_shown);
    assert_eq!(auth.prompts(), 1, "the reveal's prompt is still open");
    auth.answer(true, cx);
    assert!(!futures::executor::block_on(reveal));
    cx.read(|cx| {
        assert!(app_locked(cx));
        assert_eq!(note_access(&note, cx), NoteAccess::Locked);
    });

    // The app's own prompt opens once the stale one settles.
    assert_eq!(auth.prompts(), 1);
    auth.answer(true, cx);
    cx.read(|cx| {
        assert!(!app_locked(cx));
        assert_eq!(note_access(&note, cx), NoteAccess::Locked);
    });
}
