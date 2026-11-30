mod coordinator;
mod io;
mod payload;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::Response;
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use sentry::SentryFutureExt;
use tokio_tungstenite::tungstenite::ClientRequestBuilder;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::client::IntoClientRequest,
};

use owhisper_client::Provider;

use self::coordinator::{CoordinatorAction, SplitCoordinator, SplitEvent};
use self::io::{GatedUpstream, relay_client_to_upstreams, relay_upstream_to_events, send_text};
use self::payload::{FinalizeMode, rewrite_split_response};
use super::types::{
    ClientBinaryMessageMapper, ClientForwardPermit, ClientMessageFilter, ClientSender,
    DEFAULT_CLOSE_CODE, InitialMessage, OnCloseCallback, ResponseTransformer, ShutdownSignal,
    StartupFailoverMode, StartupFailoverState, StartupReplayBuffer, StreamingRunOutcome,
    TerminalProviderError, UpstreamEvent, convert, is_retryable_startup_error, ready_channel,
    recv_shutdown, text_commits_upstream,
};

fn proxy_debug_enabled() -> bool {
    std::env::var("LISTENER_DEBUG")
        .map(|value| !value.is_empty() && value != "0" && value != "false")
        .unwrap_or(false)
}

async fn forward_client_text(
    client_tx: &mut ClientSender,
    text: String,
    commits_upstream: bool,
    startup_failover: &StartupFailoverState,
    shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
) -> bool {
    let _permit = match startup_failover
        .begin_client_forward(commits_upstream)
        .await
    {
        ClientForwardPermit::SendUnrestricted => None,
        ClientForwardPermit::SendGuarded(guard) => Some(guard),
        ClientForwardPermit::DropFailedOver => return false,
    };

    if send_text(client_tx, text).await {
        return true;
    }

    drop(_permit);
    if startup_failover.disarm().is_disarmed() {
        let _ = shutdown_tx.send(ShutdownSignal::Close {
            code: DEFAULT_CLOSE_CODE,
            reason: "client_send_failed".to_string(),
        });
    }
    false
}

#[derive(Clone)]
pub struct ChannelSplitProxy {
    mic_request: ClientRequestBuilder,
    spk_request: ClientRequestBuilder,
    provider_name: Option<Arc<str>>,
    initial_messages: [Option<InitialMessage>; 2],
    response_transformers: [Option<ResponseTransformer>; 2],
    connect_timeout: Duration,
    on_close: Option<OnCloseCallback>,
    client_message_filters: [Option<ClientMessageFilter>; 2],
    client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
    upstream_readiness: Option<UpstreamEvent>,
    upstream_completion: Option<UpstreamEvent>,
}

impl ChannelSplitProxy {
    pub fn with_split_requests(
        mic_request: ClientRequestBuilder,
        spk_request: ClientRequestBuilder,
        initial_messages: [Option<InitialMessage>; 2],
        response_transformers: [Option<ResponseTransformer>; 2],
        connect_timeout: Duration,
        on_close: Option<OnCloseCallback>,
    ) -> Self {
        Self {
            mic_request,
            spk_request,
            provider_name: None,
            initial_messages,
            response_transformers,
            connect_timeout,
            on_close,
            client_message_filters: [None, None],
            client_binary_message_mapper: None,
            upstream_readiness: None,
            upstream_completion: None,
        }
    }

    pub(crate) fn with_provider_name(mut self, provider_name: impl Into<Arc<str>>) -> Self {
        self.provider_name = Some(provider_name.into());
        self
    }

    pub fn with_client_message_filters(
        mut self,
        filters: [Option<ClientMessageFilter>; 2],
    ) -> Self {
        self.client_message_filters = filters;
        self
    }

    pub fn with_upstream_readiness(mut self, readiness: UpstreamEvent) -> Self {
        self.upstream_readiness = Some(readiness);
        self
    }

    pub fn with_upstream_completion(mut self, completion: UpstreamEvent) -> Self {
        self.upstream_completion = Some(completion);
        self
    }

    pub fn with_client_binary_message_mapper(mut self, mapper: ClientBinaryMessageMapper) -> Self {
        self.client_binary_message_mapper = Some(mapper);
        self
    }

    async fn connect_upstream(
        request: &ClientRequestBuilder,
        timeout: Duration,
    ) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, crate::ProxyError> {
        let mut req = request
            .clone()
            .into_client_request()
            .map_err(|error| crate::ProxyError::InvalidRequest(error.to_string()))?;
        anlg_observability::inject_current_trace_context(req.headers_mut());

        let result = tokio::time::timeout(timeout, connect_async(req)).await;
        match result {
            Ok(Ok((stream, _))) => Ok(stream),
            Ok(Err(error)) => Err(crate::ProxyError::ConnectionFailed(error.to_string())),
            Err(_) => Err(crate::ProxyError::ConnectionTimeout),
        }
    }

    pub async fn handle_upgrade_with_guard<G: Send + 'static>(
        &self,
        ws: WebSocketUpgrade,
        guard: G,
    ) -> Response<Body> {
        let proxy = self.clone();
        let hub = sentry::Hub::current();
        ws.on_upgrade(move |socket| {
            async move {
                let _guard = guard;
                if let Err(_error) = proxy.handle(socket).await {
                    tracing::error!(error.type = "channel_split_proxy_error", "channel_split_proxy_error");
                }
            }
            .bind_hub(sentry::Hub::new_from_top(hub))
        })
        .into_response()
    }

    pub(crate) async fn connect_upstreams(
        &self,
    ) -> Result<
        (
            WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
            WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        ),
        crate::ProxyError,
    > {
        tracing::info!("connecting_to_upstream(channel_split)");
        tokio::try_join!(
            Self::connect_upstream(&self.mic_request, self.connect_timeout),
            Self::connect_upstream(&self.spk_request, self.connect_timeout),
        )
    }

    pub(crate) async fn run_connected_with_failover(
        &self,
        client_socket: axum::extract::ws::WebSocket,
        mic_upstream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        spk_upstream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        replay_messages: Vec<Message>,
        failover_mode: StartupFailoverMode,
    ) -> StreamingRunOutcome {
        let start_time = Instant::now();

        let outcome = self
            .run_relay(
                client_socket,
                mic_upstream,
                spk_upstream,
                replay_messages,
                failover_mode,
            )
            .await;

        if matches!(outcome, StreamingRunOutcome::RetryableStartupFailure { .. }) {
            return outcome;
        }

        let duration = start_time.elapsed();
        if let Some(on_close) = &self.on_close {
            on_close(duration).await;
        }

        tracing::info!(
            anarlog.duration_ms = %(duration.as_millis() as u64),
            "channel_split_proxy_closed"
        );
        outcome
    }

    async fn handle(
        &self,
        client_socket: axum::extract::ws::WebSocket,
    ) -> Result<(), crate::ProxyError> {
        let (mic_upstream, spk_upstream) = self.connect_upstreams().await?;
        let _ = self
            .run_connected_with_failover(
                client_socket,
                mic_upstream,
                spk_upstream,
                Vec::new(),
                StartupFailoverMode::Disabled,
            )
            .await;

        Ok(())
    }

    async fn run_relay(
        &self,
        client_socket: axum::extract::ws::WebSocket,
        mut mic_upstream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        mut spk_upstream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        replay_messages: Vec<Message>,
        failover_mode: StartupFailoverMode,
    ) -> StreamingRunOutcome {
        for (upstream, message) in [
            (&mut mic_upstream, &self.initial_messages[0]),
            (&mut spk_upstream, &self.initial_messages[1]),
        ] {
            if let Some(message) = message
                && upstream
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        message.as_str().into(),
                    ))
                    .await
                    .is_err()
            {
                tracing::error!("channel_split_initial_message_send_failed");
                if failover_mode.reports_startup_failure() {
                    return StreamingRunOutcome::RetryableStartupFailure {
                        client_socket: Box::new(client_socket),
                        replay_messages: if failover_mode.buffers_replay() {
                            replay_messages
                        } else {
                            Vec::new()
                        },
                        error_type: "initial_message_send_failed",
                        terminal_error: None,
                    };
                }
                return StreamingRunOutcome::Finished;
            }
        }

        let (mic_tx, mut mic_rx) = mic_upstream.split();
        let (spk_tx, mut spk_rx) = spk_upstream.split();
        let (mut client_tx, client_rx) = client_socket.split();

        let (shutdown_tx, client_shutdown_rx) =
            tokio::sync::broadcast::channel::<ShutdownSignal>(4);
        let mic_shutdown_rx = shutdown_tx.subscribe();
        let spk_shutdown_rx = shutdown_tx.subscribe();
        let mut coordinator_shutdown_rx = shutdown_tx.subscribe();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<SplitEvent>(64);
        let initial_replay_bytes = StartupReplayBuffer::byte_len(&replay_messages);
        let startup_failover = Arc::new(StartupFailoverState::with_initial_bytes(
            failover_mode,
            initial_replay_bytes,
        ));

        let readiness = self.upstream_readiness.as_ref();
        let (mic_ready_tx, mic_ready_rx) = ready_channel(readiness);
        let (spk_ready_tx, spk_ready_rx) = ready_channel(readiness);
        let mic_readiness = readiness.map(|r| (r.clone(), mic_ready_tx));
        let spk_readiness = readiness.map(|r| (r.clone(), spk_ready_tx));

        let client_to_upstreams = relay_client_to_upstreams(
            client_rx,
            GatedUpstream::new(mic_tx, mic_ready_rx),
            GatedUpstream::new(spk_tx, spk_ready_rx),
            self.client_message_filters.clone(),
            self.client_binary_message_mapper.clone(),
            shutdown_tx.clone(),
            client_shutdown_rx,
            event_tx.clone(),
            replay_messages,
            startup_failover.clone(),
        );
        let mic_to_events = relay_upstream_to_events(
            &mut mic_rx,
            0,
            event_tx.clone(),
            mic_shutdown_rx,
            mic_readiness,
            self.upstream_completion.as_ref(),
        );
        let spk_to_events = relay_upstream_to_events(
            &mut spk_rx,
            1,
            event_tx,
            spk_shutdown_rx,
            spk_readiness,
            self.upstream_completion.as_ref(),
        );

        let event_coordinator = {
            let shutdown_tx = shutdown_tx.clone();
            let provider_name = self.provider_name.clone();
            let response_transformers = self.response_transformers.clone();
            let startup_failover = startup_failover.clone();
            async move {
                let mut coordinator = SplitCoordinator::default();

                loop {
                    let event = tokio::select! {
                        biased;
                        signal = recv_shutdown(&mut coordinator_shutdown_rx) => {
                            if matches!(signal, Some(ShutdownSignal::Failover) | None) {
                                break;
                            }
                            continue;
                        }
                        event = event_rx.recv() => {
                            let Some(event) = event else {
                                break;
                            };
                            event
                        }
                    };

                    if startup_failover.is_failed_over() {
                        break;
                    }

                    let actions = match event {
                        SplitEvent::FinalizeRequested => coordinator.handle_finalize_requested(),
                        SplitEvent::Text { channel, raw } => {
                            let raw_log = proxy_debug_enabled().then(|| raw.clone());
                            let detected_error = Provider::detect_any_error(raw.as_bytes());
                            if let Some(error) = &detected_error {
                                if is_retryable_startup_error(error) && startup_failover.is_armed()
                                {
                                    let payload = match &response_transformers[channel] {
                                        Some(transformer) => transformer(&raw),
                                        None => Some(raw.clone()),
                                    };
                                    let terminal_error =
                                        TerminalProviderError::from_provider_error(error, payload);
                                    if startup_failover
                                        .trigger("upstream_startup_error", Some(terminal_error))
                                        .await
                                    {
                                        tracing::warn!(
                                            anarlog.stream.channel = channel,
                                            http.response.status_code = error.http_code,
                                            anarlog.stt.provider.error_code = ?error.provider_code,
                                            error.type = "provider_rejected_stream",
                                            "channel_split_startup_error_detected"
                                        );
                                        let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                        break;
                                    }
                                }
                                if startup_failover.disarm().is_failed_over() {
                                    break;
                                }
                            }
                            let transformed = match &response_transformers[channel] {
                                Some(transformer) => transformer(&raw).or_else(|| {
                                    detected_error.as_ref().map(|error| {
                                        let provider =
                                            provider_name.as_deref().unwrap_or("anarlog");
                                        TerminalProviderError::from_provider_error(error, None)
                                            .serialized_payload(provider)
                                    })
                                }),
                                None => Some(raw),
                            };
                            let upstream_error = detected_error
                                .map(|error| (error.to_ws_close_code(), error.message));
                            let transformed_log = proxy_debug_enabled()
                                .then(|| transformed.as_deref().unwrap_or("<none>").to_string());

                            let rewritten = transformed.as_deref().and_then(|text| {
                                rewrite_split_response(
                                    text,
                                    channel as i32,
                                    2,
                                    FinalizeMode::Preserve,
                                )
                            });
                            let passthrough_text = match (transformed, rewritten.as_ref()) {
                                (Some(text), None) => Some(text),
                                _ => None,
                            };

                            if proxy_debug_enabled() {
                                let rewritten_log = rewritten
                                    .as_ref()
                                    .and(transformed_log.as_deref())
                                    .and_then(|text| {
                                        rewrite_split_response(
                                            text,
                                            channel as i32,
                                            2,
                                            FinalizeMode::Preserve,
                                        )
                                    })
                                    .and_then(|response| response.into_text())
                                    .unwrap_or_else(|| "<none>".to_string());
                                let passthrough_log =
                                    passthrough_text.as_deref().unwrap_or("<none>");

                                tracing::info!(
                                    anarlog.stream.channel = channel,
                                    raw = %raw_log.as_deref().unwrap_or("<none>"),
                                    transformed = %transformed_log.as_deref().unwrap_or("<none>"),
                                    rewritten = %rewritten_log,
                                    passthrough = %passthrough_log,
                                    "channel_split_transformed_text"
                                );
                            }

                            let actions = coordinator.handle_text(
                                channel,
                                rewritten,
                                passthrough_text,
                                upstream_error,
                            );
                            if !startup_failover.buffers_replay()
                                && coordinator.has_committing_pending_finalize()
                                && startup_failover.disarm().is_failed_over()
                            {
                                break;
                            }
                            actions
                        }
                        SplitEvent::UpstreamClosed {
                            channel,
                            code,
                            reason,
                            retryable_startup,
                        } => {
                            if retryable_startup
                                && startup_failover
                                    .trigger("upstream_startup_closed", None)
                                    .await
                            {
                                tracing::warn!(
                                    anarlog.stream.channel = channel,
                                    anarlog.ws.close.code = code,
                                    anarlog.ws.close.reason = %reason,
                                    "channel_split_startup_abnormal_close"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                break;
                            }
                            if startup_failover.is_failed_over() {
                                break;
                            }
                            coordinator.handle_upstream_closed(channel, code, reason)
                        }
                        SplitEvent::Fatal {
                            signal,
                            retryable_startup,
                        } => {
                            if retryable_startup
                                && startup_failover
                                    .trigger("ws_upstream_receive_error", None)
                                    .await
                            {
                                tracing::warn!(
                                    error.type = "ws_upstream_receive_error",
                                    "channel_split_startup_receive_error"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                break;
                            }
                            if startup_failover.is_failed_over() {
                                break;
                            }
                            coordinator.handle_fatal(signal)
                        }
                        SplitEvent::ClientClosed { code, reason } => {
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            coordinator.handle_client_closed(code, reason)
                        }
                    };

                    let mut should_break = false;
                    for action in actions {
                        match action {
                            CoordinatorAction::ForwardText(text) => {
                                let commits = text_commits_upstream(&text);
                                if !forward_client_text(
                                    &mut client_tx,
                                    text,
                                    commits,
                                    &startup_failover,
                                    &shutdown_tx,
                                )
                                .await
                                {
                                    should_break = true;
                                    break;
                                }
                            }
                            CoordinatorAction::ForwardRewritten(response) => {
                                let commits_upstream = response.commits_upstream();
                                let Some(text) = response.into_text() else {
                                    continue;
                                };
                                if !forward_client_text(
                                    &mut client_tx,
                                    text,
                                    commits_upstream,
                                    &startup_failover,
                                    &shutdown_tx,
                                )
                                .await
                                {
                                    should_break = true;
                                    break;
                                }
                            }
                            CoordinatorAction::CloseDownstream { code, reason } => {
                                if startup_failover.disarm().is_failed_over() {
                                    should_break = true;
                                    break;
                                }
                                let _ = client_tx.send(convert::to_axum_close(code, reason)).await;
                            }
                            CoordinatorAction::AbortDownstream => {
                                should_break = true;
                            }
                            CoordinatorAction::ShutdownUpstreams(signal) => {
                                if startup_failover.disarm().is_failed_over() {
                                    should_break = true;
                                    break;
                                }
                                let _ = shutdown_tx.send(signal);
                                should_break = true;
                                break;
                            }
                        }
                    }

                    if should_break {
                        break;
                    }
                }

                client_tx
            }
        };

        let ((client_rx, startup_replay), _, _, client_tx) = tokio::join!(
            client_to_upstreams,
            mic_to_events,
            spk_to_events,
            event_coordinator,
        );

        if let Some(failed_over) = startup_failover.take_failed_over() {
            return match client_tx.reunite(client_rx) {
                Ok(client_socket) => StreamingRunOutcome::RetryableStartupFailure {
                    client_socket: Box::new(client_socket),
                    replay_messages: if failed_over.buffer_replay {
                        startup_replay.into_messages()
                    } else {
                        Vec::new()
                    },
                    error_type: failed_over.error_type,
                    terminal_error: failed_over.terminal_error,
                },
                Err(_) => StreamingRunOutcome::Finished,
            };
        }

        StreamingRunOutcome::Finished
    }
}
