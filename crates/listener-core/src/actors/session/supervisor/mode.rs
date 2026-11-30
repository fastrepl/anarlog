use ractor::ActorCell;

use crate::actors::source::ListenerRouting;
use crate::{DegradedError, SessionLifecycleEvent, TranscriptionMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionModeState {
    /// Live streaming transcription is active (or starting up and buffering audio until the
    /// listener attaches).
    Live,
    /// Live streaming transcription degraded to batch fallback after a listener failure and may
    /// reconnect via scheduled retry or refreshed credentials.
    BatchFallback,
    /// Session intentionally runs in batch-only mode (either explicitly requested as batch, or
    /// resolved from a requested live mode because the provider/model/languages do not support
    /// live streaming). Preserves `requested` for lifecycle reporting without permitting live
    /// streaming retries.
    BatchOnly { requested: TranscriptionMode },
}

impl SessionModeState {
    pub(super) fn new(
        requested_transcription_mode: TranscriptionMode,
        effective_transcription_mode: TranscriptionMode,
    ) -> Self {
        match (requested_transcription_mode, effective_transcription_mode) {
            (TranscriptionMode::Live, TranscriptionMode::Live) => Self::Live,
            (requested, TranscriptionMode::Batch) => Self::BatchOnly { requested },
            (TranscriptionMode::Batch, TranscriptionMode::Live) => Self::BatchOnly {
                requested: TranscriptionMode::Batch,
            },
        }
    }

    pub(super) fn should_spawn_listener(&self) -> bool {
        matches!(self, Self::Live)
    }

    pub(super) fn on_listener_attached(&mut self) {
        if matches!(self, Self::Live | Self::BatchFallback) {
            *self = Self::Live;
        }
    }

    pub(super) fn enter_batch_fallback(&mut self) {
        if matches!(self, Self::Live | Self::BatchFallback) {
            *self = Self::BatchFallback;
        }
    }

    pub(super) fn should_retry_listener(&self) -> bool {
        matches!(self, Self::BatchFallback)
    }

    pub(super) fn listener_routing(&self, listener_cell: Option<&ActorCell>) -> ListenerRouting {
        if let Some(cell) = listener_cell {
            ListenerRouting::Attached(cell.clone().into())
        } else if matches!(self, Self::Live) {
            ListenerRouting::Buffering
        } else {
            ListenerRouting::Dropped
        }
    }

    pub(super) fn active_event(
        &self,
        session_id: String,
        error: Option<DegradedError>,
    ) -> SessionLifecycleEvent {
        let (requested_transcription_mode, current_transcription_mode) = match *self {
            Self::Live => (TranscriptionMode::Live, TranscriptionMode::Live),
            Self::BatchFallback => (TranscriptionMode::Live, TranscriptionMode::Batch),
            Self::BatchOnly { requested } => (requested, TranscriptionMode::Batch),
        };
        SessionLifecycleEvent::Active {
            session_id,
            requested_transcription_mode,
            current_transcription_mode,
            error,
        }
    }
}

pub(super) fn classify_connection_failure(base_url: &str) -> String {
    if base_url.contains("localhost") || base_url.contains("127.0.0.1") {
        "Local transcription server is not running".to_string()
    } else {
        format!("Cannot reach transcription server at {}", base_url)
    }
}

pub(super) fn parse_degraded_reason(reason: Option<&String>) -> DegradedError {
    reason
        .and_then(|r| serde_json::from_str::<DegradedError>(r).ok())
        .unwrap_or_else(|| DegradedError::StreamError {
            message: reason
                .cloned()
                .unwrap_or_else(|| "listener terminated without reason".to_string()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_degraded_reason_falls_back_to_stream_error() {
        let reason = serde_json::to_string(&DegradedError::ConnectionTimeout).unwrap();
        let parsed = parse_degraded_reason(Some(&reason));
        assert!(matches!(parsed, DegradedError::ConnectionTimeout));

        let parsed = parse_degraded_reason(None);
        assert!(matches!(parsed, DegradedError::StreamError { .. }));

        let reason = "not-json".to_string();
        let parsed = parse_degraded_reason(Some(&reason));
        assert!(matches!(parsed, DegradedError::StreamError { .. }));
    }

    #[test]
    fn batch_mode_starts_with_dropped_listener_routing() {
        let state = SessionModeState::new(TranscriptionMode::Batch, TranscriptionMode::Batch);
        assert!(matches!(
            state.listener_routing(None),
            ListenerRouting::Dropped
        ));
    }

    #[test]
    fn entering_batch_fallback_disables_buffering() {
        let mut state = SessionModeState::new(TranscriptionMode::Live, TranscriptionMode::Live);
        state.enter_batch_fallback();

        assert_eq!(state, SessionModeState::BatchFallback);
        assert!(matches!(
            state.listener_routing(None),
            ListenerRouting::Dropped
        ));
    }

    #[test]
    fn reattaching_listener_restores_live_mode_and_buffering() {
        let mut state = SessionModeState::new(TranscriptionMode::Live, TranscriptionMode::Live);
        state.enter_batch_fallback();

        assert!(state.should_retry_listener());
        state.on_listener_attached();

        assert!(state.should_spawn_listener());
        assert!(matches!(
            state.listener_routing(None),
            ListenerRouting::Buffering
        ));
    }

    #[test]
    fn effective_batch_preserves_requested_live_in_active_event() {
        let state = SessionModeState::new(TranscriptionMode::Live, TranscriptionMode::Batch);
        let event = state.active_event("session".to_string(), None);

        assert!(!state.should_spawn_listener());
        assert!(!state.should_retry_listener());
        let SessionLifecycleEvent::Active {
            requested_transcription_mode,
            current_transcription_mode,
            ..
        } = event
        else {
            panic!("expected active event");
        };
        assert_eq!(requested_transcription_mode, TranscriptionMode::Live);
        assert_eq!(current_transcription_mode, TranscriptionMode::Batch);
    }
}
