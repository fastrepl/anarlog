use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumMessage, WebSocket};
use futures_util::stream::{SplitSink, SplitStream};
use owhisper_interface::stream::StreamResponse;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const DEFAULT_CLOSE_CODE: u16 = 1011;
pub const MAX_STARTUP_REPLAY_BYTES: usize = 512 * 1024;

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

#[derive(Clone, Debug)]
pub enum ShutdownSignal {
    Close { code: u16, reason: String },
    Abort,
    Failover,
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

const STARTUP_FAILOVER_DISABLED: u8 = 0;
const STARTUP_FAILOVER_ARMED: u8 = 1;
const STARTUP_FAILOVER_TRIGGERED: u8 = 2;

pub(crate) struct StartupFailoverState {
    state: AtomicU8,
    buffer_replay: bool,
    error_type: Mutex<Option<&'static str>>,
    terminal_error: Mutex<Option<TerminalProviderError>>,
}

impl StartupFailoverState {
    pub(crate) fn new(mode: StartupFailoverMode) -> Self {
        Self {
            state: AtomicU8::new(if mode.reports_startup_failure() {
                STARTUP_FAILOVER_ARMED
            } else {
                STARTUP_FAILOVER_DISABLED
            }),
            buffer_replay: mode.buffers_replay(),
            error_type: Mutex::new(None),
            terminal_error: Mutex::new(None),
        }
    }

    pub(crate) fn buffers_replay(&self) -> bool {
        self.buffer_replay
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.state.load(Ordering::Acquire) == STARTUP_FAILOVER_ARMED
    }

    pub(crate) fn is_triggered(&self) -> bool {
        self.state.load(Ordering::Acquire) == STARTUP_FAILOVER_TRIGGERED
    }

    pub(crate) fn disable(&self) -> bool {
        let _ = self.state.compare_exchange(
            STARTUP_FAILOVER_ARMED,
            STARTUP_FAILOVER_DISABLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        !self.is_triggered()
    }

    pub(crate) fn trigger(&self, error_type: &'static str) -> bool {
        if self
            .state
            .compare_exchange(
                STARTUP_FAILOVER_ARMED,
                STARTUP_FAILOVER_TRIGGERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            if let Ok(mut slot) = self.error_type.lock() {
                *slot = Some(error_type);
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn set_terminal_error(&self, error: TerminalProviderError) {
        if let Ok(mut slot) = self.terminal_error.lock() {
            *slot = Some(error);
        }
    }

    pub(crate) fn triggered_error_type(&self) -> &'static str {
        self.error_type
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .unwrap_or("upstream_startup_failed")
    }

    pub(crate) fn take_terminal_error(&self) -> Option<TerminalProviderError> {
        self.terminal_error
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }
}

pub(crate) struct StartupReplayBuffer {
    messages: Vec<AxumMessage>,
    bytes: usize,
}

impl StartupReplayBuffer {
    pub(crate) fn new(messages: Vec<AxumMessage>) -> Self {
        let bytes = messages.iter().map(client_message_byte_len).sum();
        Self { messages, bytes }
    }

    pub(crate) fn messages(&self) -> &[AxumMessage] {
        &self.messages
    }

    pub(crate) fn record_or_disable(&mut self, msg: &AxumMessage, failover: &StartupFailoverState) {
        if !failover.buffers_replay() {
            if !self.messages.is_empty() {
                self.clear();
            }
            return;
        }

        if failover.is_triggered() {
            self.bytes += client_message_byte_len(msg);
            self.messages.push(msg.clone());
            return;
        }

        if !failover.is_armed() {
            if !self.messages.is_empty() {
                self.clear();
            }
            return;
        }

        let len = client_message_byte_len(msg);
        if self.bytes + len > MAX_STARTUP_REPLAY_BYTES {
            if failover.disable() {
                self.clear();
            } else if failover.is_triggered() {
                self.bytes += len;
                self.messages.push(msg.clone());
            }
            return;
        }

        self.bytes += len;
        self.messages.push(msg.clone());
    }

    pub(crate) fn clear(&mut self) {
        self.messages.clear();
        self.bytes = 0;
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

    #[test]
    fn startup_replay_buffer_preserves_frame_popped_after_failover_trigger() {
        let failover = StartupFailoverState::new(StartupFailoverMode::FailoverWithReplay);
        let mut replay = StartupReplayBuffer::new(Vec::new());

        let first = AxumMessage::Binary(vec![1, 2, 3, 4].into());
        let concurrent = AxumMessage::Binary(vec![5, 6, 7, 8].into());

        replay.record_or_disable(&first, &failover);
        assert!(failover.trigger("upstream_startup_error"));
        replay.record_or_disable(&concurrent, &failover);

        assert_eq!(replay.into_messages(), vec![first, concurrent]);

        let report_only = StartupFailoverState::new(StartupFailoverMode::ReportPreCommitFailure);
        let mut report_only_replay = StartupReplayBuffer::new(Vec::new());
        let oversized = AxumMessage::Binary(vec![0u8; MAX_STARTUP_REPLAY_BYTES + 1].into());
        report_only_replay.record_or_disable(&oversized, &report_only);
        assert!(report_only.is_armed());
        assert!(report_only_replay.into_messages().is_empty());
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
