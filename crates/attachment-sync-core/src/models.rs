use serde::{Deserialize, Serialize};
use sqlx::FromRow;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct UploadDescriptor {
    pub attachment_ref: String,
    pub version_ref: String,
    pub ciphertext_size_bytes: u64,
    pub format_version: i16,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct PreparedUpload {
    pub cache_id: String,
    pub ciphertext_sha256: String,
    pub ciphertext_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct PreparedSharedUpload {
    pub cache_id: String,
    pub sha256: String,
    pub size_bytes: u64,
}

// Only legal delete outcomes are constructible: skipping, deleting without a
// local guard file, or deleting with a sealed guard identified by guard_id.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum DeleteGuardOutcome {
    Skip,
    DeleteDirectly,
    #[serde(rename_all = "camelCase")]
    DeleteWithGuard {
        guard_id: String,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct PreparedDeleteGuard {
    pub attachment_ref: String,
    pub version_ref: String,
    pub outcome: DeleteGuardOutcome,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct SharedUploadVersion {
    pub sha256: String,
    pub size_bytes: u64,
    pub filename: String,
    pub content_type: String,
    pub cloud_object_key: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct RestoredAttachment {
    pub attachment_id: String,
    pub session_id: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct SharedAttachmentCacheResult {
    pub cache_id: String,
    pub local_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentTransferDirection {
    Upload,
    Download,
    Delete,
}

impl AttachmentTransferDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Download => "download",
            Self::Delete => "delete",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "upload" => Some(Self::Upload),
            "download" => Some(Self::Download),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentTransferPhase {
    Queued,
    Preparing,
    Ready,
    Transferring,
    Finalizing,
    RetryWait,
    Failed,
    Completed,
}

impl AttachmentTransferPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Ready => "ready",
            Self::Transferring => "transferring",
            Self::Finalizing => "finalizing",
            Self::RetryWait => "retry_wait",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "preparing" => Some(Self::Preparing),
            "ready" => Some(Self::Ready),
            "transferring" => Some(Self::Transferring),
            "finalizing" => Some(Self::Finalizing),
            "retry_wait" => Some(Self::RetryWait),
            "failed" => Some(Self::Failed),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentTransferJob {
    pub id: String,
    pub attachment_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub direction: AttachmentTransferDirection,
    pub expected_sha256: String,
    pub expected_size_bytes: u64,
    pub ciphertext_sha256: String,
    pub ciphertext_size_bytes: u64,
    pub remote_object_id: String,
    pub object_key: String,
    pub cache_id: String,
    pub phase: AttachmentTransferPhase,
    pub attempt_count: i64,
    pub cloud_sync_enabled: bool,
    pub current_object_key: String,
    pub attachment_deleted: bool,
    pub local_present: bool,
    pub attachment_version_matches: bool,
}

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct LocalAttachment {
    pub attachment_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub relative_path: String,
    pub source_type: String,
    pub sha256: String,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct DeleteSourcePreflight {
    pub attachment_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub expected_sha256: String,
    pub expected_size_bytes: i64,
    pub object_key: String,
    pub cache_id: String,
    pub ciphertext_sha256: String,
    pub ciphertext_size_bytes: i64,
    pub current_attachment_id: Option<String>,
    pub relative_path: Option<String>,
    pub source_type: Option<String>,
    pub attachment_sha256: Option<String>,
    pub attachment_size_bytes: Option<i64>,
    pub attachment_cloud_object_key: Option<String>,
    pub cloud_sync_enabled: Option<i64>,
    pub deleted_at: Option<String>,
    pub local_availability: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_guard_outcomes_serialize_as_tagged_variants() {
        let base = |outcome| PreparedDeleteGuard {
            attachment_ref: "attachment".to_string(),
            version_ref: "version".to_string(),
            outcome,
        };

        assert_eq!(
            serde_json::to_value(base(DeleteGuardOutcome::Skip)).unwrap(),
            serde_json::json!({
                "attachmentRef": "attachment",
                "versionRef": "version",
                "outcome": { "kind": "skip" },
            })
        );
        assert_eq!(
            serde_json::to_value(base(DeleteGuardOutcome::DeleteDirectly)).unwrap(),
            serde_json::json!({
                "attachmentRef": "attachment",
                "versionRef": "version",
                "outcome": { "kind": "deleteDirectly" },
            })
        );
        assert_eq!(
            serde_json::to_value(base(DeleteGuardOutcome::DeleteWithGuard {
                guard_id: "guard-1".to_string(),
            }))
            .unwrap(),
            serde_json::json!({
                "attachmentRef": "attachment",
                "versionRef": "version",
                "outcome": { "kind": "deleteWithGuard", "guardId": "guard-1" },
            })
        );
    }
}
