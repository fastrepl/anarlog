use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anlg_listener_core::LiveTranscriptDelta;
use anlg_transcript::{FinalizedWord, WordState};
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, ServiceError, SessionId};
use serde_json::{Value, json};

use super::ai::{AiServices, Message, Part, ProviderAdapter, ProviderEvent, Request, Role};
use super::model::{Interval, MAX_TEXT, Retention, Word, recovered_additions, validate_delta};
use super::persistence::{Persistence, coalesce};
use super::retention::Activities;
use super::store::{SpeakerAssignment, SpeakerScope, TranscriptStore};
use futures::{SinkExt, StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Fixture {
    runtime: RuntimeHandle,
    store: TranscriptStore,
    session: SessionId,
    transcript: Arc<str>,
    directory: PathBuf,
    tempdir: tempfile::TempDir,
}

impl Fixture {
    async fn setting(&self, id: &str, value: Value) {
        self.sql(
            "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
            vec![json!(id), json!(value.to_string())],
        )
        .await;
    }

    fn providers(&self, url: &str) -> super::config::ProviderServices {
        let url = url.to_owned();
        super::config::ProviderServices {
            runtime: self.runtime.clone(),
            api_url: url.clone(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Ok(super::config::CloudAccess {
                        access_token: "fixture-token".into(),
                        user_id: "fixture-owner".into(),
                        is_paid: true,
                    })
                })
            }),
            local: Arc::new(move |_| {
                let url = url.clone();
                Box::pin(async move { Ok(url) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        }
    }
}

struct NetworkFixture {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for NetworkFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn provider_fixture() -> NetworkFixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut probe = [0; 3];
                stream.peek(&mut probe).await.unwrap();
                if &probe == b"GET" {
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let mut sent = false;
                    while let Some(Ok(message)) = socket.next().await {
                        if message.is_binary() && !sent {
                            sent = true;
                            let response = json!({
                                "type":"Results", "start":0.0, "duration":1.0,
                                "is_final":true, "speech_final":true, "from_finalize":false,
                                "channel_index":[0,2],
                                "channel":{"alternatives":[{"transcript":"durable résumé", "confidence":1.0,
                                    "words":[{"word":"durable", "start":0.0,"end":0.4,"confidence":1.0,"speaker":0},
                                        {"word":"résumé","start":0.4,"end":1.0,"confidence":1.0,"speaker":0}]}]},
                                "metadata":{"request_id":"fixture","model_uuid":"fixture","model_info":{"name":"fixture","version":"1","arch":"test"}}
                            });
                            assert!(
                                !owhisper_client::RealtimeSttAdapter::parse_response(
                                    &owhisper_client::DeepgramAdapter,
                                    &response.to_string()
                                )
                                .is_empty()
                            );
                            socket
                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                    response.to_string().into(),
                                ))
                                .await
                                .unwrap();
                            let mut continuation = response;
                            continuation["start"] = json!(3.0);
                            for word in continuation["channel"]["alternatives"][0]["words"]
                                .as_array_mut()
                                .unwrap()
                            {
                                word["start"] = json!(word["start"].as_f64().unwrap() + 3.0);
                                word["end"] = json!(word["end"].as_f64().unwrap() + 3.0);
                            }
                            socket
                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                    continuation.to_string().into(),
                                ))
                                .await
                                .unwrap();
                        }
                        if message
                            .to_text()
                            .is_ok_and(|text| text.contains("Finalize"))
                        {
                            for channel in 0..2 {
                                let response = json!({"type":"Results","start":4.0,"duration":0.0,"is_final":true,"speech_final":true,"from_finalize":true,"channel_index":[channel,2],"channel":{"alternatives":[{"transcript":"","confidence":1.0,"words":[]}]},"metadata":{"request_id":"fixture","model_uuid":"fixture","model_info":{"name":"fixture","version":"1","arch":"test"}}});
                                socket
                                    .send(tokio_tungstenite::tungstenite::Message::Text(
                                        response.to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                            }
                        }
                        if message.is_close() {
                            break;
                        }
                    }
                } else {
                    let mut data = Vec::new();
                    let headers = loop {
                        let mut buffer = [0; 8192];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                        assert!(data.len() < 65536);
                    };
                    let header = String::from_utf8_lossy(&data[..headers]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    assert!(length < 32 * 1024 * 1024);
                    let ai = header.contains("/chat/completions");
                    while data.len() < headers + length {
                        let mut buffer = [0; 8192];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                    }
                    let (mime, body) = if ai {
                        let request: Value =
                            serde_json::from_slice(&data[headers..headers + length]).unwrap();
                        assert_eq!(request["stream"], true);
                        ("text/event-stream", "data: {\"choices\":[{\"delta\":{\"content\":\"fixture résumé\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned())
                    } else {
                        assert!(data.len() > headers);
                        ("application/json", json!({"metadata": {}, "results": {"channels": [{"alternatives": [{"transcript":"recovered résumé", "confidence":1.0,"words":[{"word":"recovered","start":0.0,"end":0.1,"confidence":1.0,"speaker":0},{"word":"résumé","start":0.1,"end":0.2,"confidence":1.0,"speaker":0}]}]}]}}).to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
        }
    });
    NetworkFixture { url, task }
}

#[tokio::test]
async fn canonical_provider_settings_cloud_admission_and_local_paths() {
    let fixture = Fixture::new().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture
        .setting("spoken_languages", json!("[\"en\",\"fr\"]"))
        .await;
    fixture
        .setting(
            "ai_provider:stt:deepgram",
            json!({"base_url":"http://127.0.0.1:4321"}),
        )
        .await;
    fixture.setting("audio_retention", json!("none")).await;
    let mut services = fixture.providers("http://127.0.0.1:4321");
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.params.api_key, "fixture-key");
    assert_eq!(capture.params.base_url, "http://127.0.0.1:4321");
    assert_eq!(capture.retention, Retention::Never);
    assert_eq!(capture.params.languages.len(), 2);
    fixture
        .setting("current_stt_provider", json!("anarlog"))
        .await;
    fixture.setting("current_stt_model", json!("cloud")).await;
    services.cloud = Arc::new(|| {
        Box::pin(async {
            Ok(super::config::CloudAccess {
                access_token: "fixture".into(),
                user_id: "owner".into(),
                is_paid: false,
            })
        })
    });
    assert!(services.capture(fixture.session.clone()).await.is_err());
    fixture
        .setting("current_stt_provider", json!("local_file"))
        .await;
    fixture
        .setting("current_stt_model", json!("local-file"))
        .await;
    assert!(services.capture(fixture.session.clone()).await.is_err());
    fixture
        .setting("current_stt_model", json!("whisper-small"))
        .await;
    let downloaded = services.capture(fixture.session.clone()).await.unwrap();
    assert!(matches!(
        downloaded.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Batch
    ));
    fixture
        .setting("current_stt_model", json!("local-file"))
        .await;
    fixture
        .setting("local_stt_model_path", json!("/fixture/model.bin"))
        .await;
    let local = services.capture(fixture.session.clone()).await.unwrap();
    assert!(local.params.api_key.is_empty());
    assert!(matches!(
        local.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Batch
    ));
    fixture.close().await;
}

#[tokio::test]
async fn start_needing_transcription_setup_uses_on_device_or_records_audio_only() {
    use super::config::{CloudAccess, OnDeviceStatus, SIGN_IN_FOR_AI, Setup};

    let fixture = Fixture::new().await;
    let mut services = fixture.providers("http://127.0.0.1:4321");
    let audio_only = |config: super::capture::CaptureConfig| {
        assert_eq!(
            config.params.transcription_mode,
            anlg_listener_core::TranscriptionMode::Batch
        );
        assert_eq!(config.params.retain_audio, Some(true));
        assert!(config.params.base_url.is_empty() && config.params.api_key.is_empty());
        assert!(config.recovery.is_none());
        config.setup
    };
    assert_eq!(
        audio_only(services.capture(fixture.session.clone()).await.unwrap()),
        Some(Setup::Provider)
    );
    let mut without_cloud = services.clone();
    without_cloud.cloud =
        Arc::new(|| Box::pin(async { panic!("cloud resolver must not be called") }));
    let request = crate::dictation::transcribe::Request {
        preferences: super::config::preferences(&fixture.runtime).await.unwrap(),
    };
    let error = crate::dictation::transcribe::target(&without_cloud, &request)
        .await
        .err()
        .unwrap();
    assert_eq!(Setup::of(&error), Some(Setup::Provider));
    fixture.setting("audio_retention", json!("none")).await;
    assert_eq!(
        Setup::of(
            &services
                .capture(fixture.session.clone())
                .await
                .err()
                .unwrap()
        ),
        Some(Setup::Provider)
    );
    fixture.setting("audio_retention", json!("oneMonth")).await;

    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    let secret = services.secret.clone();
    services.secret = Arc::new(|_, _| Box::pin(async { Ok(None) }));
    assert_eq!(
        audio_only(services.capture(fixture.session.clone()).await.unwrap()),
        Some(Setup::ApiKey)
    );
    services.secret = secret;
    fixture.setting("current_stt_provider", json!("")).await;
    fixture.setting("current_stt_model", json!("")).await;
    services.local = Arc::new(|request| {
        Box::pin(async move {
            assert_eq!(request.model, "soniqo-parakeet-streaming");
            Ok(anlg_transcribe_soniqo::LOCAL_BASE_URL.into())
        })
    });
    services.on_device = Arc::new(|| {
        Box::pin(async {
            OnDeviceStatus {
                installed_stt_models: ["soniqo-parakeet-streaming".to_owned()].into(),
                ..Default::default()
            }
        })
    });
    let fallback = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(fallback.provider, "soniqo");
    assert_eq!(fallback.setup, None);
    assert_eq!(
        fallback.params.base_url,
        anlg_transcribe_soniqo::LOCAL_BASE_URL
    );
    let batch = services
        .batch(fixture.session.clone(), "/fixture/audio.wav".into())
        .await;
    assert_eq!(
        Setup::of(&batch.expect_err("batch runs Soniqo's batch model, which isn't downloaded")),
        Some(Setup::Provider)
    );
    fixture.setting("spoken_languages", json!("[\"ja\"]")).await;
    assert_eq!(
        audio_only(services.capture(fixture.session.clone()).await.unwrap()),
        Some(Setup::Provider),
        "Parakeet can't transcribe a Japanese meeting"
    );
    let local = services.local.clone();
    let on_device = services.on_device.clone();
    services.local = Arc::new(|_| Box::pin(async { Ok("http://127.0.0.1:4322".into()) }));
    services.on_device = Arc::new(|| {
        Box::pin(async {
            OnDeviceStatus {
                installed_stt_models: [
                    "soniqo-parakeet-streaming".to_owned(),
                    "whisper-small-en".to_owned(),
                    "whisper-large-turbo".to_owned(),
                ]
                .into(),
                ..Default::default()
            }
        })
    });
    assert_eq!(
        services
            .capture(fixture.session.clone())
            .await
            .unwrap()
            .params
            .model,
        "whisper-large-turbo",
        "an English-only Whisper model can't transcribe a Japanese meeting"
    );
    services.local = local;
    services.on_device = on_device;
    fixture.setting("spoken_languages", json!("")).await;

    fixture
        .setting("current_stt_provider", json!("anarlog"))
        .await;
    fixture.setting("current_stt_model", json!("cloud")).await;
    services.cloud = Arc::new(|| {
        Box::pin(async {
            Ok(CloudAccess {
                access_token: "fixture".into(),
                user_id: "owner".into(),
                is_paid: false,
            })
        })
    });
    assert_eq!(
        services
            .capture(fixture.session.clone())
            .await
            .unwrap()
            .provider,
        "soniqo"
    );
    services.cloud = Arc::new(|| Box::pin(async { Err(ServiceError::Failed("offline".into())) }));
    assert!(
        Setup::of(
            &services
                .capture(fixture.session.clone())
                .await
                .err()
                .unwrap()
        )
        .is_none(),
        "a transient error is not a setup step and keeps its cause"
    );

    services.on_device = Arc::new(|| Box::pin(async { Default::default() }));
    services.cloud =
        Arc::new(|| Box::pin(async { Err(ServiceError::Failed(SIGN_IN_FOR_AI.into())) }));
    assert_eq!(
        audio_only(services.capture(fixture.session.clone()).await.unwrap()),
        Some(Setup::SignIn)
    );
    services.cloud = Arc::new(|| {
        Box::pin(async {
            Ok(CloudAccess {
                access_token: "fixture".into(),
                user_id: "owner".into(),
                is_paid: false,
            })
        })
    });
    assert_eq!(
        audio_only(services.capture(fixture.session.clone()).await.unwrap()),
        Some(Setup::Plan)
    );
    services.local =
        Arc::new(|_| Box::pin(async { Ok(anlg_transcribe_soniqo::LOCAL_BASE_URL.into()) }));
    services.on_device = Arc::new(|| {
        Box::pin(async {
            OnDeviceStatus {
                installed_stt_models: ["soniqo-parakeet-batch".to_owned()].into(),
                ..Default::default()
            }
        })
    });
    fixture.setting("audio_retention", json!("none")).await;
    assert_eq!(
        Setup::of(
            &services
                .capture(fixture.session.clone())
                .await
                .err()
                .unwrap()
        ),
        Some(Setup::Plan),
        "without saved audio, a batch-only engine can't record"
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_start_moved_to_on_device_transcription_reports_why() {
    use super::capture::CaptureEvent;
    use super::config::{OnDeviceStatus, Setup};

    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    let mut services = fixture.providers("http://127.0.0.1:9");
    let config = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!((config.setup, config.substituted), (None, None));

    services.secret = Arc::new(|_, _| Box::pin(async { Ok(None) }));
    let config = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(
        (config.setup, config.substituted),
        (Some(Setup::ApiKey), None),
        "with no on-device engine the meeting records audio only, as before"
    );

    services.on_device = Arc::new(|| {
        Box::pin(async {
            OnDeviceStatus {
                installed_stt_models: ["whisper-small".to_owned()].into(),
                ..Default::default()
            }
        })
    });
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    let mut events = capture.events().unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let started = loop {
        if let CaptureEvent::Started {
            session,
            provider,
            setup,
            substituted,
        } = events.next().await.expect("the capture reports its start")
        {
            break (session, provider, setup, substituted);
        }
    };
    assert_eq!(
        started,
        (
            fixture.session.clone(),
            "local_file".into(),
            None,
            Some(Setup::ApiKey)
        )
    );
    capture.stop().unwrap().await.unwrap().unwrap();
    while !matches!(
        events.next().await.expect("the capture reports its end"),
        CaptureEvent::Ended { .. }
    ) {}
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn canonical_context_http_stream_and_tool_approval_persist() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_llm_provider", json!("custom"))
        .await;
    fixture.setting("current_llm_model", json!("fixture")).await;
    fixture
        .setting("ai_provider:llm:custom", json!({"base_url":server.url}))
        .await;
    let services = fixture.providers(&server.url);
    let context = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap();
    assert!(context.history[0].role == Role::System);
    let views = services.ai_services(Arc::new(|_| false)).unwrap();
    let chat = views
        .ai
        .chat(fixture.session.clone(), context.group)
        .unwrap();
    let result = chat
        .send(
            Message {
                id: "fixture-http-user".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Summarize".into(),
                }],
            },
            context.history,
            None,
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(matches!(&result.parts[0], Part::Text { text } if text == "fixture résumé"));
    let tool = super::ai::MeetingTool::EditMemo {
        session_id: None,
        content: "Approved résumé".into(),
    };
    let opened = Arc::new(std::sync::Mutex::new(Vec::<Arc<str>>::new()));
    let reviews = opened.clone();
    let context = super::ai::ToolContext {
        call_id: "call-memo".into(),
        session: Some(fixture.session.0.to_string()),
        review: Some(Arc::new(move |id| {
            reviews.lock().unwrap().push(id);
            true
        })),
        ..Default::default()
    };
    let execute = super::tools::executor(fixture.runtime.clone(), views.approvals.clone(), None);
    let pending = tokio::spawn(execute(tool, context, CancellationToken::new()));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !views.approvals.is_pending("call-memo") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        opened.lock().unwrap().as_slice(),
        [Arc::<str>::from("call-memo")]
    );
    let stored = crate::workspace::proposals::load(&fixture.runtime, "call-memo".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.status.as_ref(), stored.source.as_ref()),
        ("pending", "chat")
    );
    crate::workspace::proposals::apply(&fixture.runtime, "call-memo".into())
        .await
        .unwrap();
    assert!(views.approvals.resolve("call-memo", true));
    assert_eq!(
        pending.await.unwrap().unwrap(),
        json!({"status": "applied"})
    );
    let updated = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    assert!(updated.body.contains("Approved résumé"));
    let (summary, context) = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap()
        .summary
        .unwrap();
    views
        .ai
        .summarize(summary, context, CancellationToken::new(), Arc::new(|_| {}))
        .await
        .unwrap();
    drop(chat);
    drop(views);
    fixture.close().await;
}

#[tokio::test]
async fn a_saved_summary_completes_the_meeting_note_or_the_welcome_demo() {
    let fixture = Fixture::new().await;
    assert_eq!(
        super::ai::meeting_note_completion_event(&fixture.runtime, fixture.session.clone()).await,
        Some("meeting_note_completed")
    );
    fixture
        .sql(
            "UPDATE sessions SET event_json = ? WHERE id = ?",
            vec![
                json!(json!({ "tracking_id": "anarlog-onboarding-demo-v1" }).to_string()),
                json!(fixture.session),
            ],
        )
        .await;
    assert_eq!(
        super::ai::meeting_note_completion_event(&fixture.runtime, fixture.session.clone()).await,
        Some("welcome_meeting_note_completed")
    );
    assert_eq!(
        super::ai::meeting_note_completion_event(&fixture.runtime, SessionId("missing".into()))
            .await,
        None
    );
    fixture.close().await;
}

#[tokio::test]
async fn context_preview_preserves_rows_and_summary_preparation_reuses_its_document() {
    let fixture = Fixture::new().await;
    let resolver = super::context::resolver(fixture.runtime.clone());
    let documents = fixture
        .sql("SELECT * FROM session_documents ORDER BY id", vec![])
        .await;
    for _ in 0..2 {
        let context = resolver(
            fixture.session.clone(),
            super::ai_view::ContextPurpose::Preview,
        )
        .await
        .unwrap();
        assert!(context.summary.is_none());
        assert!(context.history[0].role == Role::System);
        assert_eq!(
            fixture
                .sql("SELECT * FROM session_documents ORDER BY id", vec![])
                .await,
            documents
        );
        assert!(
            fixture
                .sql("SELECT * FROM chat_groups", vec![])
                .await
                .is_empty()
        );
    }
    let prepared = resolver(
        fixture.session.clone(),
        super::ai_view::ContextPurpose::Summarize,
    )
    .await
    .unwrap()
    .summary
    .unwrap()
    .0;
    for purpose in [
        super::ai_view::ContextPurpose::Preview,
        super::ai_view::ContextPurpose::Summarize,
    ] {
        let summary = resolver(fixture.session.clone(), purpose)
            .await
            .unwrap()
            .summary
            .unwrap()
            .0;
        assert_eq!(summary.id, prepared.id);
        assert_eq!(summary.body, prepared.body);
        assert_eq!(summary.updated_at, prepared.updated_at);
    }
    assert_eq!(
        fixture
            .sql("SELECT id FROM session_documents", vec![])
            .await
            .len(),
        documents.len() + 1
    );
    assert!(
        fixture
            .sql("SELECT * FROM chat_groups", vec![])
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn first_chat_send_creates_its_group_without_creating_a_summary() {
    let fixture = Fixture::new().await;
    let provider: Arc<dyn ProviderAdapter> =
        Arc::new(FixtureProvider(Arc::new(AtomicBool::new(false))));
    let ai = Arc::new(
        AiServices::new(
            fixture.runtime.clone(),
            Arc::new(move |_| {
                let provider = provider.clone();
                Box::pin(async move { Ok(provider) })
            }),
            Arc::new(|_, _, _| Box::pin(async { Err(super::model::failure("No fixture tools")) })),
            Arc::new(|_| false),
        )
        .unwrap(),
    );
    let chat = ai
        .chat(fixture.session.clone(), fixture.session.0.clone())
        .unwrap();
    assert!(
        fixture
            .sql("SELECT * FROM chat_groups", vec![])
            .await
            .is_empty()
    );
    let user = Message {
        id: "first-message".into(),
        role: Role::User,
        parts: vec![Part::Text {
            text: "question".into(),
        }],
    };
    chat.send(user.clone(), vec![], None, Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(
        fixture
            .sql("SELECT id FROM chat_groups", vec![])
            .await
            .len(),
        1
    );
    assert_eq!(
        fixture
            .sql("SELECT id FROM chat_messages", vec![])
            .await
            .len(),
        2
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM session_documents WHERE kind = 'summary'",
                vec![]
            )
            .await
            .is_empty()
    );
    fixture
        .sql("UPDATE chat_groups SET deleted_at = 'deleted'", vec![])
        .await;
    assert!(
        chat.send(user, vec![], None, Arc::new(|_| {}))
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .sql("SELECT id FROM chat_messages", vec![])
            .await
            .len(),
        2
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM chat_groups WHERE deleted_at IS NULL",
                vec![]
            )
            .await
            .is_empty()
    );
    chat.flush().await;
    fixture.close().await;
}

#[tokio::test]
async fn provider_admission_failure_exits_preparing_and_allows_retry() {
    let fixture = Fixture::new().await;
    fixture.setting("audio_retention", json!("none")).await;
    let services = fixture.providers("http://127.0.0.1");
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    for _ in 0..2 {
        let error = capture
            .start(fixture.session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("Choose a provider"));
        let update = capture.take_update(0);
        assert_eq!(update.session, Some(fixture.session.clone()));
        assert_eq!(update.phase, super::capture::Phase::Failed);
        assert_eq!(update.status.as_ref(), "Recording could not start.");
        assert!(update.error.is_some());
    }
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn retrying_capture_prepare_replaces_the_lifecycle_marker() {
    let fixture = Fixture::new().await;
    let config = super::capture::CaptureConfig {
        params: anlg_listener_core::actors::SessionParams {
            session_id: fixture.session.0.to_string(),
            retain_audio: Some(true),
            languages: Vec::new(),
            onboarding: false,
            transcription_mode: anlg_listener_core::TranscriptionMode::Live,
            model: "nova-3".into(),
            base_url: String::new(),
            api_key: String::new(),
            keywords: Vec::new(),
            mic_device: None,
            participant_human_ids: Vec::new(),
            self_human_id: None,
            speaker_assignments: Vec::new(),
            capture_started_at_ms: None,
            preserve_existing_archive: false,
        },
        provider: "deepgram".into(),
        retention: Retention::Forever,
        memo: String::new(),
        recovery: None,
        setup: None,
        substituted: None,
    };
    let first: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let second: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let first_started = super::capture::prepare(
        &fixture.runtime,
        &fixture.session,
        first.clone(),
        &config,
        0,
    )
    .await
    .unwrap()
    .started;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let pending_chunk = chunks.join(format!("{first_started}-0-1000-0.mp3"));
    silent_chunk(&pending_chunk);

    let second_started = super::capture::prepare(
        &fixture.runtime,
        &fixture.session,
        second.clone(),
        &config,
        0,
    )
    .await
    .unwrap()
    .started;

    let rows = fixture
        .sql(
            "SELECT value_json FROM app_settings WHERE id = ?",
            vec![json!(format!(
                "capture_lifecycle_pending:{}",
                fixture.session.0
            ))],
        )
        .await;
    assert_eq!(rows.len(), 1);
    let marker: Value = serde_json::from_str(rows[0]["value_json"].as_str().unwrap()).unwrap();
    let (created_at, owner) = (marker["createdAt"].clone(), marker["ownerUserId"].clone());
    assert_eq!(marker["transcriptId"], json!(second.to_string()));
    assert_eq!(
        marker["inheritedCaptures"],
        json!([{
            "transcriptId": first.to_string(),
            "startedAt": first_started,
            "createdAt": created_at,
            "ownerUserId": owner,
            "memo": "",
            "retainAudio": true,
            "provider": "deepgram",
            "model": "nova-3",
            "exactChunkStamp": true,
        }])
    );

    let current_chunk = chunks.join(format!("{second_started}-0-1000-0.mp3"));
    silent_chunk(&current_chunk);
    let primary = super::recovery::CaptureTarget {
        transcript: second.clone(),
        started: second_started as i64,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let inherited = marker["inheritedCaptures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(super::recovery::parse_inherited_target)
        .collect::<Vec<_>>();
    super::capture::release_attempt_chunks(&directory, &primary, &inherited, i64::MAX, true)
        .await
        .unwrap();
    assert!(pending_chunk.exists());
    assert!(!current_chunk.exists());
    fixture.close().await;
}

#[tokio::test]
async fn retrying_after_a_backward_clock_keeps_the_earlier_pending_target() {
    let fixture = Fixture::new().await;
    let config = super::capture::CaptureConfig {
        params: anlg_listener_core::actors::SessionParams {
            session_id: fixture.session.0.to_string(),
            retain_audio: Some(true),
            languages: Vec::new(),
            onboarding: false,
            transcription_mode: anlg_listener_core::TranscriptionMode::Live,
            model: "nova-3".into(),
            base_url: String::new(),
            api_key: String::new(),
            keywords: Vec::new(),
            mic_device: None,
            participant_human_ids: Vec::new(),
            self_human_id: None,
            speaker_assignments: Vec::new(),
            capture_started_at_ms: None,
            preserve_existing_archive: false,
        },
        provider: "deepgram".into(),
        retention: Retention::Forever,
        memo: String::new(),
        recovery: None,
        setup: None,
        substituted: None,
    };
    let first: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let second: Arc<str> = uuid::Uuid::new_v4().to_string().into();

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();

    let future_started: i64 = 4_102_444_800_000;
    let pending_chunk = chunks.join(format!("{future_started}-0-1000-0.mp3"));
    silent_chunk(&pending_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": first,
                "retainAudio": true,
                "startedAt": future_started,
                "createdAt": "2026-11-26T00:00:00Z",
                "ownerUserId": "",
                "memo": "",
                "provider": "deepgram",
                "model": "nova-3",
            }),
        )
        .await;

    let second_started = super::capture::prepare(
        &fixture.runtime,
        &fixture.session,
        second.clone(),
        &config,
        0,
    )
    .await
    .unwrap()
    .started;

    let rows = fixture
        .sql(
            "SELECT value_json FROM app_settings WHERE id = ?",
            vec![json!(key)],
        )
        .await;
    let marker: Value = serde_json::from_str(rows[0]["value_json"].as_str().unwrap()).unwrap();
    assert_eq!(marker["transcriptId"], json!(second.to_string()));
    let inherited = marker["inheritedCaptures"].as_array().unwrap();
    assert_eq!(inherited.len(), 1);
    assert_eq!(inherited[0]["transcriptId"], json!(first.to_string()));

    let primary = super::recovery::CaptureTarget {
        transcript: second.clone(),
        started: second_started as i64,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let targets = marker["inheritedCaptures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(super::recovery::parse_inherited_target)
        .collect::<Vec<_>>();
    super::capture::release_attempt_chunks(&directory, &primary, &targets, i64::MAX, true)
        .await
        .unwrap();
    assert!(pending_chunk.exists());
    fixture.close().await;
}

#[tokio::test]
async fn discarding_one_of_three_pending_attempts_keeps_the_others_past_a_full_page() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.mp3");
    std::fs::write(&audio, b"shared recording").unwrap();
    let stop = directory.join(".delete-audio-on-stop");
    std::fs::write(&stop, b"").unwrap();
    let (a, b, c) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let (a_started, b_started, c_started) = (1_000_i64, 2_000_i64, 3_000_i64);
    let mut a_chunks = Vec::new();
    for index in 0..130 {
        let start = index * 1_000;
        let path = chunks.join(format!("{a_started}-{start}-{}-{start}.mp3", start + 1_000));
        silent_chunk(&path);
        a_chunks.push(path);
    }
    let b_chunk = chunks.join(format!("{b_started}-0-1000-0.mp3"));
    let c_chunk = chunks.join(format!("{c_started}-0-1000-0.mp3"));
    let c_partial = chunks.join(format!("{c_started}-1000-1000.part"));
    silent_chunk(&b_chunk);
    silent_chunk(&c_chunk);
    std::fs::write(&c_partial, b"partial").unwrap();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture')",
            vec![json!(c), json!(fixture.session), json!(c_started)],
        )
        .await;
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": c,
                "retainAudio": false,
                "startedAt": c_started,
                "inheritedCaptures": [
                    {"transcriptId": a, "startedAt": a_started, "createdAt": "", "ownerUserId": "", "memo": "", "retainAudio": true, "provider": "deepgram", "model": "nova-3"},
                    {"transcriptId": b, "startedAt": b_started, "createdAt": "", "ownerUserId": "", "memo": "", "retainAudio": false, "provider": "deepgram", "model": "nova-3"},
                ],
            }),
        )
        .await;
    let c_transcript: Arc<str> = c.clone().into();
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        c_transcript,
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!c_chunk.exists());
    assert!(!c_partial.exists());
    assert!(a_chunks.iter().all(|path| path.exists()));
    assert!(b_chunk.exists());
    assert!(audio.exists());
    assert!(!stop.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(marker["transcriptId"], json!(b));
    let inherited = marker["inheritedCaptures"].as_array().unwrap();
    assert_eq!(inherited.len(), 1);
    assert_eq!(inherited[0]["transcriptId"], json!(a));
    assert_eq!(marker["retainAudio"], json!(false));
    assert_eq!(marker["preserveExistingArchive"], json!(true));
    assert_eq!(inherited[0]["retainAudio"], json!(true));
    let c_row = fixture
        .sql(
            "SELECT ended_at_ms FROM transcripts WHERE id = ?",
            vec![json!(c)],
        )
        .await;
    assert_eq!(c_row.len(), 1);
    assert!(c_row[0]["ended_at_ms"].as_i64().is_some());
    fixture.close().await;
}

#[tokio::test]
async fn discarding_a_retained_retry_over_a_dont_save_attempt_keeps_the_archive() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.mp3");
    std::fs::write(&audio, b"retained recording").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let (a, b) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let (a_started, b_started) = (1_000_i64, 2_000_i64);
    let a_chunk = chunks.join(format!("{a_started}-0-1000-0.mp3"));
    let b_chunk = chunks.join(format!("{b_started}-0-1000-0.mp3"));
    silent_chunk(&a_chunk);
    silent_chunk(&b_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": b,
                "retainAudio": true,
                "startedAt": b_started,
                "inheritedCaptures": [
                    {"transcriptId": a, "startedAt": a_started, "createdAt": "", "ownerUserId": "", "memo": "", "retainAudio": false, "provider": "deepgram", "model": "nova-3"},
                ],
            }),
        )
        .await;
    let b_transcript: Arc<str> = b.clone().into();
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        b_transcript,
        true,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!b_chunk.exists());
    assert!(a_chunk.exists());
    assert!(audio.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(marker["transcriptId"], json!(a));
    assert_eq!(marker["retainAudio"], json!(false));
    assert_eq!(marker["preserveExistingArchive"], json!(true));
    let status = fixture
        .sql(
            "SELECT json_extract(metadata_json, '$.transcript_status') AS status
             FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
            vec![json!(fixture.session)],
        )
        .await[0]["status"]
        .clone();
    assert_eq!(status, "discarded");
    fixture.close().await;
}

#[tokio::test]
async fn backdated_retry_keeps_earlier_chunk_with_distinct_recorder_timestamp() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let (a, b) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let a_marker_started = 10_000_i64;
    let a_chunk_started = 10_020_u64;
    let b_started = 8_000_i64;
    let a_chunk = chunks.join(format!("{a_chunk_started}-0-1000-0.mp3"));
    silent_chunk(&a_chunk);
    let primary = super::recovery::CaptureTarget {
        transcript: b.into(),
        started: b_started,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let inherited = vec![super::recovery::CaptureTarget {
        transcript: a.into(),
        started: a_marker_started,
        provider: "deepgram".into(),
        model: "nova-3".into(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: false,
        allow_legacy_pre_start: true,
        audio_only: None,
    }];
    super::capture::release_attempt_chunks(&directory, &primary, &inherited, i64::MAX, true)
        .await
        .unwrap();
    assert!(a_chunk.exists());
    fixture.close().await;
}

#[tokio::test]
async fn release_attempt_chunks_releases_current_past_a_full_page_of_inherited() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let inherited_started = 1_000_i64;
    for index in 0..130 {
        let start = index * 1_000;
        silent_chunk(&chunks.join(format!(
            "{inherited_started}-{start}-{}-{start}.mp3",
            start + 1_000
        )));
    }
    let current_started = 9_000_i64;
    let current_chunk = chunks.join(format!("{current_started}-0-1000-0.mp3"));
    silent_chunk(&current_chunk);
    let primary = super::recovery::CaptureTarget {
        transcript: fixture.transcript.clone(),
        started: current_started,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let inherited = vec![super::recovery::CaptureTarget {
        transcript: uuid::Uuid::new_v4().to_string().into(),
        started: inherited_started,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: false,
        allow_legacy_pre_start: true,
        audio_only: None,
    }];
    super::capture::release_attempt_chunks(&directory, &primary, &inherited, i64::MAX, true)
        .await
        .unwrap();
    assert!(!current_chunk.exists());
    fixture.close().await;
}

#[tokio::test]
async fn remove_delete_on_stop_clears_the_marker() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    let stop = directory.join(".delete-audio-on-stop");
    std::fs::write(&stop, b"").unwrap();
    assert!(
        super::recovery::remove_delete_on_stop(directory.clone())
            .await
            .unwrap()
    );
    assert!(!stop.exists());
    assert!(
        !super::recovery::remove_delete_on_stop(directory)
            .await
            .unwrap()
    );
    fixture.close().await;
}

#[tokio::test]
async fn stale_discard_leaves_newer_audio_untouched() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.mp3");
    std::fs::write(&audio, b"new recording").unwrap();
    let pending = chunks.join("1000-0-1000-0.mp3");
    silent_chunk(&pending);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 2000,
            }),
        )
        .await;
    let stale: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let error = super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        stale,
        true,
        Activities::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("left untouched"));
    assert!(audio.exists());
    assert!(pending.exists());

    let activities = Activities::default();
    let capture = activities.acquire(fixture.session.clone()).unwrap();
    let error = super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        fixture.transcript.clone(),
        true,
        activities.clone(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("is recording"));
    assert!(audio.exists());
    drop(capture);

    fixture
        .sql("DELETE FROM app_settings WHERE id = ?", vec![json!(key)])
        .await;
    let error = super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        fixture.transcript.clone(),
        true,
        activities,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("left untouched"));
    assert!(audio.exists());
    assert!(pending.exists());
    fixture.close().await;
}

#[tokio::test]
async fn discarding_a_retry_keeps_inherited_pending_audio() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.mp3");
    std::fs::write(&audio, b"shared recording").unwrap();
    let stop = directory.join(".delete-audio-on-stop");
    std::fs::write(&stop, b"").unwrap();
    let inherited_started: i64 = 1_764_149_100_000;
    let primary_started: i64 = 1_764_149_200_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    let primary_chunk = chunks.join(format!("{primary_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    silent_chunk(&primary_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": primary_started,
                "inheritedCaptures": [{
                    "transcriptId": inherited,
                    "startedAt": inherited_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": true,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        fixture.transcript.clone(),
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!primary_chunk.exists());
    assert!(inherited_chunk.exists());
    assert!(audio.exists());
    assert!(!stop.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(marker["transcriptId"], json!(inherited.to_string()));
    assert_eq!(marker["startedAt"], json!(inherited_started));
    assert_eq!(marker["retainAudio"], json!(true));
    assert!(marker.get("inheritedCaptures").is_none());
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_keeps_retained_archive_when_primary_retry_was_dont_save() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.wav");
    silent_chunk(&audio);
    let stop = directory.join(".delete-audio-on-stop");
    std::fs::write(&stop, b"").unwrap();
    let inherited_started: i64 = 1_764_149_100_000;
    let primary_started: i64 = 1_764_149_200_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": primary_started,
                "inheritedCaptures": [{
                    "transcriptId": inherited,
                    "startedAt": inherited_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": true,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(!inherited_chunk.exists());
    assert!(audio.exists());
    assert!(!stop.exists());

    std::fs::write(&stop, b"").unwrap();
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": primary_started,
                "inheritedCaptures": [{
                    "transcriptId": inherited,
                    "startedAt": inherited_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": true,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;
    let services = fixture.providers(&server.url);
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    capture.devices().unwrap().await.unwrap().unwrap();
    assert!(audio.exists());
    assert!(!stop.exists());
    drop(capture);

    std::fs::write(&stop, b"").unwrap();
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(audio.exists());
    assert!(!stop.exists());
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn startup_recovery_preserves_nested_retained_archive_past_unreadable_sibling() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(Option<PathBuf>);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    let fixture = Fixture::new().await;
    let sessions = fixture.directory.join("sessions");
    let blocked = sessions.join("aaa-unreadable");
    let nested = sessions.join("zzz-folder");
    let retained_dir = nested.join(fixture.session.0.as_ref());
    let disposable_id = uuid::Uuid::new_v4().to_string();
    let disposable_dir = nested.join(&disposable_id);
    std::fs::create_dir_all(&blocked).unwrap();
    std::fs::create_dir_all(&retained_dir).unwrap();
    std::fs::create_dir_all(&disposable_dir).unwrap();
    let retained_audio = retained_dir.join("audio.mp3");
    let retained_stop = retained_dir.join(".delete-audio-on-stop");
    std::fs::write(&retained_audio, b"retained nested archive").unwrap();
    std::fs::write(&retained_stop, b"").unwrap();
    let disposable_audio = disposable_dir.join("audio.mp3");
    let disposable_stop = disposable_dir.join(".delete-audio-on-stop");
    std::fs::write(&disposable_audio, b"disposable archive").unwrap();
    std::fs::write(&disposable_stop, b"").unwrap();

    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": 20_000,
                "inheritedCaptures": [{
                    "transcriptId": inherited,
                    "startedAt": 10_000,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": true,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;

    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePermissions(Some(blocked.clone()));

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("unused")) }));
    let outcome = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await;
    if std::fs::read_dir(&blocked).is_err() {
        assert!(outcome.is_err());
    } else {
        outcome.unwrap();
    }
    assert_eq!(
        std::fs::read(&retained_audio).unwrap(),
        b"retained nested archive"
    );
    assert!(!retained_stop.exists());
    assert!(!disposable_audio.exists());
    assert!(!disposable_stop.exists());
    drop(_restore);
    fixture.close().await;
}

#[tokio::test]
async fn same_millisecond_retry_assigns_distinct_chunk_stamp_and_preserves_earlier_chunks() {
    let fixture = Fixture::new().await;
    let config = super::capture::CaptureConfig {
        params: anlg_listener_core::actors::SessionParams {
            session_id: fixture.session.0.to_string(),
            retain_audio: Some(true),
            languages: Vec::new(),
            onboarding: false,
            transcription_mode: anlg_listener_core::TranscriptionMode::Live,
            model: "nova-3".into(),
            base_url: String::new(),
            api_key: String::new(),
            keywords: Vec::new(),
            mic_device: None,
            participant_human_ids: Vec::new(),
            self_human_id: None,
            speaker_assignments: Vec::new(),
            capture_started_at_ms: None,
            preserve_existing_archive: false,
        },
        provider: "deepgram".into(),
        retention: Retention::Forever,
        memo: String::new(),
        recovery: None,
        setup: None,
        substituted: None,
    };
    let first: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let second: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let same_ms = 1_764_149_100_000_i64;
    let first_prepared = super::capture::prepare_at(
        &fixture.runtime,
        &fixture.session,
        first.clone(),
        &config,
        0,
        same_ms,
        std::collections::HashSet::new(),
    )
    .await
    .unwrap();
    assert_eq!(first_prepared.started, same_ms as u64);

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let first_chunk = chunks.join(format!("{same_ms}-0-1000-0.mp3"));
    silent_chunk(&first_chunk);

    let second_prepared = super::capture::prepare_at(
        &fixture.runtime,
        &fixture.session,
        second.clone(),
        &config,
        0,
        same_ms,
        std::collections::HashSet::from([same_ms + 1]),
    )
    .await
    .unwrap();
    assert_eq!(second_prepared.started, (same_ms + 2) as u64);

    let second_chunk = chunks.join(format!("{}-0-1000-0.mp3", second_prepared.started));
    silent_chunk(&second_chunk);
    let primary = super::recovery::CaptureTarget {
        transcript: second.clone(),
        started: second_prepared.started as i64,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    super::capture::release_attempt_chunks(
        &directory,
        &primary,
        &second_prepared.inherited,
        i64::MAX,
        true,
    )
    .await
    .unwrap();
    assert!(first_chunk.exists());
    assert!(!second_chunk.exists());
    fixture.close().await;
}

#[tokio::test]
async fn dont_save_retry_over_discarded_retained_archive_keeps_catalog_status_discarded() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(directory.join("audio-recovery")).unwrap();
    let audio = directory.join("audio.wav");
    silent_chunk(&audio);
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let unreadable = directory.join("audio-recovery").join("1000-0-0.part");
    std::fs::write(&unreadable, b"corrupt-partial").unwrap();
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 1000,
            }),
        )
        .await;
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        fixture.transcript.clone(),
        true,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(audio.exists());
    let status = || async {
        fixture
            .sql(
                "SELECT json_extract(metadata_json, '$.transcript_status') AS status
                 FROM session_attachments
                 WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                vec![json!(fixture.session)],
            )
            .await[0]["status"]
            .clone()
    };
    assert_eq!(status().await, "discarded");

    fixture.setting("audio_retention", json!("none")).await;
    let services = fixture.providers(&server.url);
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_word(&fixture, "résumé").await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    drop(capture);

    assert!(audio.exists());
    assert!(!directory.join(".delete-audio-on-stop").exists());
    assert_eq!(
        status().await,
        "discarded",
        "Don't save retry over a discarded retained archive must keep catalog status discarded"
    );

    let crashed_retry: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": crashed_retry,
                "retainAudio": false,
                "preserveExistingArchive": true,
                "startedAt": 2000,
                "exactChunkStamp": true,
            }),
        )
        .await;
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(audio.exists());
    assert_eq!(status().await, "discarded");
    fixture.close().await;
}

#[tokio::test]
async fn selective_discard_of_last_retained_target_marks_processing_archive_discarded_for_expiration()
 {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.wav");
    silent_chunk(&audio);
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();

    let retained_a: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let retained_b: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let retry_dont_save: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let (a_started, b_started, retry_started) = (10_000_i64, 20_000_i64, 30_000_i64);
    let a_chunk = chunks.join(format!("{a_started}-0-1000-0.mp3"));
    let b_partial = chunks.join(format!("{b_started}-0-0.part"));
    let retry_chunk = chunks.join(format!("{retry_started}-0-1000-0.mp3"));
    silent_chunk(&a_chunk);
    std::fs::write(&b_partial, b"corrupt-partial").unwrap();
    silent_chunk(&retry_chunk);

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": retry_dont_save,
                "retainAudio": false,
                "startedAt": retry_started,
                "exactChunkStamp": true,
                "inheritedCaptures": [
                    {
                        "transcriptId": retained_a,
                        "startedAt": a_started,
                        "createdAt": "2026-11-26T00:00:00Z",
                        "ownerUserId": "",
                        "memo": "",
                        "retainAudio": true,
                        "exactChunkStamp": true,
                        "provider": "deepgram",
                        "model": "nova-3",
                    },
                    {
                        "transcriptId": retained_b,
                        "startedAt": b_started,
                        "createdAt": "2026-11-26T00:00:00Z",
                        "ownerUserId": "",
                        "memo": "",
                        "retainAudio": true,
                        "exactChunkStamp": true,
                        "provider": "deepgram",
                        "model": "nova-3",
                    },
                ],
            }),
        )
        .await;

    let status = || async {
        fixture
            .sql(
                "SELECT json_extract(metadata_json, '$.transcript_status') AS status
                 FROM session_attachments
                 WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                vec![json!(fixture.session)],
            )
            .await[0]["status"]
            .clone()
    };
    assert_eq!(status().await, "processing");

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        retained_a,
        true,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!a_chunk.exists());
    assert!(b_partial.exists());
    assert!(retry_chunk.exists());
    assert!(audio.exists());
    assert_eq!(status().await, "processing");

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        retained_b,
        true,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!b_partial.exists());
    assert!(retry_chunk.exists());
    assert!(audio.exists());
    assert_eq!(status().await, "discarded");

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(!retry_chunk.exists());
    assert!(audio.exists());
    assert_eq!(status().await, "discarded");
    assert!(
        fixture
            .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)])
            .await
            .is_empty()
    );

    let expired = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(7),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(expired, vec![fixture.session.clone()]);
    assert!(!audio.exists());
    fixture.close().await;
}

#[tokio::test]
async fn selective_discard_of_dont_save_attempt_preserves_processing_upload_status() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.wav");
    silent_chunk(&audio);
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();

    let dont_save_a: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let dont_save_retry: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let (a_started, retry_started) = (10_000_i64, 20_000_i64);
    let a_partial = chunks.join(format!("{a_started}-0-0.part"));
    let retry_chunk = chunks.join(format!("{retry_started}-0-1000-0.mp3"));
    std::fs::write(&a_partial, b"corrupt-partial").unwrap();
    silent_chunk(&retry_chunk);

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": dont_save_retry,
                "retainAudio": false,
                "preserveExistingArchive": true,
                "startedAt": retry_started,
                "exactChunkStamp": true,
                "inheritedCaptures": [
                    {
                        "transcriptId": dont_save_a,
                        "startedAt": a_started,
                        "createdAt": "2026-11-26T00:00:00Z",
                        "ownerUserId": "",
                        "memo": "",
                        "retainAudio": false,
                        "exactChunkStamp": true,
                        "provider": "deepgram",
                        "model": "nova-3",
                    },
                ],
            }),
        )
        .await;

    let status = || async {
        fixture
            .sql(
                "SELECT json_extract(metadata_json, '$.transcript_status') AS status
                 FROM session_attachments
                 WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                vec![json!(fixture.session)],
            )
            .await[0]["status"]
            .clone()
    };
    assert_eq!(status().await, "processing");

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        dont_save_a,
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!a_partial.exists());
    assert!(retry_chunk.exists());
    assert!(audio.exists());
    assert_eq!(status().await, "processing");

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(!retry_chunk.exists());
    assert!(audio.exists());
    assert_eq!(status().await, "processing");
    assert!(
        fixture
            .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)])
            .await
            .is_empty()
    );

    let expired = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(7),
        i64::MAX,
    )
    .await
    .unwrap();
    assert!(expired.is_empty());
    assert!(audio.exists());
    fixture.close().await;
}

#[tokio::test]
async fn discarding_retry_preserves_legacy_pre_start_window_for_promoted_target_on_relaunch() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let legacy_started: i64 = 10_000;
    let retry_started: i64 = 20_000;
    let legacy_id: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let retry_id: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let legacy_chunk = chunks.join("9900-0-1000-0.mp3");
    let retry_chunk = chunks.join(format!("{retry_started}-0-1000-0.mp3"));
    silent_chunk(&legacy_chunk);
    silent_chunk(&retry_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": retry_id,
                "retainAudio": true,
                "startedAt": retry_started,
                "inheritedCaptures": [{
                    "transcriptId": legacy_id,
                    "startedAt": legacy_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": true,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        retry_id,
        true,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!retry_chunk.exists());
    assert!(legacy_chunk.exists());

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(!legacy_chunk.exists());
    let recovered = fixture
        .store
        .snapshot(legacy_id.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        recovered
            .words
            .iter()
            .any(|word| word.text.trim() == "résumé")
    );
    assert!(
        fixture
            .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)],)
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn discarding_an_inherited_target_after_retry_removes_only_its_chunks_and_preserves_archive()
{
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.mp3");
    std::fs::write(&audio, b"retained archive").unwrap();
    let (a, b): (Arc<str>, Arc<str>) = (
        uuid::Uuid::new_v4().to_string().into(),
        uuid::Uuid::new_v4().to_string().into(),
    );
    let (a_started, b_started) = (10_000_i64, 20_000_i64);
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture'), (?, ?, ?, 'live_capture')",
            vec![
                json!(a),
                json!(fixture.session),
                json!(a_started),
                json!(b),
                json!(fixture.session),
                json!(b_started),
            ],
        )
        .await;
    let a_chunk = chunks.join(format!("{a_started}-0-1000-0.mp3"));
    let b_chunk = chunks.join(format!("{b_started}-0-1000-0.mp3"));
    silent_chunk(&a_chunk);
    silent_chunk(&b_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": b,
                "retainAudio": true,
                "startedAt": b_started,
                "inheritedCaptures": [{
                    "transcriptId": a,
                    "startedAt": a_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": false,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;

    let stale: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let err = super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        stale,
        false,
        Activities::default(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("left untouched"));
    assert!(a_chunk.exists());
    assert!(b_chunk.exists());

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        a.clone(),
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!a_chunk.exists());
    assert!(b_chunk.exists());
    assert!(audio.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(marker["transcriptId"], json!(b.as_ref()));
    assert!(marker.get("inheritedCaptures").is_none());
    let a_row = fixture
        .sql(
            "SELECT ended_at_ms FROM transcripts WHERE id = ?",
            vec![json!(a)],
        )
        .await;
    assert!(a_row[0]["ended_at_ms"].as_i64().is_some());

    std::fs::remove_file(&b_chunk).unwrap();
    fixture
        .sql(
            "UPDATE transcripts SET ended_at_ms = ? WHERE id = ?",
            vec![json!(b_started + 1_000), json!(b)],
        )
        .await;
    let c: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let c_started = 15_000_i64;
    let c_chunk = chunks.join(format!("{c_started}-0-1000-0.mp3"));
    silent_chunk(&c_chunk);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": b,
                "retainAudio": true,
                "startedAt": b_started,
                "inheritedCaptures": [{
                    "transcriptId": c,
                    "startedAt": c_started,
                    "createdAt": "2026-11-26T00:00:00Z",
                    "ownerUserId": "",
                    "memo": "",
                    "retainAudio": false,
                    "provider": "deepgram",
                    "model": "nova-3",
                }],
            }),
        )
        .await;
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        c.clone(),
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!c_chunk.exists());
    assert!(audio.exists());
    assert!(
        fixture
            .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)],)
            .await
            .is_empty()
    );
    let repeat_err = super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        c,
        false,
        Activities::default(),
    )
    .await
    .unwrap_err();
    assert!(repeat_err.to_string().contains("left untouched"));
    fixture.close().await;
}

#[tokio::test]
async fn a_finished_recording_leaves_nothing_waiting_for_a_retry() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;
    fixture
        .setting(
            &super::resend::setting(&fixture.session.0),
            json!(["live:before-relaunch"]),
        )
        .await;
    assert!(
        super::resend::waiting(&fixture.runtime, &fixture.session)
            .await
            .unwrap()
    );
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        fixture.providers(&server.url).start_resolver(),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_word(&fixture, "résumé").await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    assert!(
        !super::resend::waiting(&fixture.runtime, &fixture.session)
            .await
            .unwrap()
    );
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn healthy_retry_stop_finalizes_immediately_without_waiting_on_slow_inherited_repair() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let inherited_started: i64 = 1_764_149_100_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture')",
            vec![json!(inherited), json!(fixture.session), json!(inherited_started)],
        )
        .await;
    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": inherited,
                "retainAudio": true,
                "startedAt": inherited_started,
                "createdAt": "2026-11-26T00:00:00Z",
                "ownerUserId": "",
                "memo": "",
                "provider": "deepgram",
                "model": "nova-3",
            }),
        )
        .await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let services = fixture.providers(&server.url);
    let start = services.start_resolver();
    let slow_recovery: super::recovery::RecoveryResolver = Arc::new(move |_, _| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        Box::pin(futures::future::pending())
    });
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        Arc::new(move |session| {
            let start = start.clone();
            let slow_recovery = slow_recovery.clone();
            Box::pin(async move {
                let mut config = start(session).await?;
                config.recovery = Some(slow_recovery);
                Ok(config)
            })
        }),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(40), entered_rx)
        .await
        .unwrap()
        .unwrap();
    wait_for_word(&fixture, "résumé").await;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        capture.stop().unwrap().await.unwrap().unwrap();
        wait_until_idle(&capture).await;
    })
    .await
    .expect("healthy retry stop must not block on slow inherited chunk repair");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        capture.devices().unwrap(),
    )
    .await
    .expect("capture worker should not remain blocked after stop")
    .unwrap()
    .unwrap();
    assert!(inherited_chunk.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let current = marker["transcriptId"].as_str().unwrap();
    assert_ne!(current, inherited.as_ref());
    let transcript = fixture
        .sql(
            "SELECT ended_at_ms, words_json FROM transcripts WHERE id = ?",
            vec![json!(current)],
        )
        .await;
    assert_eq!(transcript.len(), 1);
    assert!(transcript[0]["ended_at_ms"].as_i64().is_some());
    assert!(
        transcript[0]["words_json"]
            .as_str()
            .unwrap()
            .contains("résumé")
    );
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn retry_stop_finalizes_current_capture_when_inherited_repair_fails() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let inherited_started: i64 = 1_764_149_100_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture')",
            vec![json!(inherited), json!(fixture.session), json!(inherited_started)],
        )
        .await;
    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": inherited,
                "retainAudio": true,
                "startedAt": inherited_started,
                "createdAt": "2026-11-26T00:00:00Z",
                "ownerUserId": "",
                "memo": "",
                "provider": "deepgram",
                "model": "nova-3",
            }),
        )
        .await;

    let services = fixture.providers(&server.url);
    let start = services.start_resolver();
    let recovery: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("no words")) }));
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        Arc::new(move |session| {
            let start = start.clone();
            let recovery = recovery.clone();
            Box::pin(async move {
                let mut config = start(session).await?;
                config.recovery = Some(recovery);
                Ok(config)
            })
        }),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_word(&fixture, "résumé").await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    let update = capture.take_update(0);
    assert_eq!(update.phase, super::capture::Phase::Idle);
    assert!(inherited_chunk.exists());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let current = marker["transcriptId"].as_str().unwrap();
    assert_ne!(current, inherited.as_ref());
    let transcript = fixture
        .sql(
            "SELECT ended_at_ms, words_json FROM transcripts WHERE id = ?",
            vec![json!(current)],
        )
        .await;
    assert_eq!(transcript.len(), 1);
    assert!(transcript[0]["ended_at_ms"].as_i64().is_some());
    assert!(
        transcript[0]["words_json"]
            .as_str()
            .unwrap()
            .contains("résumé")
    );
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn retry_stop_advances_past_a_full_page_of_failed_inherited_chunks() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let inherited_started: i64 = 1_764_149_100_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture')",
            vec![json!(inherited), json!(fixture.session), json!(inherited_started)],
        )
        .await;
    let mut inherited_paths = Vec::with_capacity(130);
    for index in 0..130 {
        let start = index * 1_000;
        let path = chunks.join(format!(
            "{inherited_started}-{start}-{}-{start}.mp3",
            start + 1_000
        ));
        silent_chunk(&path);
        inherited_paths.push(path);
    }
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": inherited,
                "retainAudio": true,
                "startedAt": inherited_started,
                "createdAt": "2026-11-26T00:00:00Z",
                "ownerUserId": "",
                "memo": "",
                "provider": "deepgram",
                "model": "nova-3",
            }),
        )
        .await;

    let services = fixture.providers(&server.url);
    let start = services.start_resolver();
    let batch_recovery = services.recovery_resolver();
    let inherited_prefix = format!("{inherited_started}-");
    let recovery: super::recovery::RecoveryResolver = Arc::new(move |session, path| {
        let batch_recovery = batch_recovery.clone();
        let inherited_prefix = inherited_prefix.clone();
        Box::pin(async move {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&inherited_prefix))
            {
                return Err(super::model::failure("inherited chunk failed"));
            }
            batch_recovery(session, path).await
        })
    });
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        Arc::new(move |session| {
            let start = start.clone();
            let recovery = recovery.clone();
            Box::pin(async move {
                let mut config = start(session).await?;
                config.params.transcription_mode = anlg_listener_core::TranscriptionMode::Batch;
                config.recovery = Some(recovery);
                Ok(config)
            })
        }),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_update(&capture, |update| {
        update.phase == super::capture::Phase::Listening
    })
    .await;
    wait_for_update(&capture, |update| update.amplitude != (0, 0)).await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    let update = capture.take_update(0);
    assert_eq!(update.phase, super::capture::Phase::Idle);
    assert!(inherited_paths.iter().all(|path| path.exists()));
    let remaining_current_chunks: Vec<_> = std::fs::read_dir(&chunks)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| !name.starts_with(&format!("{inherited_started}-")))
        })
        .collect();
    assert!(remaining_current_chunks.is_empty());
    let marker: Value = serde_json::from_str(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(key)],
            )
            .await[0]["value_json"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let current = marker["transcriptId"].as_str().unwrap();
    assert_ne!(current, inherited.as_ref());
    let transcript = fixture
        .sql(
            "SELECT ended_at_ms, words_json FROM transcripts WHERE id = ?",
            vec![json!(current)],
        )
        .await;
    assert_eq!(transcript.len(), 1);
    assert!(transcript[0]["ended_at_ms"].as_i64().is_some());
    assert!(
        transcript[0]["words_json"]
            .as_str()
            .unwrap()
            .contains("recovered")
    );
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn dont_save_retry_over_retained_archive_survives_startup_cleanup() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;
    fixture.setting("audio_retention", json!("none")).await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let audio = directory.join("audio.wav");
    silent_chunk(&audio);
    let inherited_started: i64 = 1_764_149_100_000;
    let inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, source) VALUES (?, ?, ?, 'live_capture')",
            vec![json!(inherited), json!(fixture.session), json!(inherited_started)],
        )
        .await;
    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": inherited,
                "retainAudio": true,
                "startedAt": inherited_started,
                "createdAt": "2026-11-26T00:00:00Z",
                "ownerUserId": "",
                "memo": "",
                "provider": "deepgram",
                "model": "nova-3",
            }),
        )
        .await;

    let services = fixture.providers(&server.url);
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(!directory.join(".delete-audio-on-stop").exists());
    wait_for_word(&fixture, "résumé").await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    assert!(!directory.join(".delete-audio-on-stop").exists());
    assert!(audio.exists());
    drop(capture);

    let sessions = fixture.directory.join("sessions");
    anlg_listener_core::actors::recorder::recover_interrupted_captures(&sessions).unwrap();
    assert!(audio.exists());
    fixture.close().await;
}

#[tokio::test]
async fn native_streaming_capture_saves_transcript_and_releases_dont_save_audio() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let _ = tracing_subscriber::fmt()
        .with_env_filter("listener_core=debug,owhisper_client=debug")
        .with_test_writer()
        .try_init();
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;
    fixture.setting("audio_retention", json!("none")).await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(directory.join("audio-recovery")).unwrap();
    for index in 0..130 {
        std::fs::write(
            directory
                .join("audio-recovery")
                .join(format!("1-{index}-{}-{index}.mp3", index + 1)),
            b"",
        )
        .unwrap();
    }
    let services = fixture.providers(&server.url);
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        services.start_resolver(),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_word(&fixture, "résumé").await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_until_idle(&capture).await;
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id LIKE 'capture_lifecycle_pending:%'",
                vec![]
            )
            .await
            .is_empty()
    );
    assert!(!directory.join("audio-recovery").exists());
    assert!(!directory.join(".delete-audio-on-stop").exists());
    let reopened = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(reopened.summary.id, fixture.session);
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        loaded
            .transcripts
            .iter()
            .any(|t| t.words.iter().any(|w| w.text.trim() == "résumé"))
    );
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn interrupted_mock_capture_recovers_through_configured_batch_provider() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;
    let services = fixture.providers(&server.url);
    let start = services.start_resolver();
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        Arc::new(move |session| {
            let start = start.clone();
            Box::pin(async move {
                let mut config = start(session).await?;
                config.params.transcription_mode = anlg_listener_core::TranscriptionMode::Batch;
                config.recovery = None;
                Ok(config)
            })
        }),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_update(&capture, |update| {
        update.phase == super::capture::Phase::Listening
    })
    .await;
    wait_for_update(&capture, |update| update.amplitude != (0, 0)).await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_for_update(&capture, |update| {
        update.phase == super::capture::Phase::Failed
    })
    .await;
    drop(capture);
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        services.recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        loaded
            .transcripts
            .iter()
            .any(|t| t.words.iter().any(|w| w.text.trim() == "résumé"))
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id LIKE 'capture_lifecycle_pending:%'",
                vec![]
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

struct LosesAudio(anlg_audio_mock::MockAudio);

impl anlg_audio::AudioProvider for LosesAudio {
    fn open_capture(
        &self,
        config: anlg_audio::CaptureConfig,
    ) -> Result<anlg_audio::CaptureStream, anlg_audio::Error> {
        let lost = [
            anlg_audio::CaptureChannel::Speaker,
            anlg_audio::CaptureChannel::Mic,
        ]
        .map(|channel| {
            Ok(anlg_audio::CaptureEvent::ChannelFailed {
                channel,
                error: anlg_audio::Error::SpeakerStreamSetupFailed,
            })
        });
        let events = futures::stream::unfold(self.0.open_capture(config)?, |mut capture| async {
            capture.next_event().await.map(|event| (event, capture))
        });
        Ok(anlg_audio::CaptureStream::with_events(
            events
                .take(5)
                .chain(futures::stream::iter(lost))
                .chain(futures::stream::pending()),
        ))
    }
    fn open_speaker_capture(
        &self,
        sample_rate: u32,
        chunk_size: usize,
    ) -> Result<anlg_audio::CaptureStream, anlg_audio::Error> {
        self.0.open_speaker_capture(sample_rate, chunk_size)
    }
    fn open_mic_capture(
        &self,
        device: Option<String>,
        sample_rate: u32,
        chunk_size: usize,
    ) -> Result<anlg_audio::CaptureStream, anlg_audio::Error> {
        self.0.open_mic_capture(device, sample_rate, chunk_size)
    }
    fn default_device_name(&self) -> String {
        self.0.default_device_name()
    }
    fn list_mic_devices(&self) -> Vec<String> {
        self.0.list_mic_devices()
    }
    fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
        self.0.play_silence()
    }
    fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
        self.0.play_bytes(bytes)
    }
    fn probe_mic(&self, device: Option<String>) -> Result<(), anlg_audio::Error> {
        self.0.probe_mic(device)
    }
    fn probe_speaker(&self) -> Result<(), anlg_audio::Error> {
        self.0.probe_speaker()
    }
}

#[tokio::test]
async fn audio_lost_for_the_rest_of_a_recording_keeps_what_was_captured() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(LosesAudio(anlg_audio_mock::MockAudio::new(1))),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        fixture.providers(&server.url).start_resolver(),
    )
    .unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_update(&capture, |update| update.health.mic == Some(false)).await;
    capture.stop().unwrap().await.unwrap().unwrap();
    let update = wait_until_idle(&capture).await;
    assert!(update.audio_stopped_at_ms.is_some());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id LIKE 'capture_lifecycle_pending:%'",
                vec![]
            )
            .await
            .is_empty()
    );
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(loaded.transcripts.iter().any(|transcript| {
        transcript
            .words
            .iter()
            .any(|word| word.text.trim() == "résumé")
    }));
    drop(capture);
    fixture.close().await;
}

#[tokio::test]
async fn batch_capture_saves_its_recording_when_a_chunk_has_no_speech() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    for (transcript, saved) in [("", true), ("hello", false)] {
        let fixture = Fixture::new().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "metadata": {},
                "results": {"channels": [{"alternatives": [{"transcript": transcript, "confidence": 1.0, "words": []}]}]},
            })))
            .mount(&server)
            .await;
        fixture
            .setting("current_stt_provider", json!("deepgram"))
            .await;
        fixture.setting("current_stt_model", json!("nova-3")).await;
        fixture.setting("spoken_languages", json!("[\"en\"]")).await;
        fixture
            .setting(
                "ai_provider:stt:deepgram",
                json!({"base_url": server.uri()}),
            )
            .await;
        let services = fixture.providers(&server.uri());
        let start = services.start_resolver();
        let capture = super::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(FixtureStorage(fixture.directory.clone())),
            Arc::new(move |session| {
                let start = start.clone();
                Box::pin(async move {
                    let mut config = start(session).await?;
                    config.params.transcription_mode = anlg_listener_core::TranscriptionMode::Batch;
                    Ok(config)
                })
            }),
        )
        .unwrap();
        capture
            .start(fixture.session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        wait_for_update(&capture, |update| update.amplitude != (0, 0)).await;
        capture.stop().unwrap().await.unwrap().unwrap();
        let phase = wait_for_update(&capture, |update| {
            matches!(
                update.phase,
                super::capture::Phase::Idle | super::capture::Phase::Failed
            )
        })
        .await
        .phase;
        assert_eq!(
            phase == super::capture::Phase::Idle,
            saved,
            "{transcript:?}"
        );
        assert!(!server.received_requests().await.unwrap().is_empty());
        assert_eq!(
            fixture
                .sql(
                    "SELECT id FROM app_settings WHERE id LIKE 'capture_lifecycle_pending:%'",
                    vec![]
                )
                .await
                .is_empty(),
            saved,
            "{transcript:?}"
        );
        drop(capture);
        fixture.close().await;
    }
}

impl Fixture {
    async fn new() -> Self {
        let tempdir = tempfile::tempdir().unwrap();
        let directory = tempdir.path().to_path_buf();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.join("db.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Meeting fixture".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        let session_copy = session.clone();
        let id = transcript.clone();
        runtime.submit(move |services| async move {
            services.executor.execute("INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, 1000)".into(),
                vec![json!(id), json!(session_copy)]).await.map_err(super::model::failure)?;
            Ok(())
        }).unwrap().receive().await.unwrap();
        Self {
            store: TranscriptStore(runtime.clone()),
            runtime,
            session,
            transcript,
            directory,
            tempdir,
        }
    }

    async fn delta(&self, id: &str, delta: LiveTranscriptDelta) {
        self.store
            .journal(self.transcript.clone(), id.to_owned().into(), delta)
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    async fn sql(&self, sql: &str, params: Vec<Value>) -> Vec<Value> {
        let sql = sql.to_owned();
        self.runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql, params)
                    .await
                    .map_err(super::model::failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }

    async fn close(self) {
        self.runtime.shutdown().await.unwrap();
        self.tempdir.close().unwrap();
    }
}

async fn wait_for_update(
    capture: &super::capture::CaptureService,
    mut done: impl FnMut(&super::capture::CaptureUpdate) -> bool,
) -> super::capture::CaptureUpdate {
    let mut last = None;
    crate::test_support::poll_until("the capture status", async || {
        let update = capture.take_update(0);
        let reached = done(&update);
        last = Some(update);
        reached
    })
    .await;
    last.expect("polled at least once")
}

async fn wait_until_idle(
    capture: &super::capture::CaptureService,
) -> super::capture::CaptureUpdate {
    wait_for_update(capture, |update| {
        assert_ne!(
            update.phase,
            super::capture::Phase::Failed,
            "{:?}",
            update.error
        );
        update.phase == super::capture::Phase::Idle
    })
    .await
}

async fn wait_for_word(fixture: &Fixture, word: &str) {
    crate::test_support::poll_until(&format!("a transcript with {word:?}"), async || {
        let loaded = fixture
            .store
            .load(fixture.session.clone(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        loaded
            .transcripts
            .iter()
            .any(|t| t.words.iter().any(|w| w.text.trim() == word))
    })
    .await;
}

fn delta(id: &str, text: &str, start_ms: i64) -> LiveTranscriptDelta {
    LiveTranscriptDelta {
        new_words: vec![FinalizedWord {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms: start_ms + 100,
            channel: 0,
            state: WordState::Final,
            speaker_index: Some(2),
        }],
        replaced_ids: Vec::new(),
        partials: Vec::new(),
    }
}

fn word(id: &str, start_ms: i64) -> Word {
    Word {
        id: id.into(),
        text: "word".into(),
        start_ms,
        end_ms: start_ms + 100,
        channel: 0,
        extra: BTreeMap::new(),
    }
}

#[tokio::test]
async fn journal_is_idempotent_and_fold_replays_corrections() {
    let fixture = Fixture::new().await;
    fixture.delta("op1", delta("a", "first ", 0)).await;
    fixture.delta("op1", delta("a", "first ", 0)).await;
    let mut replacement = delta("b", "corrected ", 0);
    replacement.replaced_ids.push("a".into());
    fixture.delta("op2", replacement).await;
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.sequence, 2);
    assert_eq!(snapshot.words.len(), 1);
    assert_eq!(snapshot.words[0].text, "corrected ");
    fixture
        .store
        .fold(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.sequence, 0);
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.words[0].id, "b");
    assert!(
        fixture
            .sql("SELECT * FROM transcript_live_deltas", vec![])
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn concurrent_edits_use_word_cas_and_recovery_never_resurrects_deletions() {
    let fixture = Fixture::new().await;
    fixture
        .delta("op", delta("original", "original", 100))
        .await;
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    fixture
        .store
        .edit_word(fixture.transcript.clone(), snapshot.words[0].clone(), None)
        .unwrap()
        .receive()
        .await
        .unwrap();
    let stale = fixture
        .store
        .edit_word(
            fixture.transcript.clone(),
            snapshot.words[0].clone(),
            Some("stale".into()),
        )
        .unwrap()
        .receive()
        .await;
    assert!(matches!(stale, Err(ServiceError::Conflict)));
    fixture
        .store
        .repair(
            fixture.transcript.clone(),
            snapshot.words,
            vec![word("recovered-deleted", 100), word("gap", 2000)],
            Vec::new(),
            vec![Interval {
                start: 0,
                end: 3000,
            }],
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words.len(), 1);
    assert_eq!(snapshot.words[0].id, "gap");
    fixture.close().await;
}

#[tokio::test]
async fn worker_flushes_corrections_and_runtime_shutdown_barrier() {
    let fixture = Fixture::new().await;
    let persistence = Persistence::install(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    persistence.push(delta("a", "pending", 0)).await.unwrap();
    let mut correction = delta("b", "final", 0);
    correction.replaced_ids.push("a".into());
    persistence.push(correction).await.unwrap();
    persistence.flush().await.unwrap();
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words.len(), 1);
    assert_eq!(snapshot.words[0].text, "final");
    assert_eq!(snapshot.sequence, 0);
    persistence
        .push(delta("c", "shutdown", 1000))
        .await
        .unwrap();
    fixture.runtime.shutdown().await.unwrap();
    let (runtime, ready) = RuntimeHandle::start_with(
        Profile {
            database: fixture.directory.join("db.sqlite"),
        },
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(5),
            ..Default::default()
        },
    )
    .unwrap();
    ready.receive().await.unwrap();
    let snapshot = TranscriptStore(runtime.clone())
        .snapshot(fixture.transcript)
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words.len(), 2);
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(fixture.directory).unwrap();
}

#[tokio::test]
async fn audio_counts_as_persisted_only_once_every_channel_finalizes_it() {
    let fixture = Fixture::new().await;
    let persistence = Persistence::install(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    let persist = async |id: &str, channel: i32, end_ms: i64| {
        let mut words = delta(id, "word", end_ms - 100);
        words.new_words[0].channel = channel;
        persistence.push(words).await.unwrap();
        persistence.flush().await.unwrap();
        persistence.persisted_through()
    };
    assert_eq!(persist("a", 1, 55_000).await, 55_000);
    assert_eq!(persist("b", 0, 61_000).await, 55_000);
    assert_eq!(persist("c", 1, 62_000).await, 61_000);
    assert_eq!(persist("d", 0, 600_000).await, 510_000);
    fixture.close().await;
}

#[tokio::test]
async fn locked_sessions_accept_transcript_writes_only_once_revealed_and_deleted_ones_never() {
    let fixture = Fixture::new().await;
    fixture
        .sql(
            "UPDATE sessions SET locked = 1 WHERE id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    let result = fixture
        .store
        .journal(
            fixture.transcript.clone(),
            "locked".into(),
            delta("a", "locked", 0),
        )
        .unwrap()
        .receive()
        .await;
    assert!(result.is_err());
    assert!(
        fixture
            .sql("SELECT * FROM transcript_live_deltas", vec![])
            .await
            .is_empty()
    );
    super::access::open(&fixture.session.0);
    let revealed = fixture
        .store
        .journal(
            fixture.transcript.clone(),
            "revealed".into(),
            delta("a", "revealed", 0),
        )
        .unwrap()
        .receive()
        .await;
    super::access::close(&fixture.session.0);
    assert!(revealed.is_ok());
    fixture
        .sql(
            "UPDATE sessions SET locked = 0, deleted_at = 'deleted' WHERE id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    assert!(
        fixture
            .store
            .fold(fixture.transcript.clone())
            .unwrap()
            .receive()
            .await
            .is_err()
    );
    fixture.close().await;
}

#[tokio::test]
async fn speaker_creation_and_participant_assignment_commit_together() {
    let fixture = Fixture::new().await;
    fixture
        .delta("speaker-word", delta("word", "hello", 0))
        .await;
    let assignment = SpeakerAssignment {
        transcript_id: fixture.transcript.clone(),
        anchor: "word".into(),
        human_id: "new-human".into(),
        scope: SpeakerScope::Segment {
            word_ids: vec!["word".into()],
        },
    };
    fixture
        .store
        .assign_participant(
            fixture.session.clone(),
            assignment.clone(),
            None,
            Some("Zoë".into()),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let people = fixture.sql("SELECT h.name FROM humans h JOIN session_participants p ON p.human_id = h.id WHERE p.session_id = ?", vec![json!(fixture.session)]).await;
    assert_eq!(people[0]["name"], "Zoë");
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(loaded.segments[0].speaker_label, "Zoë");
    fixture
        .store
        .assign_participant(fixture.session.clone(), assignment, None, None)
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        fixture
            .sql(
                "SELECT COUNT(*) AS n FROM session_participants WHERE session_id = ?",
                vec![json!(fixture.session)]
            )
            .await[0]["n"],
        1
    );
    let invalid = SpeakerAssignment {
        transcript_id: fixture.transcript.clone(),
        anchor: "missing".into(),
        human_id: "rejected".into(),
        scope: SpeakerScope::Segment {
            word_ids: vec!["missing".into()],
        },
    };
    assert!(
        fixture
            .store
            .assign_participant(
                fixture.session.clone(),
                invalid,
                None,
                Some("Rejected".into())
            )
            .unwrap()
            .receive()
            .await
            .is_err()
    );
    assert!(
        fixture
            .sql("SELECT id FROM humans WHERE id = 'rejected'", vec![])
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn deleting_the_last_word_keeps_its_speaker_for_later_capture() {
    let fixture = Fixture::new().await;
    fixture
        .sql(
            "INSERT INTO humans (id, name) VALUES ('human', 'Ada')",
            vec![],
        )
        .await;
    fixture.delta("op", delta("a", "hello", 0)).await;
    fixture
        .store
        .assign(SpeakerAssignment {
            transcript_id: fixture.transcript.clone(),
            anchor: "a".into(),
            human_id: "human".into(),
            scope: SpeakerScope::All {
                channel: 0,
                speaker_index: 2,
            },
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snapshot = || {
        fixture
            .store
            .snapshot(fixture.transcript.clone())
            .unwrap()
            .receive()
    };
    let first = snapshot().await.unwrap().words.remove(0);
    fixture
        .store
        .edit_word(fixture.transcript.clone(), first, None)
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut empty = snapshot().await.unwrap();
    assert!(empty.words.is_empty());
    assert_eq!(empty.hints.len(), 1);
    assert!(empty.hints[0]["word_id"].is_null());
    empty.hints[0]["value"] = json!({
        "human_id": "human",
        "scope": {"kind":"channel_speaker", "channel":"DirectMic", "speaker_index":2}
    });
    empty.apply(&delta("b", "again", 500)).unwrap();
    assert_eq!(empty.hints[0]["word_id"], "b");
    fixture.delta("next", delta("b", "again", 500)).await;
    let mut revised = delta("c", "again.", 500);
    revised.replaced_ids.push("b".into());
    fixture.delta("revision", revised).await;
    let rendered = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rendered.segments[0].speaker_label, "Ada");
    assert_eq!(rendered.transcripts[0].hints[0]["word_id"], "c");
    fixture.close().await;
}

#[tokio::test]
async fn speaker_assignment_is_anchor_scoped_and_survives_provider_correction() {
    let fixture = Fixture::new().await;
    fixture
        .sql(
            "INSERT INTO humans (id, name) VALUES ('human', 'Alice')",
            vec![],
        )
        .await;
    fixture.delta("op", delta("a", "hello ", 0)).await;
    fixture
        .store
        .assign(SpeakerAssignment {
            transcript_id: fixture.transcript.clone(),
            anchor: "a".into(),
            human_id: "human".into(),
            scope: SpeakerScope::Segment {
                word_ids: vec!["a".into()],
            },
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut correction = delta("b", "Hello ", 0);
    correction.replaced_ids.push("a".into());
    fixture.delta("correction", correction).await;
    let rendered = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rendered.segments[0].speaker_label, "Alice");
    assert_eq!(rendered.segments[0].words[0].id.as_deref(), Some("b"));
    let invalid = fixture
        .store
        .assign(SpeakerAssignment {
            transcript_id: fixture.transcript.clone(),
            anchor: "b".into(),
            human_id: "human".into(),
            scope: SpeakerScope::Segment {
                word_ids: vec!["missing".into()],
            },
        })
        .unwrap()
        .receive()
        .await;
    assert!(invalid.is_err());
    fixture.close().await;
}

#[test]
fn recovery_filters_old_current_and_out_of_gap_words() {
    let before = vec![word("deleted", 0)];
    let current = vec![word("edited", 1000)];
    let recovered = vec![
        word("new-old", 0),
        word("new-current", 1000),
        word("new-gap", 2000),
        word("outside", 4000),
    ];
    let result = recovered_additions(
        recovered,
        &before,
        &current,
        &[Interval {
            start: 0,
            end: 3000,
        }],
    );
    assert_eq!(
        result.into_iter().map(|word| word.id).collect::<Vec<_>>(),
        vec!["new-gap"]
    );
}

#[test]
fn retention_normalizes_all_shipping_and_legacy_values() {
    for (value, retention) in [
        (json!(false), Retention::Never),
        (json!(true), Retention::Forever),
        (json!("none"), Retention::Never),
        (json!("forever"), Retention::Forever),
        (json!("oneDay"), Retention::Days(1)),
        (json!("threeDays"), Retention::Days(3)),
        (json!("oneWeek"), Retention::Days(7)),
        (json!("oneMonth"), Retention::Days(30)),
    ] {
        assert_eq!(Retention::from_setting(&value).unwrap(), retention);
    }
    assert!(Retention::from_setting(&json!("unexpected")).is_err());
}

#[test]
fn bounds_reject_oversized_authoritative_words_and_bad_timestamps() {
    assert!(validate_delta(&delta("a", &"x".repeat(MAX_TEXT), 0)).is_err());
    let mut invalid = delta("a", "ok", 1);
    invalid.new_words[0].end_ms = 0;
    assert!(validate_delta(&invalid).is_err());
}

#[test]
fn correction_chain_coalesces_without_losing_replacements() {
    let first = delta("a", "one", 0);
    let mut second = delta("b", "two", 0);
    second.replaced_ids = vec!["a".into()];
    let mut third = delta("c", "three", 0);
    third.replaced_ids = vec!["b".into()];
    let result = coalesce([first, second, third]);
    assert_eq!(result.new_words.len(), 1);
    assert_eq!(result.new_words[0].id, "c");
    assert_eq!(result.replaced_ids, ["a", "b"]);
}

#[tokio::test]
async fn retention_honors_activity_and_preserves_non_audio_data() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("audio.wav"), b"audio").unwrap();
    std::fs::write(directory.join("memo.json"), b"preserve").unwrap();
    fixture.sql("INSERT INTO session_attachments (id, session_id, source_type, source_id) VALUES ('audio', ?, 'session_audio', 'primary')", vec![json!(fixture.session)]).await;
    let activities = Activities::default();
    let lease = activities.acquire(fixture.session.clone()).unwrap();
    assert!(activities.freeze().is_err());
    assert!(
        super::retention::cleanup(
            &fixture.runtime,
            fixture.directory.clone(),
            activities.clone(),
            Retention::Days(1),
            i64::MAX
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(directory.join("audio.wav").exists());
    drop(lease);
    assert_eq!(
        super::retention::cleanup(
            &fixture.runtime,
            fixture.directory.clone(),
            activities,
            Retention::Days(1),
            i64::MAX
        )
        .await
        .unwrap(),
        vec![fixture.session.clone()]
    );
    assert!(!directory.join("audio.wav").exists());
    assert_eq!(
        std::fs::read(directory.join("memo.json")).unwrap(),
        b"preserve"
    );
    assert_eq!(
        fixture
            .sql(
                "SELECT availability FROM attachment_local_state WHERE attachment_id = 'audio'",
                vec![]
            )
            .await[0]["availability"],
        "absent"
    );
    assert!(
        fixture
            .store
            .snapshot(fixture.transcript.clone())
            .unwrap()
            .receive()
            .await
            .is_ok()
    );
    fixture.close().await;
}

#[tokio::test]
async fn retention_sweep_deletes_recordings_older_than_the_chosen_policy() {
    let fixture = Fixture::new().await;
    let fresh = fixture
        .runtime
        .create_note("Fresh meeting".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    fixture
        .sql(
            "UPDATE sessions SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-2 days') WHERE id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    let audio = |session: &SessionId| {
        let directory = super::retention::session_directory(&fixture.directory, session).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("audio.mp3"), b"audio").unwrap();
        directory.join("audio.mp3")
    };
    let (old, new) = (audio(&fixture.session), audio(&fresh));
    for (policy, kept) in [("oneDay", [false, true]), ("none", [false, true])] {
        fixture.setting("audio_retention", json!(policy)).await;
        super::retention::sweep(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
        )
        .await
        .unwrap();
        assert_eq!([old.exists(), new.exists()], kept, "{policy}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn transcription_keeps_the_main_language_with_additional_ones() {
    let fixture = Fixture::new().await;
    fixture.setting("ai_language", json!("ko")).await;
    fixture
        .setting("spoken_languages", json!("[\"en\",\"ko-KR\"]"))
        .await;
    let preferences = super::config::preferences(&fixture.runtime).await.unwrap();
    let languages = preferences.languages().unwrap();
    assert_eq!(
        languages
            .iter()
            .map(|l| l.iso639_code())
            .collect::<Vec<_>>(),
        ["ko", "en"]
    );
    fixture.close().await;
}

#[tokio::test]
async fn transcribe_now_without_a_provider_choice_does_not_upload_to_pro_cloud() {
    let fixture = Fixture::new().await;
    let services = fixture.providers("http://cloud.invalid");
    let request = crate::dictation::transcribe::Request {
        preferences: super::config::preferences(&fixture.runtime).await.unwrap(),
    };
    let error = crate::dictation::transcribe::target(&services, &request)
        .await
        .map(|target| target.provider)
        .unwrap_err();
    assert_eq!(
        super::config::Setup::of(&error),
        Some(super::config::Setup::Provider)
    );
    fixture.close().await;
}

#[tokio::test]
async fn transcribe_now_without_a_provider_choice_uses_an_installed_engine_for_its_languages() {
    let fixture = Fixture::new().await;
    let mut services = fixture.providers("http://cloud.invalid");
    services.local = Arc::new(|_| Box::pin(async { Ok("soniqo://local".into()) }));
    services.on_device = Arc::new(|| {
        Box::pin(async {
            super::config::OnDeviceStatus {
                installed_stt_models: ["soniqo-parakeet-batch".to_owned()].into(),
                ..Default::default()
            }
        })
    });
    let target = async |language: &str| {
        fixture.setting("ai_language", json!(language)).await;
        let request = crate::dictation::transcribe::Request {
            preferences: super::config::preferences(&fixture.runtime).await.unwrap(),
        };
        crate::dictation::transcribe::target(&services, &request)
            .await
            .map(|target| target.provider)
    };

    assert!(matches!(
        target("en").await,
        Ok(anlg_listener2_core::BatchProvider::Soniqo)
    ));
    assert_eq!(
        super::config::Setup::of(&target("ja").await.unwrap_err()),
        Some(super::config::Setup::Provider),
        "Parakeet can't transcribe Japanese, and Pro cloud was never chosen"
    );
    fixture.close().await;
}

#[tokio::test]
async fn transcription_falling_back_from_zoom_sends_the_app_languages() {
    let fixture = Fixture::new().await;
    fixture.setting("ai_language", json!("ko")).await;
    fixture
        .setting("spoken_languages", json!("[\"en\",\"ko-KR\"]"))
        .await;
    fixture
        .setting("current_stt_provider", json!("zoom_scribe"))
        .await;
    fixture
        .setting("current_stt_model", json!("zoom-scribe-multilingual"))
        .await;
    let mut services = fixture.providers("http://cloud.invalid");
    services.secret = Arc::new(|_, _| Box::pin(async { Ok(None) }));
    services.cloud = Arc::new(|| Box::pin(async { panic!("unexpected cloud fallback") }));
    let request = crate::dictation::transcribe::Request {
        preferences: super::config::preferences(&fixture.runtime).await.unwrap(),
    };
    let error = crate::dictation::transcribe::target(&services, &request)
        .await
        .unwrap_err();
    assert_eq!(
        super::config::Setup::of(&error),
        Some(super::config::Setup::ApiKey)
    );
    services.local = Arc::new(|_| Box::pin(async { Ok("http://127.0.0.1:8888".into()) }));
    services.on_device = Arc::new(|| {
        Box::pin(async {
            super::config::OnDeviceStatus {
                installed_stt_models: ["whisper-small".to_owned()].into(),
                ..Default::default()
            }
        })
    });
    let target = crate::dictation::transcribe::target(&services, &request)
        .await
        .unwrap();
    assert!(matches!(
        target.provider,
        anlg_listener2_core::BatchProvider::WhisperLocal
    ));
    assert_eq!(
        target
            .languages(&request)
            .iter()
            .map(|l| l.iso639_code())
            .collect::<Vec<_>>(),
        ["ko", "en"]
    );
    fixture.close().await;
}

#[tokio::test]
async fn dictation_keeps_an_undownloaded_on_device_model_off_pro_cloud() {
    use super::config::Setup;

    let fixture = Fixture::new().await;
    fixture
        .setting("current_stt_provider", json!("anarlog"))
        .await;
    fixture
        .setting("current_stt_model", json!("local-file"))
        .await;
    fixture
        .setting("local_stt_model_path", json!("/models/ggml-base.bin"))
        .await;
    let mut services = fixture.providers("http://cloud.invalid");
    services.local = Arc::new(|_| {
        Box::pin(async {
            Err(crate::product::local::failure(
                crate::product::local::models::MODEL_NOT_DOWNLOADED,
            ))
        })
    });
    let request = crate::dictation::transcribe::Request {
        preferences: super::config::preferences(&fixture.runtime).await.unwrap(),
    };
    let error = crate::dictation::transcribe::target(&services, &request)
        .await
        .map(|target| target.provider)
        .unwrap_err();
    assert_eq!(Setup::of(&error), Some(Setup::Model));
    fixture.close().await;
}

#[tokio::test]
async fn apple_speech_readiness_targets_the_meeting_language_not_the_primary_locale() {
    let fixture = Fixture::new().await;
    fixture.setting("ai_language", json!("en")).await;
    let preferences = super::config::preferences(&fixture.runtime).await.unwrap();
    let german_primary = ["de-DE".to_owned(), "en-US".to_owned()];
    assert_eq!(
        crate::product::local::models::apple_speech_locale(
            &german_primary,
            &preferences.languages().unwrap(),
        )
        .unwrap(),
        "en-US"
    );
    let korean: anlg_language::Language = "ko".parse().unwrap();
    assert!(matches!(
        crate::product::local::models::apple_speech_locale(&german_primary, &[korean]),
        Err(anlg_transcribe_speechanalyzer::Error::NoSupportedSystemLanguage)
    ));
    fixture.close().await;
}

#[test]
fn an_apple_speech_fallback_must_have_every_language_it_transcribes_in_batch() {
    let languages = |codes: &[&str]| -> Vec<anlg_language::Language> {
        codes.iter().map(|code| code.parse().unwrap()).collect()
    };
    let ready = |preferred: &[&str], codes: &[&str], batch: bool| {
        let preferred: Vec<String> = preferred.iter().map(|&locale| locale.to_owned()).collect();
        super::config::apple_speech_ready(&preferred, &languages(codes), batch, |locale| {
            locale == "en-US"
        })
    };

    assert!(ready(&["en-US"], &["en"], true));
    assert!(!ready(&["en-US"], &["en", "hi"], true));
    assert!(!ready(&["en-US", "hi-IN"], &["en", "hi"], true));
    assert!(
        ready(&["en-US"], &["en", "hi"], false),
        "a live meeting still runs its first language"
    );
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

#[derive(Clone, Copy, Debug)]
enum SpeechReply {
    Cut,
    Silent,
    Dropped,
    Busy,
    Refused,
    Empty,
    Words,
}

async fn scripted_speech_server(
    replies: &'static [SpeechReply],
) -> (NetworkFixture, Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let uploads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let received = uploads.clone();
    let task = tokio::spawn(async move {
        let mut silent = Vec::new();
        for reply in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            loop {
                let count = stream.read_buf(&mut data).await.unwrap();
                assert!(count > 0);
                let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let header = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                let body = &data[end + 4..];
                let complete = match header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                {
                    Some(length) => body.len() == length.parse::<usize>().unwrap(),
                    None => body.ends_with(b"0\r\n\r\n"),
                };
                if complete {
                    received.lock().unwrap().push(body.to_vec());
                    break;
                }
            }
            let words = |words: &[&str]| {
                let words: Vec<_> = words
                    .iter()
                    .enumerate()
                    .map(|(index, word)| json!({"word": word, "start": index, "end": index + 1, "confidence": 1.0}))
                    .collect();
                json!({"metadata": {}, "results": {"channels": [{"alternatives": [{"transcript": "", "confidence": 1.0, "words": words}]}]}})
            };
            let progress = "event: progress\ndata: {\"type\":\"transcript.text.delta\",\"delta\":\"half\",\"percentage\":0.6}\n\n";
            let (status, body) = match reply {
                SpeechReply::Cut | SpeechReply::Silent => ("200 OK", progress.to_owned()),
                SpeechReply::Dropped => continue,
                SpeechReply::Busy => ("429 Too Many Requests", "batch_busy".to_owned()),
                SpeechReply::Refused => ("400 Bad Request", "timeout".to_owned()),
                SpeechReply::Empty => {
                    ("200 OK", format!("event: result\ndata: {}\n\n", words(&[])))
                }
                SpeechReply::Words => (
                    "200 OK",
                    format!("event: result\ndata: {}\n\n", words(&["whole", "call"])),
                ),
            };
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            if matches!(reply, SpeechReply::Silent) {
                silent.push(stream);
            }
        }
        std::future::pending::<()>().await
    });
    (NetworkFixture { url, task }, uploads)
}

async fn speech_fixture(provider: &str, model: &str, url: &str) -> (Fixture, PathBuf) {
    let fixture = Fixture::new().await;
    fixture
        .setting("current_stt_provider", json!(provider))
        .await;
    fixture.setting("current_stt_model", json!(model)).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting(
            &format!("ai_provider:stt:{provider}"),
            json!({"base_url": url}),
        )
        .await;
    let audio = fixture.directory.join("call.wav");
    silent_chunk(&audio);
    (fixture, audio)
}

#[tokio::test]
async fn only_an_interrupted_on_device_transcription_starts_over_by_itself() {
    use SpeechReply::{Busy, Cut, Dropped, Empty, Refused, Silent, Words};

    const LOCAL: (&str, &str) = ("local_file", "whisper-small");
    const STOPPED: &str = "Progressive batch stream stopped without reporting completion.";
    const TIMED_OUT: &str = "Timed out waiting for progressive batch stream response.";
    const NO_SPEECH: &str = "No speech was detected in the audio.";
    const CONNECTION: &str =
        "Connection timed out. Please check your internet connection and try again.";
    const RATE_LIMIT: &str = "Rate limit exceeded. Wait a few minutes or check your provider plan's quota, then try again.";

    let rows: [(_, &'static [SpeechReply], usize, Option<&str>); 15] = [
        (LOCAL, &[Cut, Words], 2, None),
        (LOCAL, &[Silent, Busy, Cut, Words], 4, None),
        (LOCAL, &[Cut, Cut, Cut, Cut, Words], 4, Some(STOPPED)),
        (
            LOCAL,
            &[Silent, Silent, Silent, Silent, Words],
            4,
            Some(TIMED_OUT),
        ),
        (
            LOCAL,
            &[Silent, Busy, Busy, Busy, Words],
            4,
            Some(TIMED_OUT),
        ),
        (LOCAL, &[Silent, Dropped, Busy, Words], 4, None),
        (
            LOCAL,
            &[Silent, Dropped, Dropped, Dropped, Words],
            4,
            Some(TIMED_OUT),
        ),
        (LOCAL, &[Cut, Refused, Words], 2, Some(CONNECTION)),
        (LOCAL, &[Cut, Empty, Words], 2, Some(NO_SPEECH)),
        (LOCAL, &[Refused, Words], 1, Some(CONNECTION)),
        (LOCAL, &[Busy, Words], 1, Some(RATE_LIMIT)),
        (
            ("openai", "gpt-transcribe"),
            &[Cut, Words],
            1,
            Some(STOPPED),
        ),
        (
            ("openai", "gpt-transcribe"),
            &[Silent, Words],
            1,
            Some(TIMED_OUT),
        ),
        (
            ("whispercpp", "whisper-small"),
            &[Cut, Words],
            1,
            Some(STOPPED),
        ),
        (("custom", "local-file"), &[Cut, Words], 1, Some(STOPPED)),
    ];
    for ((provider, model), replies, requests, failure) in rows {
        if (provider == "local_file" || model == "local-file")
            && crate::product::local::whisper::unavailable().is_some()
        {
            continue;
        }
        let (server, uploads) = scripted_speech_server(replies).await;
        let (fixture, audio) = speech_fixture(provider, model, &server.url).await;
        tokio::time::pause();
        let result = super::upload::transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            audio,
            super::upload::provider_transcriber(fixture.providers(&server.url), true),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await;
        tokio::time::resume();
        let case = format!("{provider} {replies:?}");
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            failure,
            "{case}"
        );
        let uploads = uploads.lock().unwrap().clone();
        assert_eq!(uploads.len(), requests, "{case}");
        if provider == "local_file" {
            assert!(uploads.iter().all(|upload| upload == &uploads[0]), "{case}");
        }
        let saved = fixture
            .sql(
                "SELECT json_array_length(words_json) AS words FROM transcripts WHERE session_id = ? AND deleted_at IS NULL AND json_array_length(words_json) > 0",
                vec![json!(fixture.session)],
            )
            .await;
        let expected = if failure.is_none() {
            vec![json!({"words": 2})]
        } else {
            vec![]
        };
        assert_eq!(saved, expected, "{case}");
        fixture.close().await;
    }
}

#[tokio::test]
async fn an_interrupted_transcription_that_is_stopped_or_quit_does_not_start_over() {
    if crate::product::local::whisper::unavailable().is_some() {
        return;
    }
    for quit in [false, true] {
        let (server, uploads) =
            scripted_speech_server(&[SpeechReply::Cut, SpeechReply::Words]).await;
        let (fixture, audio) = speech_fixture("local_file", "whisper-small", &server.url).await;
        let cancellation = CancellationToken::new();
        let waiting = Arc::new(tokio::sync::Notify::new());
        let notify = waiting.clone();
        let transcription =
            super::upload::provider_transcriber(fixture.providers(&server.url), true)(
                fixture.session.clone(),
                audio,
                Arc::new(move |percentage| {
                    if percentage == 0. {
                        notify.notify_one();
                    }
                }),
                Arc::new(|_| {}),
                cancellation.clone(),
            );
        let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(transcription, async {
                waiting.notified().await;
                if quit {
                    fixture.runtime.shutdown().await.unwrap();
                } else {
                    cancellation.cancel();
                }
            })
        })
        .await
        .expect("the wait must end at once");
        assert_eq!(
            matches!(result, Err(ServiceError::Cancelled)),
            !quit,
            "{:?}",
            result.err()
        );
        assert_eq!(uploads.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn dont_save_startup_recovery_transcribes_every_chunk_page_before_deleting_audio() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    std::fs::write(directory.join(".delete-audio-on-stop"), b"").unwrap();
    for index in 0..130 {
        let start = index * 1_000;
        silent_chunk(&chunks.join(format!("1000-{start}-{}-{start}.mp3", start + 1_000)));
    }
    let marker = json!({"version":1, "sessionId":fixture.session, "transcriptId":fixture.transcript, "retainAudio":false, "startedAt":1000});
    fixture
        .setting(
            &format!("capture_lifecycle_pending:{}", fixture.session.0),
            marker,
        )
        .await;
    let markers = async || {
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![],
            )
            .await
            .len()
    };
    let offline: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Provider is offline.")) }));
    for (resolver, recovered) in [
        (offline, false),
        (fixture.providers(&server.url).recovery_resolver(), true),
    ] {
        let reports = super::recovery::recover_startup(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
            resolver,
        )
        .await
        .unwrap();
        assert_eq!(
            reports[0].result.is_ok(),
            recovered,
            "{:?}",
            reports[0].result
        );
        assert_eq!(chunks.exists(), !recovered);
        assert_eq!(directory.join(".delete-audio-on-stop").exists(), !recovered);
        assert_eq!(markers().await, usize::from(!recovered));
    }
    assert!(
        fixture
            .store
            .snapshot(fixture.transcript.clone())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .words
            .iter()
            .any(|word| word.start_ms >= 129_000)
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_recovery_transcription_that_never_answers_gives_up_and_keeps_the_chunk() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let chunk_path = chunks.join("1000-0-1000-0.mp3");
    silent_chunk(&chunk_path);
    let chunk = super::recovery::Recovery::chunks_after(directory.clone(), None)
        .await
        .unwrap()
        .remove(0);
    let stuck: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(futures::future::pending()));
    let recovery = super::recovery::Recovery::with_timeout(std::time::Duration::from_millis(200));

    let error = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        recovery.repair(
            &fixture.store,
            fixture.session.clone(),
            fixture.transcript.clone(),
            chunk,
            Vec::new(),
            &stuck,
        ),
    )
    .await
    .expect("a stuck transcription gives up on its own")
    .unwrap_err();

    assert_eq!(
        error.kind,
        Some(anlg_listener2_core::BatchFailureKind::Timeout)
    );
    assert!(
        error
            .error
            .to_string()
            .contains(super::recovery::REPAIR_TIMED_OUT)
    );
    assert!(chunk_path.exists());
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_removes_audio_a_killed_recovery_derived_and_keeps_its_chunks() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let chunk = chunks.join("1000-0-1000-0.mp3");
    silent_chunk(&chunk);
    let derived = [
        chunks.join("anarlog_channel_a1b2c3.wav"),
        chunks.join("anarlog_channel_d4e5f6.wav"),
    ];
    for file in &derived {
        std::fs::write(file, b"resampled channel").unwrap();
    }
    std::fs::create_dir(chunks.join(".tmpA1b2C3")).unwrap();
    std::fs::write(chunks.join(".tmpA1b2C3/segment-0.mp3"), b"upload").unwrap();
    fixture
        .setting(
            &format!("capture_lifecycle_pending:{}", fixture.session.0),
            json!({"version":1, "sessionId":fixture.session, "transcriptId":fixture.transcript, "retainAudio":true, "startedAt":1000}),
        )
        .await;
    let offline: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Provider is offline.")) }));

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        offline,
    )
    .await
    .unwrap();

    assert!(reports[0].result.is_err());
    assert!(chunk.exists());
    assert!(derived.iter().all(|file| !file.exists()));
    assert!(!chunks.join(".tmpA1b2C3").exists());
    fixture.close().await;
}

#[tokio::test]
async fn a_capture_shipping_finished_is_settled_without_transcribing_again() {
    let write_audio = |path: &std::path::Path, seconds: usize, sample: i16| {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..16_000 * 2 * seconds {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
    };
    for (case, chunk_name, offset, settled) in [
        ("covered", "1000-0-1000-0.mp3", 0, true),
        ("covered append", "1000-0-1000-0.mp3", 500, true),
        ("past the archive", "1000-0-5000-0.mp3", 0, false),
        (
            "appended past the archive",
            "1000-0-1000-0.mp3",
            1500,
            false,
        ),
        ("unfinished part", "1000-0-1000-0.mp3", 0, false),
        ("unrelated WAV", "1000-0-1000-0.mp3", 0, false),
        ("restored other audio", "1000-0-1000-0.mp3", 0, false),
        ("unknown append offset", "1000-0-1000-0.mp3", 0, false),
        ("later attempt", "70000-0-1000-0.mp3", 0, false),
        ("missing its first chunk", "1000-1500-2500-0.mp3", 0, false),
    ] {
        let fixture = Fixture::new().await;
        let directory =
            super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
        let chunks = directory.join("audio-recovery");
        std::fs::create_dir_all(&chunks).unwrap();
        let chunk = chunks.join(chunk_name);
        write_audio(&chunk, 1, 1024);
        if case == "unfinished part" {
            std::fs::write(chunks.join("1000-1000-1000.part"), b"unreadable").unwrap();
        }
        let archive = directory.join(if case == "unrelated WAV" {
            "audio.wav"
        } else {
            "audio.mp3"
        });
        write_audio(
            &archive,
            2,
            if case == "restored other audio" {
                0
            } else {
                1024
            },
        );
        let append = offset > 0 || case == "unknown append offset";
        let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
        fixture
            .setting(
                &key,
                json!({
                    "version": 1,
                    "sessionId": fixture.session,
                    "transcriptId": fixture.transcript,
                    "retainAudio": true,
                    "startedAt": 1000,
                    "createdAt": "2026-12-01T00:00:00Z",
                    "audioOffsetMs": offset,
                    "preserveExistingTranscript": append,
                    "preserveExistingAudio": append,
                    "ownerUserId": "",
                    "memo": "",
                    "chunkedAudio": true,
                    "phase": "finalizing",
                    "summaryMode": "if_empty",
                }),
            )
            .await;
        let transcribed = Arc::new(AtomicBool::new(false));
        let resolver: super::recovery::RecoveryResolver = Arc::new({
            let transcribed = transcribed.clone();
            move |_, _| {
                transcribed.store(true, Ordering::SeqCst);
                Box::pin(async { Err(super::model::failure("Provider is offline.")) })
            }
        });

        let reports = super::recovery::recover_startup(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
            resolver,
        )
        .await
        .unwrap();

        assert!(!transcribed.load(Ordering::SeqCst), "{case}");
        assert_eq!(reports.len(), 1, "{case}");
        assert_eq!(reports[0].result.is_ok(), settled, "{case}");
        assert_eq!(chunk.exists(), !settled, "{case}");
        assert!(archive.exists(), "{case}");
        assert_eq!(
            fixture
                .sql(
                    "SELECT id FROM session_attachments WHERE session_id = ?",
                    vec![json!(fixture.session)],
                )
                .await
                .is_empty(),
            !settled,
            "{case}"
        );
        assert_eq!(
            fixture
                .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)])
                .await
                .is_empty(),
            settled,
            "{case}"
        );
        let ended = fixture
            .sql(
                "SELECT ended_at_ms FROM transcripts WHERE id = ?",
                vec![json!(fixture.transcript)],
            )
            .await;
        assert_eq!(
            ended[0]["ended_at_ms"].as_i64().is_some(),
            settled,
            "{case}"
        );
        fixture.close().await;
    }
}

async fn status_provider(status: u16) -> (NetworkFixture, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = requests.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counted = counted.clone();
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buffer = [0; 8192];
                let headers = loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    data.extend_from_slice(&buffer[..count]);
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let length = String::from_utf8_lossy(&data[..headers])
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while data.len() < headers + length {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    data.extend_from_slice(&buffer[..count]);
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    (NetworkFixture { url, task }, requests)
}

#[tokio::test]
async fn non_retryable_repair_failure_is_not_retried_on_next_launch() {
    for (status, retryable) in [(401, false), (503, true)] {
        let fixture = Fixture::new().await;
        let (server, requests) = status_provider(status).await;
        fixture
            .setting("current_stt_provider", json!("deepgram"))
            .await;
        fixture.setting("current_stt_model", json!("nova-3")).await;
        fixture.setting("spoken_languages", json!("[\"en\"]")).await;
        fixture
            .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
            .await;
        let directory =
            super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
        let chunks = directory.join("audio-recovery");
        std::fs::create_dir_all(&chunks).unwrap();
        let archive = directory.join("audio.wav");
        let chunk = chunks.join("1000-0-1000-0.mp3");
        silent_chunk(&archive);
        silent_chunk(&chunk);
        let marker_key = format!("capture_lifecycle_pending:{}", fixture.session.0);
        fixture
            .setting(
                &marker_key,
                json!({
                    "version": 1, "sessionId": fixture.session, "transcriptId": fixture.transcript,
                    "retainAudio": true, "startedAt": 1000, "exactChunkStamp": true,
                }),
            )
            .await;
        let launch = async || {
            let reports = super::recovery::recover_startup(
                &fixture.runtime,
                fixture.directory.clone(),
                Activities::default(),
                fixture.providers(&server.url).recovery_resolver(),
            )
            .await
            .unwrap();
            for report in reports.iter().filter(|report| !report.retries_next_launch) {
                super::recovery::acknowledge_notice(
                    &fixture.runtime,
                    &Activities::default(),
                    report.session.clone(),
                    report.transcript.clone(),
                )
                .await
                .unwrap();
            }
            reports
                .iter()
                .filter(|report| report.result.is_err())
                .map(|report| report.retries_next_launch)
                .collect::<Vec<_>>()
        };

        if !retryable {
            let undelivered = super::recovery::recover_session(
                &fixture.runtime,
                fixture.directory.clone(),
                Activities::default()
                    .acquire(fixture.session.clone())
                    .unwrap(),
                fixture.providers(&server.url).recovery_resolver(),
                CancellationToken::new(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(undelivered.result.is_err());
            assert!(!undelivered.retries_next_launch);
            drop(undelivered);
            fixture
                .sql(
                    "UPDATE sessions SET locked = 1 WHERE id = ?",
                    vec![json!(fixture.session)],
                )
                .await;
            assert!(launch().await.is_empty());
            super::access::open(&fixture.session.0);
        }

        let toasts = [launch().await, launch().await];

        assert_eq!(
            (requests.load(Ordering::SeqCst), toasts),
            if retryable {
                (2, [vec![true], vec![true]])
            } else {
                (1, [vec![false], vec![]])
            },
            "HTTP {status}"
        );
        assert!(archive.exists() && chunk.exists());
        assert_eq!(
            fixture
                .sql(
                    "SELECT id FROM app_settings WHERE id = ?",
                    vec![json!(marker_key)]
                )
                .await
                .len(),
            1
        );
        if !retryable {
            fixture
                .sql(
                    "UPDATE app_settings SET value_json = json_set(value_json, '$.repairFailure.appVersion', '0.0.0') WHERE id = ?",
                    vec![json!(marker_key)],
                )
                .await;
            assert_eq!(launch().await, [false]);
            assert_eq!(requests.load(Ordering::SeqCst), 2);
            super::access::close(&fixture.session.0);
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn recovery_transcribes_a_configured_attempt_after_an_audio_only_one() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url":server.url}))
        .await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    silent_chunk(&directory.join("audio.wav"));
    silent_chunk(&chunks.join("500-0-100-0.mp3"));
    silent_chunk(&chunks.join("1000-0-1000-0.mp3"));
    let marker = json!({
        "version": 1, "sessionId": fixture.session, "transcriptId": fixture.transcript,
        "retainAudio": true, "startedAt": 1000, "exactChunkStamp": true,
        "untranscribedAudio": true,
        "inheritedCaptures": [{
            "transcriptId": "audio-only-earlier", "startedAt": 500, "retainAudio": true,
            "exactChunkStamp": true, "audioOnly": true, "audioOffsetMs": 0,
        }],
    });
    fixture
        .setting(
            &format!("capture_lifecycle_pending:{}", fixture.session.0),
            marker,
        )
        .await;
    let transcribed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recovery = fixture.providers(&server.url).recovery_resolver();
    let seen = transcribed.clone();
    let resolver: super::recovery::RecoveryResolver = Arc::new(move |session, path| {
        seen.lock().unwrap().push(path.clone());
        recovery(session, path)
    });

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap();

    assert!(reports[0].result.is_ok(), "{:?}", reports[0].result);
    let transcribed = transcribed.lock().unwrap().clone();
    assert!(!transcribed.is_empty());
    assert!(
        transcribed.iter().all(|path| path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("1000-")),
        "{transcribed:?}"
    );
    assert!(
        !fixture
            .store
            .snapshot(fixture.transcript.clone())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .words
            .is_empty()
    );
    let rows = fixture
        .sql(
            "SELECT json_extract(metadata_json, '$.transcript_status') AS status,
                    json_extract(metadata_json, '$.untranscribed_audio') AS untranscribed
             FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(rows[0]["status"], "processing");
    assert_eq!(rows[0]["untranscribed"], 1);
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_accepts_shipping_float_started_at_markers() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;
    let started_ms: i64 = 1_764_149_234_123;
    fixture
        .sql(
            "UPDATE transcripts SET started_at_ms = ? WHERE id = ?",
            vec![json!(started_ms), json!(fixture.transcript)],
        )
        .await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    let marker = serde_json::json!({
        "version": 1.0,
        "sessionId": fixture.session,
        "transcriptId": fixture.transcript,
        "retainAudio": true,
        "startedAt": 1_764_149_234_123.0_f64,
        "inheritedCaptures": [
            {"transcriptId": "inherited-prev", "startedAt": 1_764_149_200_000.0_f64}
        ]
    });
    fixture
        .setting(
            &format!("capture_lifecycle_pending:{}", fixture.session.0),
            marker,
        )
        .await;

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();

    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![],
            )
            .await
            .is_empty()
    );
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        loaded
            .transcripts
            .iter()
            .any(|t| t.words.iter().any(|w| w.text.trim() == "résumé"))
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_skips_malformed_marker_without_blocking_valid_captures() {
    let fixture = Fixture::new().await;
    let malformed_key = "capture_lifecycle_pending:0000-malformed-session";
    fixture
        .setting(
            malformed_key,
            json!({
                "version": 1,
                "sessionId": "0000-malformed-session",
                "transcriptId": "bad-transcript",
                "startedAt": "not-a-timestamp",
            }),
        )
        .await;
    let malformed_audio_only_key = "capture_lifecycle_pending:0001-malformed-audio-only";
    fixture
        .setting(
            malformed_audio_only_key,
            json!({
                "version": 1,
                "sessionId": "0001-malformed-audio-only",
                "transcriptId": "audio-only-transcript",
                "retainAudio": true,
                "startedAt": 1000,
                "audioOnly": "yes",
            }),
        )
        .await;
    fixture
        .setting(
            &format!("capture_lifecycle_pending:{}", fixture.session.0),
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 1000,
            }),
        )
        .await;
    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Unused offline resolver")) }));

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();

    let remaining = fixture
        .sql(
            "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*' ORDER BY id",
            vec![],
        )
        .await;
    assert_eq!(
        remaining,
        vec![
            json!({"id": malformed_key}),
            json!({"id": malformed_audio_only_key})
        ]
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_creates_missing_legacy_transcript_for_speech_chunk_and_rejects_tombstoned()
 {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    std::fs::write(directory.join(".delete-audio-on-stop"), b"").unwrap();

    let missing_transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let started_ms: i64 = 1_764_149_234_123;
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1.0,
                "sessionId": fixture.session,
                "transcriptId": missing_transcript,
                "retainAudio": false,
                "startedAt": started_ms as f64,
                "createdAt": "2026-11-26T00:00:00.000Z",
                "provider": "deepgram",
                "model": "nova-3",
                "memo": "Recovered memo",
            }),
        )
        .await;

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();

    let created = fixture
        .sql(
            "SELECT ended_at_ms, provider, model, memo, created_at FROM transcripts WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
            vec![json!(missing_transcript), json!(fixture.session)],
        )
        .await;
    assert_eq!(created.len(), 1);
    assert!(created[0]["ended_at_ms"].as_i64().is_some());
    assert_eq!(created[0]["provider"], json!("deepgram"));
    assert_eq!(created[0]["model"], json!("nova-3"));
    assert_eq!(created[0]["memo"], json!("Recovered memo"));
    assert_eq!(created[0]["created_at"], json!("2026-11-26T00:00:00.000Z"));
    let loaded = fixture
        .store
        .load(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        loaded.transcripts.iter().any(
            |t| t.id == missing_transcript && t.words.iter().any(|w| w.text.trim() == "résumé")
        )
    );
    assert!(!chunks.exists());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .is_empty()
    );

    let deleted_transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, deleted_at) VALUES (?, ?, ?, '2026-11-26T01:00:00.000Z')",
            vec![json!(deleted_transcript), json!(fixture.session), json!(started_ms)],
        )
        .await;
    std::fs::create_dir_all(&chunks).unwrap();
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": deleted_transcript,
                "retainAudio": false,
                "startedAt": started_ms,
            }),
        )
        .await;
    let tombstoned_reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert!(
        tombstoned_reports.is_empty(),
        "deleted primary transcript must be cleaned up silently without an error report"
    );
    assert!(!chunks.exists());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .is_empty()
    );
    let tombstoned_row = fixture
        .sql(
            "SELECT deleted_at, words_json FROM transcripts WHERE id = ?",
            vec![json!(deleted_transcript)],
        )
        .await;
    assert_eq!(tombstoned_row.len(), 1);
    assert!(!tombstoned_row[0]["deleted_at"].is_null());

    let absent_transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    std::fs::create_dir_all(&chunks).unwrap();
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": absent_transcript,
                "retainAudio": false,
                "startedAt": started_ms,
            }),
        )
        .await;
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        absent_transcript,
        false,
        Activities::default(),
    )
    .await
    .unwrap();
    assert!(!chunks.exists());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_silently_cleans_up_orphaned_marker_and_chunks_for_deleted_session() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let started_ms: i64 = 1_764_149_234_123;
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));

    fixture
        .sql(
            "UPDATE sessions SET deleted_at = '2026-11-26T01:00:00.000Z' WHERE id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    let soft_deleted_key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &soft_deleted_key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": started_ms,
            }),
        )
        .await;

    let missing_session = SessionId(uuid::Uuid::new_v4().to_string().into());
    let missing_key = format!("capture_lifecycle_pending:{}", missing_session.0);
    fixture
        .setting(
            &missing_key,
            json!({
                "version": 1,
                "sessionId": missing_session,
                "transcriptId": uuid::Uuid::new_v4().to_string(),
                "retainAudio": false,
                "startedAt": started_ms,
            }),
        )
        .await;

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("unused")) }));
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap();
    assert!(
        reports.is_empty(),
        "deleted or missing sessions must not emit startup recovery errors"
    );
    assert!(!chunks.exists());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_defers_locked_session_without_conflict_error_or_discard() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let started_ms: i64 = 1_764_149_234_123;
    let chunk_path = chunks.join(format!("{started_ms}-0-1000-0.mp3"));
    silent_chunk(&chunk_path);
    let archive_path = directory.join("audio.mp3");
    silent_chunk(&archive_path);
    fixture
        .sql(
            "UPDATE transcripts SET started_at_ms = ? WHERE id = ?",
            vec![json!(started_ms), json!(fixture.transcript)],
        )
        .await;
    fixture
        .sql(
            "UPDATE sessions SET locked = 1 WHERE id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": started_ms,
            }),
        )
        .await;

    let locked_reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert!(
        locked_reports.is_empty(),
        "locked sessions must defer quietly without reporting a conflict error"
    );
    assert!(
        chunk_path.exists(),
        "locked session recovery chunks must stay"
    );
    assert!(archive_path.exists(), "locked session audio must stay");
    assert_eq!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id = ?",
                vec![json!(&key)]
            )
            .await
            .len(),
        1,
        "locked session pending marker must be preserved until unlocked"
    );

    super::access::open(&fixture.session.0);
    let unlocked_reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await;
    super::access::close(&fixture.session.0);
    let unlocked_reports = unlocked_reports.unwrap();
    assert_eq!(unlocked_reports.len(), 1);
    unlocked_reports[0].result.as_ref().unwrap();
    assert!(!chunk_path.exists());
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id = ?",
                vec![json!(&key)]
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_routes_inherited_chunks_and_does_not_block_newer_capture() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();

    let inherited_started: i64 = 1_764_149_100_000;
    let primary_started: i64 = 1_764_149_200_000;
    let other_session = fixture
        .runtime
        .create_note("Other note".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    let foreign_inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)",
            vec![
                json!(foreign_inherited),
                json!(other_session),
                json!(inherited_started),
            ],
        )
        .await;
    fixture
        .sql(
            "UPDATE transcripts SET started_at_ms = ? WHERE id = ?",
            vec![json!(primary_started), json!(fixture.transcript)],
        )
        .await;

    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    let primary_chunk = chunks.join(format!("{primary_started}-0-1000-0.mp3"));
    silent_chunk(&inherited_chunk);
    silent_chunk(&primary_chunk);
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1.0,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": primary_started as f64,
                "inheritedCaptures": [
                    {
                        "transcriptId": foreign_inherited,
                        "startedAt": inherited_started as f64,
                    }
                ],
            }),
        )
        .await;

    let partial_reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(partial_reports.len(), 1);
    assert!(partial_reports[0].result.is_err());
    assert!(inherited_chunk.exists());
    assert!(!primary_chunk.exists());
    let primary_snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        primary_snapshot
            .words
            .iter()
            .any(|word| word.text.trim() == "résumé")
    );
    assert_eq!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .len(),
        1
    );

    let valid_inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let second_primary_chunk = chunks.join(format!("{primary_started}-1000-2000-1000.mp3"));
    silent_chunk(&second_primary_chunk);
    fixture
        .setting(
            &key,
            json!({
                "version": 1.0,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": primary_started as f64,
                "inheritedCaptures": [
                    {
                        "transcriptId": valid_inherited,
                        "startedAt": inherited_started as f64,
                        "provider": "deepgram",
                        "model": "nova-3",
                    }
                ],
            }),
        )
        .await;

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    assert!(!inherited_chunk.exists());
    assert!(!second_primary_chunk.exists());
    let inherited_snapshot = fixture
        .store
        .snapshot(valid_inherited)
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        inherited_snapshot
            .words
            .iter()
            .any(|word| word.text.trim() == "résumé")
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![]
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_preserves_uploaded_audio_when_cleaning_orphaned_dont_save_marker() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();
    let started_ms: i64 = 1_764_149_234_123;
    silent_chunk(&chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    std::fs::write(directory.join(".delete-audio-on-stop"), b"").unwrap();
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": started_ms,
            }),
        )
        .await;

    fixture.setting("audio_retention", json!("forever")).await;
    let upload_source = fixture.directory.join("interview-upload.wav");
    silent_chunk(&upload_source);
    let imported_path = super::upload::import_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
        upload_source,
        Arc::new(|_| {}),
    )
    .await
    .unwrap();
    assert!(
        !directory.join(".delete-audio-on-stop").exists(),
        "importing replacement audio must clear a stale zero-retention live-capture marker"
    );
    assert!(
        super::upload::transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            imported_path.clone(),
            super::upload::provider_transcriber(fixture.providers(&server.url), true),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    );
    let uploaded_bytes = std::fs::read(&imported_path).unwrap();

    std::fs::write(directory.join(".delete-audio-on-stop"), b"").unwrap();

    for launch in 1..=2 {
        let reports = super::recovery::recover_startup(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
            fixture.providers(&server.url).recovery_resolver(),
        )
        .await
        .unwrap();
        assert!(
            reports.is_empty(),
            "launch {launch}: orphaned marker should clean up silently"
        );
        assert!(
            imported_path.exists(),
            "launch {launch}: uploaded audio must survive orphaned no-retention marker cleanup"
        );
        assert_eq!(std::fs::read(&imported_path).unwrap(), uploaded_bytes);
        assert!(!chunks.exists());
        assert!(!directory.join(".delete-audio-on-stop").exists());
    }

    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id = ?",
                vec![json!(&key)]
            )
            .await
            .is_empty()
    );
    let attachment = fixture
        .sql(
            "SELECT a.deleted_at, json_extract(a.metadata_json, '$.transcript_status') AS status,
                    l.availability, l.pending_unlink
             FROM session_attachments a
             JOIN attachment_local_state l ON l.attachment_id = a.id
             WHERE a.session_id = ? AND a.source_type = 'session_audio' AND a.source_id = 'primary'",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(attachment.len(), 1);
    assert!(attachment[0]["deleted_at"].is_null());
    assert_eq!(attachment[0]["status"], json!("complete"));
    assert_eq!(attachment[0]["availability"], json!("present"));
    assert_eq!(attachment[0]["pending_unlink"], json!(0));
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_drops_deleted_primary_chunks_and_recovers_live_inherited_transcript() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    fixture.setting("spoken_languages", json!("[\"en\"]")).await;
    fixture
        .setting("ai_provider:stt:deepgram", json!({"base_url": server.url}))
        .await;

    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let chunks = directory.join("audio-recovery");
    std::fs::create_dir_all(&chunks).unwrap();

    let inherited_started: i64 = 1_764_149_100_000;
    let primary_started: i64 = 1_764_149_200_000;
    let live_inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)",
            vec![
                json!(live_inherited),
                json!(fixture.session),
                json!(inherited_started),
            ],
        )
        .await;
    fixture
        .sql(
            "UPDATE transcripts SET started_at_ms = ?, deleted_at = '2026-11-26T01:00:00.000Z' WHERE id = ?",
            vec![json!(primary_started), json!(fixture.transcript)],
        )
        .await;

    let inherited_chunk = chunks.join(format!("{inherited_started}-0-1000-0.mp3"));
    let primary_chunk = chunks.join(format!("{primary_started}-0-1000-0.mp3"));
    let primary_partial = chunks.join(format!("{primary_started}-1000-1000.part"));
    silent_chunk(&inherited_chunk);
    silent_chunk(&primary_chunk);
    std::fs::write(&primary_partial, b"corrupt-deleted-primary-partial").unwrap();

    let replacement_audio = directory.join("audio.mp3");
    std::fs::write(&replacement_audio, b"replacement-recording").unwrap();
    std::fs::write(directory.join(".delete-audio-on-stop"), b"").unwrap();

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": false,
                "startedAt": primary_started,
                "inheritedCaptures": [
                    {
                        "transcriptId": live_inherited,
                        "startedAt": inherited_started,
                    }
                ],
            }),
        )
        .await;

    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        fixture.providers(&server.url).recovery_resolver(),
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();

    assert!(!inherited_chunk.exists());
    assert!(!primary_chunk.exists());
    assert!(!primary_partial.exists());
    assert!(!directory.join(".delete-audio-on-stop").exists());
    assert_eq!(
        std::fs::read(&replacement_audio).unwrap(),
        b"replacement-recording"
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id = ?",
                vec![json!(&key)]
            )
            .await
            .is_empty(),
        "mixed recovery must clear the pending marker after dropping deleted-primary chunks"
    );
    let inherited_snapshot = fixture
        .store
        .snapshot(live_inherited.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(
        inherited_snapshot
            .words
            .iter()
            .any(|word| word.text.trim() == "résumé")
    );
    let inherited_row = fixture
        .sql(
            "SELECT ended_at_ms FROM transcripts WHERE id = ?",
            vec![json!(live_inherited)],
        )
        .await;
    assert!(!inherited_row[0]["ended_at_ms"].is_null());
    let primary_row = fixture
        .sql(
            "SELECT deleted_at FROM transcripts WHERE id = ?",
            vec![json!(fixture.transcript)],
        )
        .await;
    assert!(!primary_row[0]["deleted_at"].is_null());
    fixture.close().await;
}

#[tokio::test]
async fn discard_clears_foreign_transcript_marker_without_touching_owner_or_unknown_audio() {
    let fixture = Fixture::new().await;
    let other_session = fixture
        .runtime
        .create_note("Other Note".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    let other_transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let started_ms: i64 = 1_764_149_234_123;
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, started_at_ms, words_json) VALUES (?, ?, ?, ?)",
            vec![
                json!(other_transcript),
                json!(other_session),
                json!(started_ms),
                json!("[{\"text\":\"note b words\"}]"),
            ],
        )
        .await;

    let note_a_dir =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    let note_a_chunks = note_a_dir.join("audio-recovery");
    std::fs::create_dir_all(&note_a_chunks).unwrap();
    silent_chunk(&note_a_chunks.join(format!("{started_ms}-0-1000-0.mp3")));
    let note_a_audio = note_a_dir.join("audio.mp3");
    std::fs::write(&note_a_audio, b"note-a-primary-audio").unwrap();
    std::fs::write(note_a_dir.join(".delete-audio-on-stop"), b"").unwrap();

    let note_b_dir =
        super::retention::session_directory(&fixture.directory, &other_session).unwrap();
    std::fs::create_dir_all(&note_b_dir).unwrap();
    let note_b_audio = note_b_dir.join("audio.mp3");
    std::fs::write(&note_b_audio, b"note-b-primary-audio").unwrap();

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": other_transcript,
                "retainAudio": false,
                "startedAt": started_ms,
            }),
        )
        .await;

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("unused")) }));
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert!(matches!(reports[0].result, Err(ServiceError::Conflict)));
    assert_eq!(
        std::fs::read(&note_a_audio).unwrap(),
        b"note-a-primary-audio",
        "startup janitor must preserve primary audio when marker transcript belongs to another note"
    );

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        fixture.session.clone(),
        other_transcript.clone(),
        false,
        Activities::default(),
    )
    .await
    .unwrap();

    assert!(
        !note_a_chunks.exists(),
        "discard must remove Note A's recovery directory"
    );
    assert!(
        !note_a_dir.join(".delete-audio-on-stop").exists(),
        "discard must remove Note A's stale delete-on-stop marker"
    );
    assert!(
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id = ?",
                vec![json!(&key)]
            )
            .await
            .is_empty(),
        "discard must clear Note A's mismatched pending marker"
    );
    assert_eq!(
        std::fs::read(&note_a_audio).unwrap(),
        b"note-a-primary-audio",
        "discard must preserve Note A's primary audio when marker ownership is mismatched"
    );
    assert_eq!(
        std::fs::read(&note_b_audio).unwrap(),
        b"note-b-primary-audio",
        "discard must leave Note B's audio untouched"
    );
    let note_b_transcript = fixture
        .sql(
            "SELECT session_id, ended_at_ms, deleted_at, words_json FROM transcripts WHERE id = ?",
            vec![json!(other_transcript)],
        )
        .await;
    assert_eq!(note_b_transcript.len(), 1);
    assert_eq!(note_b_transcript[0]["session_id"], json!(other_session));
    assert!(note_b_transcript[0]["ended_at_ms"].is_null());
    assert!(note_b_transcript[0]["deleted_at"].is_null());
    assert_eq!(
        note_b_transcript[0]["words_json"],
        json!("[{\"text\":\"note b words\"}]")
    );
    fixture.close().await;
}

#[tokio::test]
async fn retained_startup_recovery_keeps_unreadable_partial_audio_until_discarded() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(directory.join("audio-recovery")).unwrap();
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    let marker = json!({"version":1, "sessionId":fixture.session, "transcriptId":fixture.transcript, "retainAudio":true, "startedAt":1000});
    let markers = async || {
        fixture
            .sql(
                "SELECT id FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'",
                vec![],
            )
            .await
            .len()
    };
    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Nothing to transcribe.")) }));
    let recover = async || {
        super::recovery::recover_startup(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
            resolver.clone(),
        )
        .await
        .unwrap()
        .remove(0)
    };
    fixture.setting(&key, marker.clone()).await;
    recover().await.result.unwrap();
    assert_eq!(markers().await, 0);
    let partial = directory.join("audio-recovery").join("1000-0-0.part");
    std::fs::write(&partial, b"not audio").unwrap();
    fixture.setting(&key, marker).await;
    let interrupted = recover().await;
    assert!(interrupted.result.is_err());
    assert_eq!(markers().await, 1);
    assert!(partial.exists());
    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        interrupted.session,
        interrupted.transcript,
        interrupted.retained,
        Activities::default(),
    )
    .await
    .unwrap();
    assert_eq!(markers().await, 0);
    assert!(!partial.exists());
    fixture.close().await;
}

#[tokio::test]
async fn discarding_retained_recovery_clears_processing_status_for_age_based_expiry() {
    let fixture = Fixture::new().await;
    let nested_directory = fixture
        .directory
        .join("sessions")
        .join("Projects")
        .join(fixture.session.0.as_ref());
    std::fs::create_dir_all(nested_directory.join("audio-recovery")).unwrap();
    let retained_audio = nested_directory.join("audio.wav");
    std::fs::write(&retained_audio, b"RIFF-retained-recording").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        nested_directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let partial = nested_directory
        .join("audio-recovery")
        .join("1000-0-0.part");
    std::fs::write(&partial, b"unreadable partial").unwrap();
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 1000
            }),
        )
        .await;

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Nothing to transcribe.")) }));
    let interrupted = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap()
    .remove(0);
    assert!(interrupted.result.is_err());
    assert!(retained_audio.exists());

    super::recovery::discard(
        &fixture.runtime,
        &fixture.directory,
        interrupted.session,
        interrupted.transcript,
        interrupted.retained,
        Activities::default(),
    )
    .await
    .unwrap();

    assert!(retained_audio.exists());
    assert!(!partial.exists());
    let rows = fixture
        .sql(
            "SELECT json_extract(metadata_json, '$.transcript_status') AS status
             FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "discarded");

    let expired = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(expired, vec![fixture.session.clone()]);
    assert!(!retained_audio.exists());
    fixture.close().await;
}

#[tokio::test]
async fn retention_cleanup_skips_writes_for_no_audio_and_already_absent_sessions() {
    let fixture = Fixture::new().await;
    let no_audio = fixture
        .runtime
        .create_note("No audio note".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("audio.wav"), b"RIFF-audio").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    super::upload::mark_session_audio_transcription_complete(
        &fixture.runtime,
        fixture.session.clone(),
    )
    .await
    .unwrap();

    let first = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(first, vec![fixture.session.clone()]);
    assert!(!directory.join("audio.wav").exists());

    let no_audio_rows = fixture
        .sql(
            "SELECT attachment_id FROM attachment_local_state WHERE session_id = ?",
            vec![json!(no_audio)],
        )
        .await;
    assert!(no_audio_rows.is_empty());

    let sentinel = "2020-01-01T00:00:00.000Z";
    fixture
        .sql(
            "UPDATE attachment_local_state SET updated_at = ? WHERE session_id = ?",
            vec![json!(sentinel), json!(fixture.session)],
        )
        .await;
    let second = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert!(second.is_empty());
    let updated_at = fixture
        .sql(
            "SELECT availability, updated_at FROM attachment_local_state WHERE session_id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(updated_at.len(), 1);
    assert_eq!(updated_at[0]["availability"], "absent");
    assert_eq!(updated_at[0]["updated_at"], sentinel);
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_skips_symlinked_audio_without_blocking_transcript_recovery() {
    let fixture = Fixture::new().await;
    let outside = fixture.directory.join("outside-secret.wav");
    std::fs::write(&outside, b"secret-bytes").unwrap();
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::os::unix::fs::symlink(&outside, directory.join("audio.wav")).unwrap();

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 1000
            }),
        )
        .await;

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Nothing to transcribe.")) }));
    let recovered = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap()
    .remove(0);
    assert!(
        recovered.result.is_ok(),
        "transcript recovery must succeed even when recovered audio path is a symlink"
    );
    let markers = fixture
        .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)])
        .await;
    assert!(markers.is_empty());
    let cataloged = fixture
        .sql(
            "SELECT id FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(fixture.session)],
        )
        .await;
    assert!(
        cataloged.is_empty(),
        "symlinked recovered audio must never be cataloged"
    );
    fixture.close().await;
}

#[tokio::test]
async fn startup_recovery_settles_processing_audio_catalog_when_audio_file_is_missing() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    let audio_path = directory.join("audio.wav");
    std::fs::write(&audio_path, b"RIFF-moved-after-stop").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let before = fixture
        .sql(
            "SELECT json_extract(metadata_json, '$.transcript_status') AS status
             FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["status"], "processing");

    std::fs::remove_file(&audio_path).unwrap();

    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 1000
            }),
        )
        .await;

    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("Nothing to transcribe.")) }));
    let recovered = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap()
    .remove(0);
    assert!(recovered.result.is_ok());
    assert!(
        fixture
            .sql("SELECT id FROM app_settings WHERE id = ?", vec![json!(key)])
            .await
            .is_empty()
    );
    let after = fixture
        .sql(
            "SELECT json_extract(metadata_json, '$.transcript_status') AS status
             FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0]["status"], "complete",
        "existing processing audio catalog row must settle to complete when transcript recovery succeeds without the audio file"
    );
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn retention_cleanup_skips_unreadable_recording_and_cleans_remaining_sessions() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(Option<PathBuf>);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
            }
        }
    }

    let fixture = Fixture::new().await;
    let other = fixture
        .runtime
        .create_note("Second expired note".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    let (first, second) = if fixture.session.0 < other.0 {
        (fixture.session.clone(), other)
    } else {
        (other, fixture.session.clone())
    };

    let first_dir = super::retention::session_directory(&fixture.directory, &first).unwrap();
    let second_dir = super::retention::session_directory(&fixture.directory, &second).unwrap();
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();
    let first_audio = first_dir.join("audio.wav");
    let second_audio = second_dir.join("audio.wav");
    std::fs::write(&first_audio, b"RIFF-unreadable-first").unwrap();
    std::fs::write(&second_audio, b"RIFF-cleanable-second").unwrap();

    for (dir, session) in [(&first_dir, &first), (&second_dir, &second)] {
        super::upload::catalog_session_audio(&fixture.runtime, dir.clone(), session.clone())
            .await
            .unwrap();
        super::upload::mark_session_audio_transcription_complete(&fixture.runtime, session.clone())
            .await
            .unwrap();
    }

    std::fs::set_permissions(&first_audio, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut restore_guard = RestorePermissions(Some(first_audio.clone()));
    assert!(
        std::fs::File::open(&first_audio).is_err(),
        "test requires unreadable permissions to block hashing the first candidate"
    );

    let first_sweep = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(first_sweep, vec![second.clone()]);
    assert!(
        !second_audio.exists(),
        "subsequent expired session must still be cleaned up in the same sweep"
    );
    assert!(
        first_audio.exists(),
        "unreadable recording must not be unlinked"
    );
    let first_state = fixture
        .sql(
            "SELECT availability, absent_sha256, pending_unlink
             FROM attachment_local_state
             WHERE session_id = ?",
            vec![json!(first)],
        )
        .await;
    assert_eq!(first_state.len(), 1);
    assert_eq!(first_state[0]["availability"], "present");
    assert_eq!(first_state[0]["absent_sha256"], "");
    assert_eq!(first_state[0]["pending_unlink"], 0);

    std::fs::set_permissions(&first_audio, std::fs::Permissions::from_mode(0o644)).unwrap();
    restore_guard.0 = None;
    let second_sweep = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(second_sweep, vec![first.clone()]);
    assert!(!first_audio.exists());
    fixture.close().await;
}

#[tokio::test]
async fn retention_never_expires_audio_recorded_without_a_transcript_once_discarded() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("audio.wav"), b"RIFF-audio-only").unwrap();
    super::upload::catalog_session_audio_file(
        &fixture.runtime,
        directory.join("audio.wav"),
        fixture.session.clone(),
        true,
    )
    .await
    .unwrap();
    fixture
        .sql(
            "UPDATE session_attachments SET metadata_json = json_set(metadata_json, '$.transcript_status', 'discarded') WHERE session_id = ?",
            vec![json!(fixture.session)],
        )
        .await;

    let expired = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert!(expired.is_empty());
    assert!(directory.join("audio.wav").exists());
    fixture.close().await;
}

#[tokio::test]
async fn retention_cleanup_invalidates_transferring_download_and_records_evicted_version() {
    let fixture = Fixture::new().await;
    let nested_dir = fixture
        .directory
        .join("sessions")
        .join("Team")
        .join(fixture.session.0.as_ref());
    std::fs::create_dir_all(&nested_dir).unwrap();
    std::fs::write(nested_dir.join("audio.wav"), b"RIFF-nested-recording").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        nested_dir.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    super::upload::mark_session_audio_transcription_complete(
        &fixture.runtime,
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let audio_rows = fixture
        .sql(
            "SELECT id, workspace_id, sha256, size_bytes FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(audio_rows.len(), 1);
    let att_id = audio_rows[0]["id"].as_str().unwrap().to_owned();
    let ws_id = audio_rows[0]["workspace_id"].as_str().unwrap().to_owned();
    let sha = audio_rows[0]["sha256"].as_str().unwrap().to_owned();
    let size = audio_rows[0]["size_bytes"].as_i64().unwrap();

    fixture
        .sql(
            "UPDATE session_attachments SET cloud_object_key = 'ws/audio.anb1', storage_kind = 'private_cloud' WHERE id = ?",
            vec![json!(&att_id)],
        )
        .await;
    fixture
        .sql(
            "DELETE FROM attachment_transfer_jobs WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    fixture
        .sql(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
             ) VALUES ('dl-inflight', ?, ?, ?, 'download', ?, ?, 'ws/audio.anb1', 'cache-9', 'transferring', 1)",
            vec![
                json!(&att_id),
                json!(fixture.session),
                json!(&ws_id),
                json!(&sha),
                json!(size),
            ],
        )
        .await;

    let expired = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(expired, vec![fixture.session.clone()]);
    assert!(!nested_dir.join("audio.wav").exists());

    let local_rows = fixture
        .sql(
            "SELECT availability, absent_sha256 FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(local_rows.len(), 1);
    assert_eq!(local_rows[0]["availability"], "absent");
    assert_eq!(local_rows[0]["absent_sha256"], sha);

    let job_rows = fixture
        .sql(
            "SELECT phase, attempt_count, cache_id FROM attachment_transfer_jobs WHERE id = 'dl-inflight'",
            vec![],
        )
        .await;
    assert_eq!(job_rows.len(), 1);
    assert_eq!(job_rows[0]["phase"], "completed");
    assert_eq!(job_rows[0]["attempt_count"], 2);
    assert_eq!(job_rows[0]["cache_id"], "");
    fixture.close().await;
}

#[tokio::test]
async fn failed_unlink_stays_retryable_under_forever_while_blocking_restore_and_preserving_newer_version()
 {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("audio.wav"), b"RIFF-tombstone-retry").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    let audio_rows = fixture
        .sql(
            "SELECT id, workspace_id, sha256, size_bytes FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(fixture.session)],
        )
        .await;
    let att_id = audio_rows[0]["id"].as_str().unwrap().to_owned();
    let ws_id = audio_rows[0]["workspace_id"].as_str().unwrap().to_owned();
    let sha_a = audio_rows[0]["sha256"].as_str().unwrap().to_owned();
    let size_a = audio_rows[0]["size_bytes"].as_i64().unwrap();

    fixture
        .sql(
            "UPDATE session_attachments
             SET cloud_object_key = 'ws/a.anb1', storage_kind = 'private_cloud',
                 deleted_at = '2026-07-18T00:00:00.000Z'
             WHERE id = ?",
            vec![json!(&att_id)],
        )
        .await;
    fixture
        .sql(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
             ) VALUES ('dl-tomb-a', ?, ?, ?, 'download', ?, ?, 'ws/a.anb1', 'cache-a', 'transferring', 1)",
            vec![
                json!(&att_id),
                json!(fixture.session),
                json!(&ws_id),
                json!(&sha_a),
                json!(size_a),
            ],
        )
        .await;

    let err = super::retention::cleanup_with_unlinker(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Forever,
        i64::MAX,
        |_, _| async { Err(super::model::failure("simulated unlink failure")) },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("simulated unlink failure"));
    assert!(directory.join("audio.wav").exists());
    let dl_rows = fixture
        .sql(
            "SELECT phase, attempt_count FROM attachment_transfer_jobs WHERE id = 'dl-tomb-a'",
            vec![],
        )
        .await;
    assert_eq!(dl_rows[0]["phase"], "completed");
    assert_eq!(dl_rows[0]["attempt_count"], 2);
    let local_rows = fixture
        .sql(
            "SELECT availability, absent_sha256, pending_unlink FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(local_rows[0]["availability"], "absent");
    assert_eq!(local_rows[0]["absent_sha256"], sha_a);
    assert_eq!(local_rows[0]["pending_unlink"], 1);

    let retried = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Forever,
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(retried, vec![fixture.session.clone()]);
    assert!(!directory.join("audio.wav").exists());
    let local_after = fixture
        .sql(
            "SELECT availability, absent_sha256, pending_unlink FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(local_after[0]["availability"], "absent");
    assert_eq!(local_after[0]["absent_sha256"], sha_a);
    assert_eq!(local_after[0]["pending_unlink"], 0);

    let sha_b = "b".repeat(64);
    fixture
        .sql(
            "UPDATE session_attachments
             SET sha256 = ?, cloud_object_key = 'ws/b.anb1', deleted_at = NULL,
                 metadata_json = '{\"transcript_status\":\"complete\"}'
             WHERE id = ?",
            vec![json!(&sha_b), json!(&att_id)],
        )
        .await;
    fixture
        .sql(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase
             ) VALUES ('dl-version-b', ?, ?, ?, 'download', ?, ?, 'ws/b.anb1', 'queued')",
            vec![
                json!(&att_id),
                json!(fixture.session),
                json!(&ws_id),
                json!(&sha_b),
                json!(size_a),
            ],
        )
        .await;

    let empty_sweep = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
    )
    .await
    .unwrap();
    assert!(empty_sweep.is_empty());
    let local_b = fixture
        .sql(
            "SELECT absent_sha256 FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(local_b[0]["absent_sha256"], sha_a);
    let dl_b = fixture
        .sql(
            "SELECT phase FROM attachment_transfer_jobs WHERE id = 'dl-version-b'",
            vec![],
        )
        .await;
    assert_eq!(dl_b[0]["phase"], "queued");
    fixture.close().await;
}

#[tokio::test]
async fn retention_preserves_different_format_replacement_restored_before_unlink() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    let old_mp3 = directory.join("audio.mp3");
    let new_wav = directory.join("audio.wav");
    std::fs::write(&old_mp3, b"ID3-old-mp3-recording").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        directory.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    super::upload::mark_session_audio_transcription_complete(
        &fixture.runtime,
        fixture.session.clone(),
    )
    .await
    .unwrap();

    let audio_rows = fixture
        .sql(
            "SELECT id, workspace_id, sha256 FROM session_attachments
             WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(fixture.session)],
        )
        .await;
    let att_id = audio_rows[0]["id"].as_str().unwrap().to_owned();
    let ws_id = audio_rows[0]["workspace_id"].as_str().unwrap().to_owned();
    let sha_a = audio_rows[0]["sha256"].as_str().unwrap().to_owned();

    let wav_bytes = b"RIFF-replacement-wav-recording";
    let sha_b = {
        use sha2::{Digest, Sha256};
        Sha256::digest(wav_bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    fixture
        .sql(
            "UPDATE session_attachments
             SET filename = 'audio.wav', relative_path = 'audio.wav', content_type = 'audio/wav',
                 size_bytes = ?, sha256 = ?, storage_kind = 'private_cloud',
                 cloud_object_key = 'ws/b.anb1', deleted_at = NULL
             WHERE id = ?",
            vec![json!(wav_bytes.len() as i64), json!(&sha_b), json!(&att_id)],
        )
        .await;
    fixture
        .sql(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
             ) VALUES ('dl-version-b', ?, ?, ?, 'download', ?, ?, 'ws/b.anb1', 'cache-b', 'transferring', 1)",
            vec![
                json!(&att_id),
                json!(fixture.session),
                json!(&ws_id),
                json!(&sha_b),
                json!(wav_bytes.len() as i64),
            ],
        )
        .await;

    let runtime_for_hook = fixture.runtime.clone();
    let att_for_hook = att_id.clone();
    let sha_a_expected = sha_a.clone();
    let session_for_hook = fixture.session.clone();
    let cleaned = super::retention::cleanup_with_unlinker(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Days(1),
        i64::MAX,
        move |dir, target| {
            let runtime = runtime_for_hook.clone();
            let att_id = att_for_hook.clone();
            let sha_a_expected = sha_a_expected.clone();
            let session = session_for_hook.clone();
            async move {
                assert_eq!(
                    target,
                    super::retention::UnlinkTarget::Version(Some(sha_a_expected.clone()))
                );
                let super::retention::UnlinkTarget::Version(expected_sha256) = target else {
                    unreachable!();
                };

                let fenced_rows = runtime
                    .submit({
                        let att_id = att_id.clone();
                        move |services| async move {
                            let local: (String, String, i64) = sqlx::query_as(
                                "SELECT availability, absent_sha256, pending_unlink
                                 FROM attachment_local_state WHERE attachment_id = ?",
                            )
                            .bind(&att_id)
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(super::model::failure)?;
                            let dl_phase: String = sqlx::query_scalar(
                                "SELECT phase FROM attachment_transfer_jobs WHERE id = 'dl-version-b'",
                            )
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(super::model::failure)?;
                            Ok((local, dl_phase))
                        }
                    })?
                    .receive()
                    .await?;
                assert_eq!(fenced_rows.0, ("absent".to_owned(), sha_a_expected, 1));
                assert_eq!(fenced_rows.1, "transferring");

                std::fs::write(dir.join("audio.wav"), wav_bytes).map_err(super::model::failure)?;
                runtime
                    .submit(move |services| async move {
                        sqlx::query(
                            "INSERT INTO attachment_local_state (
                               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink, updated_at
                             ) VALUES (?, ?, 'audio.wav', 'present', '', 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                             ON CONFLICT(attachment_id) DO UPDATE SET
                               relative_path = excluded.relative_path,
                               availability = excluded.availability,
                               absent_sha256 = '',
                               pending_unlink = 0,
                               updated_at = excluded.updated_at",
                        )
                        .bind(&att_id)
                        .bind(session.0.as_ref())
                        .execute(services.db.pool())
                        .await
                        .map_err(super::model::failure)?;
                        sqlx::query(
                            "UPDATE attachment_transfer_jobs
                             SET phase = 'completed', cache_id = '', completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                             WHERE id = 'dl-version-b'",
                        )
                        .execute(services.db.pool())
                        .await
                        .map_err(super::model::failure)?;
                        Ok(())
                    })?
                    .receive()
                    .await?;

                tokio::task::spawn_blocking(move || {
                    super::retention::unlink_session_audio_version(&dir, expected_sha256.as_deref())
                        .map(|_| ())
                })
                .await
                .map_err(super::model::failure)?
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(cleaned, vec![fixture.session.clone()]);
    assert!(!old_mp3.exists(), "evicted audio.mp3 must be removed");
    assert_eq!(
        std::fs::read(&new_wav).unwrap(),
        wav_bytes,
        "newly restored audio.wav must remain intact on disk"
    );
    let local_rows = fixture
        .sql(
            "SELECT relative_path, availability, absent_sha256, pending_unlink
             FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(local_rows.len(), 1);
    assert_eq!(local_rows[0]["relative_path"], "audio.wav");
    assert_eq!(local_rows[0]["availability"], "present");
    assert_eq!(local_rows[0]["absent_sha256"], "");
    assert_eq!(local_rows[0]["pending_unlink"], 0);

    let activities = Activities::default();
    fixture
        .sql(
            "UPDATE attachment_local_state
             SET availability = 'absent', absent_sha256 = ?, pending_unlink = 1
             WHERE attachment_id = ?",
            vec![json!(&sha_a), json!(&att_id)],
        )
        .await;
    let restore_guard = activities
        .lock_session_audio(fixture.session.0.as_ref())
        .await;
    let cleanup_task = tokio::spawn({
        let runtime = fixture.runtime.clone();
        let vault = fixture.directory.clone();
        let activities = activities.clone();
        async move {
            super::retention::cleanup(&runtime, vault, activities, Retention::Forever, i64::MAX)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    assert!(
        !cleanup_task.is_finished(),
        "retention must wait while restore publication holds the session audio lock"
    );
    fixture
        .sql(
            "UPDATE attachment_local_state
             SET relative_path = 'audio.wav', availability = 'present', absent_sha256 = '', pending_unlink = 0
             WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    drop(restore_guard);
    let after_restore = cleanup_task.await.unwrap().unwrap();
    assert!(
        after_restore.is_empty(),
        "re-read under the session audio lock must observe the committed restore and skip unlink"
    );
    assert!(new_wav.exists());
    let final_local = fixture
        .sql(
            "SELECT availability, absent_sha256, pending_unlink
             FROM attachment_local_state WHERE attachment_id = ?",
            vec![json!(&att_id)],
        )
        .await;
    assert_eq!(final_local[0]["availability"], "present");
    assert_eq!(final_local[0]["absent_sha256"], "");
    assert_eq!(final_local[0]["pending_unlink"], 0);
    fixture.close().await;
}

#[tokio::test]
async fn deleting_or_tombstoning_note_with_multiple_audio_formats_removes_every_playable_file() {
    let fixture = Fixture::new().await;

    let manual_dir =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&manual_dir).unwrap();
    let manual_wav = manual_dir.join("audio.wav");
    let manual_mp3 = manual_dir.join("audio.mp3");
    let manual_mic = manual_dir.join("audio_mic.wav");
    std::fs::write(&manual_wav, b"RIFF-older-wav-recording").unwrap();
    std::fs::write(&manual_mp3, b"ID3-imported-mp3-recording").unwrap();
    std::fs::write(&manual_mic, b"RIFF-aux-mic").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        manual_dir.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();

    super::upload::delete_audio(
        &fixture.runtime,
        manual_dir.clone(),
        fixture.session.clone(),
    )
    .await
    .unwrap();
    assert!(!manual_mp3.exists(), "deleted audio.mp3 must be removed");
    assert!(
        !manual_wav.exists(),
        "older audio.wav must not remain playable"
    );
    assert!(
        !manual_mic.exists(),
        "capture auxiliary audio must be removed"
    );
    let manual_rows = fixture
        .sql(
            "SELECT a.deleted_at IS NOT NULL AS deleted, l.availability, l.pending_unlink
             FROM session_attachments a
             JOIN attachment_local_state l ON l.attachment_id = a.id
             WHERE a.session_id = ?",
            vec![json!(fixture.session)],
        )
        .await;
    assert_eq!(manual_rows.len(), 1);
    assert_eq!(manual_rows[0]["deleted"], 1);
    assert_eq!(manual_rows[0]["availability"], "absent");
    assert_eq!(manual_rows[0]["pending_unlink"], 0);

    let synced_session = fixture
        .runtime
        .create_note("Synced tombstone multi-format".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    let synced_dir =
        super::retention::session_directory(&fixture.directory, &synced_session).unwrap();
    std::fs::create_dir_all(&synced_dir).unwrap();
    let synced_wav = synced_dir.join("audio.wav");
    let synced_mp3 = synced_dir.join("audio.mp3");
    let synced_m4a = synced_dir.join("audio.m4a");
    std::fs::write(&synced_wav, b"RIFF-synced-older-wav").unwrap();
    std::fs::write(&synced_mp3, b"ID3-synced-imported-mp3").unwrap();
    std::fs::write(&synced_m4a, b"M4A-legacy-recording").unwrap();
    super::upload::catalog_session_audio(
        &fixture.runtime,
        synced_dir.clone(),
        synced_session.clone(),
    )
    .await
    .unwrap();
    fixture
        .sql(
            "UPDATE session_attachments
             SET deleted_at = '2026-07-18T00:00:00.000Z'
             WHERE session_id = ? AND source_type = 'session_audio'",
            vec![json!(&synced_session)],
        )
        .await;

    let err = super::retention::cleanup_with_unlinker(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Forever,
        i64::MAX,
        |_, target| async move {
            assert_eq!(target, super::retention::UnlinkTarget::All);
            Err(super::model::failure("transient tombstone unlink failure"))
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("transient tombstone unlink failure")
    );
    assert!(synced_wav.exists());
    assert!(synced_mp3.exists());
    let pending_rows = fixture
        .sql(
            "SELECT availability, pending_unlink
             FROM attachment_local_state
             WHERE session_id = ?",
            vec![json!(&synced_session)],
        )
        .await;
    assert_eq!(pending_rows[0]["availability"], "absent");
    assert_eq!(pending_rows[0]["pending_unlink"], 1);

    let cleaned = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Forever,
        i64::MAX,
    )
    .await
    .unwrap();
    assert_eq!(cleaned, vec![synced_session.clone()]);
    assert!(!synced_mp3.exists(), "tombstoned audio.mp3 must be removed");
    assert!(
        !synced_wav.exists(),
        "tombstoned older audio.wav must not remain playable"
    );
    assert!(
        !synced_m4a.exists(),
        "tombstoned legacy audio.m4a must not remain playable"
    );
    let final_rows = fixture
        .sql(
            "SELECT availability, pending_unlink
             FROM attachment_local_state
             WHERE session_id = ?",
            vec![json!(&synced_session)],
        )
        .await;
    assert_eq!(final_rows[0]["availability"], "absent");
    assert_eq!(final_rows[0]["pending_unlink"], 0);

    let noop = super::retention::cleanup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        Retention::Forever,
        i64::MAX,
    )
    .await
    .unwrap();
    assert!(noop.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn cleanup_preserves_audio_owned_by_durable_finalization_marker() {
    let fixture = Fixture::new().await;
    let directory =
        super::retention::session_directory(&fixture.directory, &fixture.session).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("audio.wav"), b"unfinished").unwrap();
    fixture
        .sql(
            "INSERT INTO app_settings (id, value_json) VALUES (?, '{}')",
            vec![json!(format!(
                "capture_lifecycle_pending:{}",
                fixture.session.0
            ))],
        )
        .await;
    assert!(
        super::retention::cleanup(
            &fixture.runtime,
            fixture.directory.clone(),
            Activities::default(),
            Retention::Never,
            i64::MAX
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(directory.join("audio.wav").exists());
    fixture.close().await;
}

#[test]
fn activity_exclusion_and_path_provenance() {
    let activities = Activities::default();
    let frozen = activities.freeze().unwrap();
    assert!(activities.acquire(SessionId("session".into())).is_err());
    drop(frozen);
    assert!(activities.acquire(SessionId("session".into())).is_ok());
    for unsafe_id in ["", "..", "../another", "/outside", "x\\y"] {
        assert!(
            super::retention::session_directory(
                std::path::Path::new("/vault"),
                &SessionId(unsafe_id.into())
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn interrupted_recording_waits_for_the_note_and_paused_writers() {
    let activities = Activities::default();
    let session = SessionId("interrupted".into());
    let freeze = activities.freeze().unwrap();
    let waiting = activities.acquire_for_recovery(&session);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(freeze);
    let upload = activities.acquire(session.clone()).unwrap();
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(upload);
    assert!(matches!(
        futures::poll!(&mut waiting),
        std::task::Poll::Ready(Ok(_))
    ));
}

struct FixtureProvider(Arc<AtomicBool>);

impl ProviderAdapter for FixtureProvider {
    fn stream(
        &self,
        _: Request,
    ) -> BoxFuture<
        'static,
        desktop_runtime::Result<BoxStream<'static, desktop_runtime::Result<ProviderEvent>>>,
    > {
        let fail = self.0.load(Ordering::Acquire);
        Box::pin(async move {
            if fail {
                return Err(super::model::failure("Fixture provider failure"));
            }
            Ok(futures::stream::iter([
                Ok(ProviderEvent::Text("answer ".into())),
                Ok(ProviderEvent::Text("completed".into())),
            ])
            .boxed())
        })
    }
}

#[tokio::test]
async fn chat_repairs_user_row_rejects_orphans_and_preserves_failed_regeneration() {
    let fixture = Fixture::new().await;
    fixture
        .sql("INSERT INTO chat_groups (id) VALUES ('group')", vec![])
        .await;
    let fail = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn ProviderAdapter> = Arc::new(FixtureProvider(fail.clone()));
    let ai = Arc::new(
        AiServices::new(
            fixture.runtime.clone(),
            Arc::new(move |_| {
                let provider = provider.clone();
                Box::pin(async move { Ok(provider) })
            }),
            Arc::new(|_, _, _| Box::pin(async { Err(super::model::failure("No fixture tools")) })),
            Arc::new(|_| false),
        )
        .unwrap(),
    );
    let chat = ai.chat(fixture.session.clone(), "group".into()).unwrap();
    assert!(Arc::ptr_eq(
        &chat,
        &ai.chat(fixture.session.clone(), "group".into()).unwrap()
    ));
    let user = Message {
        id: "user".into(),
        role: Role::User,
        parts: vec![Part::Text {
            text: "question".into(),
        }],
    };
    let assistant = chat
        .queue_send(user.clone(), Vec::new(), None, Arc::new(|_| {}))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let rows = fixture.sql("SELECT role, content FROM chat_messages WHERE deleted_at IS NULL ORDER BY created_at, id", vec![]).await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row["role"] == "user"));
    assert!(rows.iter().any(|row| row["content"] == "answer completed"));
    fail.store(true, Ordering::Release);
    assert!(
        chat.queue_send(
            user.clone(),
            Vec::new(),
            Some(assistant.id.clone()),
            Arc::new(|_| {})
        )
        .unwrap()
        .await
        .unwrap()
        .is_err()
    );
    assert_eq!(
        fixture
            .sql(
                "SELECT id FROM chat_messages WHERE id = ? AND deleted_at IS NULL",
                vec![json!(assistant.id)]
            )
            .await
            .len(),
        1
    );
    fixture
        .sql(
            "UPDATE chat_groups SET deleted_at = 'deleted' WHERE id = 'group'",
            vec![],
        )
        .await;
    assert!(
        chat.queue_send(user, Vec::new(), None, Arc::new(|_| {}))
            .unwrap()
            .await
            .unwrap()
            .is_err()
    );
    chat.flush().await;
    fixture.close().await;
}

#[test]
fn history_window_retains_the_user_that_started_the_tool_chain() {
    let history = (0..30)
        .map(|index| Message {
            id: index.to_string(),
            role: if index % 3 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            parts: vec![],
        })
        .collect();
    let window = super::ai::window_history(history);
    assert_eq!(window[0].id, "9");
    assert_eq!(window.last().unwrap().id, "29");
}

#[tokio::test]
async fn provider_corrections_preserve_unknown_word_metadata() {
    let fixture = Fixture::new().await;
    let mut original = word("word", 0);
    original
        .extra
        .insert("future_metadata".into(), json!({"nested": [1, 2]}));
    fixture
        .sql(
            "UPDATE transcripts SET words_json = ? WHERE id = ?",
            vec![
                json!(serde_json::to_string(&vec![original]).unwrap()),
                json!(fixture.transcript),
            ],
        )
        .await;
    fixture
        .delta("correction", delta("word", "corrected", 0))
        .await;
    fixture
        .store
        .fold(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words[0].text, "corrected");
    assert_eq!(
        snapshot.words[0].extra["future_metadata"],
        json!({"nested": [1, 2]})
    );
    fixture.close().await;
}

fn summary_context() -> super::ai::SummaryContext {
    super::ai::SummaryContext {
        system: anlg_template_app::EnhanceSystem {
            language: Some("en".into()),
            format_override: "Use headings and preserve decisions.".into(),
            dictionary_terms: Vec::new(),
            brief: false,
        },
        user: anlg_template_app::EnhanceUser {
            session: anlg_template_app::Session {
                title: Some("Fixture".into()),
                started_at: None,
                ended_at: None,
                event: None,
            },
            participants: Vec::new(),
            template: None,
            transcripts: Vec::new(),
            pre_meeting_memo: "Initial note".into(),
            post_meeting_memo: String::new(),
        },
    }
}

#[test]
fn persistence_phase_only_moves_forward() {
    use super::persistence::{
        Admission,
        Phase::{self, Accepting, Drained, Retired},
    };

    let at = |phase: Phase| {
        let admission = Admission::new();
        for (from, to) in [(Accepting, Retired), (Retired, Drained)] {
            if admission.phase() != phase {
                assert!(admission.advance(from, to));
            }
        }
        admission
    };
    for (current, from, to, after) in [
        (Accepting, Accepting, Retired, Retired),
        (Retired, Retired, Drained, Drained),
        (Accepting, Accepting, Accepting, Accepting),
        (Accepting, Accepting, Drained, Accepting),
        (Retired, Retired, Accepting, Retired),
        (Retired, Retired, Retired, Retired),
        (Drained, Drained, Accepting, Drained),
        (Drained, Drained, Retired, Drained),
        (Drained, Drained, Drained, Drained),
        (Retired, Accepting, Retired, Retired),
        (Drained, Accepting, Retired, Drained),
        (Accepting, Retired, Drained, Accepting),
    ] {
        let admission = at(current);
        let step = format!("{current:?}: {from:?} -> {to:?}");
        assert_eq!(admission.advance(from, to), after != current, "{step}");
        assert_eq!(admission.phase(), after, "{step}");
    }
}

#[tokio::test]
async fn retired_capture_workers_do_not_exhaust_runtime_flush_slots() {
    let fixture = Fixture::new().await;
    let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
        .await
        .unwrap();
    for _ in 0..70 {
        let worker = group
            .transcript(&fixture.runtime, fixture.transcript.clone())
            .await
            .unwrap();
        worker.retire().await.unwrap();
        assert!(matches!(
            worker.push(delta("late", "late", 0)).await,
            Err(ServiceError::Closed)
        ));
    }
    fixture.close().await;
}

#[tokio::test]
async fn timed_out_retirement_frees_active_cap_and_still_drains_on_shutdown() {
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

    let fixture = Fixture::new().await;
    let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
        .await
        .unwrap();

    fixture
        .runtime
        .submit(|services| async move {
            sqlx::query(
                "CREATE TRIGGER test_block_journal \
                 BEFORE INSERT ON transcript_live_deltas \
                 BEGIN SELECT RAISE(ABORT, 'journal_blocked'); END",
            )
            .execute(services.db.pool())
            .await
            .map(|_| ())
            .map_err(super::model::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let lease = group
        .transcript(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    lease
        .push(delta("pending-1", "preserved", 1_000))
        .await
        .unwrap();
    let retirer = lease.retirer();
    let handle = lease.handle();
    let retire_err = retirer
        .retire_with_timeout(std::time::Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        retire_err.to_string().contains("timed out"),
        "expected retirement timeout, got: {retire_err}"
    );
    drop(lease);

    assert!(matches!(
        handle.push(delta("late", "rejected", 2_000)).await,
        Err(ServiceError::Closed)
    ));
    assert_eq!(group.draining_len(), 1);

    let mut active_leases = Vec::new();
    for _ in 0..16 {
        active_leases.push(
            group
                .transcript(&fixture.runtime, fixture.transcript.clone())
                .await
                .unwrap(),
        );
    }
    assert!(matches!(
        group
            .transcript(&fixture.runtime, fixture.transcript.clone())
            .await,
        Err(ServiceError::Busy)
    ));
    for active in active_leases {
        active.retire().await.unwrap();
    }
    assert_eq!(group.draining_len(), 1);

    let db_path = fixture.directory.join("db.sqlite");
    let unblock_db = db_path.clone();
    let mut runtime_state = fixture.runtime.state();
    let unblock = tokio::spawn(async move {
        loop {
            if matches!(
                *runtime_state.borrow_and_update(),
                desktop_runtime::RuntimeState::Flushing
            ) {
                break;
            }
            runtime_state.changed().await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            matches!(
                *runtime_state.borrow(),
                desktop_runtime::RuntimeState::Flushing
            ),
            "shutdown must remain in Flushing until the draining persistence worker succeeds"
        );
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&unblock_db)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await
        .unwrap();
        sqlx::query("DROP TRIGGER test_block_journal")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
    });

    let _tempdir = fixture.tempdir;
    fixture.runtime.shutdown().await.unwrap();
    unblock.await.unwrap();
    assert_eq!(group.draining_len(), 0);

    let (runtime, ready) = RuntimeHandle::start_with(
        Profile { database: db_path },
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(5),
            ..Default::default()
        },
    )
    .unwrap();
    ready.receive().await.unwrap();
    let snapshot = TranscriptStore(runtime.clone())
        .snapshot(fixture.transcript)
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words.len(), 1);
    assert_eq!(snapshot.words[0].id, "pending-1");
    assert_eq!(snapshot.words[0].text, "preserved");
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_flush_never_acquires_admission_or_blocks_try_push_with_busy() {
    use std::sync::atomic::AtomicUsize;

    let fixture = Fixture::new().await;
    let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
        .await
        .unwrap();
    let lease = group
        .transcript(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    let handle = lease.handle();

    let live_phase = Arc::new(AtomicBool::new(true));
    let worker_locks_while_live = Arc::new(AtomicUsize::new(0));
    let live_busy_errors = Arc::new(AtomicUsize::new(0));
    let worker_locks_after_retire = Arc::new(AtomicUsize::new(0));
    {
        let hook_handle = handle.clone();
        let hook_live = live_phase.clone();
        let hook_live_locks = worker_locks_while_live.clone();
        let hook_busy = live_busy_errors.clone();
        let hook_retired_locks = worker_locks_after_retire.clone();
        handle.set_worker_admission_hook_for_test(Box::new(move || {
            if hook_live.load(Ordering::SeqCst) {
                hook_live_locks.fetch_add(1, Ordering::SeqCst);
                if matches!(
                    hook_handle.try_push(delta("during-flush", "live", 1_500)),
                    Err(ServiceError::Busy)
                ) {
                    hook_busy.fetch_add(1, Ordering::SeqCst);
                }
            } else {
                hook_retired_locks.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }

    handle
        .try_push(delta("before-flush", "hello", 1_000))
        .unwrap();
    handle.flush().await.unwrap();
    assert_eq!(
        worker_locks_while_live.load(Ordering::SeqCst),
        0,
        "live flush must check retired before attempting to acquire admission"
    );
    assert_eq!(
        live_busy_errors.load(Ordering::SeqCst),
        0,
        "live flush must never cause try_push to return Busy"
    );
    assert!(!handle.is_drained_for_test());

    handle
        .try_push(delta("after-flush", "world", 2_000))
        .unwrap();
    live_phase.store(false, Ordering::SeqCst);
    lease.retire().await.unwrap();
    assert_eq!(
        worker_locks_after_retire.load(Ordering::SeqCst),
        1,
        "retired flush must still synchronize with admission before marking drained"
    );
    assert!(handle.is_drained_for_test());

    let snapshot = fixture
        .store
        .snapshot(fixture.transcript.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let ids: Vec<&str> = snapshot.words.iter().map(|w| w.id.as_str()).collect();
    assert_eq!(ids, vec!["before-flush", "after-flush"]);
    fixture.close().await;
}

#[tokio::test]
async fn draining_flush_all_retains_and_flushes_admitted_push_across_retirement_and_first_barrier()
{
    let fixture = Fixture::new().await;
    let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
        .await
        .unwrap();
    let lease = group
        .transcript(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    let handle = lease.handle();

    let words_hold = handle.acquire_all_words_for_test().await;
    let push_handle = handle.clone();
    let push_task = tokio::spawn(async move {
        push_handle
            .push(delta("admitted-1", "survivor", 1_000))
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !handle.admission_is_locked_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    drop(lease);
    assert_eq!(group.draining_len(), 1);

    handle.flush().await.unwrap();
    assert!(!handle.is_drained_for_test());
    assert_eq!(group.draining_len(), 1);
    assert!(
        group
            .flush_all_with_timeout(std::time::Duration::from_millis(150))
            .await
            .is_err()
    );
    assert_eq!(group.draining_len(), 1);

    let db_path = fixture.directory.join("db.sqlite");
    let mut runtime_state = fixture.runtime.state();
    let release_producer = tokio::spawn(async move {
        loop {
            if matches!(
                *runtime_state.borrow_and_update(),
                desktop_runtime::RuntimeState::Flushing
            ) {
                break;
            }
            runtime_state.changed().await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            matches!(
                *runtime_state.borrow(),
                desktop_runtime::RuntimeState::Flushing
            ),
            "shutdown must stay in Flushing while an admitted producer is still finishing push"
        );
        drop(words_hold);
        push_task.await.unwrap().unwrap();
    });

    let _tempdir = fixture.tempdir;
    fixture.runtime.shutdown().await.unwrap();
    release_producer.await.unwrap();
    assert_eq!(group.draining_len(), 0);
    assert!(handle.is_drained_for_test());

    let (runtime, ready) = RuntimeHandle::start_with(
        Profile { database: db_path },
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(5),
            ..Default::default()
        },
    )
    .unwrap();
    ready.receive().await.unwrap();
    let snapshot = TranscriptStore(runtime.clone())
        .snapshot(fixture.transcript)
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(snapshot.words.len(), 1);
    assert_eq!(snapshot.words[0].id, "admitted-1");
    assert_eq!(snapshot.words[0].text, "survivor");
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn flush_all_journals_every_delta_admitted_before_retire() {
    let fixture = Fixture::new().await;
    let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
        .await
        .unwrap();
    let lease = group
        .transcript(&fixture.runtime, fixture.transcript.clone())
        .await
        .unwrap();
    let handle = lease.handle();

    let words_hold = handle.acquire_all_words_for_test().await;
    let producer = handle.clone();
    let push_task =
        tokio::spawn(async move { producer.push(delta("admitted", "survivor", 1_000)).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !handle.admission_is_locked_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let retire = tokio::spawn(async move { lease.retire().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(
            handle.try_push(delta("late", "rejected", 2_000)),
            Err(ServiceError::Closed)
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let db_path = fixture.directory.join("db.sqlite");
    let mut runtime_state = fixture.runtime.state();
    let release_producer = tokio::spawn(async move {
        loop {
            if matches!(
                *runtime_state.borrow_and_update(),
                desktop_runtime::RuntimeState::Flushing
            ) {
                break;
            }
            runtime_state.changed().await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            matches!(
                *runtime_state.borrow(),
                desktop_runtime::RuntimeState::Flushing
            ),
            "shutdown must stay in Flushing while a delta admitted before retire is still pending"
        );
        drop(words_hold);
        push_task.await.unwrap().unwrap();
    });

    let _tempdir = fixture.tempdir;
    fixture.runtime.shutdown().await.unwrap();
    release_producer.await.unwrap();
    let _ = retire.await.unwrap();

    let (runtime, ready) = RuntimeHandle::start_with(
        Profile { database: db_path },
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(5),
            ..Default::default()
        },
    )
    .unwrap();
    ready.receive().await.unwrap();
    let snapshot = TranscriptStore(runtime.clone())
        .snapshot(fixture.transcript)
        .unwrap()
        .receive()
        .await
        .unwrap();
    let ids: Vec<&str> = snapshot.words.iter().map(|word| word.id.as_str()).collect();
    assert_eq!(ids, vec!["admitted"]);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_member_that_retires_during_flush_all_is_drained_before_shutdown() {
    for save_fails in [false, true] {
        let fixture = Fixture::new().await;
        let group = super::persistence::PersistenceGroup::install(&fixture.runtime)
            .await
            .unwrap();
        let sql = |sql: &'static str| {
            fixture
                .runtime
                .submit(move |services| async move {
                    sqlx::query(sql)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(super::model::failure)
                })
                .unwrap()
                .receive()
        };
        sql(
            "CREATE TRIGGER test_block_journal BEFORE INSERT ON transcript_live_deltas \
             BEGIN SELECT RAISE(ABORT, 'journal_blocked'); END",
        )
        .await
        .unwrap();
        if save_fails {
            sql(
                "CREATE TRIGGER test_block_save BEFORE UPDATE ON transcripts \
                 BEGIN SELECT RAISE(ABORT, 'save_blocked'); END",
            )
            .await
            .unwrap();
        }
        let lease = group
            .transcript(&fixture.runtime, fixture.transcript.clone())
            .await
            .unwrap();
        let handle = lease.handle();
        handle.try_push(delta("first", "queued", 1_000)).unwrap();

        let flush = group.flush_all_with_timeout(std::time::Duration::from_secs(10));
        tokio::pin!(flush);
        assert!(futures::poll!(&mut flush).is_pending());
        handle.try_push(delta("second", "admitted", 2_000)).unwrap();
        drop(lease);
        sql("DROP TRIGGER test_block_journal").await.unwrap();

        assert_eq!(flush.await.is_err(), save_fails);
        assert_eq!(
            handle.persisted_through(),
            2_100,
            "both deltas are journaled when flush_all returns (save fails: {save_fails})"
        );
        if save_fails {
            sql("DROP TRIGGER test_block_save").await.unwrap();
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn summaries_reject_notes_active_capture_and_stale_targets() {
    let fixture = Fixture::new().await;
    let base = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    let active = Arc::new(AtomicBool::new(false));
    let recording = active.clone();
    let provider: Arc<dyn ProviderAdapter> =
        Arc::new(FixtureProvider(Arc::new(AtomicBool::new(false))));
    let services = AiServices::new(
        fixture.runtime.clone(),
        Arc::new(move |_| {
            let provider = provider.clone();
            Box::pin(async move { Ok(provider) })
        }),
        Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
        Arc::new(move |_| recording.load(Ordering::Acquire)),
    )
    .unwrap();
    assert!(matches!(
        services
            .summarize(
                base.clone(),
                summary_context(),
                CancellationToken::new(),
                Arc::new(|_| {})
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    fixture
        .sql(
            "UPDATE session_documents SET kind = 'summary' WHERE id = ?",
            vec![json!(base.id)],
        )
        .await;
    active.store(true, Ordering::Release);
    assert!(matches!(
        services
            .summarize(
                base.clone(),
                summary_context(),
                CancellationToken::new(),
                Arc::new(|_| {})
            )
            .await,
        Err(ServiceError::Busy)
    ));
    active.store(false, Ordering::Release);
    let saved = services
        .summarize(
            base.clone(),
            summary_context(),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(saved.body.contains("answer completed"));
    assert!(matches!(
        services
            .summarize(
                base,
                summary_context(),
                CancellationToken::new(),
                Arc::new(|_| {})
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    fixture.close().await;
}

struct ScriptedProvider {
    replies: std::sync::Mutex<std::collections::VecDeque<&'static str>>,
    prompts: std::sync::Mutex<Vec<String>>,
    window: Option<usize>,
}

impl ProviderAdapter for ScriptedProvider {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<
        'static,
        desktop_runtime::Result<BoxStream<'static, desktop_runtime::Result<ProviderEvent>>>,
    > {
        let prompt = request
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(prompt);
        let reply = self.replies.lock().unwrap().pop_front().unwrap();
        Box::pin(async move {
            Ok(futures::stream::iter([Ok(ProviderEvent::Text(reply.into()))]).boxed())
        })
    }

    fn context_window(&self) -> Option<usize> {
        self.window
    }
}

#[tokio::test]
async fn the_summary_request_also_remembers_the_kind_of_meeting() {
    use desktop_runtime::MeetingKind;

    let fixture = Fixture::new().await;
    let note = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    fixture
        .sql(
            "UPDATE session_documents SET kind = 'summary' WHERE id = ?",
            vec![json!(note.id)],
        )
        .await;
    let steps = [
        (
            "# Hiring\n\n- Mina walked through her Rust work\n\n<note-type>interview</note-type>",
            Some(MeetingKind::Interview),
        ),
        ("# Hiring\n\n- No tag", Some(MeetingKind::Interview)),
        (
            "# Hiring\n\n- Made up\n\n<note-type>board-meeting</note-type>",
            Some(MeetingKind::Interview),
        ),
        (
            "# Hiring\n\n- Scope\n\n<note-type>planning</note-type>",
            Some(MeetingKind::Planning),
        ),
        ("# Hiring\n\n- Mixed\n\n<note-type>other</note-type>", None),
    ];
    let provider = Arc::new(ScriptedProvider {
        replies: std::sync::Mutex::new(steps.iter().map(|(reply, _)| *reply).collect()),
        prompts: Default::default(),
        window: None,
    });
    let services = AiServices::new(
        fixture.runtime.clone(),
        Arc::new({
            let provider = provider.clone();
            move |_| {
                let provider: Arc<dyn ProviderAdapter> = provider.clone();
                Box::pin(async move { Ok(provider) })
            }
        }),
        Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
        Arc::new(|_| false),
    )
    .unwrap();
    let title = |page: &desktop_runtime::LibraryPage| page.items[0].title.clone();
    let library = || async {
        fixture
            .runtime
            .library(Default::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap()
    };
    let named = title(&library().await);
    let mut base = note;
    for (index, (reply, expected)) in steps.into_iter().enumerate() {
        let mut context = summary_context();
        context.user.session.title = Some("Q3 planning".into());
        base = services
            .summarize(base, context, CancellationToken::new(), Arc::new(|_| {}))
            .await
            .unwrap();
        assert!(base.body.contains("Hiring"), "{reply}");
        assert!(!base.body.contains("note-type"), "{reply}");
        let page = library().await;
        assert_eq!(page.items[0].meeting_kind, expected, "{reply}");
        assert_eq!(title(&page), named);
        assert_eq!(provider.prompts.lock().unwrap().len(), index + 1);
    }
    assert!(provider.prompts.lock().unwrap().iter().all(|prompt| {
        MeetingKind::ALL
            .iter()
            .all(|kind| prompt.contains(kind.key()))
    }));
    fixture.close().await;
}

#[tokio::test]
async fn a_summary_not_asked_for_the_note_type_is_streamed_and_saved_as_written() {
    use desktop_runtime::MeetingKind;

    let fixture = Fixture::new().await;
    let mut base = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    fixture
        .sql(
            "UPDATE session_documents SET kind = 'summary' WHERE id = ?",
            vec![json!(base.id)],
        )
        .await;
    fixture
        .sql(
            "INSERT INTO session_meeting_kinds (session_id, kind) VALUES (?, 'planning')",
            vec![json!(fixture.session)],
        )
        .await;
    let reply = "# Pricing\n\nClose with </note-type>\n\nNote type: interview";
    let context = summary_context();
    let plain = anlg_template_app::render(anlg_template_app::Template::EnhanceSystem(
        context.system.clone(),
    ))
    .unwrap()
    .len()
        + anlg_template_app::render(anlg_template_app::Template::EnhanceUser(Box::new(
            context.user.clone(),
        )))
        .unwrap()
        .len();
    for (spare, asked, kept, kind) in [
        (10, false, reply, MeetingKind::Planning),
        (
            1000,
            true,
            "# Pricing\n\nClose with",
            MeetingKind::Interview,
        ),
    ] {
        let provider = Arc::new(ScriptedProvider {
            replies: std::sync::Mutex::new([reply].into()),
            prompts: Default::default(),
            window: Some(plain / 3 + 1024 + spare),
        });
        let services = AiServices::new(
            fixture.runtime.clone(),
            Arc::new({
                let provider = provider.clone();
                move |_| {
                    let provider: Arc<dyn ProviderAdapter> = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }
            }),
            Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
            Arc::new(|_| false),
        )
        .unwrap();
        let shown = Arc::new(std::sync::Mutex::new(String::new()));
        base = services
            .summarize(
                base,
                summary_context(),
                CancellationToken::new(),
                Arc::new({
                    let shown = shown.clone();
                    move |update| shown.lock().unwrap().push_str(&update.text)
                }),
            )
            .await
            .unwrap();
        let expected = super::ai::summary_document(kept).unwrap();
        let saved: Value = serde_json::from_str(&base.body).unwrap();
        assert_eq!(saved, expected);
        assert_eq!(shown.lock().unwrap().contains("</note-type>"), !asked);
        if !asked {
            assert_eq!(*shown.lock().unwrap(), reply);
        }
        let page = fixture
            .runtime
            .library(Default::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items[0].meeting_kind, Some(kind));
        let prompts = provider.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].contains("<note-type>"), asked);
    }
    fixture.close().await;
}

struct SmallWindowProvider(Arc<std::sync::Mutex<Vec<String>>>, &'static str);

impl ProviderAdapter for SmallWindowProvider {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<
        'static,
        desktop_runtime::Result<BoxStream<'static, desktop_runtime::Result<ProviderEvent>>>,
    > {
        let prompt = request
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.0.lock().unwrap().push(prompt.clone());
        let notes = self.1;
        Box::pin(async move {
            if prompt.len() / 4 + 300 > 4096 {
                return Err(super::model::failure("Exceeded model context window size"));
            }
            let reply = if prompt.contains("# Transcript") {
                "# Pricing\n- Bob owns the pricing page"
            } else {
                notes
            };
            Ok(futures::stream::iter([Ok(ProviderEvent::Text(reply.into()))]).boxed())
        })
    }

    fn context_window(&self) -> Option<usize> {
        Some(4096)
    }
}

#[tokio::test]
async fn small_context_models_summarize_hour_long_meetings_from_condensed_parts() {
    let fixture = Fixture::new().await;
    let base = fixture
        .runtime
        .open_session(fixture.session.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    fixture
        .sql(
            "UPDATE session_documents SET kind = 'summary' WHERE id = ?",
            vec![json!(base.id)],
        )
        .await;
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let small_window = |notes: &'static str| {
        let provider: Arc<dyn ProviderAdapter> =
            Arc::new(SmallWindowProvider(prompts.clone(), notes));
        AiServices::new(
            fixture.runtime.clone(),
            Arc::new(move |_| {
                let provider = provider.clone();
                Box::pin(async move { Ok(provider) })
            }),
            Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
            Arc::new(|_| false),
        )
        .unwrap()
    };
    let services = small_window("- Bob owns the pricing page");

    let short = services
        .summarize(
            base,
            summary_context(),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert_eq!(prompts.lock().unwrap().len(), 1);

    let mut context = summary_context();
    let mut segments: Vec<anlg_template_app::Segment> = (0..600)
        .map(|index| anlg_template_app::Segment {
            text: format!("Item {index}: Bob will own the pricing page and report back on Thursday with numbers."),
            speaker: ["Alice", "Bob"][index % 2].into(),
            start_ms: None,
        })
        .collect();
    segments.push(anlg_template_app::Segment {
        text: "가격 페이지 논의 ".repeat(400),
        speaker: "Chen".into(),
        start_ms: None,
    });
    context.user.transcripts = vec![anlg_template_app::Transcript {
        segments,
        started_at: None,
        ended_at: None,
        now_ms: None,
    }];
    let transcripts = context.user.transcripts.clone();
    prompts.lock().unwrap().clear();
    let saved = services
        .summarize(short, context, CancellationToken::new(), Arc::new(|_| {}))
        .await
        .unwrap();
    assert!(saved.body.contains("Pricing"));
    let sent = prompts.lock().unwrap().clone();
    assert!(sent.len() > 2);
    assert!(sent.iter().all(|prompt| prompt.len() / 4 + 300 <= 4096));
    assert!(sent.last().unwrap().contains("Notes on part 1 of"));

    let mut context = summary_context();
    context.user.transcripts = transcripts;
    prompts.lock().unwrap().clear();
    assert!(
        small_window("")
            .summarize(saved, context, CancellationToken::new(), Arc::new(|_| {}))
            .await
            .is_err()
    );
    assert!(
        prompts
            .lock()
            .unwrap()
            .iter()
            .all(|prompt| !prompt.contains("Notes on part"))
    );
    fixture.close().await;
}

#[test]
fn generated_summaries_leave_a_blank_line_before_each_section_that_follows_content() {
    let markdown = "# Weekly sync\n## Decisions\n- Ship the pricing page\n\nLegal signs off first.\n### Open questions\n- Reseller terms\n## Action items\n1. Maya sends the copy";
    let document = super::ai::summary_document(markdown).unwrap();
    let blocks: Vec<String> = document["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(
            |block| match (block["type"].as_str().unwrap(), block.get("content")) {
                ("heading", _) => format!("h{}", block["attrs"]["level"]),
                ("paragraph", None) => "blank".into(),
                (kind, _) => kind.into(),
            },
        )
        .collect();
    assert_eq!(
        blocks,
        [
            "h1",
            "h2",
            "bulletList",
            "paragraph",
            "blank",
            "h3",
            "bulletList",
            "blank",
            "h2",
            "orderedList"
        ]
    );
    let exported = anlg_tiptap::tiptap_json_to_md(&document).unwrap();
    assert_eq!(
        anlg_tiptap::md_to_tiptap_json(&exported).unwrap(),
        anlg_tiptap::md_to_tiptap_json(markdown).unwrap()
    );
}

struct ToolProvider;
impl ProviderAdapter for ToolProvider {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<
        'static,
        desktop_runtime::Result<BoxStream<'static, desktop_runtime::Result<ProviderEvent>>>,
    > {
        Box::pin(async move {
            let event = if request.tools_allowed {
                ProviderEvent::Tool {
                    call_id: uuid::Uuid::new_v4().to_string(),
                    name: "get_meeting".into(),
                    input: json!({"meeting_id": request.session.unwrap().0}),
                }
            } else {
                ProviderEvent::Text("Final report".into())
            };
            Ok(futures::stream::iter([Ok(event)]).boxed())
        })
    }
}

#[tokio::test]
async fn tool_loop_executes_five_typed_calls_then_a_final_report() {
    let fixture = Fixture::new().await;
    fixture
        .sql("INSERT INTO chat_groups (id) VALUES ('tools')", vec![])
        .await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let ai = Arc::new(
        AiServices::new(
            fixture.runtime.clone(),
            Arc::new(|_| {
                Box::pin(async { Ok(Arc::new(ToolProvider) as Arc<dyn ProviderAdapter>) })
            }),
            Arc::new(move |tool, _, _| {
                assert!(matches!(tool, super::ai::MeetingTool::GetMeeting(_)));
                observed.fetch_add(1, Ordering::AcqRel);
                Box::pin(async { Ok(json!({"title": "Meeting fixture"})) })
            }),
            Arc::new(|_| false),
        )
        .unwrap(),
    );
    let chat = ai.chat(fixture.session.clone(), "tools".into()).unwrap();
    let answer = chat
        .queue_send(
            Message {
                id: "question".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Find this meeting".into(),
                }],
            },
            Vec::new(),
            None,
            Arc::new(|_| {}),
        )
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 5);
    assert!(matches!(answer.parts.last(), Some(Part::Text { text }) if text == "Final report"));
    assert_eq!(
        answer
            .parts
            .iter()
            .filter(|part| matches!(part, Part::Tool { .. }))
            .count(),
        5
    );
    let stored = fixture
        .sql(
            "SELECT parts_json FROM chat_messages WHERE chat_group_id = 'tools' AND role = 'assistant'",
            vec![],
        )
        .await;
    let parts: Vec<Value> =
        serde_json::from_str(stored[0]["parts_json"].as_str().unwrap()).unwrap();
    assert_eq!(parts[0]["type"], "tool-get_meeting");
    assert!(parts[0].get("toolName").is_none());
    fixture.close().await;
}

#[tokio::test]
async fn cancelling_queued_chat_prevents_provider_calls_and_persistence() {
    let fixture = Fixture::new().await;
    fixture
        .sql("INSERT INTO chat_groups (id) VALUES ('cancelled')", vec![])
        .await;
    let (release, blocked) = tokio::sync::oneshot::channel();
    let ai = Arc::new(
        AiServices::new(
            fixture.runtime.clone(),
            Arc::new(|_| {
                Box::pin(async { panic!("Cancelled queued work must never request a provider") })
            }),
            Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
            Arc::new(|_| false),
        )
        .unwrap(),
    );
    let blocker = ai
        .enqueue(Box::pin(async move {
            blocked.await.map_err(super::model::failure)
        }))
        .unwrap();
    let chat = ai
        .chat(fixture.session.clone(), "cancelled".into())
        .unwrap();
    let answer = chat
        .queue_send(
            Message {
                id: "cancelled".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "queued".into(),
                }],
            },
            Vec::new(),
            None,
            Arc::new(|_| {}),
        )
        .unwrap();
    chat.cancel().unwrap();
    release.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    assert!(matches!(
        answer.await.unwrap(),
        Err(ServiceError::Cancelled)
    ));
    assert!(
        fixture
            .sql("SELECT * FROM chat_messages", vec![])
            .await
            .is_empty()
    );
    ai.flush().await.unwrap();
    fixture.close().await;
}

#[test]
fn stereo_waveform_is_normalized_and_bounded_for_long_input() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stereo.wav");
    let frames = 16_000 * 45;
    let data_length = frames * 4;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36_u32 + data_length).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_000_u32.to_le_bytes());
    bytes.extend_from_slice(&64_000_u32.to_le_bytes());
    bytes.extend_from_slice(&4_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_length.to_le_bytes());
    for _ in 0..frames {
        bytes.extend_from_slice(&8192_i16.to_le_bytes());
        bytes.extend_from_slice(&16384_i16.to_le_bytes());
    }
    std::fs::write(&path, bytes).unwrap();
    let (peaks, duration) = super::playback::decode_waveform(&path).unwrap();
    assert!(peaks.len() <= 4096);
    assert_eq!(duration.as_secs(), 45);
    assert!(peaks.iter().all(|peak| peak[0] == 0.5 && peak[1] == 1.0));
}

struct FixtureStorage(PathBuf);

#[test]
fn recovery_chunks_align_resumed_capture_and_overlap_offsets() {
    let chunk = anlg_listener_core::actors::recorder::RecoveryAudioChunk {
        id: "chunk".into(),
        path: "unused.mp3".into(),
        capture_started_at: 105_000,
        start_ms: 60_000,
        audio_start_ms: 58_000,
        end_ms: 120_000,
    };
    assert_eq!(
        super::recovery::chunk_interval(&chunk, 100_000),
        Interval {
            start: 65_000,
            end: 125_000
        }
    );
    assert_eq!(
        chunk.capture_started_at as i64 - 100_000 + chunk.audio_start_ms as i64,
        63_000
    );
}

impl anlg_storage::StorageRuntime for FixtureStorage {
    fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
        Ok(self.0.clone())
    }
    fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn native_capture_uses_fixture_audio_and_keeps_unresolved_batch_marker() {
    let _lock = super::capture::CAPTURE_TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let capture = super::capture::CaptureService::spawn(
        fixture.runtime.clone(),
        Arc::new(anlg_audio_mock::MockAudio::new(1)),
        Arc::new(FixtureStorage(fixture.directory.clone())),
        Arc::new(|session| {
            Box::pin(async move {
                Ok(super::capture::CaptureConfig {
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
        }),
    )
    .unwrap();
    let devices = capture.devices().unwrap().await.unwrap().unwrap();
    assert_eq!(devices.default, "mock-mic");
    assert!(devices.microphones.contains(&"mock-mic".to_owned()));
    capture.microphone(None).unwrap().await.unwrap().unwrap();
    capture
        .start(fixture.session.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    wait_for_update(&capture, |update| {
        update.phase == super::capture::Phase::Listening
    })
    .await;
    let marker = fixture
        .sql(
            "SELECT value_json FROM app_settings WHERE id = ?",
            vec![json!(format!(
                "capture_lifecycle_pending:{}",
                fixture.session.0
            ))],
        )
        .await;
    assert_eq!(marker.len(), 1);
    wait_for_update(&capture, |update| update.amplitude != (0, 0)).await;
    capture.stop().unwrap().await.unwrap().unwrap();
    wait_for_update(&capture, |update| {
        update.phase == super::capture::Phase::Failed
    })
    .await;
    assert!(
        capture
            .take_update(0)
            .error
            .unwrap()
            .to_string()
            .contains("incomplete")
    );
    assert_eq!(
        fixture
            .sql(
                "SELECT value_json FROM app_settings WHERE id = ?",
                vec![json!(format!(
                    "capture_lifecycle_pending:{}",
                    fixture.session.0
                ))]
            )
            .await
            .len(),
        1
    );
    drop(capture);
    fixture.close().await;
}

#[cfg(unix)]
#[test]
fn retention_refuses_symlinked_session_directories() {
    let vault = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sessions = vault.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    std::os::unix::fs::symlink(outside.path(), sessions.join("meeting")).unwrap();
    assert!(
        super::retention::session_directory(vault.path(), &SessionId("meeting".into())).is_err()
    );
}

#[test]
fn playback_centers_both_recording_channels_without_clipping() {
    let source = rodio::buffer::SamplesBuffer::new(
        std::num::NonZeroU16::new(2).unwrap(),
        std::num::NonZeroU32::new(16_000).unwrap(),
        vec![1., 0., 0., 1., 0.8, 0.2, 1., 1.],
    );
    let centered = super::playback::Centered(source);
    assert_eq!(anlg_audio_utils::Source::channels(&centered).get(), 1);
    assert_eq!(centered.collect::<Vec<_>>(), vec![0.5, 0.5, 0.5, 1.]);
}

#[tokio::test]
async fn local_models_resolve_without_a_desktop_keyring() {
    let fixture = Fixture::new().await;
    let mut services = fixture.providers("http://127.0.0.1:9");
    services.secret = Arc::new(|_, _| {
        Box::pin(async {
            Err(super::model::failure(
                "Linux Secret Service is unavailable. Start your desktop keyring service, then try again.",
            ))
        })
    });

    for (provider, base_url) in [
        ("ollama", "http://127.0.0.1:11434/v1"),
        ("lmstudio", "http://127.0.0.1:1234/v1"),
    ] {
        fixture
            .setting("current_llm_provider", json!(provider))
            .await;
        fixture.setting("current_llm_model", json!("qwen3")).await;
        let prefs = super::config::preferences(&fixture.runtime).await.unwrap();
        let connection = services
            .connection(&prefs, super::config::ProviderKind::Llm, false)
            .await
            .unwrap();
        assert_eq!(connection.base_url, base_url);
        assert_eq!(connection.api_key, "");
    }

    fixture
        .setting(
            "ai_provider:llm:ollama",
            json!({"base_url": "https://ollama.example.com/v1"}),
        )
        .await;
    for provider in ["ollama", "openai"] {
        fixture
            .setting("current_llm_provider", json!(provider))
            .await;
        let prefs = super::config::preferences(&fixture.runtime).await.unwrap();
        let error = services
            .connection(&prefs, super::config::ProviderKind::Llm, false)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("Secret Service is unavailable"));
    }
}

#[tokio::test]
async fn scaleway_requires_its_own_key_and_keeps_requests_on_the_project_endpoint() {
    use super::config::{ProviderKind, preferences};

    let fixture = Fixture::new().await;
    let mut services = fixture.providers("https://example.org");
    let secret = services.secret.clone();
    for (kind, model) in [
        (ProviderKind::Stt, "whisper-large-v3"),
        (ProviderKind::Llm, "llama-3.3-70b-instruct"),
    ] {
        fixture
            .setting(
                &format!("current_{}_provider", kind.key()),
                json!("scaleway"),
            )
            .await;
        fixture
            .setting(&format!("current_{}_model", kind.key()), json!(model))
            .await;
        let request = crate::dictation::transcribe::Request {
            preferences: preferences(&fixture.runtime).await.unwrap(),
        };
        services.secret = Arc::new(|_, _| Box::pin(async { Ok(None) }));
        assert!(
            services
                .connection(&request.preferences, kind, false)
                .await
                .is_err()
        );
        if kind == ProviderKind::Stt {
            let error = crate::dictation::transcribe::target(&services, &request)
                .await
                .unwrap_err();
            assert_eq!(
                super::config::Setup::of(&error),
                Some(super::config::Setup::ApiKey)
            );
        }
        services.secret = secret.clone();
        let connection = services
            .connection(&request.preferences, kind, false)
            .await
            .unwrap();
        assert_eq!(connection.base_url, "https://api.scaleway.ai/v1");
        assert_eq!(connection.api_key, "fixture-key");
        if kind == ProviderKind::Stt {
            let mut offline = services.clone();
            offline.cloud = Arc::new(|| Box::pin(std::future::pending()));
            let target = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::dictation::transcribe::target(&offline, &request),
            )
            .await
            .expect("ready dictation must not wait for cloud access")
            .unwrap();
            assert!(matches!(
                target.provider,
                anlg_listener2_core::BatchProvider::Scaleway
            ));
        }

        let setting = format!("ai_provider:{}:scaleway", kind.key());
        let project = "https://api.scaleway.ai/11111111-2222-3333-4444-555555555555/v1";
        fixture
            .setting(&setting, json!({"base_url": project}))
            .await;
        let prefs = preferences(&fixture.runtime).await.unwrap();
        assert_eq!(
            services
                .connection(&prefs, kind, false)
                .await
                .unwrap()
                .base_url,
            project
        );
        fixture
            .setting(&setting, json!({"base_url": "https://example.org/v1"}))
            .await;
        let prefs = preferences(&fixture.runtime).await.unwrap();
        assert!(services.connection(&prefs, kind, false).await.is_err());
    }
    fixture.close().await;
}

#[tokio::test]
async fn on_device_and_cloud_stt_and_llm_providers_resolve_across_modes() {
    let fixture = Fixture::new().await;
    let server = provider_fixture().await;
    fixture.setting("ai_language", json!("en")).await;
    let paid = Arc::new(AtomicBool::new(true));
    let has_secret = Arc::new(AtomicBool::new(true));
    let local_calls: Arc<std::sync::Mutex<Vec<(String, bool)>>> = Arc::default();

    let mut services = fixture.providers(&server.url);
    {
        let paid = paid.clone();
        services.cloud = Arc::new(move || {
            let is_paid = paid.load(Ordering::SeqCst);
            Box::pin(async move {
                Ok(super::config::CloudAccess {
                    access_token: "paid-token".into(),
                    user_id: "owner".into(),
                    is_paid,
                })
            })
        });
    }
    {
        let local_calls = local_calls.clone();
        services.local = Arc::new(move |request| {
            local_calls
                .lock()
                .unwrap()
                .push((request.model.clone(), request.batch));
            let endpoint = if request.model == "apple-speech" {
                anlg_transcribe_speechanalyzer::LOCAL_BASE_URL
            } else {
                anlg_transcribe_soniqo::LOCAL_BASE_URL
            };
            Box::pin(async move { Ok(endpoint.into()) })
        });
    }
    {
        let has_secret = has_secret.clone();
        services.secret = Arc::new(move |_, _| {
            let present = has_secret.load(Ordering::SeqCst);
            Box::pin(async move { Ok(present.then(|| "byok-key".into())) })
        });
    }

    fixture
        .setting("current_stt_provider", json!("anarlog"))
        .await;
    fixture.setting("current_stt_model", json!("")).await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.params.base_url, format!("{}/stt", server.url));
    fixture.setting("current_stt_model", json!("cloud")).await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.params.base_url, format!("{}/stt", server.url));
    assert_eq!(capture.params.api_key, "paid-token");
    assert_eq!(
        capture.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Live
    );
    let batch = services
        .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
        .await
        .unwrap();
    assert!(matches!(
        batch.provider,
        anlg_listener2_core::BatchProvider::Anarlog
    ));

    fixture
        .setting("current_stt_provider", json!("openai"))
        .await;
    fixture
        .setting("current_stt_model", json!("gpt-live-transcribe"))
        .await;
    let openai = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(openai.params.base_url, "https://api.openai.com/v1");
    assert_eq!(openai.params.api_key, "byok-key");
    assert_eq!(
        openai.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Live
    );
    let openai_batch = services
        .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
        .await
        .unwrap();
    assert!(matches!(
        openai_batch.provider,
        anlg_listener2_core::BatchProvider::OpenAI
    ));

    for (provider, model, expected_base, expected_mode, expected_adapter) in [
        (
            "scaleway",
            "whisper-large-v3",
            "https://api.scaleway.ai/v1",
            anlg_listener_core::TranscriptionMode::Batch,
            owhisper_client::AdapterKind::Scaleway,
        ),
        (
            "elevenlabs",
            "scribe_v3",
            "https://api.elevenlabs.io",
            anlg_listener_core::TranscriptionMode::Batch,
            owhisper_client::AdapterKind::ElevenLabs,
        ),
        (
            "elevenlabs",
            "scribe_v3_live",
            "https://api.elevenlabs.io",
            anlg_listener_core::TranscriptionMode::Live,
            owhisper_client::AdapterKind::ElevenLabs,
        ),
        (
            "assemblyai",
            "assemblyai-stt-3-7",
            "https://api.assemblyai.com",
            anlg_listener_core::TranscriptionMode::Batch,
            owhisper_client::AdapterKind::AssemblyAI,
        ),
        (
            "assemblyai",
            "assemblyai-stt-3-7-realtime",
            "https://api.assemblyai.com",
            anlg_listener_core::TranscriptionMode::Live,
            owhisper_client::AdapterKind::AssemblyAI,
        ),
    ] {
        fixture
            .setting("current_stt_provider", json!(provider))
            .await;
        fixture.setting("current_stt_model", json!(model)).await;
        let capture = services.capture(fixture.session.clone()).await.unwrap();
        assert_eq!(capture.params.base_url, expected_base, "{provider}/{model}");
        assert_eq!(
            capture.params.transcription_mode, expected_mode,
            "{provider}/{model}"
        );
        let batch = services
            .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
            .await
            .unwrap();
        assert_eq!(
            batch.provider.to_adapter_kind(),
            Some(expected_adapter),
            "{provider}/{model}"
        );
        assert_eq!(batch.model.as_deref(), Some(model));
    }

    let expected_soniqo_live = if anlg_transcribe_soniqo::SoniqoModel::ParakeetStreaming
        .supports_live_on_current_platform()
    {
        anlg_listener_core::TranscriptionMode::Live
    } else {
        anlg_listener_core::TranscriptionMode::Batch
    };
    for provider in ["soniqo", "anarlog"] {
        fixture
            .setting("current_stt_provider", json!(provider))
            .await;
        fixture
            .setting("current_stt_model", json!("soniqo-parakeet-streaming"))
            .await;
        let soniqo = services.capture(fixture.session.clone()).await.unwrap();
        assert_eq!(
            soniqo.params.base_url,
            anlg_transcribe_soniqo::LOCAL_BASE_URL
        );
        assert_eq!(
            soniqo.params.effective_transcription_mode(),
            expected_soniqo_live
        );
        let soniqo_batch = services
            .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
            .await
            .unwrap();
        assert!(matches!(
            soniqo_batch.provider,
            anlg_listener2_core::BatchProvider::Soniqo
        ));
    }

    fixture
        .setting("current_stt_provider", json!("soniqo"))
        .await;
    fixture
        .setting("current_stt_model", json!("soniqo-parakeet-batch"))
        .await;
    let soniqo_batch_capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(
        soniqo_batch_capture.params.base_url,
        anlg_transcribe_soniqo::LOCAL_BASE_URL
    );
    assert_eq!(
        soniqo_batch_capture.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Batch
    );
    let soniqo_batch_recovery = services
        .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
        .await
        .unwrap();
    assert!(matches!(
        soniqo_batch_recovery.provider,
        anlg_listener2_core::BatchProvider::Soniqo
    ));

    for provider in ["apple_speech", "anarlog"] {
        fixture
            .setting("current_stt_provider", json!(provider))
            .await;
        fixture
            .setting("current_stt_model", json!("apple-speech"))
            .await;
        let apple = services.capture(fixture.session.clone()).await.unwrap();
        assert_eq!(
            apple.params.base_url,
            anlg_transcribe_speechanalyzer::LOCAL_BASE_URL
        );
        let apple_batch = services
            .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
            .await
            .unwrap();
        assert!(matches!(
            apple_batch.provider,
            anlg_listener2_core::BatchProvider::AppleSpeech
        ));
    }
    assert!(
        local_calls
            .lock()
            .unwrap()
            .contains(&("soniqo-parakeet-batch".to_owned(), false))
    );

    async fn read_completion(
        resolver: &super::ai::ProviderResolver,
        session: &SessionId,
    ) -> String {
        let adapter = resolver(session.clone()).await.unwrap();
        let mut stream = adapter
            .stream(Request {
                session: Some(session.clone()),
                messages: vec![Message {
                    id: "u1".into(),
                    role: Role::User,
                    parts: vec![Part::Text {
                        text: "Summarize".into(),
                    }],
                }],
                tools_allowed: false,
                structured: None,
                cancellation: CancellationToken::new(),
            })
            .await
            .unwrap();
        let mut streamed = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(text) = event.unwrap() {
                streamed.push_str(&text);
            }
        }
        streamed
    }

    fixture
        .setting("current_llm_provider", json!("anarlog"))
        .await;
    fixture.setting("current_llm_model", json!("Auto")).await;
    let resolver = services.ai_resolver();
    assert_eq!(
        read_completion(&resolver, &fixture.session).await,
        "fixture résumé"
    );
    paid.store(false, Ordering::SeqCst);
    assert!(resolver(fixture.session.clone()).await.is_err());

    has_secret.store(false, Ordering::SeqCst);
    fixture
        .setting("current_llm_provider", json!("lmstudio"))
        .await;
    fixture.setting("current_llm_model", json!("qwen2.5")).await;
    let lmstudio_prefs = super::config::preferences(&fixture.runtime).await.unwrap();
    let lmstudio = services
        .connection(&lmstudio_prefs, super::config::ProviderKind::Llm, false)
        .await
        .unwrap();
    assert_eq!(lmstudio.base_url, "http://127.0.0.1:1234/v1");

    fixture
        .setting("current_llm_provider", json!("ollama"))
        .await;
    fixture
        .setting("current_llm_model", json!("llama3.2"))
        .await;
    let ollama_prefs = super::config::preferences(&fixture.runtime).await.unwrap();
    let ollama = services
        .connection(&ollama_prefs, super::config::ProviderKind::Llm, false)
        .await
        .unwrap();
    assert_eq!(ollama.base_url, "http://127.0.0.1:11434/v1");
    fixture
        .setting("ai_provider:llm:ollama", json!({"base_url": server.url}))
        .await;
    assert_eq!(
        read_completion(&resolver, &fixture.session).await,
        "fixture résumé"
    );

    fixture
        .setting("current_llm_provider", json!("apple_foundation"))
        .await;
    fixture
        .setting("current_llm_model", json!("System Language Model"))
        .await;
    assert!(resolver(fixture.session.clone()).await.is_ok());

    fixture
        .setting("current_llm_provider", json!("antigravity"))
        .await;
    fixture
        .setting("current_llm_model", json!("gemini-3-pro"))
        .await;
    let error = resolver(fixture.session.clone()).await.err().unwrap();
    assert!(error.to_string().contains("Google Antigravity"));
    services.antigravity = Some(desktop_antigravity::Antigravity::new(
        fixture.tempdir.path().join("antigravity"),
        "0.0.0",
    ));
    let antigravity = services.ai_resolver();
    for table in ["app_settings", "managed_app_settings"] {
        fixture
            .sql(
                &format!("INSERT OR REPLACE INTO {table} (id, value_json) VALUES (?, ?)"),
                vec![json!("antigravity_enabled"), json!("false")],
            )
            .await;
    }
    let error = antigravity(fixture.session.clone()).await.err().unwrap();
    assert_eq!(error.to_string(), super::antigravity::MANAGED_OFF);

    fixture
        .setting("current_stt_provider", json!("nvidia"))
        .await;
    fixture
        .setting("current_stt_model", json!("nemotron-asr-streaming"))
        .await;
    fixture
        .setting(
            "ai_provider:stt:nvidia",
            json!({"type": "stt", "base_url": "http://localhost:9000", "api_key": ""}),
        )
        .await;
    let nim = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(nim.provider, "nvidia");
    assert_eq!(
        owhisper_client::AdapterKind::from_url_and_languages(&nim.params.base_url, &[], None),
        owhisper_client::AdapterKind::Nvidia
    );
    assert_eq!(
        nim.params.transcription_mode,
        anlg_listener_core::TranscriptionMode::Live
    );
    fixture
        .setting("spoken_languages", json!(["en", "de"]))
        .await;
    assert!(matches!(
        services.capture(fixture.session.clone()).await,
        Err(ServiceError::Unsupported(_))
    ));
    fixture.setting("spoken_languages", json!(["en"])).await;

    fixture
        .setting("current_stt_provider", json!("custom"))
        .await;
    fixture
        .setting("current_stt_model", json!("whisper-large-v3"))
        .await;
    fixture
        .setting(
            "ai_provider:stt:custom",
            json!({"type": "stt", "base_url": "http://192.168.1.2:8080/v1", "api_key": ""}),
        )
        .await;
    let custom_stt = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(custom_stt.provider, "custom");
    assert_eq!(custom_stt.params.base_url, "http://192.168.1.2:8080/v1");
    assert!(custom_stt.params.api_key.is_empty());

    has_secret.store(true, Ordering::SeqCst);
    fixture
        .setting(
            "ai_provider:stt:custom",
            json!({"type": "stt", "base_url": "http://public.example/v1", "api_key": ""}),
        )
        .await;
    assert!(services.capture(fixture.session.clone()).await.is_err());

    fixture
        .setting("current_stt_provider", json!("zoom_scribe"))
        .await;
    fixture
        .setting("current_stt_model", json!("zoom-scribe-multilingual"))
        .await;
    fixture
        .setting(
            "ai_provider:stt:zoom_scribe",
            json!({"type": "stt", "base_url": "https://scribe.example.com/scribe", "api_key": ""}),
        )
        .await;
    let zoom = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(
        zoom.params.base_url,
        "https://scribe.example.com/scribe?provider=zoom_scribe"
    );
    assert_eq!(
        owhisper_client::AdapterKind::from_url_and_languages(&zoom.params.base_url, &[], None),
        owhisper_client::AdapterKind::ZoomScribe
    );
    has_secret.store(false, Ordering::SeqCst);

    let models_dir = tempfile::tempdir().unwrap();
    let engines_dir = tempfile::tempdir().unwrap();
    let model_service = Arc::new(crate::product::local::models::ModelService::new(
        models_dir.path().to_owned(),
        crate::product::local::models::EngineResources {
            argmax: engines_dir.path().join("argmax"),
            llama_server: engines_dir.path().join("llama-server"),
            argmax_api_key: String::new(),
        },
    ));
    let real_models = model_service.clone();
    services.local = Arc::new(move |request| {
        let models = real_models.clone();
        Box::pin(async move {
            let model = crate::product::local::models::ModelService::resolve(&request.model)?;
            let cancel = CancellationToken::new();
            if request.batch {
                models.batch(model, cancel).await
            } else {
                models.start(model, cancel).await
            }
        })
    });
    for (provider, model_id, expected_url) in [
        (
            "soniqo",
            "soniqo-parakeet-streaming",
            anlg_transcribe_soniqo::LOCAL_BASE_URL,
        ),
        (
            "soniqo",
            "soniqo-parakeet-batch",
            anlg_transcribe_soniqo::LOCAL_BASE_URL,
        ),
        (
            "apple_speech",
            "apple-speech",
            anlg_transcribe_speechanalyzer::LOCAL_BASE_URL,
        ),
    ] {
        fixture
            .setting("current_stt_provider", json!(provider))
            .await;
        fixture.setting("current_stt_model", json!(model_id)).await;
        let model = crate::product::local::models::ModelService::resolve(model_id).unwrap();
        let state = model_service.state(model.clone()).await.unwrap();
        if state.installed {
            let config = services.capture(fixture.session.clone()).await.unwrap();
            assert_eq!(config.params.base_url, expected_url);
            let params = services
                .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
                .await
                .unwrap();
            assert_eq!(params.base_url, expected_url);
        } else {
            let Err(expected_error) = model_service
                .batch(model.clone(), desktop_runtime::CancellationToken::new())
                .await
            else {
                panic!("expected model service rejection for uninstalled {model_id}");
            };
            let capture = services.capture(fixture.session.clone()).await;
            let expected_error = match expected_error.to_string() {
                error if error == crate::product::local::models::MODEL_NOT_DOWNLOADED => {
                    assert_eq!(capture.unwrap().setup, Some(super::config::Setup::Model));
                    super::config::Setup::Model.message().to_owned()
                }
                error => {
                    let Err(capture_error) = capture else {
                        panic!("expected local capture error for uninstalled {model_id}");
                    };
                    assert_eq!(capture_error.to_string(), error);
                    error
                }
            };
            let Err(batch_error) = services
                .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
                .await
            else {
                panic!("expected local batch error for uninstalled {model_id}");
            };
            assert_eq!(batch_error.to_string(), expected_error);
        }
        assert!(!model_service.state(model).await.unwrap().running);
    }
    fixture.close().await;
}

#[test]
fn resolve_chunk_target_prefers_started_capture_before_tolerance() {
    let chunk = anlg_listener_core::actors::recorder::RecoveryAudioChunk {
        id: "10001-0-1000-0.mp3".into(),
        path: "10001-0-1000-0.mp3".into(),
        capture_started_at: 10_001,
        start_ms: 0,
        end_ms: 1000,
        audio_start_ms: 0,
    };
    let primary = super::recovery::CaptureTarget {
        transcript: "primary".into(),
        started: 20_000,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let inherited = vec![
        super::recovery::CaptureTarget {
            transcript: "older".into(),
            started: 10_000,
            provider: String::new(),
            model: String::new(),
            memo: String::new(),
            created_at: None,
            owner_user_id: String::new(),
            retained: true,
            exact_chunk_stamp: false,
            allow_legacy_pre_start: true,
            audio_only: None,
        },
        super::recovery::CaptureTarget {
            transcript: "newer".into(),
            started: 10_004,
            provider: String::new(),
            model: String::new(),
            memo: String::new(),
            created_at: None,
            owner_user_id: String::new(),
            retained: true,
            exact_chunk_stamp: false,
            allow_legacy_pre_start: true,
            audio_only: None,
        },
    ];
    let target = super::recovery::resolve_chunk_target(&chunk, &primary, &inherited).unwrap();
    assert_eq!(target.transcript.as_ref(), "older");

    let legacy_pre_start = anlg_listener_core::actors::recorder::RecoveryAudioChunk {
        id: "9900-0-1000-0.mp3".into(),
        path: "9900-0-1000-0.mp3".into(),
        capture_started_at: 9_900,
        start_ms: 0,
        end_ms: 1000,
        audio_start_ms: 0,
    };
    let backdated_retry = super::recovery::CaptureTarget {
        transcript: "retry".into(),
        started: 8_000,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let target =
        super::recovery::resolve_chunk_target(&legacy_pre_start, &backdated_retry, &inherited[..1])
            .unwrap();
    assert_eq!(target.transcript.as_ref(), "older");

    let legacy_post_start = anlg_listener_core::actors::recorder::RecoveryAudioChunk {
        id: "10050-0-1000-0.mp3".into(),
        path: "10050-0-1000-0.mp3".into(),
        capture_started_at: 10_050,
        start_ms: 0,
        end_ms: 1000,
        audio_start_ms: 0,
    };
    let legacy_primary = super::recovery::CaptureTarget {
        transcript: "legacy-primary".into(),
        started: 10_000,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: false,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    let target =
        super::recovery::resolve_chunk_target(&legacy_post_start, &legacy_primary, &[]).unwrap();
    assert_eq!(target.transcript.as_ref(), "legacy-primary");
}

#[tokio::test]
async fn startup_recovery_finalizes_already_repaired_inherited_transcript_on_retry() {
    let fixture = Fixture::new().await;
    let inherited_id: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let other_missing_inherited: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    fixture
        .sql(
            "INSERT INTO transcripts (id, session_id, owner_user_id, workspace_id, source, provider, model, started_at_ms, memo, created_at) SELECT ?, id, owner_user_id, workspace_id, 'live_capture', '', '', 1000, '', '2026-11-26T00:00:00Z' FROM sessions WHERE id = ?",
            vec![json!(inherited_id), json!(fixture.session)],
        )
        .await;
    let key = format!("capture_lifecycle_pending:{}", fixture.session.0);
    fixture
        .setting(
            &key,
            json!({
                "version": 1,
                "sessionId": fixture.session,
                "transcriptId": fixture.transcript,
                "retainAudio": true,
                "startedAt": 2000,
                "inheritedCaptures": [
                    { "transcriptId": inherited_id, "startedAt": 1000 },
                    { "transcriptId": other_missing_inherited, "startedAt": 1500 },
                ],
            }),
        )
        .await;
    let resolver: super::recovery::RecoveryResolver =
        Arc::new(|_, _| Box::pin(async { Err(super::model::failure("unused")) }));
    let reports = super::recovery::recover_startup(
        &fixture.runtime,
        fixture.directory.clone(),
        Activities::default(),
        resolver,
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    reports[0].result.as_ref().unwrap();
    let rows = fixture
        .sql(
            "SELECT ended_at_ms FROM transcripts WHERE id = ?",
            vec![json!(inherited_id)],
        )
        .await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0]["ended_at_ms"].is_null());
    assert!(
        fixture
            .sql(
                "SELECT id FROM transcripts WHERE id = ?",
                vec![json!(other_missing_inherited)],
            )
            .await
            .is_empty()
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_chatgpt_plan_connection_summarizes_and_answers_chat_with_local_tools() {
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let server = MockServer::start().await;
    fixture
        .setting("current_llm_provider", json!("chatgpt"))
        .await;
    fixture
        .setting("current_llm_model", json!("gpt-plan"))
        .await;
    fixture
        .setting(
            "ai_provider:llm:chatgpt",
            json!({"base_url": format!("{}/v1", server.uri())}),
        )
        .await;
    let credential = super::subscription::serialize(&super::subscription::Credential {
        kind: "oauth".into(),
        refresh: "plan-refresh".into(),
        access: "plan-access".into(),
        expires: u64::MAX,
        account_id: Some("user-sub".into()),
        reauth_required: None,
        client_id: Some("oaiapp_test".into()),
    })
    .unwrap();
    let mut services = fixture.providers(&server.uri());
    services.secret = Arc::new(move |_, slot| {
        let credential = credential.clone();
        Box::pin(async move { Ok((slot == "chatgpt").then_some(credential)) })
    });
    let stream = |events: &[Value]| {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(
                events
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect::<String>(),
            )
    };
    let views = services.ai_services(Arc::new(|_| false)).unwrap();

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer plan-access"))
        .respond_with(stream(&[
            json!({"type": "response.output_text.delta", "delta": "## Plan summary"}),
            json!({"type": "response.completed", "response": {}}),
        ]))
        .expect(1)
        .mount(&server)
        .await;
    let (summary, context) = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap()
        .summary
        .unwrap();
    views
        .ai
        .summarize(summary, context, CancellationToken::new(), Arc::new(|_| {}))
        .await
        .unwrap();
    let summarized = &server.received_requests().await.unwrap()[0];
    let body: Value = serde_json::from_slice(&summarized.body).unwrap();
    assert_eq!(
        (&body["store"], &body["stream"]),
        (&json!(false), &json!(true))
    );
    assert!(!summarized.headers.contains_key("originator"));
    server.reset().await;

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_string_contains("function_call_output"))
        .respond_with(stream(&[
            json!({"type": "response.output_text.delta", "delta": "One meeting so far."}),
            json!({"type": "response.completed", "response": {}}),
        ]))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_string_contains(r#""type":"namespace""#))
        .respond_with(stream(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": {
                "type": "function_call", "call_id": "call_plan", "name": "list_meetings",
                "namespace": "anarlog", "arguments": "{}"
            }}),
            json!({"type": "response.completed", "response": {}}),
        ]))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let context = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap();
    let chat = views
        .ai
        .chat(fixture.session.clone(), context.group)
        .unwrap();
    let reply = chat
        .send(
            Message {
                id: "plan-user".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "How many meetings do I have?".into(),
                }],
            },
            context.history,
            None,
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(
        reply
            .parts
            .iter()
            .any(|part| matches!(part, Part::Text { text } if text == "One meeting so far."))
    );
    let followup = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
        .find(|body| body.to_string().contains("function_call_output"))
        .unwrap();
    let call = followup["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(
        (&call["name"], &call["namespace"], &call["call_id"]),
        (
            &json!("list_meetings"),
            &json!("anarlog"),
            &json!("call_plan")
        )
    );
    let output = followup["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["call_id"], "call_plan");
    let meetings: Value = serde_json::from_str(output["output"].as_str().unwrap()).unwrap();
    assert!(meetings.get("error").is_none(), "{meetings}");
    assert!(
        meetings["meetings"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{meetings}"
    );
    drop(chat);
    drop(views);
    fixture.close().await;
}

#[tokio::test]
async fn litellm_voice_uses_the_intelligence_gateway_and_keeps_its_key_on_that_gateway() {
    use super::config::ProviderKind;

    let fixture = Fixture::new().await;
    fixture.setting("ai_language", json!("en")).await;
    let reads: Arc<std::sync::Mutex<Vec<ProviderKind>>> = Arc::default();
    let stored = Arc::new(std::sync::Mutex::new(super::litellm::bind_key(
        "https://gw.example.com/litellm/v1",
        "sk-virtual-fixture",
    )));
    let mut services = fixture.providers("http://127.0.0.1:9");
    {
        let (reads, stored) = (reads.clone(), stored.clone());
        services.secret = Arc::new(move |kind, _| {
            reads.lock().unwrap().push(kind);
            let stored = stored.lock().unwrap().clone();
            Box::pin(async move { Ok(stored) })
        });
    }
    let gateway = |base: &str| json!({"type": "llm", "base_url": base, "api_key": ""});
    fixture
        .setting("current_stt_provider", json!("litellm"))
        .await;
    fixture
        .setting("current_stt_model", json!("team-transcribe"))
        .await;
    fixture
        .setting("current_llm_provider", json!("litellm"))
        .await;
    fixture
        .setting("current_llm_model", json!("team-summary"))
        .await;
    let error = services
        .capture(fixture.session.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), super::litellm::NEEDS_GATEWAY);

    fixture
        .setting(
            "ai_provider:llm:litellm",
            gateway("https://gw.example.com/litellm/v1"),
        )
        .await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.provider, "litellm");
    assert_eq!(capture.params.base_url, "https://gw.example.com/litellm/v1");
    assert_eq!(capture.params.api_key, "sk-virtual-fixture");
    assert_eq!(
        capture.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Batch
    );
    let batch = services
        .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
        .await
        .unwrap();
    assert!(matches!(
        batch.provider,
        anlg_listener2_core::BatchProvider::LiteLlm
    ));
    assert_eq!(batch.model.as_deref(), Some("team-transcribe"));
    assert!(matches!(
        super::config::batch_provider("litellm", "local-file"),
        Ok(anlg_listener2_core::BatchProvider::LiteLlm)
    ));
    assert!(
        reads
            .lock()
            .unwrap()
            .iter()
            .all(|kind| *kind == ProviderKind::Llm)
    );

    let llm_key = |base: &'static str| {
        let services = &services;
        let fixture = &fixture;
        async move {
            fixture
                .setting("ai_provider:llm:litellm", gateway(base))
                .await;
            let prefs = super::config::preferences(&fixture.runtime).await.unwrap();
            services
                .connection(&prefs, ProviderKind::Llm, false)
                .await
                .map(|connection| connection.api_key)
                .map_err(|error| error.to_string())
        }
    };
    assert_eq!(
        llm_key("https://gw.example.com/litellm/").await,
        Ok("sk-virtual-fixture".into())
    );
    let refused = Err(super::litellm::KEY_FOR_OTHER_GATEWAY.to_owned());
    assert_eq!(llm_key("https://gw.example.com/v1").await, refused);
    assert_eq!(
        llm_key("https://other.example.net/litellm/v1").await,
        refused
    );
    let error = services
        .capture(fixture.session.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), super::litellm::KEY_FOR_OTHER_GATEWAY);

    for (base, expected) in [
        ("https://gw.example.org/litellm/v1", refused.clone()),
        (
            "https://gw.example.com/litellm/v1",
            Ok("sk-virtual-fixture".into()),
        ),
    ] {
        for table in ["managed_app_settings", "app_settings"] {
            fixture
                .sql(
                    &format!("INSERT OR REPLACE INTO {table} (id, value_json) VALUES (?, ?)"),
                    vec![
                        json!("ai_provider:llm:litellm"),
                        json!(gateway(base).to_string()),
                    ],
                )
                .await;
        }
        let prefs = super::config::preferences(&fixture.runtime).await.unwrap();
        let key = services
            .connection(&prefs, ProviderKind::Llm, false)
            .await
            .map(|connection| connection.api_key)
            .map_err(|error| error.to_string());
        assert_eq!(key, expected, "{base}");
    }

    *stored.lock().unwrap() = Some("sk-unbound".into());
    let prefs = super::config::preferences(&fixture.runtime).await.unwrap();
    let error = services
        .connection(&prefs, ProviderKind::Llm, false)
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), super::litellm::KEY_FOR_OTHER_GATEWAY);
    fixture.close().await;
}

#[tokio::test]
async fn openrouter_summarizes_and_streams_chat_without_choosing_routes_for_the_user() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let server = MockServer::start().await;
    fixture
        .setting("current_llm_provider", json!("openrouter"))
        .await;
    fixture
        .setting("current_llm_model", json!("anthropic/claude-sonnet-5"))
        .await;
    fixture
        .setting(
            "ai_provider:llm:openrouter",
            json!({"base_url": format!("{}/api/v1", server.uri())}),
        )
        .await;
    let services = fixture.providers(&server.uri());
    let stream = |text: &str| {
        let delta = json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]});
        let stop = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                ": OPENROUTER PROCESSING\n\ndata: {delta}\n\n: OPENROUTER PROCESSING\n\ndata: {stop}\n\ndata: [DONE]\n\n"
            ))
    };
    let views = services.ai_services(Arc::new(|_| false)).unwrap();

    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(stream("## OpenRouter summary"))
        .expect(1)
        .mount(&server)
        .await;
    let (summary, context) = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap()
        .summary
        .unwrap();
    let saved = views
        .ai
        .summarize(summary, context, CancellationToken::new(), Arc::new(|_| {}))
        .await
        .unwrap();
    assert!(saved.body.contains("OpenRouter summary"));
    let reopened = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap()
        .summary
        .unwrap()
        .0;
    assert!(reopened.body.contains("OpenRouter summary"));
    server.reset().await;

    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .respond_with(stream("Streamed through OpenRouter."))
        .expect(1)
        .mount(&server)
        .await;
    let context = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap();
    let chat = views
        .ai
        .chat(fixture.session.clone(), context.group)
        .unwrap();
    let reply = chat
        .send(
            Message {
                id: "openrouter-user".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "What did we decide?".into(),
                }],
            },
            context.history,
            None,
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(
        reply.parts.iter().any(
            |part| matches!(part, Part::Text { text } if text == "Streamed through OpenRouter.")
        )
    );
    let request: Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(request["model"], "anthropic/claude-sonnet-5");
    assert_eq!(request["stream"], true);
    for chosen_for_user in ["provider", "models", "route"] {
        assert!(request.get(chosen_for_user).is_none(), "{chosen_for_user}");
    }
    server.reset().await;

    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "No endpoints found matching your data policy for sk-or-v1-fixture: What did we decide?"}
        })))
        .mount(&server)
        .await;
    let context = super::context::load(&fixture.runtime, fixture.session.clone())
        .await
        .unwrap();
    let error = chat
        .send(
            Message {
                id: "openrouter-user-2".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "What did we decide?".into(),
                }],
            },
            context.history,
            None,
            Arc::new(|_| {}),
        )
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("privacy, provider and region settings"),
        "{error}"
    );
    assert!(!error.contains("sk-or") && !error.contains("What did we decide"));
    drop(chat);
    drop(views);
    fixture.close().await;
}

#[tokio::test]
async fn openrouter_voice_uses_the_intelligence_key_only_when_shared_picked_and_after_recording() {
    use super::config::ProviderKind;

    let fixture = Fixture::new().await;
    fixture.setting("ai_language", json!("en")).await;
    let mut services = fixture.providers("http://127.0.0.1:9");
    services.secret = Arc::new(|kind, provider| {
        Box::pin(async move {
            Ok((kind == ProviderKind::Llm && provider == "openrouter")
                .then(|| "sk-or-v1-fixture".to_owned()))
        })
    });
    fixture
        .setting(
            "ai_provider:llm:openrouter",
            json!({"base_url": "https://eu.openrouter.ai/api/v1"}),
        )
        .await;
    fixture
        .setting("current_llm_provider", json!("openrouter"))
        .await;
    fixture
        .setting("current_llm_model", json!("anthropic/claude-sonnet-5"))
        .await;
    fixture
        .setting("current_stt_provider", json!("deepgram"))
        .await;
    fixture.setting("current_stt_model", json!("nova-3")).await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.setup, Some(super::config::Setup::ApiKey));
    assert_ne!(capture.provider, "openrouter");
    assert!(capture.params.api_key.is_empty());

    fixture
        .setting("current_stt_provider", json!("openrouter"))
        .await;
    fixture
        .setting("current_stt_model", json!("openai/whisper-large-v3"))
        .await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.setup, Some(super::config::Setup::ApiKey));
    assert!(capture.params.api_key.is_empty());

    fixture
        .setting(
            "ai_provider:stt:openrouter",
            json!({"base_url": "", super::openrouter::SHARED: true}),
        )
        .await;
    let capture = services.capture(fixture.session.clone()).await.unwrap();
    assert_eq!(capture.provider, "openrouter");
    assert_eq!(capture.params.base_url, "https://eu.openrouter.ai/api/v1");
    assert_eq!(capture.params.api_key, "sk-or-v1-fixture");
    assert_eq!(
        capture.params.effective_transcription_mode(),
        anlg_listener_core::TranscriptionMode::Batch
    );
    let batch = services
        .batch(fixture.session.clone(), PathBuf::from("meeting.wav"))
        .await
        .unwrap();
    assert!(matches!(
        batch.provider,
        anlg_listener2_core::BatchProvider::OpenRouter
    ));
    assert_eq!(batch.base_url, "https://eu.openrouter.ai/api/v1");
    assert_eq!(batch.api_key, "sk-or-v1-fixture");
    assert_eq!(batch.model.as_deref(), Some("openai/whisper-large-v3"));
    fixture.close().await;
}
