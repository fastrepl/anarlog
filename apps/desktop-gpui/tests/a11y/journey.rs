//! One meeting from the trial's first question to an exported note, driven and read only
//! through the accessibility tree. An EU account's trial asks where meetings are processed; the
//! user keeps them off Anarlog Cloud, records a new note from the mock microphone, sees it
//! transcribed live by a fake endpoint on 127.0.0.1, gets a fake model's summary and exports it
//! as Markdown. Nothing leaves this machine.

use std::sync::Arc;

use desktop_gpui::{
    meeting::{MeetingServices, ai, ai_view::AiViewServices, config, context, tools},
    product::{
        account::{self, Account, Claims, User},
        processing::{self, ProcessingRegion},
    },
};
use desktop_runtime::{RuntimeHandle, ServiceError};
use futures::{SinkExt as _, StreamExt as _};
use gpui::Role;
use serde_json::{Value, json};

use crate::Harness;

const ACCOUNT: &str = "6f0c2a8e-3b1d-4e57-9a64-0d2b7c5e1f93";
const SPOKEN: &str = "Globex offered net sixty payment terms for the annual contract. Support moves to a shared Slack channel next month, and Maya sends the signed order form by Friday so legal can approve the reseller terms.";
const SUMMARY: &str = "## Vendor terms\n\n- Globex offered net-60 payment terms for the annual contract.\n- Support moves to a shared Slack channel next month.\n\n## Next steps\n\n- Maya sends the signed order form by Friday.";

#[test]
fn eu_trial_asks_before_processing_then_a_recorded_note_reaches_summary_and_markdown_export() {
    let stt = FakeStt::start();
    let exports = tempfile::tempdir().unwrap();
    let app = Harness::start();
    // Meeting services start in the background; the fake model replaces theirs once they have.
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
                    Arc::new(|_| {
                        Box::pin(async { Ok(Arc::new(FakeModel) as Arc<dyn ai::ProviderAdapter>) })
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

    // The sign-in page saw an EU country, then the Pro trial starts.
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

    // The question comes before anything is processed, holds focus and offers three named,
    // described choices. The library already uses its own language model, so on every platform
    // the last choice is the user's own provider.
    let own_provider = app.until("the processing choice", |tree| {
        let dialog = tree.try_find(Role::Dialog, "Where should your meetings be processed?")?;
        assert!(
            dialog
                .raw()
                .description()
                .is_some_and(|text| text.contains("in the EU or the US")),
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
        assert_eq!(
            names,
            [
                "Anarlog Cloud (EU)",
                "Anarlog Cloud (US)",
                "Use my own provider"
            ]
        );
        assert!(
            choices
                .iter()
                .all(|choice| choice.clickable() && choice.raw().description().is_some()),
            "{}",
            dialog.outline()
        );
        Some(choices[2].id)
    });
    app.press(own_provider);

    // The answer is kept for the account, nothing moved to Anarlog Cloud, and the user lands on
    // the transcription provider settings.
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
    tree.find(Role::Heading, "Transcription");
    assert_eq!(
        tree.find(Role::Navigation, "Settings")
            .find(Role::Button, "Transcription")
            .selected(),
        Some(true)
    );

    // The user's own providers, both on this machine. The library's Markdown auto-export
    // targets a folder outside the test, so it stays off.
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

    app.press(tree.find(Role::Button, "Go home").id);
    app.press(app.tree().find(Role::Button, "New note").id);
    app.press(app.tree().find(Role::Button, "Record").id);
    let transcript_tab = app.until("the recording note's Transcript tab", |tree| {
        tree.try_find(Role::Button, "Stop")?;
        let views = tree.try_find(Role::TabList, "Session note views")?;
        views.try_find(Role::Tab, "Transcript").map(|tab| tab.id)
    });
    app.press(transcript_tab);
    app.until("the live transcript", |tree| {
        tree.try_find(Role::List, "Transcript")?
            .items(Role::ListItem)
            .into_iter()
            .any(|segment| segment.label() == format!("You: {SPOKEN}"))
            .then_some(())
    });

    // Stopping finishes the note, and the fake model's summary arrives as its own tab.
    app.press(app.tree().find(Role::Button, "Stop").id);
    let summary_tab = app.until("the summary tab", |tree| {
        tree.try_find(Role::TabList, "Session note views")?
            .items(Role::Tab)
            .into_iter()
            .find(|tab| !["Memos", "Transcript"].contains(&tab.label()))
            .map(|tab| tab.id)
    });
    app.press(summary_tab);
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

    // Markdown export writes what the note reads: its headings as headings, its bullets as
    // bullets.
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

/// A Deepgram-compatible live endpoint on 127.0.0.1: it hears the first audio frame as
/// [SPOKEN] and answers a finalize with nothing more.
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

/// Like the screens harness's model: every request streams the same summary.
struct FakeModel;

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
        Box::pin(async {
            Ok(futures::stream::iter([Ok(ai::ProviderEvent::Text(SUMMARY.into()))]).boxed())
        })
    }
}
