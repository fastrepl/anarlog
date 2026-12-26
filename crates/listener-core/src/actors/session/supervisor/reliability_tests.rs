use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use ractor::{Actor, ActorProcessingErr, ActorRef, ActorStatus, registry};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::tests::{SessionStopProbe, test_ctx, test_state};
use super::{SessionActor, SessionMsg, children};
use crate::actors::{
    ListenerActor, ListenerAudioResult, ListenerMsg, RecMsg, RecorderActor, SourceActor,
};
use crate::{
    ListenerRuntime, SessionDataEvent, SessionErrorEvent, SessionLifecycleEvent,
    SessionProgressEvent,
};

struct FinalizationGate;

#[ractor::async_trait]
impl Actor for FinalizationGate {
    type Msg = ();
    type State = (Option<oneshot::Sender<()>>, Option<oneshot::Receiver<()>>);
    type Arguments = Self::State;

    async fn pre_start(
        &self,
        _myself: ActorRef<()>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(args)
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<()>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _ = state.0.take().unwrap().send(());
        state.1.take().unwrap().await?;
        Ok(())
    }
}

async fn record_audio(recorder: &ractor::ActorCell) {
    let recorder: ActorRef<RecMsg> = recorder.clone().into();
    let audio = Arc::from(vec![0.1_f32; crate::actors::SAMPLE_RATE as usize]);
    assert_eq!(
        ractor::call_t!(recorder, RecMsg::AudioSingle, 1000, audio).unwrap(),
        crate::actors::RecorderEnqueueResult::Accepted,
    );
}

#[tokio::test]
async fn shutdown_waits_for_a_recorder_that_stopped_first_without_hanging() {
    for (exits_first, fails) in [(false, false), (false, true), (true, false), (true, true)] {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (recorder, recorder_task) =
            Actor::spawn(None, FinalizationGate, (Some(entered_tx), Some(release_rx)))
                .await
                .unwrap();
        let mut state = test_state(test_ctx());
        state.recorder = super::RecorderSlot::Running(recorder.get_cell());
        recorder.stop(Some("audio_storage_backpressure".into()));
        timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let finish = || {
            if fails {
                drop(release_tx);
            } else {
                release_tx.send(()).unwrap();
            }
        };
        let shutdown = children::shutdown_children(&mut state, "session_stop");
        tokio::pin!(shutdown);
        if exits_first {
            finish();
            recorder_task.await.unwrap();
        } else {
            assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
            finish();
        }
        timeout(Duration::from_secs(5), shutdown).await.unwrap();
        assert_eq!(recorder.get_status(), ActorStatus::Stopped);
    }
}

#[tokio::test]
async fn next_recorder_runs_while_previous_listener_finalizes() {
    let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(2).await;
    let vault = tempfile::tempdir().unwrap();
    let (supervisor, supervisor_task) = Actor::spawn(None, SessionStopProbe, ()).await.unwrap();
    let mut previous_ctx = test_ctx();
    previous_ctx.app_dir = vault.path().to_path_buf();
    previous_ctx.params.session_id = uuid::Uuid::new_v4().to_string();
    let recorder = children::spawn_recorder(supervisor.get_cell(), &previous_ctx)
        .await
        .unwrap();
    record_audio(&recorder).await;
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (listener, listener_task) =
        Actor::spawn(None, FinalizationGate, (Some(entered_tx), Some(release_rx)))
            .await
            .unwrap();
    let mut previous = test_state(previous_ctx);
    previous.recorder = super::RecorderSlot::Running(recorder.clone());
    previous.listener = super::ListenerSlot::Attached {
        cell: listener.get_cell(),
        mic_isolated: false,
    };
    let shutdown =
        tokio::spawn(
            async move { children::shutdown_children(&mut previous, "session_stop").await },
        );
    timeout(Duration::from_secs(5), entered_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recorder.get_status(), ActorStatus::Running);

    let mut next_ctx = test_ctx();
    next_ctx.app_dir = vault.path().to_path_buf();
    next_ctx.params.session_id = uuid::Uuid::new_v4().to_string();
    let (next_supervisor, next_supervisor_task) =
        Actor::spawn(None, SessionStopProbe, ()).await.unwrap();
    let next_recorder = children::spawn_recorder(next_supervisor.get_cell(), &next_ctx)
        .await
        .expect("previous finalization must not reserve the next meeting's recorder");
    record_audio(&next_recorder).await;
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    listener_task.await.unwrap();
    assert_eq!(next_recorder.get_status(), ActorStatus::Running);
    record_audio(&next_recorder).await;
    next_recorder
        .stop_and_wait(None, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(
        vault
            .path()
            .join(&next_ctx.params.session_id)
            .join("audio.mp3")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    supervisor.stop(None);
    next_supervisor.stop(None);
    supervisor_task.await.unwrap();
    next_supervisor_task.await.unwrap();
}

struct TranscriptRuntime {
    events: mpsc::UnboundedSender<SessionDataEvent>,
}

impl anlg_storage::StorageRuntime for TranscriptRuntime {
    fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
        Ok(std::env::temp_dir())
    }
    fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
        Ok(std::env::temp_dir())
    }
}

impl ListenerRuntime for TranscriptRuntime {
    fn emit_lifecycle(&self, _event: SessionLifecycleEvent) {}
    fn emit_progress(&self, _event: SessionProgressEvent) {}
    fn emit_error(&self, _event: SessionErrorEvent) {}
    fn emit_data(&self, event: SessionDataEvent) {
        let _ = self.events.send(event);
    }
}

fn response(word: &str, is_final: bool) -> Message {
    let raw = serde_json::json!({
        "type": "Results", "start": 0.0, "duration": 1.0,
        "is_final": is_final, "speech_final": is_final, "from_finalize": false,
        "channel_index": [0, 2],
        "channel": {"alternatives": [{"transcript": format!("{word} speech"), "confidence": 1.0,
            "words": [
                {"word": word, "start": 0.0, "end": 0.5, "confidence": 1.0, "speaker": 0},
                {"word": "speech", "start": 0.5, "end": 1.0, "confidence": 1.0, "speaker": 0}
            ]}]},
        "metadata": {"request_id": "test", "model_uuid": "test", "model_info": {"name": "test", "version": "1", "arch": "test"}}
    });
    Message::Text(raw.to_string().into())
}

async fn wait_for_word(events: &mut mpsc::UnboundedReceiver<SessionDataEvent>, word: &str) {
    timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let SessionDataEvent::TranscriptDelta { delta, .. } = event
                && delta
                    .new_words
                    .iter()
                    .any(|value| value.text.trim() == word)
            {
                return;
            }
        }
        panic!("transcript event channel closed before {word}");
    })
    .await
    .expect("finalized transcript should resume");
}

async fn wait_for_listener(
    session_id: &str,
    previous_id: Option<ractor::ActorId>,
) -> ActorRef<ListenerMsg> {
    timeout(Duration::from_secs(15), async {
        loop {
            if let Some(actor) = registry::where_is(ListenerActor::name(session_id))
                && actor.get_status() == ActorStatus::Running
                && Some(actor.get_id()) != previous_id
            {
                return actor.into();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("listener should connect automatically")
}

async fn send_audio(listener: &ActorRef<ListenerMsg>) {
    let audio = Bytes::from(
        1000_i16
            .to_le_bytes()
            .repeat(crate::actors::SAMPLE_RATE as usize),
    );
    assert_eq!(
        ractor::call_t!(listener, ListenerMsg::AudioDual, 1000, audio.clone(), audio).unwrap(),
        ListenerAudioResult::Accepted
    );
}

#[derive(Clone, Copy)]
enum StreamFailure {
    Silent,
    Unfinalized,
    RepeatedFinal,
}

#[tokio::test]
#[allow(
    clippy::result_large_err,
    reason = "Tungstenite requires an unboxed HTTP response in handshake callbacks"
)]
async fn refreshed_credentials_resume_live_transcription_after_authentication_failure() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(1).await;
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let (rejected_tx, rejected_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = socket.accept().await.unwrap();
        let rejected = tokio_tungstenite::accept_hdr_async(
            stream,
            |request: &Request, _response: Response| {
                assert_eq!(request.headers()["authorization"], "Bearer test-key");
                Err(Response::builder()
                    .status(401)
                    .body(Some("Expired".into()))
                    .unwrap())
            },
        )
        .await;
        assert!(rejected.is_err());
        rejected_tx.send(()).unwrap();
        let (stream, _) = socket.accept().await.unwrap();
        let mut ws =
            tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
                assert_eq!(request.headers()["authorization"], "Bearer refreshed-token");
                Ok(response)
            })
            .await
            .unwrap();
        while let Some(Ok(message)) = ws.next().await {
            match message {
                Message::Binary(_) => {
                    ws.send(response("recovered", true)).await.unwrap();
                }
                Message::Text(text) if text.contains("Finalize") => {
                    let _ = ws.close(None).await;
                    break;
                }
                _ => {}
            }
        }
    });
    let vault = tempfile::tempdir().unwrap();
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let mut ctx = test_ctx();
    ctx.runtime = Arc::new(TranscriptRuntime { events: events_tx });
    ctx.app_dir = vault.path().to_path_buf();
    ctx.params.session_id = uuid::Uuid::new_v4().to_string();
    ctx.params.base_url = format!("http://{address}/stt");
    ctx.params.model = "cloud".into();
    ctx.params.retain_audio = Some(false);
    let session_id = ctx.params.session_id.clone();
    let (supervisor, supervisor_task) = Actor::spawn(None, SessionActor, ctx).await.unwrap();
    timeout(Duration::from_secs(10), rejected_rx)
        .await
        .unwrap()
        .unwrap();
    let recorder = registry::where_is(RecorderActor::name(&session_id)).unwrap();
    record_audio(&recorder).await;
    supervisor
        .cast(SessionMsg::UpdateCredentials("refreshed-token".into()))
        .unwrap();
    let listener = wait_for_listener(&session_id, None).await;
    send_audio(&listener).await;
    wait_for_word(&mut events, "recovered").await;
    assert_eq!(
        registry::where_is(RecorderActor::name(&session_id))
            .unwrap()
            .get_id(),
        recorder.get_id()
    );
    supervisor.cast(SessionMsg::Shutdown).unwrap();
    timeout(Duration::from_secs(10), supervisor_task)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let session_dir = vault.path().join(&session_id);
    let chunks = crate::actors::recorder::list_recovery_chunks(&session_dir).unwrap();
    assert_eq!(chunks.len(), 1);
    assert!(!crate::actors::recorder::delete_transcribed_capture_audio(&session_dir).unwrap());

    for chunk in chunks {
        crate::actors::recorder::acknowledge_recovery_chunk(&session_dir, &chunk.id).unwrap();
    }
    assert!(crate::actors::recorder::delete_transcribed_capture_audio(&session_dir).unwrap());
    assert!(
        crate::actors::recorder::list_recovery_chunks(&session_dir)
            .unwrap()
            .is_empty()
    );
    assert!(!session_dir.join("audio.mp3").exists());
}

#[tokio::test]
async fn live_words_resume_after_stalled_streams_without_restarting_recorder() {
    let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(1).await;
    for failure in [
        StreamFailure::Silent,
        StreamFailure::Unfinalized,
        StreamFailure::RepeatedFinal,
    ] {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for connection in 0..2 {
                let (stream, _) = socket.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();
                let mut first_audio = true;
                while let Some(Ok(message)) = ws.next().await {
                    match message {
                        Message::Binary(_) => {
                            if first_audio || connection == 1 {
                                ws.send(response(
                                    if connection == 0 { "before" } else { "after" },
                                    true,
                                ))
                                .await
                                .unwrap();
                                first_audio = false;
                            } else {
                                let update = match failure {
                                    StreamFailure::Silent => None,
                                    StreamFailure::Unfinalized => {
                                        Some(response("unfinished", false))
                                    }
                                    StreamFailure::RepeatedFinal => Some(response("before", true)),
                                };
                                if let Some(update) = update
                                    && ws.send(update).await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Message::Text(text) if text.contains("Finalize") => {
                            let _ = ws.close(None).await;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        });
        let vault = tempfile::tempdir().unwrap();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let mut ctx = test_ctx();
        ctx.runtime = Arc::new(TranscriptRuntime { events: events_tx });
        ctx.app_dir = vault.path().to_path_buf();
        ctx.params.session_id = uuid::Uuid::new_v4().to_string();
        ctx.params.base_url = format!("http://{address}/stt");
        ctx.params.model = "cloud".to_string();
        let session_id = ctx.params.session_id.clone();
        let (supervisor, supervisor_task) = Actor::spawn(None, SessionActor, ctx).await.unwrap();
        let listener = wait_for_listener(&session_id, None).await;
        let recorder = registry::where_is(RecorderActor::name(&session_id)).unwrap();
        let source = registry::where_is(SourceActor::name(&session_id)).unwrap();
        record_audio(&recorder).await;
        send_audio(&listener).await;
        wait_for_word(&mut events, "before").await;

        match failure {
            StreamFailure::Unfinalized => {
                for _ in 0..89 {
                    send_audio(&listener).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            StreamFailure::Silent => {
                tokio::time::sleep(Duration::from_secs(30)).await;
                for _ in 0..4 {
                    send_audio(&listener).await;
                }
            }
            StreamFailure::RepeatedFinal => {
                for _ in 0..5 {
                    send_audio(&listener).await;
                    tokio::time::sleep(Duration::from_secs(6)).await;
                }
            }
        }
        send_audio(&listener).await;
        let recovered = wait_for_listener(&session_id, Some(listener.get_id())).await;
        assert_eq!(
            registry::where_is(RecorderActor::name(&session_id))
                .unwrap()
                .get_id(),
            recorder.get_id()
        );
        assert_eq!(
            registry::where_is(SourceActor::name(&session_id))
                .unwrap()
                .get_id(),
            source.get_id()
        );
        assert_eq!(recorder.get_status(), ActorStatus::Running);
        record_audio(&recorder).await;
        send_audio(&recovered).await;
        wait_for_word(&mut events, "after").await;
        supervisor.cast(SessionMsg::Shutdown).unwrap();
        timeout(Duration::from_secs(10), supervisor_task)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert!(
            vault
                .path()
                .join(&session_id)
                .join("audio.mp3")
                .metadata()
                .unwrap()
                .len()
                > 0
        );
    }
}

#[tokio::test]
async fn stop_during_source_restart_backoff_finishes_promptly() {
    let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(1).await;
    let vault = tempfile::tempdir().unwrap();
    let mut ctx = test_ctx();
    ctx.app_dir = vault.path().to_path_buf();
    ctx.params.session_id = uuid::Uuid::new_v4().to_string();
    ctx.requested_transcription_mode = crate::TranscriptionMode::Batch;
    ctx.params.transcription_mode = crate::TranscriptionMode::Batch;
    let session_id = ctx.params.session_id.clone();
    let (supervisor, supervisor_task) = Actor::spawn(None, SessionActor, ctx).await.unwrap();
    let source = registry::where_is(SourceActor::name(&session_id)).unwrap();
    source
        .stop_and_wait(Some("capture_failed".into()), Some(Duration::from_secs(5)))
        .await
        .unwrap();

    let stop_requested = std::time::Instant::now();
    supervisor.cast(SessionMsg::Shutdown).unwrap();
    timeout(Duration::from_secs(10), supervisor_task)
        .await
        .unwrap()
        .unwrap();
    let stopped_after = stop_requested.elapsed();
    assert!(
        stopped_after < Duration::from_millis(800),
        "{stopped_after:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum BackoffListenerWork {
    LanguageChange,
    CredentialRefresh,
}

#[tokio::test]
#[allow(
    clippy::result_large_err,
    reason = "Tungstenite requires an unboxed HTTP response in handshake callbacks"
)]
async fn source_restarts_on_time_while_listener_work_waits_for_it() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(1).await;
    for work in [
        BackoffListenerWork::LanguageChange,
        BackoffListenerWork::CredentialRefresh,
    ] {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for connection in 0.. {
                let Ok((stream, _)) = socket.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let ws = match (work, connection) {
                        (BackoffListenerWork::CredentialRefresh, 0) => {
                            let _ = tokio_tungstenite::accept_hdr_async(
                                stream,
                                |_: &Request, _: Response| {
                                    Err(Response::builder()
                                        .status(401)
                                        .body(Some("Expired".into()))
                                        .unwrap())
                                },
                            )
                            .await;
                            return;
                        }
                        (BackoffListenerWork::CredentialRefresh, _) => {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            accept_async(stream).await
                        }
                        (BackoffListenerWork::LanguageChange, _) => accept_async(stream).await,
                    };
                    let Ok(mut ws) = ws else {
                        return;
                    };
                    let answers_finalize =
                        !matches!((work, connection), (BackoffListenerWork::LanguageChange, 0));
                    while let Some(Ok(message)) = ws.next().await {
                        if answers_finalize
                            && matches!(&message, Message::Text(text) if text.contains("Finalize"))
                        {
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                });
            }
        });
        let vault = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx();
        ctx.app_dir = vault.path().to_path_buf();
        ctx.params.session_id = uuid::Uuid::new_v4().to_string();
        ctx.params.base_url = format!("http://{address}/stt");
        ctx.params.model = "cloud".into();
        ctx.params.languages = vec![anlg_language::ISO639::En.into()];
        let session_id = ctx.params.session_id.clone();
        let (supervisor, supervisor_task) = Actor::spawn(None, SessionActor, ctx).await.unwrap();
        let listener = match work {
            BackoffListenerWork::LanguageChange => {
                Some(wait_for_listener(&session_id, None).await.get_id())
            }
            BackoffListenerWork::CredentialRefresh => None,
        };
        let source = registry::where_is(SourceActor::name(&session_id)).unwrap();
        source
            .stop_and_wait(Some("capture_failed".into()), Some(Duration::from_secs(5)))
            .await
            .unwrap();
        let failed_at = std::time::Instant::now();

        let message = match work {
            BackoffListenerWork::LanguageChange => {
                SessionMsg::UpdateConfig(crate::actors::SessionConfigUpdate {
                    session_id: session_id.clone(),
                    languages: vec![anlg_language::ISO639::Ko.into()],
                    participant_human_ids: vec![],
                    self_human_id: None,
                    speaker_assignments: vec![],
                })
            }
            BackoffListenerWork::CredentialRefresh => {
                SessionMsg::UpdateCredentials("refreshed-token".into())
            }
        };
        supervisor.cast(message).unwrap();
        let restarted = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(actor) = registry::where_is(SourceActor::name(&session_id))
                    && actor.get_status() == ActorStatus::Running
                    && actor.get_id() != source.get_id()
                {
                    return failed_at.elapsed();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the source should restart after its backoff");
        assert!(
            restarted >= Duration::from_millis(900) && restarted < Duration::from_millis(2500),
            "{work:?}: {restarted:?}"
        );
        wait_for_listener(&session_id, listener).await;

        supervisor.cast(SessionMsg::Shutdown).unwrap();
        timeout(Duration::from_secs(20), supervisor_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }
}
