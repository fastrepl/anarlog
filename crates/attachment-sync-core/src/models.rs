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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentLocalPresence {
    /// Verified local file is present on disk and not pending unlink.
    Present,
    /// Local copy is absent (never downloaded or missing), not retention-evicted.
    Absent,
    /// Current `session_audio` version was locally evicted (or has pending unlink) by retention.
    RetentionEvicted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileTransferAction {
    None,
    EnqueueUpload,
    EnqueueDownload,
    EnqueueDelete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimedTransferDecision {
    Execute,
    CompleteNoOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadReservationState {
    /// Server object is still `reserved` or `ready` (not promoted to `current`); `/delete` rejects
    /// non-current objects with `404` (`attachment_backup_not_found`) and server GC reaps expired
    /// unpromoted reservations.
    Unpromoted,
    /// Server object is already `current` (potentially promoted by another device sharing the
    /// reservation key for `(owner, version_ref)`); aborting before attaching `cloud_object_key`
    /// must not enqueue orphan deletion or persist the observed key as attempt-owned.
    Current,
}

impl UploadReservationState {
    pub fn from_object_state(object_state: &str) -> Self {
        if object_state == "current" {
            Self::Current
        } else {
            Self::Unpromoted
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadStepOutcome {
    /// Attachment remained eligible and the upload transfer advanced to the requested state.
    Proceed,
    /// Attachment became ineligible or the upload attempt was fenced before promotion; no delete
    /// job was enqueued because unpromoted reservations rely on server GC lease expiry.
    AbortedUnpromoted,
    /// Attachment became ineligible or the upload attempt was fenced while observing an already
    /// `current` remote object (potentially promoted by another device); no delete job was
    /// enqueued.
    AbortedObservedExisting,
    /// Attachment became ineligible or the upload attempt was fenced with a promoted `current`
    /// remote object created by this attempt; an orphan delete job was enqueued and this attempt
    /// should stop cleanly.
    AbortedForCleanup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadCommitOwnership {
    /// This attempt created or promoted `object_key` from its own reservation. If committing
    /// `cloud_object_key` fails because the attempt was fenced or the attachment became ineligible,
    /// `complete_upload` enqueues an orphan delete for `object_key`.
    CreatedByAttempt,
    /// `object_key` was observed as an existing remote `current` backup (for example via `head`,
    /// a 409 promote race, or an already-current reservation created elsewhere). If committing
    /// `cloud_object_key` fails, `complete_upload` must not enqueue an orphan delete for it; any
    /// unpromoted reservation from this attempt is left to gateway GC.
    ObservedExisting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadCommitOutcome {
    /// Attachment remained eligible; `cloud_object_key` was attached and the upload completed.
    Committed,
    /// Attachment became ineligible (opted out, tombstoned, replaced, or evicted) or the upload
    /// attempt was fenced while in flight; `cloud_object_key` was not attached and remote cleanup
    /// was enqueued for the promoted object created by this attempt unless a live eligible
    /// attachment already owns the object.
    OrphanDeleteEnqueued,
    /// Attachment became ineligible or the upload attempt was fenced while in flight, but
    /// `object_key` was not created by this attempt (so no orphan delete was enqueued and any
    /// unpromoted reservation is left to gateway GC).
    AbortedWithoutOrphanDelete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteCommitLocalDisposition {
    /// No live catalog attachment references the deleted cloud object.
    NoLiveReference,
    /// Local `session_audio` was evicted or marked pending unlink by retention while delete was in
    /// flight; never resurrect the local file or clear retention absence markers.
    PreserveRetentionAbsence,
    /// Live attachment still depends on its local copy; ensure canonical bytes are present on disk.
    RestoreLocal(LocalAttachment),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitDeleteGuardOutcome {
    /// Local state and `cloud_object_key` were updated and the delete job completed.
    Committed,
    /// Live `session_audio` became retention-evicted while remote deletion was in flight;
    /// `cloud_object_key`, retention absence markers, sealed delete guard, and the active delete
    /// job were preserved so the caller can cancel the exact server delete request first.
    RetentionEvictedNeedsCancel,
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
    pub retention_evicted: bool,
    pub attachment_version_matches: bool,
}

impl AttachmentTransferJob {
    pub fn upload_decision(&self) -> ClaimedTransferDecision {
        if self.cloud_sync_enabled
            && !self.attachment_deleted
            && self.local_present
            && !self.retention_evicted
            && self.attachment_version_matches
        {
            ClaimedTransferDecision::Execute
        } else {
            ClaimedTransferDecision::CompleteNoOp
        }
    }

    pub fn download_decision(&self) -> ClaimedTransferDecision {
        if !self.attachment_deleted
            && !self.local_present
            && self.attachment_version_matches
            && !self.object_key.is_empty()
            && self.current_object_key == self.object_key
            && !(!self.cloud_sync_enabled && self.retention_evicted)
        {
            ClaimedTransferDecision::Execute
        } else {
            ClaimedTransferDecision::CompleteNoOp
        }
    }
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
    pub local_absent_sha256: String,
    pub local_pending_unlink: i64,
}

impl DeleteSourcePreflight {
    pub fn is_retention_evicted(&self) -> bool {
        self.source_type.as_deref() == Some("session_audio")
            && (self.local_availability == "absent" || self.local_pending_unlink != 0)
            && !self.local_absent_sha256.is_empty()
            && self.attachment_sha256.as_deref() == Some(self.local_absent_sha256.as_str())
    }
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
