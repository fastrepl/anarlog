use crate::BatchErrorCode;

use serde::{Serialize, ser::Serializer};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum BatchFailure {
    #[error("Failed to start transcription (internal task error).")]
    AudioMetadataJoinFailed,
    #[error("{message}")]
    AudioMetadataReadFailed { message: String },
    #[error("{provider} does not support batch transcription")]
    BatchCapabilityUnsupported { provider: String },
    #[error("{provider} requires progressive batch mode")]
    DirectBatchUnsupported { provider: String },
    #[error("{provider} does not support progressive batch mode")]
    ProgressiveBatchUnsupported { provider: String },
    #[error("{message}")]
    DirectRequestFailed {
        provider: String,
        kind: BatchFailureKind,
        message: String,
    },
    #[error("{provider} transcription timed out after {timeout_seconds} seconds.")]
    DirectRequestTimedOut {
        provider: String,
        timeout_seconds: u64,
    },
    #[error("{message}")]
    ProgressiveActorSpawnFailed { provider: String, message: String },
    #[error("Progressive batch stream start cancelled unexpectedly.")]
    ProgressiveStartCancelled,
    #[error("Progressive batch stream stopped without reporting completion.")]
    ProgressiveStoppedWithoutCompletionSignal,
    #[error("Progressive batch stream finished without reporting status.")]
    ProgressiveFinishedWithoutStatus,
    #[error("{message}")]
    ProgressiveStartFailed {
        provider: String,
        kind: BatchFailureKind,
        message: String,
    },
    #[error("{message}")]
    ProgressiveStreamError {
        provider: String,
        kind: BatchFailureKind,
        message: String,
    },
    #[error("Timed out waiting for progressive batch stream response.")]
    ProgressiveStreamTimeout,
}

impl BatchFailure {
    pub fn code(&self) -> BatchErrorCode {
        match self {
            Self::AudioMetadataJoinFailed => BatchErrorCode::AudioMetadataJoinFailed,
            Self::AudioMetadataReadFailed { .. } => BatchErrorCode::AudioMetadataReadFailed,
            Self::BatchCapabilityUnsupported { .. } => BatchErrorCode::BatchCapabilityUnsupported,
            Self::DirectBatchUnsupported { .. } => BatchErrorCode::DirectBatchUnsupported,
            Self::ProgressiveBatchUnsupported { .. } => BatchErrorCode::ProgressiveBatchUnsupported,
            Self::DirectRequestFailed { .. } => BatchErrorCode::DirectRequestFailed,
            Self::DirectRequestTimedOut { .. } => BatchErrorCode::TimedOut,
            Self::ProgressiveActorSpawnFailed { .. } => BatchErrorCode::ProgressiveActorSpawnFailed,
            Self::ProgressiveStartCancelled => BatchErrorCode::ProgressiveStartCancelled,
            Self::ProgressiveStoppedWithoutCompletionSignal => {
                BatchErrorCode::ProgressiveStoppedWithoutCompletionSignal
            }
            Self::ProgressiveFinishedWithoutStatus => {
                BatchErrorCode::ProgressiveFinishedWithoutStatus
            }
            Self::ProgressiveStartFailed { .. } => BatchErrorCode::ProgressiveStartFailed,
            Self::ProgressiveStreamError { .. } => BatchErrorCode::ProgressiveStreamError,
            Self::ProgressiveStreamTimeout => BatchErrorCode::ProgressiveStreamTimeout,
        }
    }

    pub fn kind(&self) -> BatchFailureKind {
        match self {
            Self::DirectRequestFailed { kind, .. }
            | Self::ProgressiveStartFailed { kind, .. }
            | Self::ProgressiveStreamError { kind, .. } => *kind,
            Self::AudioMetadataReadFailed { .. } => BatchFailureKind::AudioUnreadable,
            Self::BatchCapabilityUnsupported { .. }
            | Self::DirectBatchUnsupported { .. }
            | Self::ProgressiveBatchUnsupported { .. } => BatchFailureKind::Unsupported,
            Self::DirectRequestTimedOut { .. } | Self::ProgressiveStreamTimeout => {
                BatchFailureKind::Timeout
            }
            Self::ProgressiveStoppedWithoutCompletionSignal
            | Self::ProgressiveFinishedWithoutStatus => BatchFailureKind::StreamInterrupted,
            Self::AudioMetadataJoinFailed
            | Self::ProgressiveActorSpawnFailed { .. }
            | Self::ProgressiveStartCancelled => BatchFailureKind::Internal,
        }
    }
}

/// Why a batch failed, for error reports: a stable code that never carries a path, a provider
/// message or transcript text. The codes match the desktop's analytics failure reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchFailureKind {
    InvalidBaseUrl,
    ModelUnavailable,
    ProviderAuth,
    ProviderAccount,
    NotFound,
    RateLimited,
    ProviderUnavailable,
    ProviderRejected,
    Network,
    Timeout,
    StreamInterrupted,
    InputTooLarge,
    AudioUnreadable,
    Unsupported,
    Cancelled,
    Internal,
    Other,
}

impl BatchFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidBaseUrl => "invalid_base_url",
            Self::ModelUnavailable => "model_unavailable",
            Self::ProviderAuth => "provider_auth",
            Self::ProviderAccount => "provider_account",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::ProviderRejected => "provider_rejected",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::StreamInterrupted => "stream_interrupted",
            Self::InputTooLarge => "input_too_large",
            Self::AudioUnreadable => "audio_unreadable",
            Self::Unsupported => "unsupported",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
            Self::Other => "other",
        }
    }

    pub(crate) fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::ProviderAuth,
            402 => Self::ProviderAccount,
            404 => Self::NotFound,
            408 => Self::Timeout,
            429 => Self::RateLimited,
            500..=599 => Self::ProviderUnavailable,
            _ => Self::ProviderRejected,
        }
    }
}

impl From<&owhisper_client::Error> for BatchFailureKind {
    fn from(error: &owhisper_client::Error) -> Self {
        use owhisper_client::Error;

        match error {
            Error::ProviderConfiguration { .. } => Self::InvalidBaseUrl,
            Error::UnexpectedStatus { status, .. }
            | Error::ProviderFailure {
                status: Some(status),
                ..
            } => Self::from_status(status.as_u16()),
            Error::ProviderFailure {
                retryable: true, ..
            } => Self::ProviderUnavailable,
            Error::ProviderFailure { .. } => Self::ProviderRejected,
            Error::Http(error) if error.is_timeout() => Self::Timeout,
            Error::Http(error) => error
                .status()
                .map_or(Self::Network, |status| Self::from_status(status.as_u16())),
            Error::HttpMiddleware(error) if error.is_timeout() => Self::Timeout,
            Error::HttpMiddleware(error) => error
                .status()
                .map_or(Self::Network, |status| Self::from_status(status.as_u16())),
            Error::WebSocket(_) => Self::StreamInterrupted,
            Error::RequestTooLarge { .. } => Self::InputTooLarge,
            Error::AudioProcessing(_) => Self::AudioUnreadable,
            Error::Task(_) => Self::Internal,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error(transparent)]
    Batch(#[from] owhisper_client::Error),
    #[error(transparent)]
    SpawnError(#[from] ractor::SpawnErr),
    #[error("batch start failed: {0}")]
    BatchStartFailed(String),
    #[error("batch error: {0}")]
    BatchError(String),
    #[error(transparent)]
    BatchFailed(#[from] BatchFailure),
}

impl Error {
    pub fn kind(&self) -> BatchFailureKind {
        match self {
            Self::IoError(_) => BatchFailureKind::AudioUnreadable,
            Self::Batch(error) => error.into(),
            Self::SpawnError(_) => BatchFailureKind::Internal,
            Self::BatchStartFailed(_) | Self::BatchError(_) => BatchFailureKind::Other,
            Self::BatchFailed(failure) => failure.kind(),
        }
    }
}

impl Serialize for Error {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.to_string().as_ref())
    }
}
