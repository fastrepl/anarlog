use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use owhisper_client::StreamingBatchStream;
use owhisper_interface::batch_stream::BatchStreamEvent;
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort, rpc::CallResult};
use tokio::sync::oneshot;
use tracing::Instrument;

use super::super::accumulator::StreamBatchAccumulator;
use super::super::{
    BatchParams, BatchRunOutput, format_user_friendly_error, log_batch_failure, session_span,
};
use super::ProgressiveProvider;
use super::bootstrap::{ProviderJob, run_provider_task};
use crate::{BatchEvent, BatchRuntime};

const PROVIDER_RESPONSE_ACK_TIMEOUT: Duration = Duration::from_secs(1);
const STREAM_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const TASK_PANICKED: &str = "Transcription failed (internal task error).";

type ProviderTask =
    Box<dyn FnOnce(ActorRef<BatchMsg>, oneshot::Receiver<()>) -> BoxFuture<'static, ()> + Send>;

pub(super) async fn run_progressive_batch(
    runtime: Arc<dyn BatchRuntime>,
    params: BatchParams,
    listen_params: owhisper_interface::ListenParams,
    progressive_provider: ProgressiveProvider,
) -> crate::Result<BatchRunOutput> {
    let span = session_span(&params.session_id);
    let job = ProviderJob {
        provider: progressive_provider,
        file_path: params.file_path,
        base_url: params.base_url,
        api_key: params.api_key,
        listen_params,
        response_timeout: runtime.response_timeout(),
    };
    let task: ProviderTask =
        Box::new(|myself, shutdown_rx| run_provider_task(job, myself, shutdown_rx).boxed());
    run_batch_actor(
        runtime,
        params.session_id,
        progressive_provider.label(),
        task,
    )
    .instrument(span)
    .await
}

async fn run_batch_actor(
    runtime: Arc<dyn BatchRuntime>,
    session_id: String,
    provider: &'static str,
    task: ProviderTask,
) -> crate::Result<BatchRunOutput> {
    let (start, start_rx) = oneshot::channel();
    let (done, done_rx) = oneshot::channel();
    let run = Run::Starting { start, done };
    let batch = BatchRun {
        runtime,
        session_id,
        provider,
        run,
    };

    let batch_ref = match Actor::spawn(None, BatchActor, (batch, task)).await {
        Ok((batch_ref, _)) => {
            tracing::info!("batch actor spawned successfully");
            batch_ref
        }
        Err(err) => {
            let raw_error = format!("{err:?}");
            let message = format_user_friendly_error(&raw_error);
            log_batch_failure("progressive_actor_spawn", &raw_error);
            return Err(crate::BatchFailure::ProgressiveActorSpawnFailed {
                provider: provider.to_string(),
                message,
            }
            .into());
        }
    };

    struct StopGuard(Option<ActorRef<BatchMsg>>);

    impl Drop for StopGuard {
        fn drop(&mut self) {
            if let Some(actor) = self.0.take() {
                actor.stop(Some("listener2-core: run_batch dropped".to_string()));
            }
        }
    }

    let mut stop_guard = StopGuard(Some(batch_ref));

    match start_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            log_batch_failure("progressive_actor_start", &err.to_string());
            return Err(err);
        }
        Err(_) => {
            tracing::warn!("batch actor start notifier dropped before reporting result");
            return Err(crate::BatchFailure::ProgressiveStartCancelled.into());
        }
    }

    match done_rx.await {
        Ok(Ok(output)) => {
            stop_guard.0 = None;
            Ok(output)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(crate::BatchFailure::ProgressiveFinishedWithoutStatus.into()),
    }
}

fn is_completion_event(event: &BatchStreamEvent) -> bool {
    matches!(
        event,
        BatchStreamEvent::Result { .. } | BatchStreamEvent::Terminal { .. }
    )
}

fn provider_error_from_event(event: &BatchStreamEvent) -> Option<(&str, &str, Option<i32>)> {
    let BatchStreamEvent::Error {
        provider,
        error_message,
        error_code,
    } = event
    else {
        return None;
    };

    Some((provider.as_str(), error_message.as_str(), *error_code))
}

pub(super) enum BatchMsg {
    Started(RpcReplyPort<()>),
    StreamResponse {
        event: Box<BatchStreamEvent>,
        reply: RpcReplyPort<()>,
    },
    StreamError(crate::BatchFailure),
    StreamEnded,
    StreamStartFailed(crate::BatchFailure),
    TaskPanicked,
}

enum Run {
    Starting {
        start: oneshot::Sender<crate::Result<()>>,
        done: oneshot::Sender<crate::Result<BatchRunOutput>>,
    },
    Streaming {
        done: oneshot::Sender<crate::Result<BatchRunOutput>>,
        accumulator: StreamBatchAccumulator,
    },
    Finished,
}

struct BatchRun {
    runtime: Arc<dyn BatchRuntime>,
    session_id: String,
    provider: &'static str,
    run: Run,
}

impl BatchRun {
    fn on(&mut self, message: BatchMsg) {
        self.run = match (std::mem::replace(&mut self.run, Run::Finished), message) {
            (Run::Starting { start, done }, BatchMsg::Started(reply)) => {
                let _ = start.send(Ok(()));
                let _ = reply.send(());
                Run::Streaming {
                    done,
                    accumulator: StreamBatchAccumulator::new(),
                }
            }
            (Run::Starting { start, .. }, BatchMsg::StreamStartFailed(error)) => {
                log_batch_failure("progressive_stream_start", &error.to_string());
                let _ = start.send(Err(error.into()));
                Run::Finished
            }
            (Run::Starting { start, .. }, BatchMsg::TaskPanicked) => {
                let _ = start.send(Err(crate::BatchFailure::ProgressiveStartFailed {
                    provider: self.provider.to_string(),
                    kind: crate::BatchFailureKind::Internal,
                    message: TASK_PANICKED.to_string(),
                }
                .into()));
                Run::Finished
            }
            (
                Run::Streaming {
                    done,
                    mut accumulator,
                },
                BatchMsg::StreamResponse { event, reply },
            ) => {
                tracing::info!("batch stream response received");
                accumulator.observe(&event);
                self.runtime.emit(BatchEvent::BatchResponseStreamed {
                    session_id: self.session_id.clone(),
                    event: *event,
                });
                let _ = reply.send(());
                Run::Streaming { done, accumulator }
            }
            (Run::Streaming { done, .. }, BatchMsg::StreamError(error)) => {
                log_batch_failure("progressive_stream", &error.to_string());
                let _ = done.send(Err(error.into()));
                Run::Finished
            }
            (Run::Streaming { done, accumulator }, BatchMsg::StreamEnded) => {
                tracing::info!("batch_stream_ended");
                let _ = done.send(Ok(accumulator.finish(&self.session_id)));
                Run::Finished
            }
            (Run::Streaming { done, .. }, BatchMsg::TaskPanicked) => {
                let _ = done.send(Err(crate::BatchFailure::ProgressiveStreamError {
                    provider: self.provider.to_string(),
                    kind: crate::BatchFailureKind::Internal,
                    message: TASK_PANICKED.to_string(),
                }
                .into()));
                Run::Finished
            }
            (run, _) => {
                tracing::warn!(
                    error.type = "invalid_transition",
                    "progressive_batch_message_ignored"
                );
                run
            }
        };
    }
}

struct BatchState {
    batch: BatchRun,
    rx_task: tokio::task::JoinHandle<()>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

struct BatchActor;

#[ractor::async_trait]
impl Actor for BatchActor {
    type Msg = BatchMsg;
    type State = BatchState;
    type Arguments = (BatchRun, ProviderTask);

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        (batch, task): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = AssertUnwindSafe(task(myself.clone(), shutdown_rx)).catch_unwind();
        let rx_task = tokio::spawn(
            async move {
                if task.await.is_err() {
                    let context = "progressive batch task";
                    send_actor_message(&myself, BatchMsg::TaskPanicked, context, "task panicked");
                }
            }
            .in_current_span(),
        );

        Ok(BatchState {
            batch,
            rx_task,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        stop_stream_task(
            &mut state.shutdown_tx,
            &mut state.rx_task,
            STREAM_TASK_SHUTDOWN_TIMEOUT,
        )
        .await;

        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        state.batch.on(message);
        if matches!(state.batch.run, Run::Finished) {
            myself.stop(None);
        }

        Ok(())
    }
}

async fn stop_stream_task(
    shutdown_tx: &mut Option<tokio::sync::oneshot::Sender<()>>,
    rx_task: &mut tokio::task::JoinHandle<()>,
    timeout: Duration,
) {
    if let Some(shutdown_tx) = shutdown_tx.take() {
        let _ = shutdown_tx.send(());
    }

    if tokio::time::timeout(timeout, &mut *rx_task).await.is_err() {
        tracing::warn!("progressive_batch_stream_task_shutdown_timed_out");
        rx_task.abort();
        let _ = rx_task.await;
    }
}

pub(super) fn report_stream_start_failure(
    myself: &ActorRef<BatchMsg>,
    provider: &str,
    error: &owhisper_client::Error,
    context: &str,
) {
    let raw_error = format!("{error:?}");
    let message = format_user_friendly_error(&raw_error);
    let failure = crate::BatchFailure::ProgressiveStartFailed {
        provider: provider.to_string(),
        kind: error.into(),
        message: message.clone(),
    };

    log_batch_failure(context, &raw_error);
    report_start_failure(myself, failure.into(), context);
}

pub(super) fn report_start_failure(
    myself: &ActorRef<BatchMsg>,
    error: crate::Error,
    context: &str,
) {
    log_batch_failure(context, &error.to_string());

    let failure = match error {
        crate::Error::BatchFailed(failure) => failure,
        error => crate::BatchFailure::ProgressiveStartFailed {
            provider: "openai".to_string(),
            kind: error.kind(),
            message: error.to_string(),
        },
    };

    let _ = myself.send_message(BatchMsg::StreamStartFailed(failure));
}

pub(super) async fn process_provider_stream(
    stream: StreamingBatchStream,
    myself: ActorRef<BatchMsg>,
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    provider: &str,
    context: &str,
    response_timeout: Duration,
) {
    futures_util::pin_mut!(stream);
    process_stream_loop(
        &mut stream,
        myself,
        shutdown_rx,
        provider,
        context,
        response_timeout,
        1,
        std::convert::identity,
    )
    .await;
}

async fn process_stream_loop<S, Item, E, F>(
    stream: &mut std::pin::Pin<&mut S>,
    myself: ActorRef<BatchMsg>,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    provider: &str,
    context: &str,
    response_timeout: Duration,
    expected_completions: usize,
    mut into_response: F,
) where
    S: futures_util::Stream<Item = Result<Item, E>>,
    E: std::fmt::Debug,
    for<'e> crate::BatchFailureKind: From<&'e E>,
    F: FnMut(Item) -> BatchStreamEvent,
{
    let mut response_count = 0;
    let mut completions_seen: usize = 0;

    loop {
        tracing::debug!(
            "{context}: waiting for next item (received {} so far)",
            response_count
        );

        tokio::select! {
            _ = &mut shutdown_rx => {
                tracing::info!("{context}: shutdown");
                return;
            }
            result = tokio::time::timeout(
                response_timeout,
                futures_util::StreamExt::next(stream),
            ) => {
                tracing::debug!("{context}: received result");
                match result {
                    Ok(Some(Ok(item))) => {
                        response_count += 1;
                        let event = into_response(item);

                        let is_completion = is_completion_event(&event);

                        tracing::info!(
                            "{context}: response #{}{}",
                            response_count,
                            if matches!(&event, BatchStreamEvent::Result { .. }) {
                                " (result)"
                            } else {
                                ""
                            }
                        );

                        if let Some((provider, error_message, error_code)) =
                            provider_error_from_event(&event)
                        {
                            log_batch_failure(context, error_message);
                            let message = format_user_friendly_error(error_message);
                            let kind = error_code
                                .and_then(|code| u16::try_from(code).ok())
                                .map_or(
                                    crate::BatchFailureKind::ProviderRejected,
                                    crate::BatchFailureKind::from_status,
                                );
                            send_actor_message(
                                &myself,
                                BatchMsg::StreamError(crate::BatchFailure::ProgressiveStreamError {
                                    provider: provider.to_string(),
                                    kind,
                                    message,
                                }),
                                context,
                                "stream error",
                            );
                            break;
                        }

                        let delivery = myself.call(
                            move |reply| BatchMsg::StreamResponse {
                                event: Box::new(event),
                                reply,
                            },
                            Some(PROVIDER_RESPONSE_ACK_TIMEOUT),
                        );
                        tokio::pin!(delivery);

                        tokio::select! {
                            biased;
                            _ = &mut shutdown_rx => {
                                tracing::info!("{context}: shutdown while delivering response");
                                return;
                            }
                            result = &mut delivery => {
                                match result {
                                    Ok(CallResult::Success(())) => {}
                                    Ok(CallResult::Timeout) => {
                                        tracing::warn!("{context}: provider response acknowledgement timed out");
                                        myself.kill();
                                        return;
                                    }
                                    Ok(CallResult::SenderError) | Err(_) => {
                                        tracing::warn!("{context}: batch actor stopped while delivering response");
                                        return;
                                    }
                                }
                            }
                        }

                        if is_completion {
                            completions_seen += 1;
                            if completions_seen >= expected_completions {
                                break;
                            }
                        }
                    }
                    Ok(Some(Err(err))) => {
                        let raw_error = format!("{err:?}");
                        let message = format_user_friendly_error(&raw_error);
                        log_batch_failure(context, &raw_error);
                        send_actor_message(
                            &myself,
                            BatchMsg::StreamError(crate::BatchFailure::ProgressiveStreamError {
                                provider: provider.to_string(),
                                kind: (&err).into(),
                                message,
                            }),
                            context,
                            "stream error",
                        );
                        break;
                    }
                    Ok(None) => {
                        if completions_seen >= expected_completions {
                            tracing::info!(
                                anarlog.response.count = response_count,
                                "{context} completed"
                            );
                            break;
                        }

                        tracing::warn!(
                            anarlog.response.count = response_count,
                            anarlog.completions.expected = expected_completions,
                            anarlog.completions.seen = completions_seen,
                            "{context} ended without completion signal"
                        );
                        send_actor_message(
                            &myself,
                            BatchMsg::StreamError(
                                crate::BatchFailure::ProgressiveStoppedWithoutCompletionSignal,
                            ),
                            context,
                            "stream error",
                        );
                        break;
                    }
                    Err(elapsed) => {
                        tracing::warn!(
                            anarlog.timeout.elapsed = ?elapsed,
                            anarlog.response.count = response_count,
                            "{context} timeout"
                        );
                        send_actor_message(
                            &myself,
                            BatchMsg::StreamError(crate::BatchFailure::ProgressiveStreamTimeout),
                            context,
                            "timeout error",
                        );
                        break;
                    }
                }
            }
        }
    }

    if completions_seen >= expected_completions {
        send_actor_message(&myself, BatchMsg::StreamEnded, context, "stream ended");
    }
    tracing::info!("{context}: processing loop exited");
}

fn send_actor_message(
    myself: &ActorRef<BatchMsg>,
    message: BatchMsg,
    context: &str,
    message_kind: &str,
) {
    if let Err(_error) = myself.send_message(message) {
        tracing::warn!(
            anarlog.operation = context,
            anarlog.message.kind = message_kind,
            error.type = "actor_message_delivery_failed",
            "progressive_actor_message_delivery_failed"
        );
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn completion_event_result() {
        let event = BatchStreamEvent::Result {
            response: owhisper_interface::batch::Response {
                metadata: serde_json::json!({}),
                results: owhisper_interface::batch::Results { channels: vec![] },
            },
        };
        assert!(is_completion_event(&event));
    }

    #[test]
    fn completion_event_terminal() {
        let event = BatchStreamEvent::Terminal {
            request_id: "req".into(),
            created: "now".into(),
            duration: 1.0,
            channels: 1,
        };
        assert!(is_completion_event(&event));
    }

    #[test]
    fn provider_error_extracts_fields() {
        let event = BatchStreamEvent::Error {
            provider: "deepgram".into(),
            error_message: "boom".into(),
            error_code: Some(429),
        };
        assert_eq!(
            provider_error_from_event(&event),
            Some(("deepgram", "boom", Some(429)))
        );
    }

    #[tokio::test]
    async fn stream_task_shutdown_is_bounded_when_task_ignores_shutdown() {
        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let mut shutdown_tx = Some(shutdown_tx);
        let mut task = tokio::spawn(std::future::pending::<()>());

        stop_stream_task(&mut shutdown_tx, &mut task, Duration::from_millis(10)).await;

        assert!(shutdown_tx.is_none());
        assert!(task.is_finished());
    }

    async fn openai_fixture() -> (tempfile::NamedTempFile, String, tokio::task::JoinHandle<()>) {
        let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(source.path(), spec).unwrap();
        for _ in 0..16_000 {
            writer.write_sample(1000_i16).unwrap();
        }
        writer.finalize().unwrap();

        let app = axum::Router::new().fallback(|_audio: axum::body::Bytes| async {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"type\":\"transcript.text.done\",\"text\":\"hello\"}\n\n",
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (source, format!("http://{address}/v1"), server)
    }

    #[tokio::test]
    async fn two_progressive_runs_complete_concurrently() {
        let (source, base_url, server) = openai_fixture().await;

        let run = || {
            run_progressive_batch(
                Arc::new(super::super::super::test_fixtures::NeverCancelled),
                super::super::super::test_fixtures::params(
                    super::super::super::BatchProvider::OpenAI,
                    &base_url,
                    source.path().to_str().unwrap(),
                ),
                owhisper_interface::ListenParams::default(),
                ProgressiveProvider::OpenAI,
            )
        };
        let (first, second) = tokio::join!(run(), run());
        server.abort();

        for output in [first.unwrap(), second.unwrap()] {
            assert_eq!(
                output.response.results.channels[0].alternatives[0].transcript,
                "hello"
            );
        }
    }

    struct SlowStart;

    #[ractor::async_trait]
    impl Actor for SlowStart {
        type Msg = BatchMsg;
        type State = Option<oneshot::Sender<()>>;
        type Arguments = oneshot::Sender<()>;

        async fn pre_start(
            &self,
            _myself: ActorRef<BatchMsg>,
            ended: oneshot::Sender<()>,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(Some(ended))
        }

        async fn handle(
            &self,
            _myself: ActorRef<BatchMsg>,
            message: BatchMsg,
            ended: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            match message {
                BatchMsg::Started(reply) => {
                    let late = PROVIDER_RESPONSE_ACK_TIMEOUT + Duration::from_millis(200);
                    tokio::time::sleep(late).await;
                    let _ = reply.send(());
                }
                BatchMsg::StreamResponse { reply, .. } => {
                    let _ = reply.send(());
                }
                BatchMsg::StreamEnded => {
                    if let Some(ended) = ended.take() {
                        let _ = ended.send(());
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_late_start_acknowledgement_still_streams_to_the_end() {
        let (source, base_url, server) = openai_fixture().await;
        let (ended_tx, ended_rx) = oneshot::channel();
        let (actor, _) = Actor::spawn(None, SlowStart, ended_tx).await.unwrap();
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let job = ProviderJob {
            provider: ProgressiveProvider::OpenAI,
            file_path: source.path().to_str().unwrap().to_string(),
            base_url,
            api_key: String::new(),
            listen_params: owhisper_interface::ListenParams::default(),
            response_timeout: Duration::from_secs(30),
        };

        run_provider_task(job, actor.clone(), shutdown_rx).await;
        let ended = tokio::time::timeout(Duration::from_secs(5), ended_rx).await;
        actor.stop(None);
        server.abort();

        assert!(
            matches!(ended, Ok(Ok(()))),
            "the actor must receive StreamEnded"
        );
    }

    fn run_label(run: &Run) -> &'static str {
        match run {
            Run::Starting { .. } => "starting",
            Run::Streaming { .. } => "streaming",
            Run::Finished => "finished",
        }
    }

    fn outcome<T>(rx: &mut oneshot::Receiver<crate::Result<T>>) -> String {
        match rx.try_recv() {
            Ok(Ok(_)) => "ok".to_string(),
            Ok(Err(crate::Error::BatchFailed(failure))) => {
                format!("{:?}/{}", failure.code(), failure.kind().as_str())
            }
            Ok(Err(error)) => error.to_string(),
            Err(oneshot::error::TryRecvError::Empty) => "pending".to_string(),
            Err(oneshot::error::TryRecvError::Closed) => "dropped".to_string(),
        }
    }

    fn message(name: &str) -> BatchMsg {
        match name {
            "started" => BatchMsg::Started(ractor::concurrency::oneshot().0.into()),
            "response" => BatchMsg::StreamResponse {
                event: Box::new(BatchStreamEvent::Progress {
                    percentage: 0.5,
                    partial_text: None,
                }),
                reply: ractor::concurrency::oneshot().0.into(),
            },
            "error" => BatchMsg::StreamError(crate::BatchFailure::ProgressiveStreamTimeout),
            "ended" => BatchMsg::StreamEnded,
            "start_failed" => {
                BatchMsg::StreamStartFailed(crate::BatchFailure::ProgressiveStartFailed {
                    provider: "openai".to_string(),
                    kind: crate::BatchFailureKind::ProviderAuth,
                    message: "Authentication failed.".to_string(),
                })
            }
            "panicked" => BatchMsg::TaskPanicked,
            other => panic!("unknown message {other}"),
        }
    }

    #[test]
    fn run_transitions_resolve_each_waiter_once() {
        let rows = [
            ("starting", "started", "streaming", "ok", "pending"),
            (
                "starting",
                "start_failed",
                "finished",
                "ProgressiveStartFailed/provider_auth",
                "dropped",
            ),
            (
                "starting",
                "panicked",
                "finished",
                "ProgressiveStartFailed/internal",
                "dropped",
            ),
            ("starting", "response", "starting", "pending", "pending"),
            ("starting", "error", "starting", "pending", "pending"),
            ("starting", "ended", "starting", "pending", "pending"),
            ("streaming", "response", "streaming", "ok", "pending"),
            ("streaming", "ended", "finished", "ok", "ok"),
            (
                "streaming",
                "error",
                "finished",
                "ok",
                "ProgressiveStreamTimeout/timeout",
            ),
            (
                "streaming",
                "panicked",
                "finished",
                "ok",
                "ProgressiveStreamError/internal",
            ),
            ("streaming", "started", "streaming", "ok", "pending"),
            ("streaming", "start_failed", "streaming", "ok", "pending"),
            ("finished", "error", "finished", "ok", "ok"),
            ("finished", "panicked", "finished", "ok", "ok"),
            ("finished", "started", "finished", "ok", "ok"),
            ("finished", "ended", "finished", "ok", "ok"),
        ];

        for (from, input, to, start, done) in rows {
            let (start_tx, mut start_rx) = oneshot::channel();
            let (done_tx, mut done_rx) = oneshot::channel();
            let mut batch = BatchRun {
                runtime: Arc::new(super::super::super::test_fixtures::NeverCancelled),
                session_id: "s".to_string(),
                provider: "openai",
                run: Run::Starting {
                    start: start_tx,
                    done: done_tx,
                },
            };
            let path: &[&str] = match from {
                "starting" => &[],
                "streaming" => &["started"],
                _ => &["started", "ended"],
            };
            for step in path {
                batch.on(message(step));
            }

            batch.on(message(input));

            assert_eq!(
                (
                    run_label(&batch.run),
                    outcome(&mut start_rx).as_str(),
                    outcome(&mut done_rx).as_str(),
                ),
                (to, start, done),
                "{from} + {input}"
            );
        }
    }

    #[tokio::test]
    async fn panicking_provider_task_reports_typed_failure() {
        let before_start: ProviderTask =
            Box::new(|_, _| async { panic!("provider task panicked") }.boxed());
        let after_start: ProviderTask = Box::new(|myself, _| {
            async move {
                let _ = myself.call(BatchMsg::Started, None).await;
                panic!("provider task panicked");
            }
            .boxed()
        });

        for (task, code) in [
            (before_start, crate::BatchErrorCode::ProgressiveStartFailed),
            (after_start, crate::BatchErrorCode::ProgressiveStreamError),
        ] {
            let run = run_batch_actor(
                Arc::new(super::super::super::test_fixtures::NeverCancelled),
                "s".to_string(),
                "whispercpp",
                task,
            );
            let error = tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .expect("a panicking task must end the run")
                .unwrap_err();

            let crate::Error::BatchFailed(failure) = error else {
                panic!("expected a batch failure, got {error:?}");
            };
            assert_eq!(
                (failure.code(), failure.kind()),
                (code, crate::BatchFailureKind::Internal)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_runtime_decides_how_long_a_slow_model_may_take_to_answer() {
        for (limit, finishes) in [(30, false), (600, true)] {
            let task: ProviderTask = Box::new(move |myself, shutdown_rx| {
                async move {
                    let stream: StreamingBatchStream =
                        Box::pin(futures_util::stream::once(async {
                            tokio::time::sleep(Duration::from_secs(120)).await;
                            Ok(BatchStreamEvent::Terminal {
                                request_id: "req".into(),
                                created: "now".into(),
                                duration: 1.0,
                                channels: 1,
                            })
                        }));
                    let _ = myself.call(BatchMsg::Started, None).await;
                    let limit = Duration::from_secs(limit);
                    process_provider_stream(stream, myself, shutdown_rx, "p", "test", limit).await;
                }
                .boxed()
            });
            let run = run_batch_actor(
                Arc::new(super::super::super::test_fixtures::NeverCancelled),
                "s".to_string(),
                "whispercpp",
                task,
            )
            .await;
            assert_eq!(run.is_ok(), finishes, "{limit}");
        }
    }
}
