#![forbid(unsafe_code)]

mod cache;
mod control;
mod delete_guard;
mod download;
mod error;
mod gateway;
mod hydration;
mod layout;
mod models;
mod private_transfer;
mod tus;
mod validation;

pub use cache::{
    CacheFileGuard, MAX_RANGE_BYTES, SharedUploadCacheFileGuard, cached_shared_attachment_path,
    cleanup_shared_upload_path, clear_attachment_cache_directory, commit_shared_cache_entry,
    create_shared_upload_cache_root, ensure_file_size, file_matches, file_matches_async,
    file_matches_cancellable, file_matches_cancellable_async, hash_identifier, hex_digest,
    private_cache_path, read_range, read_shared_cache_metadata, shared_cache_id,
    shared_cache_matches, shared_cache_matches_async, shared_cache_metadata_path,
    shared_upload_cache_path, snapshot_verified_file, sync_destination_directory, valid_cache_id,
    valid_sha256, validate_range, write_shared_cache_metadata,
};
pub use control::{DownloadControl, DownloadOperation, SharedScopeClear, SharedScopePrefixClear};
pub use delete_guard::{
    DELETE_GUARD_ORPHAN_GRACE, DELETE_PREFLIGHT_SELECT, DeleteGuardFileGuard, DeleteGuardReconcile,
    cleanup_delete_guard_path, cleanup_linked_delete_guard, commit_delete_guard,
    create_delete_guard_root, delete_commit_local_disposition, delete_guard_metadata,
    delete_guard_path, delete_source_attachment, delete_source_changed, exact_delete_dependency,
    guarded_file_matches_async, prepare_delete_guard, reconcile_delete_guard_files,
    reconcile_delete_guards, reconcile_staged_delete_guard, reconcile_staged_delete_guard_once,
    recover_expired_delete_guard, same_delete_job, seal_delete_guard, stage_delete_guard_restore,
};
pub use download::{
    DownloadObject, download_to_path, persist_staged_attachment, require_configured_supabase_url,
    stage_attachment_restore, validate_signed_download_url,
};
pub use error::{Error, Result};
pub use gateway::{
    AttachmentBackupClient, AttachmentBackupDeleteRequest, AttachmentBackupDownload,
    AttachmentBackupUploadGrant, CurrentAttachmentBackup, FinalizedAttachmentBackup,
    GrantAttachmentBackupUploadRequest, PromoteAttachmentBackupRequest, PromotedAttachmentBackup,
    ReserveAttachmentBackupRequest, ReservedAttachmentBackup, ScheduledAttachmentBackupDelete,
    is_backup_not_found, is_delete_cancelled, is_delete_too_late, is_dependency_appeared,
};
pub use hydration::{
    claim_next_delete_transfer_job, claim_next_transfer_job, cleanup_transfer_cache,
    clear_shared_attachment_preview_scopes_at, clear_shared_attachment_scope,
    complete_cancelled_delete_transfer, complete_upload, complete_without_transfer,
    defer_delete_for_preservation, describe_upload, download_and_restore,
    download_and_restore_with_commit_lock, download_shared_attachment,
    enqueue_attachment_hydration, existing_shared_attachment_path, fail_transfer_job,
    has_due_delete_transfer_job, list_due_delete_transfer_workspace_ids, mark_transfer_phase,
    mark_upload_promoted_by_attempt, prepare_delete_transfer, prepare_upload, read_upload_range,
    reconcile_delete_transfer_jobs, reconcile_transfer_jobs, recover_interrupted_transfers,
    remove_shared_attachment, reset_process_local_attempts, retry_transfer_job, set_download_grant,
    set_upload_reservation,
};
pub use layout::{SHARED_PREVIEW_SCOPE_PREFIX, TransferPaths};
pub use models::{
    AttachmentLocalPresence, AttachmentTransferDirection, AttachmentTransferJob,
    AttachmentTransferPhase, ClaimedTransferDecision, CommitDeleteGuardOutcome,
    DeleteCommitLocalDisposition, DeleteGuardOutcome, DeleteSourcePreflight, LocalAttachment,
    PreparedDeleteGuard, PreparedSharedUpload, PreparedUpload, ReconcileTransferAction,
    RestoredAttachment, SharedAttachmentCacheResult, SharedUploadVersion, UploadCommitOutcome,
    UploadCommitOwnership, UploadDescriptor, UploadReservationState, UploadStepOutcome,
};
pub use private_transfer::seal_attachment_to_cache;
pub use tus::{
    PRIVATE_ATTACHMENT_BUCKET, PRIVATE_ATTACHMENT_CONTENT_TYPE, PrivateAttachmentUpload,
    SHARED_ATTACHMENT_BUCKET, SharedAttachmentUpload, TUS_CHUNK_SIZE, TUS_RESUMABLE_VERSION,
    TUS_RETRY_DELAYS_MS, TusUploadConfig, encode_tus_metadata, is_safe_shared_content_type,
    signed_tus_endpoint, tus_endpoint, upload_private_attachment_from_path,
    upload_private_attachment_with_config, upload_shared_attachment_from_path,
    upload_shared_attachment_with_config, validate_private_object_key, validate_shared_object_key,
    validate_signed_upload_token,
};
pub use validation::{
    FORMAT_VERSION, MAX_ATTACHMENT_BYTES, MAX_CIPHERTEXT_BYTES, MAX_PLAINTEXT_BYTES,
    attachment_backup_refs, plaintext_metadata, private_object_id,
    validate_attachment_relative_path, validate_attachment_size, validate_ciphertext_size,
    validate_object_identity, validate_opaque_id, validate_plaintext_size, validate_uuid_v4,
    validate_uuid_v4_or_v7,
};
