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

use super::builder::WebSocketProxyBuilder;
use super::pending::{FlushError, PendingState, QueuedPayload};
use super::types::{
    ClientBinaryMessage, ClientBinaryMessageMapper, ClientMessageFilter, ClientReceiver,
    ClientSender, ControlMessageTypes, DEFAULT_CLOSE_CODE, FirstMessageTransformer, InitialMessage,
    OnCloseCallback, ReadyNotifier, ReadyWaiter, ResponseTransformer, ShutdownSignal,
    UpstreamEvent, UpstreamReceiver, UpstreamSender, convert, is_control_message, ready_channel,
    wait_until_ready,
};

pub(crate) const UPSTREAM_READY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct WebSocketProxy {
    upstream_request: ClientRequestBuilder,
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

    pub(crate) fn with_client_binary_message_mapper(
        mut self,
        mapper: ClientBinaryMessageMapper,
    ) -> Self {
        self.client_binary_message_mapper = Some(mapper);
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

    pub(crate) async fn run_connected(
        &self,
        client_socket: WebSocket,
        upstream_stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    ) {
        Self::run_proxy_loop(
            client_socket,
            upstream_stream,
            self.control_message_types.clone(),
            self.transform_first_message.clone(),
            self.initial_message.clone(),
            self.response_transformer.clone(),
            self.on_close.clone(),
            self.client_message_filter.clone(),
            self.client_binary_message_mapper.clone(),
            self.upstream_readiness.clone(),
        )
        .await;
    }

    pub async fn handle(&self, client_socket: WebSocket) -> Result<(), crate::ProxyError> {
        let upstream_stream = self.connect_upstream().await?;
        self.run_connected(client_socket, upstream_stream).await;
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
        upstream_stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        control_message_types: Option<ControlMessageTypes>,
        transform_first_message: Option<FirstMessageTransformer>,
        initial_message: Option<InitialMessage>,
        response_transformer: Option<ResponseTransformer>,
        on_close: Option<OnCloseCallback>,
        client_message_filter: Option<ClientMessageFilter>,
        client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
        upstream_readiness: Option<UpstreamEvent>,
    ) {
        let start_time = Instant::now();

        let (upstream_sender, upstream_receiver) = upstream_stream.split();
        let (client_sender, client_receiver) = client_socket.split();

        let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownSignal>(1);
        let shutdown_rx2 = shutdown_tx.subscribe();
        let (ready_tx, ready_rx) = ready_channel(upstream_readiness.as_ref());

        let client_to_upstream = Self::run_client_to_upstream(
            client_receiver,
            upstream_sender,
            shutdown_tx.clone(),
            shutdown_rx,
            control_message_types,
            transform_first_message,
            initial_message,
            client_message_filter,
            client_binary_message_mapper,
            ready_rx,
        );

        let upstream_to_client = Self::run_upstream_to_client(
            upstream_receiver,
            client_sender,
            shutdown_tx.clone(),
            shutdown_rx2,
            response_transformer,
            upstream_readiness.map(|readiness| (readiness, ready_tx)),
        );

        let _ = tokio::join!(client_to_upstream, upstream_to_client);

        let duration = start_time.elapsed();
        if let Some(on_close) = on_close {
            on_close(duration).await;
        }

        tracing::info!(
            anarlog.duration_ms = duration.as_millis() as u64,
            "websocket_proxy_connection_closed"
        );
    }

    async fn process_data_message(
        pending: &mut PendingState,
        data: Vec<u8>,
        is_text: bool,
        control_types: &Option<ControlMessageTypes>,
        shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
        upstream_sender: &mut UpstreamSender,
        upstream_ready: bool,
    ) -> bool {
        let is_control = control_types
            .as_ref()
            .is_some_and(|types| is_control_message(&data, types));
        let size = data.len();
        let queued = QueuedPayload { data, is_text };

        if let Err(reason) = pending.enqueue(queued, is_control) {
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
            return true;
        }

        if !upstream_ready {
            return false;
        }

        Self::flush_pending(pending, shutdown_tx, upstream_sender).await
    }

    async fn flush_pending(
        pending: &mut PendingState,
        shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
        upstream_sender: &mut UpstreamSender,
    ) -> bool {
        if let Err(e) = pending.flush_to(upstream_sender).await {
            match e {
                FlushError::SendFailed => {
                    tracing::error!(
                        error.type = "upstream_send_failed",
                        error = ?e,
                        "pending_flush_failed"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Abort);
                }
                FlushError::InvalidUtf8 => {
                    tracing::error!(
                        error.type = "invalid_utf8_in_message",
                        error = ?e,
                        "pending_flush_failed"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Close {
                        code: DEFAULT_CLOSE_CODE,
                        reason: "invalid_utf8_in_message".to_string(),
                    });
                }
            }
            return true;
        }

        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_client_to_upstream(
        mut client_receiver: ClientReceiver,
        mut upstream_sender: UpstreamSender,
        shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
        control_types: Option<ControlMessageTypes>,
        mut first_msg_transformer: Option<FirstMessageTransformer>,
        initial_message: Option<InitialMessage>,
        client_message_filter: Option<ClientMessageFilter>,
        client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
        mut ready_rx: ReadyWaiter,
    ) {
        let mut pending = PendingState::default();
        let mut upstream_ready = *ready_rx.borrow();
        let ready_deadline = tokio::time::sleep(UPSTREAM_READY_TIMEOUT);
        tokio::pin!(ready_deadline);

        if let Some(msg) = initial_message {
            if let Err(_e) = upstream_sender
                .send(TungsteniteMessage::Text(msg.as_str().into()))
                .await
            {
                tracing::error!(error.type = "upstream_send_failed", "initial_message_send_failed");
                let _ = shutdown_tx.send(ShutdownSignal::Abort);
                return;
            }
            tracing::debug!("initial_message_sent");
        }

        loop {
            tokio::select! {
                biased;

                result = shutdown_rx.recv() => {
                    if let Ok(signal) = result
                        && let ShutdownSignal::Close { code, reason } = signal {
                            let _ = upstream_sender.send(convert::to_tungstenite_close(code, reason)).await;
                        }
                    break;
                }

                _ = wait_until_ready(&mut ready_rx), if !upstream_ready => {
                    upstream_ready = true;
                    tracing::debug!("upstream_ready");
                    if Self::flush_pending(&mut pending, &shutdown_tx, &mut upstream_sender).await {
                        break;
                    }
                }

                _ = &mut ready_deadline, if !upstream_ready => {
                    tracing::error!(
                        error.type = "upstream_ready_timeout",
                        anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                        "upstream_ready_timeout"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Close {
                        code: DEFAULT_CLOSE_CODE,
                        reason: "upstream_ready_timeout".to_string(),
                    });
                    break;
                }

                msg_opt = client_receiver.next() => {
                    let Some(msg_result) = msg_opt else {
                        let _ = shutdown_tx.send(ShutdownSignal::Close {
                            code: DEFAULT_CLOSE_CODE,
                            reason: "client_disconnected".to_string(),
                        });
                        break;
                    };

                    let msg = match msg_result {
                        Ok(m) => m,
                        Err(_e) => {
                            tracing::error!(
                                error.type = "ws_client_receive_error",
                                "client_receive_error"
                            );
                            let _ = shutdown_tx.send(ShutdownSignal::Close {
                                code: DEFAULT_CLOSE_CODE,
                                reason: "client_error".to_string(),
                            });
                            break;
                        }
                    };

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
                                    None => continue,
                                },
                                None => text_str,
                            };

                            let data = text_str.into_bytes();

                            if Self::process_data_message(&mut pending, data, true, &control_types, &shutdown_tx, &mut upstream_sender, upstream_ready).await {
                                break;
                            }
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
                                    None => continue,
                                },
                                None => ClientBinaryMessage::Binary(bytes.to_vec()),
                            };

                            let (data, is_text) = match mapped {
                                ClientBinaryMessage::Text(text) => (text.into_bytes(), true),
                                ClientBinaryMessage::Binary(data) => (data, false),
                            };

                            if Self::process_data_message(&mut pending, data, is_text, &control_types, &shutdown_tx, &mut upstream_sender, upstream_ready).await {
                                break;
                            }
                        }
                        Message::Ping(data) => {
                            if let Err(e) = upstream_sender.send(TungsteniteMessage::Ping(data.to_vec().into())).await {
                                tracing::error!(
                                    error = ?e,
                                    "upstream_ping_failed"
                                );
                            }
                        }
                        Message::Pong(data) => {
                            if let Err(e) = upstream_sender.send(TungsteniteMessage::Pong(data.to_vec().into())).await {
                                tracing::error!(
                                    error = ?e,
                                    "upstream_pong_failed"
                                );
                            }
                        }
                        Message::Close(frame) => {
                            let (code, reason) = convert::extract_axum_close(frame, "client_closed");
                            tracing::info!(
                                anarlog.ws.close.code = code,
                                anarlog.ws.close.reason = %reason,
                                "ws_client_close_received"
                            );
                            let _ = shutdown_tx.send(ShutdownSignal::Close { code, reason });
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn run_upstream_to_client(
        mut upstream_receiver: UpstreamReceiver,
        mut client_sender: ClientSender,
        shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
        response_transformer: Option<ResponseTransformer>,
        mut readiness: Option<(UpstreamEvent, ReadyNotifier)>,
    ) {
        let mut pending_error: Option<(u16, String)> = None;

        loop {
            tokio::select! {
                biased;

                result = shutdown_rx.recv() => {
                    if let Ok(signal) = result
                        && let ShutdownSignal::Close { code, reason } = signal {
                            let _ = client_sender.send(convert::to_axum_close(code, reason)).await;
                        }
                    break;
                }

                msg_opt = upstream_receiver.next() => {
                    let Some(msg_result) = msg_opt else {
                        let signal = pending_error
                            .take()
                            .map(|(code, reason)| ShutdownSignal::Close { code, reason })
                            .unwrap_or(ShutdownSignal::Abort);
                        let _ = shutdown_tx.send(signal);
                        break;
                    };

                    let msg = match msg_result {
                        Ok(m) => m,
                        Err(_e) => {
                            tracing::error!(
                                error.type = "ws_upstream_receive_error",
                                "upstream_receive_error"
                            );
                            let signal = pending_error
                                .take()
                                .map(|(code, reason)| ShutdownSignal::Close { code, reason })
                                .unwrap_or(ShutdownSignal::Abort);
                            let _ = shutdown_tx.send(signal);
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
                                tracing::warn!(
                                    http.response.status_code = upstream_err.http_code,
                                    anarlog.stt.provider.error_code = ?upstream_err.provider_code,
                                    error.type = "provider_rejected_stream",
                                    "upstream_error_detected"
                                );

                                pending_error = Some((
                                    upstream_err.to_ws_close_code(),
                                    "provider error".to_string(),
                                ));
                            }

                            let output_text = match &response_transformer {
                                Some(transformer) => match transformer(text_str) {
                                    Some(transformed) => transformed,
                                    None => continue,
                                },
                                None => text_str.to_string(),
                            };

                            if client_sender.send(Message::Text(output_text.into())).await.is_err() {
                                let _ = shutdown_tx.send(ShutdownSignal::Close {
                                    code: DEFAULT_CLOSE_CODE,
                                    reason: "client_send_failed".to_string(),
                                });
                                break;
                            }
                        }
                        TungsteniteMessage::Binary(data) => {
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
                            let signal = if let Some((code, reason)) = pending_error.take() {
                                ShutdownSignal::Close { code, reason }
                            } else {
                                let (code, reason) =
                                    convert::extract_tungstenite_close(frame, "upstream_closed");
                                if code == 1000 {
                                    ShutdownSignal::Close { code, reason }
                                } else {
                                    tracing::warn!(
                                        anarlog.ws.close.code = code,
                                        anarlog.ws.close.reason = %reason,
                                        "ws_upstream_abnormal_close"
                                    );
                                    ShutdownSignal::Abort
                                }
                            };

                            if let ShutdownSignal::Close { code, reason } = &signal {
                                tracing::info!(
                                    anarlog.ws.close.code = *code,
                                    anarlog.ws.close.reason = %reason,
                                    "ws_upstream_close_received"
                                );
                            }

                            let _ = shutdown_tx.send(signal);
                            break;
                        }
                        TungsteniteMessage::Frame(_) => {}
                    }
                }
            }
        }
    }
}
