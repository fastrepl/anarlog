use hyper_util::client::proxy::matcher::Matcher;
use serde::de::DeserializeOwned;
use tokio::time::{Instant, sleep_until};

use futures_util::{
    SinkExt, Stream, StreamExt,
    future::{FutureExt, pending},
};
pub use tokio_tungstenite::tungstenite::{
    ClientRequestBuilder, Utf8Bytes, client::IntoClientRequest, protocol::Message,
};

pub use crate::retry::{WebSocketConnectPolicy, WebSocketRetryCallback, WebSocketRetryEvent};

const TRAILING_MESSAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

enum ControlCommand {
    Finalize(Box<dyn FnOnce() -> Vec<Message> + Send>),
}

#[derive(Debug, PartialEq)]
enum SendState {
    Streaming(Instant),
    Uncontrolled(Instant),
    InputEnded(Instant),
    Closing(Option<Instant>),
}

enum SendEvent {
    Sent,
    AudioEnded,
    ControlClosed,
    Finalized,
    GraceElapsed,
    Stopped,
}

impl SendState {
    fn on(self, event: SendEvent, now: Instant) -> Self {
        use SendEvent::*;
        let grace_until = Some(now + TRAILING_MESSAGE_GRACE);
        match (self, event) {
            (_, Stopped) => Self::Closing(None),
            (state @ Self::Closing(_), _) => state,
            (_, Finalized) => Self::Closing(grace_until),
            (Self::Streaming(_), Sent) => Self::Streaming(now),
            (Self::Uncontrolled(_), Sent) => Self::Uncontrolled(now),
            (Self::Streaming(_), AudioEnded) => Self::InputEnded(now + TRAILING_MESSAGE_GRACE),
            (Self::Uncontrolled(_), AudioEnded) | (Self::InputEnded(_), ControlClosed) => {
                Self::Closing(grace_until)
            }
            (Self::Streaming(last_sent), ControlClosed) => Self::Uncontrolled(last_sent),
            (Self::InputEnded(_), GraceElapsed) => Self::Closing(None),
            (state @ (Self::Streaming(_) | Self::Uncontrolled(_)), GraceElapsed)
            | (state @ Self::Uncontrolled(_), ControlClosed)
            | (state @ Self::InputEnded(_), Sent | AudioEnded) => state,
        }
    }
}

struct OutputDropGuard(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for OutputDropGuard {
    fn drop(&mut self) {
        if let Some(cancel_tx) = self.0.take() {
            let _ = cancel_tx.send(());
        }
    }
}

#[derive(Clone)]
struct KeepAliveConfig {
    interval: std::time::Duration,
    message: Message,
}

#[derive(Clone)]
pub struct WebSocketHandle {
    control_tx: tokio::sync::mpsc::UnboundedSender<ControlCommand>,
}

impl WebSocketHandle {
    pub async fn finalize_with_text(&self, text: Utf8Bytes) {
        self.finalize_with_message(move || Message::Text(text))
            .await;
    }

    pub async fn finalize_with_message(&self, message: impl FnOnce() -> Message + Send + 'static) {
        self.finalize_with_messages(move || vec![message()]).await;
    }

    pub async fn finalize_with_messages(
        &self,
        message: impl FnOnce() -> Vec<Message> + Send + 'static,
    ) {
        let _ = self
            .control_tx
            .send(ControlCommand::Finalize(Box::new(message)));
    }
}

pub trait WebSocketIO: Send + 'static {
    type Data: Send;
    type Input: Send;
    type Output: DeserializeOwned;

    fn to_input(data: Self::Data) -> Self::Input;
    fn to_message(input: Self::Input) -> Message;
    fn from_message(msg: Message) -> Result<Option<Self::Output>, crate::Error>;
}

pub struct WebSocketClient {
    request: ClientRequestBuilder,
    keep_alive: Option<KeepAliveConfig>,
    connect_policy: WebSocketConnectPolicy,
    on_retry: Option<WebSocketRetryCallback>,
    request_headers: Option<crate::retry::RequestHeaders>,
    proxy: Matcher,
    initial_response_type: Option<&'static str>,
    initial_response_field: &'static str,
    initial_response_ignored_types: &'static [&'static str],
}

impl WebSocketClient {
    pub fn new(request: ClientRequestBuilder) -> Self {
        Self {
            request,
            keep_alive: None,
            connect_policy: WebSocketConnectPolicy::default(),
            on_retry: None,
            request_headers: None,
            proxy: Matcher::from_system(),
            initial_response_type: None,
            initial_response_field: "type",
            initial_response_ignored_types: &[],
        }
    }

    pub fn with_keep_alive_message(
        mut self,
        interval: std::time::Duration,
        message: Message,
    ) -> Self {
        self.keep_alive = Some(KeepAliveConfig { interval, message });
        self
    }

    pub fn with_initial_response_type(mut self, event_type: &'static str) -> Self {
        self.initial_response_type = Some(event_type);
        self
    }

    pub fn with_initial_response_field(mut self, field: &'static str) -> Self {
        self.initial_response_field = field;
        self
    }

    pub fn with_initial_response_ignored_types(mut self, types: &'static [&'static str]) -> Self {
        self.initial_response_ignored_types = types;
        self
    }

    pub fn with_connect_policy(mut self, policy: WebSocketConnectPolicy) -> Self {
        self.connect_policy = policy;
        self
    }

    pub fn on_retry(mut self, callback: WebSocketRetryCallback) -> Self {
        self.on_retry = Some(callback);
        self
    }

    /// Adds headers chosen for each connection attempt from the handshake's destination, so a
    /// retry sends what applies when it is made rather than what applied to the first attempt.
    pub fn with_request_headers(
        mut self,
        headers: impl Fn(&tokio_tungstenite::tungstenite::http::Uri) -> Vec<(String, String)>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.request_headers = Some(std::sync::Arc::new(headers));
        self
    }

    pub fn with_proxy(mut self, proxy: Matcher) -> Self {
        self.proxy = proxy;
        self
    }

    pub async fn from_audio<T: WebSocketIO, S: Stream<Item = T::Data> + Send + Unpin + 'static>(
        &self,
        initial_message: Option<Message>,
        mut audio_stream: S,
    ) -> Result<
        (
            impl Stream<Item = Result<T::Output, crate::Error>> + use<T, S>,
            WebSocketHandle,
        ),
        crate::Error,
    > {
        let keep_alive_config = self.keep_alive.clone();
        let ws_stream = crate::retry::connect_with_retry(
            self.request.clone(),
            &self.connect_policy,
            &self.proxy,
            self.on_retry.as_ref(),
            self.request_headers.as_ref(),
        )
        .await?;

        let (mut ws_sender, mut ws_receiver) = ws_stream.split();
        let mut initial_message = initial_message;
        if let Some(expected) = self.initial_response_type {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                if let Some(message) = initial_message.take() {
                    ws_sender.send(message).await?;
                }
                loop {
                    match ws_receiver.next().await {
                        Some(Ok(Message::Text(text))) => {
                            let event: serde_json::Value =
                                serde_json::from_str(&text).map_err(|_| {
                                    crate::Error::ParseError {
                                        message: "invalid session acknowledgement".into(),
                                    }
                                })?;
                            let field = self.initial_response_field;
                            let actual = if field.starts_with('/') {
                                event.pointer(field)
                            } else {
                                event.get(field)
                            };
                            if actual.and_then(|v| v.as_str()) == Some(expected) {
                                return Ok::<_, crate::Error>(());
                            }
                            if actual.and_then(|v| v.as_str()).is_some_and(|kind| {
                                self.initial_response_ignored_types.contains(&kind)
                            }) {
                                continue;
                            }
                            return Err(crate::Error::InvalidRequest {
                                message: format!(
                                    "session configuration rejected: {}",
                                    event
                                        .pointer("/error/code")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("unexpected acknowledgement")
                                ),
                            });
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            ws_sender.send(Message::Pong(payload)).await?
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            return Err(crate::Error::InvalidRequest {
                                message: "connection closed before session acknowledgement".into(),
                            });
                        }
                        Some(Err(error)) => return Err(error.into()),
                        _ => {}
                    }
                }
            })
            .await
            .map_err(crate::Error::Timeout)??;
        }

        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel::<crate::Error>();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let handle = WebSocketHandle { control_tx };

        let _send_task = tokio::spawn(async move {
            if let Some(msg) = initial_message
                && let Err(e) = ws_sender.send(msg).await
            {
                tracing::error!("ws_initial_message_failed: {:?}", e);
                let _ = error_tx.send(e.into());
                return;
            }

            let failed = |label: &str, e: tokio_tungstenite::tungstenite::Error| {
                tracing::error!("{label}: {:?}", e);
                let _ = error_tx.send(e.into());
                SendEvent::Stopped
            };
            let mut state = SendState::Streaming(Instant::now());

            let grace_until = loop {
                let (last_sent, control_open, input_end) = match state {
                    SendState::Streaming(last_sent) => (Some(last_sent), true, None),
                    SendState::Uncontrolled(last_sent) => (Some(last_sent), false, None),
                    SendState::InputEnded(grace_until) => (None, true, Some(grace_until)),
                    SendState::Closing(grace_until) => break grace_until,
                };
                let keep_alive_fut = match keep_alive_config.as_ref().zip(last_sent) {
                    Some((cfg, at)) => sleep_until(at + cfg.interval).map(move |_| cfg).boxed(),
                    None => pending().boxed(),
                };
                let input_end_fut = sleep_until(input_end.unwrap_or_else(Instant::now));

                let event = tokio::select! {
                    biased;

                    _ = &mut cancel_rx => SendEvent::Stopped,
                    cfg = keep_alive_fut => match ws_sender.send(cfg.message.clone()).await {
                        Ok(()) => SendEvent::Sent,
                        Err(e) => failed("ws_keepalive_failed", e),
                    },
                    maybe_data = audio_stream.next(), if last_sent.is_some() => match maybe_data {
                        Some(data) => match ws_sender.send(T::to_message(T::to_input(data))).await {
                            Ok(()) => SendEvent::Sent,
                            Err(e) => failed("ws_send_failed", e),
                        },
                        None => SendEvent::AudioEnded,
                    },
                    _ = input_end_fut, if input_end.is_some() => SendEvent::GraceElapsed,
                    command = control_rx.recv(), if control_open => match command {
                        Some(ControlCommand::Finalize(message)) => 'finalize: {
                            for message in message() {
                                if let Err(e) = ws_sender.send(message).await {
                                    break 'finalize failed("ws_finalize_failed", e);
                                }
                            }
                            SendEvent::Finalized
                        }
                        None => SendEvent::ControlClosed,
                    },
                };
                state = state.on(event, Instant::now());
            };

            if let Some(grace_until) = grace_until {
                tokio::select! {
                    _ = sleep_until(grace_until) => {}
                    _ = &mut cancel_rx => {}
                }
            }

            let _ = ws_sender.close().await;
        });

        let output_stream = async_stream::stream! {
            let _drop_guard = OutputDropGuard(Some(cancel_tx));

            loop {
                tokio::select! {
                    biased;

                    Some(msg_result) = ws_receiver.next() => {
                        match msg_result {
                            Ok(msg) => {
                                match msg {
                                    Message::Text(_) | Message::Binary(_) => {
                                        match T::from_message(msg) {
                                            Ok(Some(output)) => {
                                                yield Ok(output);
                                            }
                                            Ok(None) => {}
                                            Err(error) => {
                                                yield Err(error);
                                                break;
                                            }
                                        }
                                    }
                                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                                    Message::Close(frame) => {
                                        if let Ok(error) = error_rx.try_recv() {
                                            yield Err(error);
                                            break;
                                        }

                                        if let Some(frame) = frame
                                            && frame.code != tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal
                                        {
                                            yield Err(crate::Error::remote_closed(
                                                Some(u16::from(frame.code)),
                                                frame.reason.to_string(),
                                            ));
                                        }

                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::error!("ws_receiver_failed: {:?}", e);
                                yield Err(e.into());
                                break;
                            }
                        }
                    }
                    Some(error) = error_rx.recv() => {
                        yield Err(error);
                        break;
                    }
                    else => {
                        if let Ok(error) = error_rx.try_recv() {
                            yield Err(error);
                        }
                        break;
                    }
                }
            }
        };

        Ok((output_stream, handle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_state_transitions() {
        use SendEvent::*;
        use SendState::*;

        let now = Instant::now();
        let later = now + std::time::Duration::from_secs(1);
        let grace = now + TRAILING_MESSAGE_GRACE;
        let rows = [
            (Streaming(later), Sent, Streaming(now)),
            (Streaming(later), AudioEnded, InputEnded(grace)),
            (Streaming(later), ControlClosed, Uncontrolled(later)),
            (Streaming(later), Finalized, Closing(Some(grace))),
            (Streaming(later), GraceElapsed, Streaming(later)),
            (Streaming(later), Stopped, Closing(None)),
            (Uncontrolled(later), Sent, Uncontrolled(now)),
            (Uncontrolled(later), AudioEnded, Closing(Some(grace))),
            (Uncontrolled(later), ControlClosed, Uncontrolled(later)),
            (Uncontrolled(later), Finalized, Closing(Some(grace))),
            (Uncontrolled(later), GraceElapsed, Uncontrolled(later)),
            (Uncontrolled(later), Stopped, Closing(None)),
            (InputEnded(later), Sent, InputEnded(later)),
            (InputEnded(later), AudioEnded, InputEnded(later)),
            (InputEnded(later), ControlClosed, Closing(Some(grace))),
            (InputEnded(later), Finalized, Closing(Some(grace))),
            (InputEnded(later), GraceElapsed, Closing(None)),
            (InputEnded(later), Stopped, Closing(None)),
            (Closing(Some(later)), Sent, Closing(Some(later))),
            (Closing(Some(later)), AudioEnded, Closing(Some(later))),
            (
                Closing(Some(later)),
                ControlClosed,
                Closing(Some(later)),
            ),
            (Closing(Some(later)), Finalized, Closing(Some(later))),
            (Closing(Some(later)), GraceElapsed, Closing(Some(later))),
            (Closing(Some(later)), Stopped, Closing(None)),
        ];

        for (index, (state, event, expected)) in rows.into_iter().enumerate() {
            assert_eq!(state.on(event, now), expected, "row {index}");
        }
    }
}
