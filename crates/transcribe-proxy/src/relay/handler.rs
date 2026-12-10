use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::Response;
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use sentry::SentryFutureExt;
use tokio_tungstenite::tungstenite::ClientRequestBuilder;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::client::IntoClientRequest,
};

use owhisper_client::Provider;

use super::append_anarlog_user_agent;
use super::builder::WebSocketProxyBuilder;
use super::pending::{FlushError, PendingItem, PendingQueue};
use super::types::{
    ClientBinaryMessage, ClientBinaryMessageMapper, ClientMessageFilter, ClientReceiver,
    ClientSender, ControlMessageTypes, DEFAULT_CLOSE_CODE, FirstMessageTransformer, InitialMessage,
    OnCloseCallback, ReadyNotifier, ReadyWaiter, ReplayObservation, ResponseTransformer,
    ShutdownSignal, StartupFailoverMode, StartupFailoverState, StartupReplayBuffer,
    StreamingRunOutcome, TerminalProviderError, UpstreamEvent, UpstreamReceiver, UpstreamSender,
    convert, forward_client_text_with_failover, is_control_message,
    is_retryable_startup_close_code, is_retryable_startup_error, ready_channel, recv_shutdown,
    send_client_close_best_effort, send_upstream_close_best_effort, text_commits_upstream,
    wait_until_ready,
};

pub(crate) const UPSTREAM_READY_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct WebSocketProxy {
    upstream_request: ClientRequestBuilder,
    provider_name: Option<Arc<str>>,
    control_message_types: Option<ControlMessageTypes>,
    transform_first_message: Option<FirstMessageTransformer>,
    initial_message: Option<InitialMessage>,
    response_transformer: Option<ResponseTransformer>,
    connect_timeout: Duration,
    on_close: Option<OnCloseCallback>,
    client_message_filter: Option<ClientMessageFilter>,
    client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
    upstream_readiness: Option<UpstreamEvent>,
}

impl WebSocketProxy {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        upstream_request: ClientRequestBuilder,
        control_message_types: Option<ControlMessageTypes>,
        transform_first_message: Option<FirstMessageTransformer>,
        initial_message: Option<InitialMessage>,
        response_transformer: Option<ResponseTransformer>,
        connect_timeout: Duration,
        on_close: Option<OnCloseCallback>,
        client_message_filter: Option<ClientMessageFilter>,
        client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
    ) -> Self {
        Self {
            upstream_request,
            provider_name: None,
            control_message_types,
            transform_first_message,
            initial_message,
            response_transformer,
            connect_timeout,
            on_close,
            client_message_filter,
            client_binary_message_mapper,
            upstream_readiness: None,
        }
    }

    pub(crate) fn with_upstream_readiness(mut self, readiness: UpstreamEvent) -> Self {
        self.upstream_readiness = Some(readiness);
        self
    }

    pub(crate) fn with_provider_name(mut self, provider_name: impl Into<Arc<str>>) -> Self {
        self.provider_name = Some(provider_name.into());
        self
    }

    pub fn builder() -> WebSocketProxyBuilder {
        WebSocketProxyBuilder::default()
    }

    pub(crate) async fn connect_upstream(
        &self,
    ) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, crate::ProxyError> {
        let mut req = self
            .upstream_request
            .clone()
            .into_client_request()
            .map_err(|e| crate::ProxyError::InvalidRequest(e.to_string()))?;
        append_anarlog_user_agent(req.headers_mut());
        anlg_observability::inject_current_trace_context(req.headers_mut());

        let connect_start = Instant::now();
        tracing::info!("upstream_connect_started");

        let upstream_result = tokio::time::timeout(self.connect_timeout, connect_async(req)).await;

        match upstream_result {
            Ok(Ok((stream, _))) => {
                tracing::info!(
                    anarlog.duration_ms = connect_start.elapsed().as_millis() as u64,
                    "upstream_connect_succeeded"
                );
                Ok(stream)
            }
            Ok(Err(_e)) => {
                tracing::warn!(
                    error.type = "upstream_connect_failed",
                    anarlog.duration_ms = connect_start.elapsed().as_millis() as u64,
                    "upstream_connect_failed"
                );
                Err(crate::ProxyError::ConnectionFailed(
                    "provider connection failed".to_string(),
                ))
            }
            Err(_) => {
                tracing::warn!(
                    error.type = "upstream_connect_timeout",
                    anarlog.timeout_ms = self.connect_timeout.as_millis() as u64,
                    "upstream_connect_timeout"
                );
                Err(crate::ProxyError::ConnectionTimeout)
            }
        }
    }

    pub(crate) async fn run_connected_with_failover(
        &self,
        client_socket: WebSocket,
        upstream_stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        replay_messages: Vec<Message>,
        failover_mode: StartupFailoverMode,
    ) -> StreamingRunOutcome {
        Self::run_proxy_loop(
            client_socket,
            upstream_stream,
            self.provider_name.clone(),
            self.control_message_types.clone(),
            self.transform_first_message.clone(),
            self.initial_message.clone(),
            self.response_transformer.clone(),
            self.on_close.clone(),
            self.client_message_filter.clone(),
            self.client_binary_message_mapper.clone(),
            self.upstream_readiness.clone(),
            replay_messages,
            failover_mode,
        )
        .await
    }

    pub async fn handle(&self, client_socket: WebSocket) -> Result<(), crate::ProxyError> {
        let upstream_stream = self.connect_upstream().await?;
        let _ = self
            .run_connected_with_failover(
                client_socket,
                upstream_stream,
                Vec::new(),
                StartupFailoverMode::Disabled,
            )
            .await;
        Ok(())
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
                if let Err(_e) = proxy.handle(socket).await {
                    tracing::error!(error.type = "websocket_proxy_error", "websocket_proxy_error");
                }
            }
            .bind_hub(sentry::Hub::new_from_top(hub))
        })
        .into_response()
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_proxy_loop(
        client_socket: WebSocket,
        mut upstream_stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        provider_name: Option<Arc<str>>,
        control_message_types: Option<ControlMessageTypes>,
        transform_first_message: Option<FirstMessageTransformer>,
        initial_message: Option<InitialMessage>,
        response_transformer: Option<ResponseTransformer>,
        on_close: Option<OnCloseCallback>,
        client_message_filter: Option<ClientMessageFilter>,
        client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
        upstream_readiness: Option<UpstreamEvent>,
        replay_messages: Vec<Message>,
        failover_mode: StartupFailoverMode,
    ) -> StreamingRunOutcome {
        let start_time = Instant::now();

        if let Some(msg) = initial_message {
            if let Err(_e) = upstream_stream
                .send(TungsteniteMessage::Text(msg.as_str().into()))
                .await
            {
                tracing::error!(
                    error.type = "upstream_send_failed",
                    "initial_message_send_failed"
                );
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
                let duration = start_time.elapsed();
                if let Some(on_close) = on_close {
                    on_close(duration).await;
                }
                tracing::info!(
                    anarlog.duration_ms = duration.as_millis() as u64,
                    "websocket_proxy_connection_closed"
                );
                return StreamingRunOutcome::Finished;
            }
            tracing::debug!("initial_message_sent");
        }

        let (upstream_sender, upstream_receiver) = upstream_stream.split();
        let (client_sender, client_receiver) = client_socket.split();

        let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownSignal>(4);
        let shutdown_rx2 = shutdown_tx.subscribe();
        let (ready_tx, ready_rx) = ready_channel(upstream_readiness.as_ref());
        let initial_replay_bytes = StartupReplayBuffer::byte_len(&replay_messages);
        let startup_failover = Arc::new(StartupFailoverState::with_initial_bytes(
            failover_mode,
            initial_replay_bytes,
        ));

        let client_to_upstream = Self::run_client_to_upstream(
            client_receiver,
            upstream_sender,
            shutdown_tx.clone(),
            shutdown_rx,
            control_message_types,
            transform_first_message,
            client_message_filter,
            client_binary_message_mapper,
            ready_rx,
            replay_messages,
            startup_failover.clone(),
        );

        let upstream_to_client = Self::run_upstream_to_client(
            upstream_receiver,
            client_sender,
            shutdown_tx.clone(),
            shutdown_rx2,
            provider_name,
            response_transformer,
            upstream_readiness.map(|readiness| (readiness, ready_tx)),
            startup_failover.clone(),
        );

        let ((mut client_receiver, startup_replay), (client_sender, sent_client_close)) =
            tokio::join!(client_to_upstream, upstream_to_client);

        if let Some(failed_over) = startup_failover.take_failed_over() {
            return match client_sender.reunite(client_receiver) {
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

        let duration = start_time.elapsed();
        if let Some(on_close) = on_close {
            on_close(duration).await;
        }

        tracing::info!(
            anarlog.duration_ms = duration.as_millis() as u64,
            "websocket_proxy_connection_closed"
        );
        if sent_client_close {
            Self::await_client_close(&mut client_receiver).await;
        }
        StreamingRunOutcome::Finished
    }

    // Dropping the socket while client audio is still unread makes the kernel
    // reset the connection, which can discard the frames just sent to the
    // client, so wait for its Close reply first.
    async fn await_client_close(client_receiver: &mut ClientReceiver) {
        let _ = tokio::time::timeout(CLIENT_CLOSE_TIMEOUT, async {
            while let Some(Ok(message)) = client_receiver.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }

    async fn forward_shutdown_close_to_upstream(
        upstream_sender: &mut UpstreamSender,
        signal: Option<ShutdownSignal>,
    ) {
        if let Some(ShutdownSignal::Close { code, reason }) = signal {
            send_upstream_close_best_effort(upstream_sender, code, reason).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_data_message(
        pending: &mut PendingQueue,
        item: PendingItem,
        control_types: &Option<ControlMessageTypes>,
        shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
        upstream_sender: &mut UpstreamSender,
        upstream_ready: bool,
        startup_failover: &StartupFailoverState,
    ) -> bool {
        let is_control = control_types
            .as_ref()
            .is_some_and(|types| is_control_message(item.as_bytes(), types));
        let size = item.byte_len();

        if let Err(reason) = pending.enqueue(item) {
            if startup_failover.disarm().is_failed_over() {
                return true;
            }
            tracing::warn!(
                error.type = "pending_queue_full",
                anarlog.payload.size_bytes = %size,
                anarlog.ws.is_control_message = %is_control,
                "pending_queue_enqueue_failed"
            );
            let _ = shutdown_tx.send(ShutdownSignal::Close {
                code: DEFAULT_CLOSE_CODE,
                reason: reason.to_string(),
            });
            send_upstream_close_best_effort(
                upstream_sender,
                DEFAULT_CLOSE_CODE,
                reason.to_string(),
            )
            .await;
            return true;
        }

        if !upstream_ready {
            return false;
        }

        Self::flush_pending(
            pending,
            shutdown_tx,
            shutdown_rx,
            upstream_sender,
            startup_failover,
        )
        .await
    }

    async fn flush_pending(
        pending: &mut PendingQueue,
        shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
        upstream_sender: &mut UpstreamSender,
        startup_failover: &StartupFailoverState,
    ) -> bool {
        if let Err(e) = pending.flush_to(upstream_sender, shutdown_rx).await {
            match e {
                FlushError::Shutdown(signal) => {
                    Self::forward_shutdown_close_to_upstream(upstream_sender, signal).await;
                    return true;
                }
                FlushError::SendFailed => {
                    if startup_failover.trigger("upstream_send_failed", None).await {
                        tracing::warn!(
                            error.type = "upstream_send_failed",
                            "startup_pending_flush_failed_failing_over"
                        );
                        let _ = shutdown_tx.send(ShutdownSignal::Failover);
                        return true;
                    }
                    if startup_failover.is_failed_over() {
                        return true;
                    }
                    tracing::error!(
                        error.type = "upstream_send_failed",
                        error = ?e,
                        "pending_flush_failed"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Abort);
                }
            }
            return true;
        }

        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_client_data_message(
        msg: Message,
        pending: &mut PendingQueue,
        control_types: &Option<ControlMessageTypes>,
        first_msg_transformer: &mut Option<FirstMessageTransformer>,
        client_message_filter: &Option<ClientMessageFilter>,
        client_binary_message_mapper: &Option<ClientBinaryMessageMapper>,
        shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
        upstream_sender: &mut UpstreamSender,
        upstream_ready: bool,
        startup_failover: &StartupFailoverState,
    ) -> bool {
        match msg {
            Message::Text(text) => {
                let text_owned = text.to_string();
                let text_str = match first_msg_transformer.take() {
                    Some(t) => t(text_owned),
                    None => text_owned,
                };

                let text_str = match client_message_filter.as_ref() {
                    Some(filter) => match filter(text_str) {
                        Some(s) => s,
                        None => return false,
                    },
                    None => text_str,
                };

                Self::process_data_message(
                    pending,
                    PendingItem::Text(text_str),
                    control_types,
                    shutdown_tx,
                    shutdown_rx,
                    upstream_sender,
                    upstream_ready,
                    startup_failover,
                )
                .await
            }
            Message::Binary(bytes) => {
                // Note: Don't consume first_msg_transformer here - it's only meant for text messages.
                // If the first message is binary, we preserve the transformer for any subsequent text message.
                // This ensures authentication transformers are applied when a text message eventually arrives.
                if first_msg_transformer.is_some() {
                    tracing::debug!("binary_message_received_before_text_transform");
                }
                let mapped = match client_binary_message_mapper.as_ref() {
                    Some(mapper) => match mapper(bytes.to_vec()) {
                        Some(message) => message,
                        None => return false,
                    },
                    None => ClientBinaryMessage::Binary(bytes.to_vec()),
                };

                let item = match mapped {
                    ClientBinaryMessage::Text(text) => PendingItem::Text(text),
                    ClientBinaryMessage::Binary(data) => PendingItem::Binary(data),
                };

                Self::process_data_message(
                    pending,
                    item,
                    control_types,
                    shutdown_tx,
                    shutdown_rx,
                    upstream_sender,
                    upstream_ready,
                    startup_failover,
                )
                .await
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_client_to_upstream(
        mut client_receiver: ClientReceiver,
        mut upstream_sender: UpstreamSender,
        shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
        control_types: Option<ControlMessageTypes>,
        mut first_msg_transformer: Option<FirstMessageTransformer>,
        client_message_filter: Option<ClientMessageFilter>,
        client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
        mut ready_rx: ReadyWaiter,
        replay_messages: Vec<Message>,
        startup_failover: Arc<StartupFailoverState>,
    ) -> (ClientReceiver, StartupReplayBuffer) {
        let mut pending = PendingQueue::default();
        let mut startup_replay = StartupReplayBuffer::new(replay_messages);
        let mut upstream_ready = *ready_rx.borrow();
        let ready_deadline = tokio::time::sleep(UPSTREAM_READY_TIMEOUT);
        tokio::pin!(ready_deadline);

        for idx in 0..startup_replay.messages().len() {
            if startup_failover.is_failed_over() {
                return (client_receiver, startup_replay);
            }
            if let Ok(signal) = shutdown_rx.try_recv() {
                Self::forward_shutdown_close_to_upstream(&mut upstream_sender, Some(signal)).await;
                return (client_receiver, startup_replay);
            }

            let msg = startup_replay.messages()[idx].clone();
            if Self::forward_client_data_message(
                msg,
                &mut pending,
                &control_types,
                &mut first_msg_transformer,
                &client_message_filter,
                &client_binary_message_mapper,
                &shutdown_tx,
                &mut shutdown_rx,
                &mut upstream_sender,
                upstream_ready,
                &startup_failover,
            )
            .await
            {
                return (client_receiver, startup_replay);
            }
        }

        if !startup_failover.buffers_replay() {
            startup_replay.clear();
        }

        loop {
            tokio::select! {
                biased;

                signal = recv_shutdown(&mut shutdown_rx) => {
                    Self::forward_shutdown_close_to_upstream(&mut upstream_sender, signal).await;
                    break;
                }

                _ = wait_until_ready(&mut ready_rx), if !upstream_ready => {
                    upstream_ready = true;
                    tracing::debug!("upstream_ready");
                    if Self::flush_pending(
                        &mut pending,
                        &shutdown_tx,
                        &mut shutdown_rx,
                        &mut upstream_sender,
                        &startup_failover,
                    )
                    .await
                    {
                        break;
                    }
                }

                _ = &mut ready_deadline, if !upstream_ready => {
                    if startup_failover.trigger("upstream_ready_timeout", None).await {
                        tracing::warn!(
                            error.type = "upstream_ready_timeout",
                            anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                            "startup_upstream_ready_timeout_failing_over"
                        );
                        let _ = shutdown_tx.send(ShutdownSignal::Failover);
                        break;
                    }
                    if let Ok(signal) = shutdown_rx.try_recv() {
                        Self::forward_shutdown_close_to_upstream(&mut upstream_sender, Some(signal))
                            .await;
                        break;
                    }
                    if startup_failover.disarm().is_failed_over() {
                        break;
                    }
                    tracing::error!(
                        error.type = "upstream_ready_timeout",
                        anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                        "upstream_ready_timeout"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Close {
                        code: DEFAULT_CLOSE_CODE,
                        reason: "upstream_ready_timeout".to_string(),
                    });
                    send_upstream_close_best_effort(
                        &mut upstream_sender,
                        DEFAULT_CLOSE_CODE,
                        "upstream_ready_timeout".to_string(),
                    )
                    .await;
                    break;
                }

                msg_opt = client_receiver.next() => {
                    let Some(msg_result) = msg_opt else {
                        if startup_failover.disarm().is_failed_over() {
                            break;
                        }
                        let _ = shutdown_tx.send(ShutdownSignal::Close {
                            code: DEFAULT_CLOSE_CODE,
                            reason: "client_disconnected".to_string(),
                        });
                        send_upstream_close_best_effort(
                            &mut upstream_sender,
                            DEFAULT_CLOSE_CODE,
                            "client_disconnected".to_string(),
                        )
                        .await;
                        break;
                    };

                    let msg = match msg_result {
                        Ok(m) => m,
                        Err(_e) => {
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            tracing::error!(
                                error.type = "ws_client_receive_error",
                                "client_receive_error"
                            );
                            let _ = shutdown_tx.send(ShutdownSignal::Close {
                                code: DEFAULT_CLOSE_CODE,
                                reason: "client_error".to_string(),
                            });
                            send_upstream_close_best_effort(
                                &mut upstream_sender,
                                DEFAULT_CLOSE_CODE,
                                "client_error".to_string(),
                            )
                            .await;
                            break;
                        }
                    };

                    match msg {
                        Message::Text(_) | Message::Binary(_) => {
                            if startup_replay.record_or_disarm(&msg, &startup_failover)
                                == ReplayObservation::StopForFailover
                            {
                                break;
                            }
                            if Self::forward_client_data_message(
                                msg,
                                &mut pending,
                                &control_types,
                                &mut first_msg_transformer,
                                &client_message_filter,
                                &client_binary_message_mapper,
                                &shutdown_tx,
                                &mut shutdown_rx,
                                &mut upstream_sender,
                                upstream_ready,
                                &startup_failover,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        Message::Ping(data) => {
                            let send_result = tokio::select! {
                                biased;
                                signal = recv_shutdown(&mut shutdown_rx) => {
                                    Self::forward_shutdown_close_to_upstream(&mut upstream_sender, signal).await;
                                    break;
                                }
                                result = upstream_sender.send(TungsteniteMessage::Ping(data.to_vec().into())) => result,
                            };
                            if let Err(e) = send_result {
                                tracing::error!(
                                    error = ?e,
                                    "upstream_ping_failed"
                                );
                            }
                        }
                        Message::Pong(data) => {
                            let send_result = tokio::select! {
                                biased;
                                signal = recv_shutdown(&mut shutdown_rx) => {
                                    Self::forward_shutdown_close_to_upstream(&mut upstream_sender, signal).await;
                                    break;
                                }
                                result = upstream_sender.send(TungsteniteMessage::Pong(data.to_vec().into())) => result,
                            };
                            if let Err(e) = send_result {
                                tracing::error!(
                                    error = ?e,
                                    "upstream_pong_failed"
                                );
                            }
                        }
                        Message::Close(frame) => {
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            let (code, reason) = convert::extract_axum_close(frame, "client_closed");
                            tracing::info!(
                                anarlog.ws.close.code = code,
                                anarlog.ws.close.reason = %reason,
                                "ws_client_close_received"
                            );
                            let _ = shutdown_tx.send(ShutdownSignal::Close {
                                code,
                                reason: reason.clone(),
                            });
                            send_upstream_close_best_effort(&mut upstream_sender, code, reason)
                                .await;
                            break;
                        }
                    }
                }
            }
        }

        (client_receiver, startup_replay)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_upstream_to_client(
        mut upstream_receiver: UpstreamReceiver,
        mut client_sender: ClientSender,
        shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
        provider_name: Option<Arc<str>>,
        response_transformer: Option<ResponseTransformer>,
        mut readiness: Option<(UpstreamEvent, ReadyNotifier)>,
        startup_failover: Arc<StartupFailoverState>,
    ) -> (ClientSender, bool) {
        let mut sent_client_close = false;
        loop {
            tokio::select! {
                biased;

                signal = recv_shutdown(&mut shutdown_rx) => {
                    if let Some(ShutdownSignal::Close { code, reason }) = signal {
                        send_client_close_best_effort(&mut client_sender, code, reason).await;
                        sent_client_close = true;
                    }
                    break;
                }

                msg_opt = upstream_receiver.next() => {
                    let Some(msg_result) = msg_opt else {
                        if startup_failover.disarm().is_failed_over() {
                            break;
                        }
                        let _ = shutdown_tx.send(ShutdownSignal::Abort);
                        break;
                    };

                    let msg = match msg_result {
                        Ok(m) => m,
                        Err(_e) => {
                            if startup_failover
                                .trigger("ws_upstream_receive_error", None)
                                .await
                            {
                                tracing::warn!(
                                    error.type = "ws_upstream_receive_error",
                                    "startup_upstream_receive_error_failing_over"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                break;
                            }
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            tracing::error!(
                                error.type = "ws_upstream_receive_error",
                                "upstream_receive_error"
                            );
                            let _ = shutdown_tx.send(ShutdownSignal::Abort);
                            break;
                        }
                    };

                    match msg {
                        TungsteniteMessage::Text(text) => {
                            let text_str = text.as_str();
                            let text_bytes = text_str.as_bytes();

                            if readiness.as_ref().is_some_and(|(r, _)| r.matches(text_str))
                                && let Some((_, notifier)) = readiness.take()
                            {
                                let _ = notifier.send(true);
                            }

                            if let Some(upstream_err) = Provider::detect_any_error(text_bytes) {
                                if is_retryable_startup_error(&upstream_err)
                                    && startup_failover.is_armed()
                                {
                                    let payload = match &response_transformer {
                                        Some(transformer) => transformer(text_str),
                                        None => Some(text_str.to_string()),
                                    };
                                    let terminal_error = TerminalProviderError::from_provider_error(
                                        &upstream_err,
                                        payload,
                                    );
                                    if startup_failover
                                        .trigger("upstream_startup_error", Some(terminal_error))
                                        .await
                                    {
                                        tracing::warn!(
                                            http.response.status_code = upstream_err.http_code,
                                            anarlog.stt.provider.error_code = ?upstream_err.provider_code,
                                            error.type = "provider_rejected_stream",
                                            "upstream_startup_error_detected"
                                        );
                                        let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                        break;
                                    }
                                }
                                if startup_failover.disarm().is_failed_over() {
                                    break;
                                }
                                tracing::warn!(
                                    http.response.status_code = upstream_err.http_code,
                                    anarlog.stt.provider.error_code = ?upstream_err.provider_code,
                                    error.type = "provider_rejected_stream",
                                    "upstream_error_detected"
                                );

                                let close_code = upstream_err.to_ws_close_code();
                                let close_reason = "provider error".to_string();
                                // A transformed error is the client's terminal event, so the
                                // stream then closes normally instead of erroring twice.
                                let (output_text, client_close_code) = match &response_transformer
                                {
                                    Some(transformer) => match transformer(text_str) {
                                        Some(transformed) => (transformed, 1000),
                                        None => {
                                            let provider =
                                                provider_name.as_deref().unwrap_or("anarlog");
                                            let synthesized =
                                                TerminalProviderError::from_provider_error(
                                                    &upstream_err,
                                                    None,
                                                )
                                                .serialized_payload(provider);
                                            (synthesized, close_code)
                                        }
                                    },
                                    None => (text_str.to_string(), close_code),
                                };

                                let _ = client_sender.send(Message::Text(output_text.into())).await;
                                let _ = client_sender
                                    .send(convert::to_axum_close(
                                        client_close_code,
                                        close_reason.clone(),
                                    ))
                                    .await;
                                sent_client_close = true;
                                let _ = shutdown_tx.send(ShutdownSignal::Close {
                                    code: close_code,
                                    reason: close_reason,
                                });
                                break;
                            }

                            let output_text = match &response_transformer {
                                Some(transformer) => match transformer(text_str) {
                                    Some(transformed) => transformed,
                                    None => continue,
                                },
                                None => text_str.to_string(),
                            };

                            let commits = text_commits_upstream(&output_text);
                            if !forward_client_text_with_failover(
                                &mut client_sender,
                                output_text,
                                commits,
                                &startup_failover,
                                &shutdown_tx,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        TungsteniteMessage::Binary(data) => {
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            if client_sender.send(Message::Binary(data.to_vec().into())).await.is_err() {
                                let _ = shutdown_tx.send(ShutdownSignal::Close {
                                    code: DEFAULT_CLOSE_CODE,
                                    reason: "client_send_failed".to_string(),
                                });
                                break;
                            }
                        }
                        TungsteniteMessage::Ping(data) => {
                            if let Err(e) = client_sender.send(Message::Ping(data.to_vec().into())).await {
                                tracing::error!(
                                    error = ?e,
                                    "client_ping_failed"
                                );
                            }
                        }
                        TungsteniteMessage::Pong(data) => {
                            if let Err(e) = client_sender.send(Message::Pong(data.to_vec().into())).await {
                                tracing::error!(
                                    error = ?e,
                                    "client_pong_failed"
                                );
                            }
                        }
                        TungsteniteMessage::Close(frame) => {
                            if frame.as_ref().is_some_and(|frame| {
                                is_retryable_startup_close_code(u16::from(frame.code))
                            }) && startup_failover
                                .trigger("upstream_startup_closed", None)
                                .await
                            {
                                let (code, reason) =
                                    convert::extract_tungstenite_close(frame, "upstream_closed");
                                tracing::warn!(
                                    anarlog.ws.close.code = code,
                                    anarlog.ws.close.reason = %reason,
                                    "ws_upstream_startup_abnormal_close"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Failover);
                                break;
                            }
                            if startup_failover.disarm().is_failed_over() {
                                break;
                            }
                            let (code, reason) =
                                convert::extract_tungstenite_close(frame, "upstream_closed");
                            if code == 1000 {
                                tracing::info!(
                                    anarlog.ws.close.code = code,
                                    anarlog.ws.close.reason = %reason,
                                    "ws_upstream_close_received"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Close {
                                    code,
                                    reason: reason.clone(),
                                });
                                send_client_close_best_effort(&mut client_sender, code, reason)
                                    .await;
                                sent_client_close = true;
                            } else {
                                tracing::warn!(
                                    anarlog.ws.close.code = code,
                                    anarlog.ws.close.reason = %reason,
                                    "ws_upstream_abnormal_close"
                                );
                                let _ = shutdown_tx.send(ShutdownSignal::Abort);
                            }
                            break;
                        }
                        TungsteniteMessage::Frame(_) => {}
                    }
                }
            }
        }

        (client_sender, sent_client_close)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::ClientRequestBuilder;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    use super::super::channel_split::ChannelSplitProxy;

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn channel_split_dial_preserves_custom_user_agent_and_appends_anarlog_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let tx = tx.clone();
                let _ws = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                    let ua = req
                        .headers()
                        .get("user-agent")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let _ = tx.send(ua);
                    Ok(resp)
                })
                .await
                .unwrap();
            }
        });

        let ws_url = format!("ws://{addr}/listen");
        let uri: axum::http::Uri = ws_url.parse().unwrap();
        let split_proxy = ChannelSplitProxy::with_split_requests(
            ClientRequestBuilder::new(uri.clone()).with_header("User-Agent", "Provider/1.0"),
            ClientRequestBuilder::new(uri).with_header("User-Agent", "Provider/1.0 Anarlog"),
            [None, None],
            [None, None],
            Duration::from_secs(5),
            None,
        );
        let _ = split_proxy.connect_upstreams().await.unwrap();
        assert_eq!(
            rx.recv().await.unwrap().as_deref(),
            Some("Provider/1.0 Anarlog")
        );
        assert_eq!(
            rx.recv().await.unwrap().as_deref(),
            Some("Provider/1.0 Anarlog")
        );

        server.await.unwrap();
    }
}
