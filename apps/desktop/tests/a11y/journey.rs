use std::sync::Arc;

use desktop_gpui::{
    i18n,
    meeting::{MeetingServices, ai, ai_view::AiViewServices, config, context, tools},
    product::{
        account::{self, Account, Claims, User},
        processing::{self, ProcessingRegion},
    },
    workspace::navigation::Route,
};
use desktop_runtime::{RuntimeHandle, ServiceError};
use futures::{FutureExt as _, SinkExt as _, StreamExt as _, channel::oneshot, future::Shared};
use gpui::Role;
use serde_json::{Value, json};

use crate::{CAPTURE_TEST_LOCK, Harness};

const ACCOUNT: &str = "6f0c2a8e-3b1d-4e57-9a64-0d2b7c5e1f93";
const SPOKEN: &str = "Globex offered net sixty payment terms for the annual contract. Support moves to a shared Slack channel next month, and Maya sends the signed order form by Friday so legal can approve the reseller terms.";
const SUMMARY: &str = "## Vendor terms\n\n- Globex offered net-60 payment terms for the annual contract.\n- Support moves to a shared Slack channel next month.\n\n## Next steps\n\n- Maya sends the signed order form by Friday.";

#[test]
fn eu_trial_asks_before_processing_then_a_recorded_note_reaches_summary_and_markdown_export() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    use_model(&app, FakeModel::ready());

    futures::executor::block_on(processing::pin_sign_in(&app.runtime, ACCOUNT, Some("DE")))
        .unwrap();
    let now = account::now();
    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: ACCOUNT.into(),
                    email: Some("lena@example.eu".into()),
                    created_at: None,
                }),
                claims: Some(Claims {
                    subscription_status: Some("trialing".into()),
                    trial_end: Some(now + 14 * 86_400),
                    has_payment_method: Some(true),
                    ..Claims::default()
                }),
                workspaces: Some(vec![].into()),
                trial_eligible: false,
                devices: None,
            },
            cx,
        )
    });
    let got_it = app.until("the trial-started dialog", |tree| {
        let dialog = tree.try_find(Role::Dialog, "Your Pro trial just started")?;
        Some(dialog.find(Role::Button, "Got it").id)
    });
    app.press(got_it);

    let own_provider = app.until("the processing choice", |tree| {
        let dialog = tree.try_find(Role::Dialog, "Where should your meetings be processed?")?;
        assert!(
            dialog
                .raw()
                .description()
                .is_some_and(|text| text.contains("United States")),
            "{}",
            dialog.outline()
        );
        let mut focused = Some(tree.focused());
        while focused.is_some_and(|node| node.id != dialog.id) {
            focused = focused.and_then(|node| node.parent());
        }
        assert!(
            focused.is_some(),
            "focus left the dialog:\n{}",
            tree.outline()
        );
        let choices = dialog.items(Role::Button);
        let names: Vec<_> = choices.iter().map(|choice| choice.label()).collect();
        assert_eq!(names, ["Anarlog Cloud (US)", "Use my own provider"]);
        assert!(
            choices
                .iter()
                .all(|choice| choice.clickable() && choice.raw().description().is_some()),
            "{}",
            dialog.outline()
        );
        Some(choices[1].id)
    });
    app.press(own_provider);

    let stored =
        futures::executor::block_on(processing::pin(&app.runtime, ACCOUNT, ProcessingRegion::Us))
            .unwrap();
    assert_eq!(stored, Some(ProcessingRegion::OwnProvider));
    let preferences = futures::executor::block_on(config::preferences(&app.runtime)).unwrap();
    assert_eq!(preferences.text("current_stt_provider"), "");
    assert_eq!(preferences.text("current_llm_provider"), "ollama");
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Dialog, "Where should your meetings be processed?")
            .is_none()
    );
    tree.find(Role::Heading, "Voice");
    assert_eq!(
        tree.find(Role::Navigation, "Settings")
            .find(Role::Button, "Voice")
            .selected(),
        Some(true)
    );

    use_local_providers(&app, &stt, &exports);

    app.press(tree.find(Role::Button, "Go home").id);
    app.press(app.tree().find(Role::Button, "Record").id);
    until_transcribed(&app, "You");

    app.press(app.tree().find(Role::Button, "Stop").id);
    app.until("the summary tab to open", |tree| {
        tree.try_find(Role::TabList, "Session note views")?
            .items(Role::Tab)
            .into_iter()
            .find(|tab| !["Memos", "Transcript"].contains(&tab.label()))
            .and_then(|tab| tab.selected())
            .filter(|selected| *selected)
    });
    let (headings, bullets) = app.until("the summary", |tree| {
        let summary = tree.focused();
        (summary.role() == Role::MultilineTextInput
            && summary.value()?.contains("Globex offered net-60"))
        .then_some(())?;
        let names = |role| {
            summary
                .items(role)
                .into_iter()
                .map(|node| node.label().to_owned())
                .collect::<Vec<_>>()
        };
        Some((names(Role::Heading), names(Role::ListItem)))
    });
    assert!(headings.contains(&"Next steps".to_owned()), "{headings:?}");
    assert_eq!(bullets.len(), 3, "{bullets:?}");

    app.press(app.tree().find(Role::Button, "More").id);
    app.press(app.tree().find(Role::MenuItem, "Export").id);
    let markdown = app.until("the export dialog", |tree| {
        let dialog = tree.try_find(Role::Dialog, "Export")?;
        Some(dialog.find(Role::RadioButton, "Markdown").id)
    });
    app.press(markdown);
    app.press(
        app.tree()
            .find(Role::Dialog, "Export")
            .find(Role::Button, "Export")
            .id,
    );
    app.until("the export to finish", |tree| {
        tree.try_find(Role::Dialog, "Export")
            .is_none()
            .then_some(())
    });
    let files: Vec<_> = std::fs::read_dir(exports.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].extension().unwrap(), "md");
    let exported = std::fs::read_to_string(&files[0]).unwrap();
    for heading in &headings {
        assert!(
            exported.lines().any(|line| line.starts_with('#')
                && line.trim_start_matches('#').trim() == heading),
            "heading {heading:?} missing from:\n{exported}"
        );
    }
    for bullet in &bullets {
        assert!(
            exported.lines().any(|line| line == format!("- {bullet}")),
            "bullet {bullet:?} missing from:\n{exported}"
        );
    }
}

#[test]
fn new_note_saves_a_pending_title_and_opens_while_the_stopped_note_is_summarized() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    let (release, model) = FakeModel::held();
    use_model(&app, model);
    use_local_providers(&app, &stt, &exports);

    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    }]);
    let Route::Session(stopped) = route(&app) else {
        panic!("New note opened no note");
    };
    app.set_value(
        app.tree().find(Role::TextInput, "Session title").id,
        "Globex renewal",
    );
    until_transcribed(&app, "Alex Rivera (You)");
    app.press(app.tree().find(Role::Button, "Stop").id);
    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    }]);

    let opened = route(&app);
    assert!(
        matches!(&opened, Route::Session(id) if *id != stopped),
        "New note stayed on {opened:?}:\n{}",
        app.tree().outline()
    );
    let (title, _) = note(&app.runtime, &stopped);
    assert_eq!(title, "Globex renewal");
    let summarized = || {
        note(&app.runtime, &stopped)
            .1
            .is_some_and(|summary| summary.contains("Globex offered net-60"))
    };
    assert!(!summarized());

    release.send(()).unwrap();
    assert!(
        (0..50).any(|_| {
            app.settle();
            summarized()
        }),
        "the stopped note's summary never landed"
    );
    assert_eq!(route(&app), opened);
}

#[test]
fn recordings_left_running_by_closed_apps_leave_room_to_save_the_next_one() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let start = || {
        let app = Harness::start();
        use_model(&app, FakeModel::ready());
        use_local_providers(&app, &stt, &exports);
        record_until_transcribed(&app);
        app
    };
    for _ in 0..4 {
        drop(start());
    }

    let app = start();
    let Route::Session(recorded) = route(&app) else {
        panic!("Record opened no note");
    };
    app.press(app.tree().find(Role::Button, "Stop").id);
    app.until("the saved recording's summary", |_| {
        note(&app.runtime, &recorded)
            .1
            .filter(|summary| summary.contains("Globex offered net-60"))
    });
}

#[test]
fn a_failed_summary_explains_itself_in_the_display_language() {
    const REFUSED: &str = "Your ChatGPT subscription session expired (PROVIDER TEXT). Reconnect ChatGPT in Settings → Intelligence.";
    let app = Harness::start();
    use_model(&app, Arc::new(RefusingModel(REFUSED)));
    save(&app.runtime, &[("ai_language", json!("ko"))]);
    app.app.update(|cx| i18n::set_locale("ko", cx));
    app.open(Route::Session(desktop_runtime::SessionId(
        "s-vendor".into(),
    )));
    let generate = i18n::t_static("ko", "Generate summary");
    app.press(app.tree().find(Role::Button, generate).id);

    let failed = i18n::t_static("ko", "Summary generation failed");
    let shown = app.until("the failed summary", |tree| {
        tree.try_find(Role::Alert, failed)
            .and_then(|alert| alert.raw().description().map(str::to_owned))
    });
    assert_eq!(
        shown,
        i18n::tf_for(
            "ko",
            "Your {provider} subscription session expired. Reconnect {provider} in Settings → Intelligence.",
            &[("provider", "ChatGPT")],
        )
    );
    app.tree()
        .find(Role::Button, i18n::t_static("ko", "Open Settings"));
}

#[test]
fn record_on_home_opens_one_new_note_at_once_and_captures_in_it_when_repeated() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    use_model(&app, FakeModel::ready());
    use_local_providers(&app, &stt, &exports);
    let notes = crate::scenarios::note_count(&app);

    let (release, held) = oneshot::channel::<()>();
    let hold = app
        .runtime
        .submit(move |_| async move {
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    let record = app.tree().find(Role::Button, "Record").id;
    app.press(record);
    assert!(matches!(route(&app), Route::Session(_)));
    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    }]);
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Button, "Stop").is_none(),
        "{}",
        tree.outline()
    );
    for role in [Role::Alert, Role::Status] {
        assert!(
            tree.try_find(
                role,
                "Save or restore unsaved edits before closing or changing tabs."
            )
            .is_none(),
            "{}",
            tree.outline()
        );
    }
    app.press(tree.find(Role::Button, "More").id);
    app.press(app.tree().find(Role::MenuItem, "Start listening").id);
    if app
        .tree()
        .try_find(Role::MenuItem, "Start listening")
        .is_some()
    {
        app.keys(&["escape"]);
    }
    release.send(()).unwrap();
    futures::executor::block_on(hold.receive()).unwrap();

    until_transcribed(&app, "Alex Rivera (You)");
    assert!(matches!(route(&app), Route::Session(_)));
    assert_eq!(crate::scenarios::note_count(&app), notes + 1);
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Alert, "This note is already recording.")
            .is_none(),
        "{}",
        tree.outline()
    );
}

#[test]
fn new_recording_pressed_twice_while_the_title_saves_records_in_one_new_note() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    use_model(&app, FakeModel::ready());
    use_local_providers(&app, &stt, &exports);
    let record = if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    };
    let first = desktop_runtime::SessionId("s-sync".into());
    app.open(Route::Session(first.clone()));
    app.set_value(
        app.tree().find(Role::TextInput, "Session title").id,
        "Vendor sync",
    );
    let notes = crate::scenarios::note_count(&app);

    let (release, held) = oneshot::channel::<()>();
    let hold = app
        .runtime
        .submit(move |_| async move {
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    app.keys(&[record]);
    app.keys(&[record]);
    release.send(()).unwrap();
    futures::executor::block_on(hold.receive()).unwrap();

    until_transcribed(&app, "Alex Rivera (You)");
    assert!(matches!(route(&app), Route::Session(id) if id != first));
    assert_eq!(crate::scenarios::note_count(&app), notes + 1);
}

#[test]
fn assistive_tech_can_stop_the_recording_while_typing_keeps_the_dock_away() {
    use gpui::AppContext;

    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    use_model(&app, FakeModel::ready());
    use_local_providers(&app, &stt, &exports);
    record_until_transcribed(&app);
    app.keys(&["escape"]);
    assert!(app.tree().try_find(Role::List, "Transcript").is_none());
    app.click(gpui::point(gpui::px(300.), gpui::px(250.)));
    let stop_top = || {
        app.tree()
            .find(Role::Button, "Stop")
            .raw()
            .bounds()
            .expect("a laid-out Stop button")
            .y0
    };
    let rest = stop_top();
    app.app.update(|cx| {
        cx.update_window(app.window.into(), |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse("a").unwrap(), cx);
        })
        .unwrap()
    });
    app.platform
        .dispatcher
        .advance_clock(std::time::Duration::from_millis(800));
    app.platform.dispatcher.run_until_parked();
    assert!(stop_top() > rest + 70., "the dock is out of view");

    app.press(app.tree().find(Role::Button, "Stop").id);
    app.until("the recording to stop", |tree| {
        tree.try_find(Role::Button, "Stop").is_none().then_some(())
    });
}

#[test]
fn home_hides_record_while_a_capture_runs_and_restores_it_after_stop() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    use_model(&app, FakeModel::ready());
    use_local_providers(&app, &stt, &exports);
    let bounds = |tree: &crate::tree::Tree, name| {
        tree.find(Role::Button, name)
            .raw()
            .bounds()
            .expect("a laid-out button")
    };
    let tree = app.tree();
    let (record, ask) = (bounds(&tree, "Record"), bounds(&tree, "Ask anything"));

    app.press(tree.find(Role::Button, "Record").id);
    until_transcribed(&app, "Alex Rivera (You)");
    assert!(matches!(route(&app), Route::Session(_)));
    app.open(Route::Home);
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Button, "Record").is_none(),
        "{}",
        tree.outline()
    );
    let full = bounds(&tree, "Ask anything");
    assert_eq!((full.x0, full.x1), (record.x0, ask.x1));
    let notes = crate::scenarios::note_count(&app);
    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    }]);
    assert_eq!(crate::scenarios::note_count(&app), notes + 1);

    app.open(Route::Home);
    app.press(
        app.tree()
            .find(Role::List, "Timeline")
            .find(Role::Button, "Stop listening")
            .id,
    );
    app.until("Record back on Home", |tree| {
        tree.try_find(Role::Button, "Record").map(|_| ())
    });
    let tree = app.tree();
    assert_eq!(bounds(&tree, "Ask anything"), ask);
}

fn use_model(app: &Harness, model: Arc<dyn ai::ProviderAdapter>) {
    assert!(
        (0..50).any(|_| {
            app.settle();
            app.app.update(|cx| cx.has_global::<MeetingServices>())
        }),
        "meeting services never started"
    );
    app.app.update(|cx| {
        let approvals = tools::Approvals::default();
        cx.set_global(AiViewServices {
            ai: Arc::new(
                ai::AiServices::new(
                    app.runtime.clone(),
                    Arc::new(move |_| {
                        let model = model.clone();
                        Box::pin(async move { Ok(model) })
                    }),
                    tools::executor(app.runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: context::resolver(app.runtime.clone()),
            approvals,
        });
    });
}

fn use_local_providers(app: &Harness, stt: &FakeStt, exports: &tempfile::TempDir) {
    save(
        &app.runtime,
        &[
            ("current_stt_provider", json!("custom")),
            ("current_stt_model", json!("fixture")),
            ("ai_provider:stt:custom", json!({ "base_url": stt.url })),
            ("current_llm_provider", json!("custom")),
            ("current_llm_model", json!("fixture")),
            (
                "ai_provider:llm:custom",
                json!({ "base_url": format!("{}/v1", stt.url) }),
            ),
            ("spoken_languages", json!(["en"])),
            ("export_directory", json!(exports.path())),
            ("automation_markdown_export_enabled", json!(false)),
        ],
    );
}

fn record_until_transcribed(app: &Harness) {
    app.press(app.tree().find(Role::Button, "Record").id);
    until_transcribed(app, "Alex Rivera (You)");
}

fn until_transcribed(app: &Harness, speaker: &str) {
    let stop = app.until("the recording note's Stop button", |tree| {
        tree.try_find(Role::Button, "Stop").map(|stop| stop.id)
    });
    assert!(app.tree().try_find(Role::Tab, "Transcript").is_none());
    app.focus(stop);
    app.until("the live transcript", |tree| {
        tree.try_find(Role::List, "Transcript")?
            .items(Role::ListItem)
            .into_iter()
            .any(|segment| segment.label() == format!("{speaker}: {SPOKEN}"))
            .then_some(())
    });
}

fn route(app: &Harness) -> Route {
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| root.workspace().read(cx).current_route())
            .unwrap()
    })
}

fn note(runtime: &RuntimeHandle, session: &desktop_runtime::SessionId) -> (String, Option<String>) {
    let session = session.clone();
    let reply = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "SELECT s.title, d.body FROM sessions s LEFT JOIN session_documents d
                     ON d.session_id = s.id AND d.kind IN ('summary', 'template_output')
                       AND d.deleted_at IS NULL
                     WHERE s.id = ?"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    let rows = futures::executor::block_on(reply.receive()).unwrap();
    let row = rows.first().expect("the note");
    (
        row["title"].as_str().unwrap_or_default().to_owned(),
        row["body"].as_str().map(str::to_owned),
    )
}

fn save(runtime: &RuntimeHandle, settings: &[(&'static str, Value)]) {
    let rows: Vec<_> = settings
        .iter()
        .map(|(id, value)| (*id, value.to_string()))
        .collect();
    let reply = runtime
        .submit(move |services| async move {
            for (id, value) in rows {
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings (id, value_json) VALUES (?1, ?2)
                         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json"
                            .into(),
                        vec![json!(id), json!(value)],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            }
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
}

struct FakeStt {
    url: String,
    _runtime: tokio::runtime::Runtime,
}

impl FakeStt {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(transcribe(stream));
            }
        });
        Self {
            url,
            _runtime: runtime,
        }
    }
}

async fn transcribe(stream: tokio::net::TcpStream) {
    use tokio_tungstenite::tungstenite::Message;
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let mut heard = false;
    while let Some(Ok(message)) = socket.next().await {
        let replies = if message.is_binary() && !heard {
            heard = true;
            vec![results(0, SPOKEN, false)]
        } else if message
            .to_text()
            .is_ok_and(|text| text.contains("Finalize"))
        {
            (0..2).map(|channel| results(channel, "", true)).collect()
        } else if message.is_close() {
            break;
        } else {
            continue;
        };
        for reply in replies {
            if socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

fn results(channel: usize, transcript: &str, from_finalize: bool) -> Value {
    let words: Vec<_> = transcript
        .split_whitespace()
        .enumerate()
        .map(|(index, word)| {
            json!({
                "word": word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase(),
                "punctuated_word": word,
                "start": index as f64 * 0.3,
                "end": index as f64 * 0.3 + 0.25,
                "confidence": 1.0,
                "speaker": 0,
            })
        })
        .collect();
    json!({
        "type": "Results",
        "start": 0.0,
        "duration": words.len() as f64 * 0.3,
        "is_final": true,
        "speech_final": true,
        "from_finalize": from_finalize,
        "channel_index": [channel, 2],
        "channel": { "alternatives": [{ "transcript": transcript, "confidence": 1.0, "words": words }] },
        "metadata": {
            "request_id": "fixture",
            "model_uuid": "fixture",
            "model_info": { "name": "fixture", "version": "1", "arch": "test" },
        },
    })
}

struct FakeModel {
    release: Shared<oneshot::Receiver<()>>,
}

impl FakeModel {
    fn ready() -> Arc<Self> {
        let (_, release) = oneshot::channel();
        Arc::new(Self {
            release: release.shared(),
        })
    }

    fn held() -> (oneshot::Sender<()>, Arc<Self>) {
        let (sender, release) = oneshot::channel();
        (
            sender,
            Arc::new(Self {
                release: release.shared(),
            }),
        )
    }
}

struct RefusingModel(&'static str);

impl ai::ProviderAdapter for RefusingModel {
    fn stream(
        &self,
        _: ai::Request,
    ) -> futures::future::BoxFuture<
        'static,
        desktop_runtime::Result<
            futures::stream::BoxStream<'static, desktop_runtime::Result<ai::ProviderEvent>>,
        >,
    > {
        let error = ServiceError::Failed(self.0.into());
        Box::pin(async move { Err(error) })
    }
}

impl ai::ProviderAdapter for FakeModel {
    fn stream(
        &self,
        _: ai::Request,
    ) -> futures::future::BoxFuture<
        'static,
        desktop_runtime::Result<
            futures::stream::BoxStream<'static, desktop_runtime::Result<ai::ProviderEvent>>,
        >,
    > {
        let release = self.release.clone();
        Box::pin(async move {
            let _ = release.await;
            Ok(futures::stream::iter([Ok(ai::ProviderEvent::Text(SUMMARY.into()))]).boxed())
        })
    }
}
