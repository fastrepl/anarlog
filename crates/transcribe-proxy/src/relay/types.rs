use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumMessage, WebSocket};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{Sink, SinkExt};
use owhisper_interface::stream::StreamResponse;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const DEFAULT_CLOSE_CODE: u16 = 1011;
pub const MAX_STARTUP_REPLAY_BYTES: usize = 512 * 1024;
pub(crate) const UPSTREAM_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const GUARDED_CLIENT_SEND_TIMEOUT: Duration = UPSTREAM_CLOSE_TIMEOUT;

pub type OnCloseCallback =
    Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
pub type ControlMessageTypes = Arc<HashSet<&'static str>>;
pub type FirstMessageTransformer = Arc<dyn Fn(String) -> String + Send + Sync>;
pub type InitialMessage = Arc<String>;
pub type ResponseTransformer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub type ClientMessageFilter = Arc<dyn Fn(String) -> Option<String> + Send + Sync>;
pub type ClientBinaryMessageMapper =
    Arc<dyn Fn(Vec<u8>) -> Option<ClientBinaryMessage> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientBinaryMessage {
    Text(String),
    Binary(Vec<u8>),
}

/// Matches an upstream JSON message by field value (readiness, completion, ...).
/// `field` is a top-level key or a JSON Pointer (leading `/`).
#[derive(Clone, Debug)]
pub struct UpstreamEvent {
    pub field: String,
    pub expected: String,
}

impl UpstreamEvent {
    pub fn new(field: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            expected: expected.into(),
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return false;
        };
        let actual = if self.field.starts_with('/') {
            value.pointer(&self.field)
        } else {
            value.get(&self.field)
        };
        actual.and_then(|v| v.as_str()) == Some(self.expected.as_str())
    }
}

pub type ReadyNotifier = tokio::sync::watch::Sender<bool>;
pub type ReadyWaiter = tokio::sync::watch::Receiver<bool>;

pub fn ready_channel(readiness: Option<&UpstreamEvent>) -> (ReadyNotifier, ReadyWaiter) {
    tokio::sync::watch::channel(readiness.is_none())
}

pub async fn wait_until_ready(waiter: &mut ReadyWaiter) {
    let _ = waiter.wait_for(|ready| *ready).await;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShutdownSignal {
    Close { code: u16, reason: String },
    Abort,
    Failover,
}

pub(crate) async fn recv_shutdown(
    rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
) -> Option<ShutdownSignal> {
    loop {
        match rx.recv().await {
            Ok(signal) => return Some(signal),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}

pub(crate) async fn send_upstream_close_best_effort(
    sender: &mut UpstreamSender,
    code: u16,
    reason: String,
) {
    let close = convert::to_tungstenite_close(code, reason);
    if tokio::time::timeout(UPSTREAM_CLOSE_TIMEOUT, sender.send(close))
        .await
        .is_err()
    {
        tracing::debug!(
            anarlog.timeout_ms = UPSTREAM_CLOSE_TIMEOUT.as_millis() as u64,
            "upstream_close_timed_out"
        );
    }
}

pub(crate) async fn send_client_close_best_effort<S>(sender: &mut S, code: u16, reason: String)
where
    S: Sink<AxumMessage> + Unpin,
{
    let close = convert::to_axum_close(code, reason);
    if tokio::time::timeout(UPSTREAM_CLOSE_TIMEOUT, sender.send(close))
        .await
        .is_err()
    {
        tracing::debug!(
            anarlog.timeout_ms = UPSTREAM_CLOSE_TIMEOUT.as_millis() as u64,
            "client_close_timed_out"
        );
    }
}

pub(crate) async fn forward_client_text_with_failover<S>(
    client_sender: &mut S,
    text: String,
    commits_upstream: bool,
    startup_failover: &StartupFailoverState,
    shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
) -> bool
where
    S: Sink<AxumMessage> + Unpin,
{
    let permit = match startup_failover
        .begin_client_forward(commits_upstream)
        .await
    {
        ClientForwardPermit::SendUnrestricted => None,
        ClientForwardPermit::SendGuarded(guard) => Some(guard),
        ClientForwardPermit::DropFailedOver => return false,
    };

    let send_future = client_sender.send(AxumMessage::Text(text.into()));
    let sent = match permit.as_ref() {
        Some(_) => tokio::time::timeout(GUARDED_CLIENT_SEND_TIMEOUT, send_future)
            .await
            .is_ok_and(|result| result.is_ok()),
        None => send_future.await.is_ok(),
    };

    if sent {
        return true;
    }

    // Disarm and publish Close while still holding the send gate so a timed-out or
    // failed guarded write cannot hand a half-flushed client socket to a retry attempt.
    if startup_failover.disarm().is_disarmed() {
        let _ = shutdown_tx.send(ShutdownSignal::Close {
            code: DEFAULT_CLOSE_CODE,
            reason: "client_send_failed".to_string(),
        });
    }
    drop(permit);
    false
}

#[derive(Clone, Debug)]
pub struct TerminalProviderError {
    pub payload: Option<String>,
    pub http_code: u16,
    pub message: String,
    pub close_code: u16,
    pub close_reason: String,
}

impl TerminalProviderError {
    pub fn from_provider_error(
        error: &owhisper_client::ProviderError,
        payload: Option<String>,
    ) -> Self {
        Self {
            payload,
            http_code: error.http_code,
            message: error.message.clone(),
            close_code: error.to_ws_close_code(),
            close_reason: "provider error".to_string(),
        }
    }

    pub fn synthetic(http_code: u16, message: impl Into<String>) -> Self {
        let message = message.into();
        let provider_error = owhisper_client::ProviderError::new(http_code, message.clone());
        Self {
            payload: None,
            http_code,
            message,
            close_code: provider_error.to_ws_close_code(),
            close_reason: "provider error".to_string(),
        }
    }

    pub fn serialized_payload(&self, provider: &str) -> String {
        if let Some(payload) = &self.payload {
            return payload.clone();
        }

        serde_json::to_string(&StreamResponse::ErrorResponse {
            error_code: Some(self.http_code as i32),
            error_message: self.message.clone(),
            provider: provider.to_string(),
        })
        .unwrap_or_else(|_| {
            r#"{"type":"Error","error_code":503,"error_message":"provider error","provider":"anarlog"}"#
                .to_string()
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFailoverMode {
    Disabled,
    ReportPreCommitFailure,
    FailoverWithReplay,
}

impl StartupFailoverMode {
    pub(crate) fn reports_startup_failure(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub(crate) fn buffers_replay(self) -> bool {
        matches!(self, Self::FailoverWithReplay)
    }
}

pub enum StreamingRunOutcome {
    Finished,
    RetryableStartupFailure {
        client_socket: Box<WebSocket>,
        replay_messages: Vec<AxumMessage>,
        error_type: &'static str,
        terminal_error: Option<TerminalProviderError>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailoverDisarmResult {
    Disarmed,
    AlreadyFailedOver,
}

impl FailoverDisarmResult {
    pub(crate) fn is_disarmed(self) -> bool {
        matches!(self, Self::Disarmed)
    }

    pub(crate) fn is_failed_over(self) -> bool {
        matches!(self, Self::AlreadyFailedOver)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayObservation {
    Continue,
    StopForFailover,
}

pub(crate) enum ClientForwardPermit<'a> {
    SendUnrestricted,
    SendGuarded(tokio::sync::MutexGuard<'a, ()>),
    DropFailedOver,
}

pub(crate) struct FailedOverOutcome {
    pub(crate) buffer_replay: bool,
    pub(crate) error_type: &'static str,
    pub(crate) terminal_error: Option<TerminalProviderError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseKind {
    Armed,
    Disarmed,
    FailedOver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObserveBytesOutcome {
    RecordInBuffer,
    ContinueUnbuffered,
    Disarmed,
    FailedOverRecord,
    FailedOverDrop,
}

enum FailoverPhase {
    Armed {
        buffer_replay: bool,
        observed_bytes: usize,
    },
    Disarmed,
    FailedOver {
        buffer_replay: bool,
        error_type: &'static str,
        terminal_error: Option<TerminalProviderError>,
    },
}

pub(crate) struct StartupFailoverState {
    phase: Mutex<FailoverPhase>,
    client_send_gate: tokio::sync::Mutex<()>,
}

impl StartupFailoverState {
    #[cfg(test)]
    pub(crate) fn new(mode: StartupFailoverMode) -> Self {
        Self::with_initial_bytes(mode, 0)
    }

    pub(crate) fn with_initial_bytes(
        mode: StartupFailoverMode,
        initial_observed_bytes: usize,
    ) -> Self {
        let phase = match mode {
            StartupFailoverMode::Disabled => FailoverPhase::Disarmed,
            StartupFailoverMode::ReportPreCommitFailure => FailoverPhase::Armed {
                buffer_replay: false,
                observed_bytes: initial_observed_bytes,
            },
            StartupFailoverMode::FailoverWithReplay => FailoverPhase::Armed {
                buffer_replay: true,
                observed_bytes: initial_observed_bytes,
            },
        };
        Self {
            phase: Mutex::new(phase),
            client_send_gate: tokio::sync::Mutex::new(()),
        }
    }

    fn lock_phase(&self) -> std::sync::MutexGuard<'_, FailoverPhase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn phase_kind(&self) -> PhaseKind {
        match *self.lock_phase() {
            FailoverPhase::Armed { .. } => PhaseKind::Armed,
            FailoverPhase::Disarmed => PhaseKind::Disarmed,
            FailoverPhase::FailedOver { .. } => PhaseKind::FailedOver,
        }
    }

    pub(crate) fn buffers_replay(&self) -> bool {
        match *self.lock_phase() {
            FailoverPhase::Armed { buffer_replay, .. }
            | FailoverPhase::FailedOver { buffer_replay, .. } => buffer_replay,
            FailoverPhase::Disarmed => false,
        }
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.phase_kind() == PhaseKind::Armed
    }

    pub(crate) fn is_failed_over(&self) -> bool {
        self.phase_kind() == PhaseKind::FailedOver
    }

    pub(crate) fn disarm(&self) -> FailoverDisarmResult {
        let mut phase = self.lock_phase();
        match *phase {
            FailoverPhase::Armed { .. } => {
                *phase = FailoverPhase::Disarmed;
                FailoverDisarmResult::Disarmed
            }
            FailoverPhase::Disarmed => FailoverDisarmResult::Disarmed,
            FailoverPhase::FailedOver { .. } => FailoverDisarmResult::AlreadyFailedOver,
        }
    }

    pub(crate) async fn trigger(
        &self,
        error_type: &'static str,
        terminal_error: Option<TerminalProviderError>,
    ) -> bool {
        if !self.is_armed() {
            return false;
        }
        let _gate = self.client_send_gate.lock().await;
        let mut phase = self.lock_phase();
        match *phase {
            FailoverPhase::Armed { buffer_replay, .. } => {
                *phase = FailoverPhase::FailedOver {
                    buffer_replay,
                    error_type,
                    terminal_error,
                };
                true
            }
            FailoverPhase::Disarmed | FailoverPhase::FailedOver { .. } => false,
        }
    }

    pub(crate) async fn begin_client_forward(
        &self,
        commits_upstream: bool,
    ) -> ClientForwardPermit<'_> {
        if commits_upstream {
            return match self.disarm() {
                FailoverDisarmResult::Disarmed => ClientForwardPermit::SendUnrestricted,
                FailoverDisarmResult::AlreadyFailedOver => ClientForwardPermit::DropFailedOver,
            };
        }

        match self.phase_kind() {
            PhaseKind::Disarmed => return ClientForwardPermit::SendUnrestricted,
            PhaseKind::FailedOver => return ClientForwardPermit::DropFailedOver,
            PhaseKind::Armed => {}
        }

        let guard = self.client_send_gate.lock().await;
        match self.phase_kind() {
            PhaseKind::Armed => ClientForwardPermit::SendGuarded(guard),
            PhaseKind::Disarmed => {
                drop(guard);
                ClientForwardPermit::SendUnrestricted
            }
            PhaseKind::FailedOver => {
                drop(guard);
                ClientForwardPermit::DropFailedOver
            }
        }
    }

    fn observe_client_bytes(&self, len: usize) -> ObserveBytesOutcome {
        let mut phase = self.lock_phase();
        match &mut *phase {
            FailoverPhase::Armed {
                buffer_replay,
                observed_bytes,
            } => {
                let next_bytes = observed_bytes.saturating_add(len);
                if next_bytes > MAX_STARTUP_REPLAY_BYTES {
                    *phase = FailoverPhase::Disarmed;
                    ObserveBytesOutcome::Disarmed
                } else {
                    *observed_bytes = next_bytes;
                    if *buffer_replay {
                        ObserveBytesOutcome::RecordInBuffer
                    } else {
                        ObserveBytesOutcome::ContinueUnbuffered
                    }
                }
            }
            FailoverPhase::Disarmed => ObserveBytesOutcome::Disarmed,
            FailoverPhase::FailedOver {
                buffer_replay: true,
                ..
            } => ObserveBytesOutcome::FailedOverRecord,
            FailoverPhase::FailedOver {
                buffer_replay: false,
                ..
            } => ObserveBytesOutcome::FailedOverDrop,
        }
    }

    pub(crate) fn take_failed_over(&self) -> Option<FailedOverOutcome> {
        let mut phase = self.lock_phase();
        match &mut *phase {
            FailoverPhase::FailedOver {
                buffer_replay,
                error_type,
                terminal_error,
            } => Some(FailedOverOutcome {
                buffer_replay: *buffer_replay,
                error_type,
                terminal_error: terminal_error.take(),
            }),
            FailoverPhase::Armed { .. } | FailoverPhase::Disarmed => None,
        }
    }
}

pub(crate) struct StartupReplayBuffer {
    messages: Vec<AxumMessage>,
}

impl StartupReplayBuffer {
    pub(crate) fn new(messages: Vec<AxumMessage>) -> Self {
        Self { messages }
    }

    pub(crate) fn byte_len(messages: &[AxumMessage]) -> usize {
        messages.iter().map(client_message_byte_len).sum()
    }

    pub(crate) fn messages(&self) -> &[AxumMessage] {
        &self.messages
    }

    pub(crate) fn record_or_disarm(
        &mut self,
        msg: &AxumMessage,
        failover: &StartupFailoverState,
    ) -> ReplayObservation {
        let len = client_message_byte_len(msg);
        match failover.observe_client_bytes(len) {
            ObserveBytesOutcome::RecordInBuffer => {
                self.messages.push(msg.clone());
                ReplayObservation::Continue
            }
            ObserveBytesOutcome::ContinueUnbuffered | ObserveBytesOutcome::Disarmed => {
                if !self.messages.is_empty() {
                    self.clear();
                }
                ReplayObservation::Continue
            }
            ObserveBytesOutcome::FailedOverRecord => {
                self.messages.push(msg.clone());
                ReplayObservation::StopForFailover
            }
            ObserveBytesOutcome::FailedOverDrop => {
                if !self.messages.is_empty() {
                    self.clear();
                }
                ReplayObservation::StopForFailover
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.messages.clear();
    }

    pub(crate) fn into_messages(self) -> Vec<AxumMessage> {
        self.messages
    }
}

pub(crate) fn stream_response_commits_upstream(response: &StreamResponse) -> bool {
    match response {
        StreamResponse::TranscriptResponse { channel, .. } => {
            channel.alternatives.iter().any(|alt| {
                !alt.transcript.trim().is_empty()
                    || alt.words.iter().any(|word| {
                        !word.word.trim().is_empty()
                            || word
                                .punctuated_word
                                .as_deref()
                                .is_some_and(|punctuated| !punctuated.trim().is_empty())
                    })
            })
        }
        StreamResponse::ErrorResponse { .. } => true,
        StreamResponse::TerminalResponse { .. }
        | StreamResponse::SpeechStartedResponse { .. }
        | StreamResponse::UtteranceEndResponse { .. } => false,
        _ => false,
    }
}

pub(crate) fn text_commits_upstream(text: &str) -> bool {
    if let Ok(response) = serde_json::from_str::<StreamResponse>(text) {
        return stream_response_commits_upstream(&response);
    }

    if let Ok(responses) = serde_json::from_str::<Vec<StreamResponse>>(text) {
        return responses.iter().any(stream_response_commits_upstream);
    }

    false
}

pub(crate) fn is_retryable_startup_error(error: &owhisper_client::ProviderError) -> bool {
    matches!(error.http_code, 408 | 429 | 500..=599)
}

pub(crate) fn is_retryable_startup_close_code(code: u16) -> bool {
    matches!(code, 1011..=1013 | 4429 | 4500..=4599)
}

fn client_message_byte_len(msg: &AxumMessage) -> usize {
    match msg {
        AxumMessage::Binary(bytes) => bytes.len(),
        AxumMessage::Text(text) => text.len(),
        _ => 0,
    }
}

pub type UpstreamSender = SplitSink<
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::Message,
>;
pub type UpstreamReceiver = SplitStream<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>>;
pub type ClientSender = SplitSink<WebSocket, axum::extract::ws::Message>;
pub type ClientReceiver = SplitStream<WebSocket>;

#[derive(serde::Deserialize)]
struct TypeOnly<'a> {
    #[serde(borrow, rename = "type")]
    msg_type: Option<&'a str>,
}

pub fn is_control_message(data: &[u8], types: &HashSet<&str>) -> bool {
    if types.is_empty() {
        return false;
    }
    if data.first() != Some(&b'{') {
        return false;
    }
    let Ok(parsed) = serde_json::from_slice::<TypeOnly>(data) else {
        return false;
    };
    parsed.msg_type.is_some_and(|t| types.contains(t))
}

pub fn normalize_close_code(code: u16) -> u16 {
    if code == 1005 || code == 1006 || code == 1015 || code >= 5000 {
        DEFAULT_CLOSE_CODE
    } else {
        code
    }
}

pub mod convert {
    use super::{DEFAULT_CLOSE_CODE, normalize_close_code};
    use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMessage};
    use tokio_tungstenite::tungstenite::{
        Message as TungsteniteMessage,
        protocol::{CloseFrame as TungsteniteCloseFrame, frame::coding::CloseCode},
    };

    pub fn extract_axum_close(
        frame: Option<AxumCloseFrame>,
        default_reason: &str,
    ) -> (u16, String) {
        match frame {
            Some(f) => (normalize_close_code(f.code), f.reason.to_string()),
            None => (DEFAULT_CLOSE_CODE, default_reason.to_string()),
        }
    }

    pub fn extract_tungstenite_close(
        frame: Option<TungsteniteCloseFrame>,
        default_reason: &str,
    ) -> (u16, String) {
        match frame {
            Some(f) => (normalize_close_code(f.code.into()), f.reason.to_string()),
            None => (DEFAULT_CLOSE_CODE, default_reason.to_string()),
        }
    }

    pub fn to_axum_close(code: u16, reason: String) -> AxumMessage {
        AxumMessage::Close(Some(AxumCloseFrame {
            code,
            reason: reason.into(),
        }))
    }

    pub fn to_tungstenite_close(code: u16, reason: String) -> TungsteniteMessage {
        TungsteniteMessage::Close(Some(TungsteniteCloseFrame {
            code: CloseCode::from(code),
            reason: reason.into(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_readiness_matches_pointer_and_top_level_fields() {
        let nested = UpstreamEvent::new("/header/event", "task-started");
        assert!(nested.matches(r#"{"header":{"event":"task-started"}}"#));
        assert!(!nested.matches(r#"{"header":{"event":"result-generated"}}"#));
        assert!(!nested.matches("not json"));

        let flat = UpstreamEvent::new("type", "session.created");
        assert!(flat.matches(r#"{"type":"session.created"}"#));
        assert!(!flat.matches(r#"{"type":"other"}"#));
    }

    #[test]
    fn stream_response_commits_upstream_only_on_deliverable_content() {
        use owhisper_interface::stream::{Alternatives, Channel, Metadata, Word};

        let empty_results = StreamResponse::TranscriptResponse {
            start: 0.0,
            duration: 0.0,
            is_final: false,
            speech_final: false,
            from_finalize: false,
            channel: Channel {
                alternatives: vec![Alternatives {
                    transcript: "   ".to_string(),
                    words: vec![],
                    confidence: 0.0,
                    languages: vec![],
                }],
            },
            metadata: Metadata::default(),
            channel_index: vec![0, 1],
        };
        assert!(!stream_response_commits_upstream(&empty_results));

        let metadata = StreamResponse::TerminalResponse {
            request_id: "req".to_string(),
            created: String::new(),
            duration: 0.0,
            channels: 1,
        };
        assert!(!stream_response_commits_upstream(&metadata));
        assert!(!stream_response_commits_upstream(
            &StreamResponse::SpeechStartedResponse {
                channel: vec![0],
                timestamp: 0.0,
            }
        ));
        assert!(!stream_response_commits_upstream(
            &StreamResponse::UtteranceEndResponse {
                channel: vec![0],
                last_word_end: 0.0,
            }
        ));

        let text_results = StreamResponse::TranscriptResponse {
            start: 0.0,
            duration: 0.5,
            is_final: false,
            speech_final: false,
            from_finalize: false,
            channel: Channel {
                alternatives: vec![Alternatives {
                    transcript: "hello".to_string(),
                    words: vec![],
                    confidence: 0.9,
                    languages: vec![],
                }],
            },
            metadata: Metadata::default(),
            channel_index: vec![0, 1],
        };
        assert!(stream_response_commits_upstream(&text_results));

        let words_only_results = StreamResponse::TranscriptResponse {
            start: 0.0,
            duration: 0.5,
            is_final: false,
            speech_final: false,
            from_finalize: false,
            channel: Channel {
                alternatives: vec![Alternatives {
                    transcript: String::new(),
                    words: vec![Word {
                        word: String::new(),
                        start: 0.0,
                        end: 0.2,
                        confidence: 0.9,
                        speaker: None,
                        punctuated_word: Some("Hello.".to_string()),
                        language: None,
                    }],
                    confidence: 0.9,
                    languages: vec![],
                }],
            },
            metadata: Metadata::default(),
            channel_index: vec![0, 1],
        };
        assert!(stream_response_commits_upstream(&words_only_results));
        assert!(stream_response_commits_upstream(
            &StreamResponse::ErrorResponse {
                error_code: Some(400),
                error_message: "bad request".to_string(),
                provider: "soniox".to_string(),
            }
        ));

        let empty_json = serde_json::to_string(&empty_results).unwrap();
        let metadata_json = serde_json::to_string(&metadata).unwrap();
        let text_json = serde_json::to_string(&text_results).unwrap();
        let non_committing_batch =
            serde_json::to_string(&vec![empty_results.clone(), metadata]).unwrap();
        let committing_batch = serde_json::to_string(&vec![empty_results, text_results]).unwrap();

        assert!(!text_commits_upstream(&empty_json));
        assert!(!text_commits_upstream(&metadata_json));
        assert!(!text_commits_upstream(r#"{"type":"KeepAlive"}"#));
        assert!(!text_commits_upstream(&non_committing_batch));
        assert!(text_commits_upstream(&text_json));
        assert!(text_commits_upstream(&committing_batch));
    }

    #[tokio::test]
    async fn startup_failover_replays_concurrent_frame_and_disarms_report_only_over_budget() {
        let failover = StartupFailoverState::new(StartupFailoverMode::FailoverWithReplay);
        let mut replay = StartupReplayBuffer::new(Vec::new());

        let first = AxumMessage::Binary(vec![1, 2, 3, 4].into());
        let concurrent = AxumMessage::Binary(vec![5, 6, 7, 8].into());

        assert_eq!(
            replay.record_or_disarm(&first, &failover),
            ReplayObservation::Continue
        );
        assert!(failover.trigger("upstream_startup_error", None).await);
        assert_eq!(
            replay.record_or_disarm(&concurrent, &failover),
            ReplayObservation::StopForFailover
        );

        assert_eq!(replay.into_messages(), vec![first, concurrent]);
        assert!(matches!(
            failover.begin_client_forward(false).await,
            ClientForwardPermit::DropFailedOver
        ));

        let report_only = StartupFailoverState::new(StartupFailoverMode::ReportPreCommitFailure);
        let mut report_only_replay = StartupReplayBuffer::new(Vec::new());
        let within_budget = AxumMessage::Binary(vec![0u8; MAX_STARTUP_REPLAY_BYTES].into());
        assert_eq!(
            report_only_replay.record_or_disarm(&within_budget, &report_only),
            ReplayObservation::Continue
        );
        assert!(report_only.is_armed());
        assert!(report_only_replay.messages().is_empty());

        let crossing_budget = AxumMessage::Binary(vec![1u8].into());
        assert_eq!(
            report_only_replay.record_or_disarm(&crossing_budget, &report_only),
            ReplayObservation::Continue
        );
        assert!(!report_only.is_armed());
        assert!(!report_only.is_failed_over());
        assert!(!report_only.trigger("upstream_startup_closed", None).await);
        assert!(report_only_replay.into_messages().is_empty());
    }

    #[tokio::test]
    async fn client_forward_gate_serializes_armed_non_committing_send_with_failover_trigger() {
        let failover = Arc::new(StartupFailoverState::new(
            StartupFailoverMode::FailoverWithReplay,
        ));

        let permit = failover.begin_client_forward(false).await;
        assert!(matches!(permit, ClientForwardPermit::SendGuarded(_)));

        let failover_for_trigger = failover.clone();
        let trigger_task = tokio::spawn(async move {
            failover_for_trigger
                .trigger("upstream_send_failed", None)
                .await
        });

        tokio::task::yield_now().await;
        assert!(
            failover.is_armed(),
            "failover must wait until an in-flight guarded client send releases the gate"
        );

        drop(permit);
        assert!(
            trigger_task.await.unwrap(),
            "failover should trigger once the in-flight send releases the gate"
        );
        assert!(matches!(
            failover.begin_client_forward(false).await,
            ClientForwardPermit::DropFailedOver
        ));
        assert!(matches!(
            failover.begin_client_forward(true).await,
            ClientForwardPermit::DropFailedOver
        ));
    }

    #[tokio::test]
    async fn guarded_client_send_timeout_unblocks_failover_trigger_and_disarms() {
        use std::task::{Context, Poll};

        struct BlockingClientSink {
            started: Option<tokio::sync::oneshot::Sender<()>>,
        }

        impl Sink<AxumMessage> for BlockingClientSink {
            type Error = ();

            fn poll_ready(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                Poll::Pending
            }

            fn start_send(self: Pin<&mut Self>, _item: AxumMessage) -> Result<(), Self::Error> {
                Ok(())
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }

            fn poll_close(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }

        let failover = Arc::new(StartupFailoverState::new(
            StartupFailoverMode::FailoverWithReplay,
        ));
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownSignal>(4);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let failover_for_send = failover.clone();
        let shutdown_tx_for_send = shutdown_tx.clone();
        let send_task = tokio::spawn(async move {
            let mut sink = BlockingClientSink {
                started: Some(started_tx),
            };
            forward_client_text_with_failover(
                &mut sink,
                r#"{"type":"Metadata"}"#.to_string(),
                false,
                &failover_for_send,
                &shutdown_tx_for_send,
            )
            .await
        });

        started_rx
            .await
            .expect("guarded send should acquire the gate and start writing");

        let triggered = tokio::time::timeout(
            GUARDED_CLIENT_SEND_TIMEOUT + Duration::from_secs(1),
            failover.trigger("upstream_ready_timeout", None),
        )
        .await
        .expect("failover trigger must not hang unboundedly behind a stalled client write");

        assert!(
            !triggered,
            "timed-out guarded send must disarm failover before releasing the gate"
        );
        assert!(!send_task.await.unwrap());
        assert!(!failover.is_armed());
        assert!(!failover.is_failed_over());
        assert_eq!(
            shutdown_rx.try_recv(),
            Ok(ShutdownSignal::Close {
                code: DEFAULT_CLOSE_CODE,
                reason: "client_send_failed".to_string(),
            })
        );

        let mut close_sink = BlockingClientSink { started: None };
        tokio::time::timeout(
            UPSTREAM_CLOSE_TIMEOUT + Duration::from_secs(1),
            send_client_close_best_effort(&mut close_sink, 1000, "done".to_string()),
        )
        .await
        .expect("bounded client close must time out on a stalled sink");
    }

    #[test]
    fn is_control_message_matches_only_configured_string_types() {
        let cases: &[(&[u8], &[&str], bool)] = &[
            (br#"{"type": "KeepAlive"}"#, &[], false),
            (
                br#"{"type": "KeepAlive"}"#,
                &["KeepAlive", "CloseStream"],
                true,
            ),
            (
                br#"{"type": "CloseStream"}"#,
                &["KeepAlive", "CloseStream"],
                true,
            ),
            (br#"{"type": "DataMessage"}"#, &["KeepAlive"], false),
            (b"not json", &["KeepAlive"], false),
            (br#"{"message": "hello"}"#, &["KeepAlive"], false),
            (br#"{"type": 123}"#, &["KeepAlive"], false),
            (b"", &["KeepAlive"], false),
            (br#"["type", "KeepAlive"]"#, &["KeepAlive"], false),
            (br#" {"type": "KeepAlive"}"#, &["KeepAlive"], false),
            (br#"{"data": {"type": "KeepAlive"}}"#, &["KeepAlive"], false),
            (br#"{"type": null}"#, &["KeepAlive"], false),
            (br#"{"type": ""}"#, &[""], true),
            (
                br#"{"type": "KeepAlive", "timestamp": 12345, "data": {"foo": "bar"}}"#,
                &["KeepAlive"],
                true,
            ),
        ];

        for (data, configured_types, expected) in cases {
            let types = configured_types.iter().copied().collect();
            assert_eq!(
                is_control_message(data, &types),
                *expected,
                "data: {}",
                String::from_utf8_lossy(data)
            );
        }
    }

    #[test]
    fn normalize_close_code_replaces_reserved_and_out_of_range_codes() {
        for (input, expected) in [
            (1000, 1000),
            (1001, 1001),
            (1002, 1002),
            (1003, 1003),
            (4999, 4999),
            (1005, DEFAULT_CLOSE_CODE),
            (1006, DEFAULT_CLOSE_CODE),
            (1015, DEFAULT_CLOSE_CODE),
            (5000, DEFAULT_CLOSE_CODE),
            (5001, DEFAULT_CLOSE_CODE),
            (9999, DEFAULT_CLOSE_CODE),
            (0, 0),
            (u16::MAX, DEFAULT_CLOSE_CODE),
        ] {
            assert_eq!(normalize_close_code(input), expected, "close code {input}");
        }
    }

    mod convert_tests {
        use super::super::DEFAULT_CLOSE_CODE;
        use super::super::convert::*;
        use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMessage};
        use tokio_tungstenite::tungstenite::{
            Message as TungsteniteMessage,
            protocol::{CloseFrame as TungsteniteCloseFrame, frame::coding::CloseCode},
        };

        #[test]
        fn extract_close_normalizes_code_and_defaults_missing_frames() {
            let frame = Some(AxumCloseFrame {
                code: 1000,
                reason: "normal closure".into(),
            });
            let (code, reason) = extract_axum_close(frame, "default");
            assert_eq!(code, 1000);
            assert_eq!(reason, "normal closure");

            let (code, reason) = extract_axum_close(None, "client_disconnected");
            assert_eq!(code, DEFAULT_CLOSE_CODE);
            assert_eq!(reason, "client_disconnected");

            let frame = Some(AxumCloseFrame {
                code: 1006,
                reason: "abnormal".into(),
            });
            let (code, reason) = extract_axum_close(frame, "default");
            assert_eq!(code, DEFAULT_CLOSE_CODE);
            assert_eq!(reason, "abnormal");

            let frame = Some(AxumCloseFrame {
                code: 1000,
                reason: "".into(),
            });
            let (code, reason) = extract_axum_close(frame, "default");
            assert_eq!(code, 1000);
            assert_eq!(reason, "");

            let frame = Some(TungsteniteCloseFrame {
                code: CloseCode::Normal,
                reason: "goodbye".into(),
            });
            let (code, reason) = extract_tungstenite_close(frame, "default");
            assert_eq!(code, 1000);
            assert_eq!(reason, "goodbye");

            let (code, reason) = extract_tungstenite_close(None, "upstream_closed");
            assert_eq!(code, DEFAULT_CLOSE_CODE);
            assert_eq!(reason, "upstream_closed");

            let frame = Some(TungsteniteCloseFrame {
                code: CloseCode::Abnormal,
                reason: "abnormal".into(),
            });
            let (code, reason) = extract_tungstenite_close(frame, "default");
            assert_eq!(code, DEFAULT_CLOSE_CODE);
            assert_eq!(reason, "abnormal");

            let frame = Some(TungsteniteCloseFrame {
                code: CloseCode::from(4001),
                reason: "custom error".into(),
            });
            let (code, reason) = extract_tungstenite_close(frame, "default");
            assert_eq!(code, 4001);
            assert_eq!(reason, "custom error");
        }

        #[test]
        fn to_close_messages_preserve_code_and_reason() {
            let msg = to_axum_close(1000, "normal".to_string());
            match msg {
                AxumMessage::Close(Some(frame)) => {
                    assert_eq!(frame.code, 1000);
                    assert_eq!(&*frame.reason, "normal");
                }
                _ => panic!("expected Close message"),
            }

            let msg = to_axum_close(4400, "bad request".to_string());
            match msg {
                AxumMessage::Close(Some(frame)) => {
                    assert_eq!(frame.code, 4400);
                    assert_eq!(&*frame.reason, "bad request");
                }
                _ => panic!("expected Close message"),
            }

            let msg = to_axum_close(1000, "".to_string());
            match msg {
                AxumMessage::Close(Some(frame)) => {
                    assert_eq!(frame.code, 1000);
                    assert_eq!(&*frame.reason, "");
                }
                _ => panic!("expected Close message"),
            }

            let msg = to_tungstenite_close(1000, "normal".to_string());
            match msg {
                TungsteniteMessage::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 1000);
                    assert_eq!(&*frame.reason, "normal");
                }
                _ => panic!("expected Close message"),
            }

            let msg = to_tungstenite_close(4429, "rate limited".to_string());
            match msg {
                TungsteniteMessage::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 4429);
                    assert_eq!(&*frame.reason, "rate limited");
                }
                _ => panic!("expected Close message"),
            }

            let msg = to_tungstenite_close(1001, "".to_string());
            match msg {
                TungsteniteMessage::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 1001);
                    assert_eq!(&*frame.reason, "");
                }
                _ => panic!("expected Close message"),
            }

            let long_reason = "a".repeat(1000);
            let msg = to_tungstenite_close(1000, long_reason.clone());
            match msg {
                TungsteniteMessage::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 1000);
                    assert_eq!(&*frame.reason, long_reason.as_str());
                }
                _ => panic!("expected Close message"),
            }
        }
    }
}
