//! Cloud attachment backup and hydration runner built on `anlg-attachment-sync-core`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anlg_attachment_sync_core::{
    AttachmentBackupClient, AttachmentBackupDeleteRequest, AttachmentTransferDirection,
    AttachmentTransferJob, AttachmentTransferPhase, DeleteGuardOutcome, DownloadControl,
    DownloadOperation, Error as CoreError, GrantAttachmentBackupUploadRequest, LocalAttachment,
    PrivateAttachmentUpload, PromoteAttachmentBackupRequest, ReserveAttachmentBackupRequest,
    RestoredAttachment, ScheduledAttachmentBackupDelete, TransferPaths, TusUploadConfig,
    claim_next_transfer_job, cleanup_transfer_cache, commit_delete_guard,
    complete_cancelled_delete_transfer, complete_upload, complete_without_transfer,
    defer_delete_for_preservation, describe_upload, download_and_restore, fail_transfer_job,
    is_delete_cancelled, is_delete_too_late, is_dependency_appeared, mark_transfer_phase,
    prepare_delete_guard, prepare_delete_transfer, prepare_upload, read_upload_range,
    reconcile_delete_guards, reconcile_transfer_jobs, recover_interrupted_transfers,
    reset_process_local_attempts, retry_transfer_job, set_download_grant, set_upload_reservation,
    upload_private_attachment_with_config, valid_sha256, validate_attachment_relative_path,
};
use anlg_e2ee::WorkspaceKey;
use anlg_fs_sync_core::FsSyncCore;
use chrono::{SecondsFormat, Utc};
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use gpui::Global;
use serde_json::json;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{CloudServices, auth::SecureAuthProvider, transport::failure};

pub const MAX_JOBS_PER_PASS: usize = 4;
const STALE_ACTIVE_MINUTES: i64 = 15;
const MAX_RETRY_DELAY_MS: u64 = 15 * 60 * 1000;
const DELETE_GUARD_RECONCILE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Generation counter bumped whenever one or more cloud attachments finish downloading locally
/// so open editors and audio players can re-resolve their attachment paths.
#[derive(Default)]
pub struct AttachmentsSynced(pub u64);

impl Global for AttachmentsSynced {}

/// Cloud hydration status of a catalogued session attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentHydrationState {
    Ready,
    Downloading,
    CloudOnly,
    Missing,
}

/// Resolution outcome for a session attachment, distinguishing cloud hydration states from
/// permanently missing files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentResolution {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub state: AttachmentHydrationState,
    pub path: Option<Arc<PathBuf>>,
}

/// Summary of one `AttachmentSyncRunner::run_pass` execution.
#[derive(Clone, Debug, Default)]
pub struct AttachmentSyncPassReport {
    pub processed: usize,
    pub restored: Vec<RestoredAttachment>,
}

/// Resolves channel-scoped OS cache and data directories for packaged builds, or isolated
/// directories alongside the vault for sandbox and test profiles.
pub fn default_transfer_paths(vault: &Path) -> TransferPaths {
    if let Some(channel) = crate::platform::package::channel() {
        let identifier = channel.identifier();
        if let (Some(cache), Some(data)) = (
            anlg_desktop_identity::app_cache_dir(identifier),
            anlg_desktop_identity::app_data_dir(identifier),
        ) {
            return TransferPaths::new(cache, data);
        }
    }
    if vault.file_name().and_then(|name| name.to_str()) == Some("vault")
        && let Some(parent) = vault.parent()
    {
        return TransferPaths::new(parent.join("cache"), parent.join("data"));
    }
    TransferPaths::new(vault.join(".cache"), vault.join(".data"))
}

/// Resolves a local session attachment inside `vault`, validating that it stays within the
/// session directory and creating parent directories when restoring (`!must_exist`).
pub fn resolve_local_attachment_path(
    vault: &Path,
    attachment: &LocalAttachment,
    must_exist: bool,
) -> anlg_attachment_sync_core::Result<PathBuf> {
    validate_attachment_relative_path(&attachment.source_type, &attachment.relative_path)?;
    if attachment.attachment_id.is_empty()
        || attachment.session_id.is_empty()
        || attachment.workspace_id.is_empty()
        || !valid_sha256(&attachment.sha256)
    {
        return Err(CoreError::InvalidMetadata);
    }
    if !must_exist {
        std::fs::create_dir_all(vault)?;
    }
    let session_candidate = FsSyncCore::new(vault.to_path_buf())
        .resolve_session_dir(&attachment.session_id)
        .map_err(|_| CoreError::LocalAttachmentUnavailable)?;
    let session_dir = anlg_fs_sync_core::resolve_path_inside_base(vault, &session_candidate)
        .map_err(|_| CoreError::LocalAttachmentUnavailable)?;
    if !must_exist {
        std::fs::create_dir_all(&session_dir)?;
    }
    let path = anlg_fs_sync_core::resolve_path_inside_base(
        &session_dir,
        Path::new(&attachment.relative_path),
    )
    .map_err(|_| CoreError::LocalAttachmentUnavailable)?;
    if must_exist {
        if !path.is_file() {
            return Err(CoreError::LocalAttachmentUnavailable);
        }
    } else if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(path)
}

/// Toggles `cloud_sync_enabled` on a session attachment and updates its transfer queue using
/// `anlg_db_app::attachment_ops`.
pub async fn set_attachment_cloud_sync_enabled(
    runtime: &RuntimeHandle,
    session_id: SessionId,
    attachment_id: String,
    enabled: bool,
) -> Result<bool> {
    runtime
        .submit(move |services| async move {
            anlg_db_app::set_attachment_cloud_sync_enabled(
                services.db.pool(),
                session_id.0.as_ref(),
                &attachment_id,
                enabled,
            )
            .await
            .map_err(|error| failure(&error.to_string()))
        })?
        .receive()
        .await
}

/// Runs private E2EE attachment upload, download, and delete-guarded removal passes against
/// `CloudServices`.
#[derive(Clone)]
pub struct AttachmentSyncRunner {
    cloud: CloudServices,
    vault: Arc<PathBuf>,
    paths: TransferPaths,
    tus_config: TusUploadConfig,
    initialized: Arc<AtomicBool>,
    last_guard_reconcile: Arc<Mutex<Option<Instant>>>,
    active_attempts: Arc<Mutex<HashMap<(String, i64), usize>>>,
}

impl AttachmentSyncRunner {
    pub fn new(cloud: CloudServices, vault: PathBuf) -> Self {
        let paths = default_transfer_paths(&vault);
        Self::with_paths(cloud, vault, paths)
    }

    pub fn with_paths(cloud: CloudServices, vault: PathBuf, paths: TransferPaths) -> Self {
        Self {
            cloud,
            vault: Arc::new(vault),
            paths,
            tus_config: TusUploadConfig::default(),
            initialized: Arc::new(AtomicBool::new(false)),
            last_guard_reconcile: Arc::new(Mutex::new(None)),
            active_attempts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_tus_config(mut self, tus_config: TusUploadConfig) -> Self {
        self.tus_config = tus_config;
        self
    }

    pub fn paths(&self) -> &TransferPaths {
        &self.paths
    }

    pub async fn run_pass(&self, cancel: &CancellationToken) -> Result<AttachmentSyncPassReport> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let Some(account_id) = self.cloud.identity().account_id else {
            return Ok(AttachmentSyncPassReport::default());
        };
        if !self.cloud.e2ee_unlocked() {
            return Ok(AttachmentSyncPassReport::default());
        }
        let runner = self.clone();
        let cancel = cancel.clone();
        self.cloud
            .runtime()
            .service(move |services| async move {
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                if !runner.cloud.core.sync.enabled(&services).await? {
                    return Ok(AttachmentSyncPassReport::default());
                }
                let lease = runner.cloud.core.auth.lease(&account_id, false).await?;
                let access_token = lease.access_token()?.to_owned();
                let client =
                    AttachmentBackupClient::new(runner.cloud.api_url().as_str(), access_token)
                        .map_err(|error| failure(&error.to_string()))?;
                let pool = services.db.pool();

                runner.ensure_startup_maintenance(pool).await?;

                let active = runner.active_attempts_snapshot();
                let stale_before = (Utc::now() - chrono::Duration::minutes(STALE_ACTIVE_MINUTES))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                recover_interrupted_transfers(pool, &active, &stale_before)
                    .await
                    .map_err(map_core_error)?;
                reconcile_transfer_jobs(pool)
                    .await
                    .map_err(map_core_error)?;

                let mut report = AttachmentSyncPassReport::default();
                while report.processed < MAX_JOBS_PER_PASS && !cancel.is_cancelled() {
                    let Some(job) = claim_next_transfer_job(pool)
                        .await
                        .map_err(map_core_error)?
                    else {
                        break;
                    };
                    let _attempt = ActiveAttemptGuard::register(
                        runner.active_attempts.clone(),
                        job.id.clone(),
                        job.attempt_count,
                    );
                    match runner.run_job(pool, &client, &job, &cancel).await {
                        Ok(Some(restored)) => report.restored.push(restored),
                        Ok(None) => {}
                        Err(error) => {
                            if let TransferError::Core(CoreError::Gateway { status: 409, .. }) =
                                &error
                            {
                                crate::telemetry::track(
                                    "cloud_sync_conflict",
                                    &[
                                        ("resource_type", json!("attachment")),
                                        ("operation", json!(job.direction.as_str())),
                                    ],
                                );
                            }
                            persist_transfer_failure(pool, &job, &error, cancel.is_cancelled())
                                .await;
                        }
                    }
                    report.processed += 1;
                }
                Ok(report)
            })?
            .receive()
            .await
    }

    async fn ensure_startup_maintenance(&self, pool: &SqlitePool) -> Result<()> {
        if !self.initialized.swap(true, Ordering::AcqRel)
            && let Err(error) = reset_process_local_attempts(pool).await
        {
            self.initialized.store(false, Ordering::Release);
            return Err(map_core_error(error));
        }
        let needs_reconcile = {
            let guard = self
                .last_guard_reconcile
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard.is_none_or(|at| at.elapsed() >= DELETE_GUARD_RECONCILE_INTERVAL)
        };
        if needs_reconcile {
            reconcile_delete_guards(pool, &self.paths)
                .await
                .map_err(map_core_error)?;
            *self
                .last_guard_reconcile
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(Instant::now());
        }
        Ok(())
    }

    fn active_attempts_snapshot(&self) -> Vec<(String, i64)> {
        self.active_attempts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    fn workspace_key_or_err(
        &self,
        remote_ws_id: &str,
    ) -> anlg_attachment_sync_core::Result<WorkspaceKey> {
        self.cloud
            .workspace_key(remote_ws_id)
            .ok_or(CoreError::WorkspaceKeyUnavailable)
    }

    async fn run_job(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<RestoredAttachment>, TransferError> {
        if cancel.is_cancelled() {
            return Err(TransferError::Core(CoreError::Cancelled));
        }
        match job.direction {
            AttachmentTransferDirection::Upload => {
                self.run_upload(pool, client, job, cancel).await?;
                Ok(None)
            }
            AttachmentTransferDirection::Download => {
                self.run_download(pool, client, job, cancel).await
            }
            AttachmentTransferDirection::Delete => {
                self.run_delete(pool, client, job, cancel).await?;
                Ok(None)
            }
        }
    }

    async fn run_upload(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), TransferError> {
        if !job.cloud_sync_enabled
            || job.attachment_deleted
            || !job.local_present
            || !job.attachment_version_matches
        {
            complete_without_transfer(pool, job).await?;
            return Ok(());
        }

        let descriptor = describe_upload(
            pool,
            |ws| self.workspace_key_or_err(ws),
            &job.id,
            job.attempt_count,
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(TransferError::Core(CoreError::Cancelled));
        }

        let reservation = client
            .reserve(
                &ReserveAttachmentBackupRequest {
                    attachment_ref: descriptor.attachment_ref.clone(),
                    version_ref: descriptor.version_ref.clone(),
                    ciphertext_size_bytes: descriptor.ciphertext_size_bytes,
                    format_version: descriptor.format_version,
                },
                cancel,
            )
            .await?;
        set_upload_reservation(pool, job, &reservation.object_id, &reservation.object_key).await?;

        if reservation.object_state == "current" || reservation.object_state == "ready" {
            let result = async {
                let object_key = if reservation.object_state == "current" {
                    reservation.object_key.clone()
                } else {
                    promote_upload(
                        client,
                        &descriptor.attachment_ref,
                        &descriptor.version_ref,
                        &reservation.object_key,
                        cancel,
                    )
                    .await?
                };
                complete_upload(pool, job, &object_key).await?;
                Ok::<(), TransferError>(())
            }
            .await;
            cleanup_cache_best_effort(pool, &self.paths, job, &job.cache_id).await;
            return result;
        }

        let prepared = prepare_upload(
            pool,
            &self.paths,
            |att| resolve_local_attachment_path(&self.vault, att, true),
            |ws| self.workspace_key_or_err(ws),
            &job.id,
            job.attempt_count,
            &reservation.object_id,
            &reservation.object_key,
        )
        .await?;
        let cache_id = prepared.cache_id.clone();

        let result = async {
            if cancel.is_cancelled() {
                return Err(TransferError::Core(CoreError::Cancelled));
            }
            let grant = client
                .grant_upload(
                    &GrantAttachmentBackupUploadRequest {
                        object_key: reservation.object_key.clone(),
                        ciphertext_sha256: prepared.ciphertext_sha256.clone(),
                    },
                    cancel,
                )
                .await?;
            if grant.object_id != reservation.object_id
                || grant.object_key != reservation.object_key
                || grant.ciphertext_sha256 != prepared.ciphertext_sha256
                || grant.ciphertext_size_bytes != prepared.ciphertext_size_bytes
                || grant.format_version != descriptor.format_version
            {
                return Err(TransferError::Permanent(
                    "The upload grant referenced a different attachment object.".into(),
                ));
            }

            if let Some(upload_token) = grant
                .upload_token
                .as_deref()
                .filter(|token| !token.is_empty())
            {
                mark_transfer_phase(pool, job, AttachmentTransferPhase::Transferring).await?;
                let supabase_url = self.cloud.supabase_url();
                let request = PrivateAttachmentUpload {
                    object_key: &grant.object_key,
                    signed_upload_token: upload_token,
                    ciphertext_sha256: &prepared.ciphertext_sha256,
                    ciphertext_size_bytes: prepared.ciphertext_size_bytes,
                    supabase_url: supabase_url.as_str(),
                };
                upload_private_attachment_with_config(
                    &request,
                    &self.tus_config,
                    cancel,
                    None,
                    |start, end| {
                        read_upload_range(
                            pool,
                            &self.paths,
                            &job.id,
                            job.attempt_count,
                            &prepared.cache_id,
                            start,
                            end,
                        )
                    },
                )
                .await?;
            }

            mark_transfer_phase(pool, job, AttachmentTransferPhase::Finalizing).await?;
            client.finalize(&reservation.object_key, cancel).await?;
            let object_key = promote_upload(
                client,
                &descriptor.attachment_ref,
                &descriptor.version_ref,
                &reservation.object_key,
                cancel,
            )
            .await?;
            complete_upload(pool, job, &object_key).await?;
            Ok::<(), TransferError>(())
        }
        .await;

        cleanup_cache_best_effort(pool, &self.paths, job, &cache_id).await;
        result
    }

    async fn run_download(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<RestoredAttachment>, TransferError> {
        if job.attachment_deleted
            || job.local_present
            || !job.attachment_version_matches
            || job.current_object_key != job.object_key
        {
            complete_without_transfer(pool, job).await?;
            return Ok(None);
        }

        let download = client.download(&job.object_key, cancel).await?;
        if download.object_key != job.object_key {
            return Err(TransferError::Permanent(
                "The download grant referenced a different attachment object.".into(),
            ));
        }
        set_download_grant(
            pool,
            job,
            &download.object_id,
            &download.ciphertext_sha256,
            download.ciphertext_size_bytes,
        )
        .await?;

        let (operation, _cancel_bridge) =
            start_controlled_operation(self.cloud.download_control(), None, cancel)?;
        let supabase_url = self.cloud.supabase_url();
        let restored = download_and_restore(
            pool,
            &self.paths,
            Some(supabase_url.as_str()),
            |att| resolve_local_attachment_path(&self.vault, att, false),
            |ws| self.workspace_key_or_err(ws),
            &operation,
            &job.id,
            job.attempt_count,
            &download.object_id,
            &download.signed_url,
            &download.ciphertext_sha256,
            download.ciphertext_size_bytes,
            download.format_version,
        )
        .await?;
        if restored.attachment_id != job.attachment_id
            || restored.session_id != job.session_id
            || restored.sha256 != job.expected_sha256
            || restored.size_bytes != job.expected_size_bytes
        {
            return Err(TransferError::Permanent(
                "The restored attachment did not match the requested attachment.".into(),
            ));
        }
        Ok(Some(restored))
    }

    async fn run_delete(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), TransferError> {
        let should_delete = prepare_delete_transfer(pool, job).await?;
        let (prepare_op, _prepare_bridge) =
            start_controlled_operation(self.cloud.download_control(), None, cancel)?;
        let guard = prepare_delete_guard(
            pool,
            &self.paths,
            |att| resolve_local_attachment_path(&self.vault, att, true),
            |ws| self.workspace_key_or_err(ws),
            &prepare_op,
            &job.id,
            job.attempt_count,
            should_delete,
        )
        .await?;
        drop(_prepare_bridge);
        drop(prepare_op);

        let request = AttachmentBackupDeleteRequest {
            object_key: job.object_key.clone(),
            attachment_ref: guard.attachment_ref.clone(),
            version_ref: guard.version_ref.clone(),
            delete_request_id: job.id.clone(),
        };

        if !should_delete {
            client.cancel_delete(&request, cancel).await?;
            complete_cancelled_delete_transfer(pool, job).await?;
            return Ok(());
        }
        if matches!(guard.outcome, DeleteGuardOutcome::Skip) {
            client.cancel_delete(&request, cancel).await?;
            defer_delete_for_preservation(pool, job).await?;
            return Ok(());
        }

        match client.schedule_delete(&request, cancel).await {
            Ok(Some(scheduled)) => validate_scheduled_delete(&scheduled, &request)?,
            Ok(None) => {}
            Err(error) if is_delete_cancelled(&error) => {
                complete_cancelled_delete_transfer(pool, job).await?;
                return Ok(());
            }
            Err(error) if is_dependency_appeared(&error) => {
                // Another device or restored reference depends on this backup; commit_delete_guard
                // reconciles local preservation and clears the delete job safely.
            }
            Err(error) => return Err(error.into()),
        }

        let guard_id = match &guard.outcome {
            DeleteGuardOutcome::DeleteWithGuard { guard_id } => Some(guard_id.as_str()),
            DeleteGuardOutcome::DeleteDirectly | DeleteGuardOutcome::Skip => None,
        };
        let (commit_op, _commit_bridge) =
            start_controlled_operation(self.cloud.download_control(), None, cancel)?;
        let write_guard = self.cloud.synced_write_guard();
        commit_delete_guard(
            pool,
            &self.paths,
            |att| resolve_local_attachment_path(&self.vault, att, false),
            |ws| self.workspace_key_or_err(ws),
            move || {
                let lock = write_guard.clone();
                async move { lock.read_owned().await }
            },
            &commit_op,
            &job.id,
            job.attempt_count,
            guard_id,
        )
        .await?;
        Ok(())
    }
}

async fn promote_upload(
    client: &AttachmentBackupClient,
    attachment_ref: &str,
    version_ref: &str,
    candidate_object_key: &str,
    cancel: &CancellationToken,
) -> std::result::Result<String, TransferError> {
    let current = client.head(attachment_ref, cancel).await?;
    if let Some(current) = current.as_ref()
        && current.version_ref == version_ref
    {
        return Ok(current.object_key.clone());
    }

    match client
        .promote(
            &PromoteAttachmentBackupRequest {
                object_key: candidate_object_key.to_owned(),
                expected_current_object_key: current.map(|entry| entry.object_key),
            },
            cancel,
        )
        .await
    {
        Ok(promoted) => {
            if promoted.current_version_ref != version_ref {
                return Err(TransferError::Permanent(
                    "The promoted attachment version did not match the local attachment.".into(),
                ));
            }
            Ok(promoted.current_object_key)
        }
        Err(error) if matches!(error, CoreError::Gateway { status: 409, .. }) => {
            let raced = client.head(attachment_ref, cancel).await?;
            if let Some(raced) = raced
                && raced.version_ref == version_ref
            {
                return Ok(raced.object_key);
            }
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

fn validate_scheduled_delete(
    scheduled: &ScheduledAttachmentBackupDelete,
    request: &AttachmentBackupDeleteRequest,
) -> std::result::Result<(), TransferError> {
    if scheduled.object_key != request.object_key
        || scheduled.attachment_ref != request.attachment_ref
        || scheduled.version_ref != request.version_ref
        || scheduled.delete_request_id != request.delete_request_id
    {
        return Err(TransferError::Permanent(
            "The delete lease referenced a different attachment backup.".into(),
        ));
    }
    Ok(())
}

async fn cleanup_cache_best_effort(
    pool: &SqlitePool,
    paths: &TransferPaths,
    job: &AttachmentTransferJob,
    cache_id: &str,
) {
    if cache_id.is_empty() {
        return;
    }
    if let Err(error) =
        cleanup_transfer_cache(pool, paths, &job.id, job.attempt_count, cache_id).await
    {
        tracing::warn!(%error, job_id = %job.id, "failed to clean attachment transfer cache");
    }
}

async fn persist_transfer_failure(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    error: &TransferError,
    aborted: bool,
) {
    let message = error.to_string();
    let result = if aborted || matches!(error, TransferError::Core(CoreError::Cancelled)) {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        retry_transfer_job(pool, job, "Attachment transfer paused.", &now).await
    } else if is_permanent_failure(error) {
        fail_transfer_job(pool, job, &message).await
    } else {
        let next = retry_at_iso8601(job.attempt_count, error);
        retry_transfer_job(pool, job, &message, &next).await
    };
    if let Err(persist_error) = result {
        tracing::warn!(
            %persist_error,
            job_id = %job.id,
            "failed to persist attachment transfer failure"
        );
    }
}

fn is_permanent_failure(error: &TransferError) -> bool {
    match error {
        TransferError::Permanent(_) => true,
        TransferError::Core(core) => match core {
            CoreError::Gateway { status, .. } => {
                is_delete_too_late(core) || matches!(status, 400 | 404 | 507)
            }
            CoreError::InvalidMetadata
            | CoreError::InvalidRange
            | CoreError::AttachmentTooLarge { .. }
            | CoreError::ChecksumMismatch
            | CoreError::InvalidDownloadUrl
            | CoreError::InvalidUploadUrl
            | CoreError::InvalidUploadGrant
            | CoreError::E2ee(_) => true,
            _ => false,
        },
    }
}

fn retry_at_iso8601(attempt_count: i64, error: &TransferError) -> String {
    let base_ms: u64 = if matches!(
        error,
        TransferError::Core(CoreError::Gateway { status: 403, .. })
    ) {
        5 * 60 * 1000
    } else {
        5_000
    };
    let shift = u32::try_from((attempt_count - 1).clamp(0, 8)).unwrap_or(0);
    let delay_ms = base_ms
        .saturating_mul(1_u64 << shift)
        .min(MAX_RETRY_DELAY_MS);
    (Utc::now() + chrono::Duration::milliseconds(delay_ms as i64))
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) struct CancelBridge(tokio::task::AbortHandle);

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn start_controlled_operation(
    control: &DownloadControl,
    scope_id: Option<&str>,
    cancel: &CancellationToken,
) -> anlg_attachment_sync_core::Result<(DownloadOperation, CancelBridge)> {
    let operation_id = Uuid::new_v4().to_string();
    control.begin(&operation_id, scope_id)?;
    let operation = control.start(&operation_id, scope_id)?;
    let control = control.clone();
    let cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        cancel.cancelled().await;
        let _ = control.cancel(&operation_id);
    })
    .abort_handle();
    Ok((operation, CancelBridge(bridge)))
}

struct ActiveAttemptGuard {
    attempts: Arc<Mutex<HashMap<(String, i64), usize>>>,
    key: (String, i64),
}

impl ActiveAttemptGuard {
    fn register(
        attempts: Arc<Mutex<HashMap<(String, i64), usize>>>,
        job_id: String,
        attempt_count: i64,
    ) -> Self {
        let key = (job_id, attempt_count);
        {
            let mut map = attempts.lock().unwrap_or_else(|error| error.into_inner());
            *map.entry(key.clone()).or_insert(0) += 1;
        }
        Self { attempts, key }
    }
}

impl Drop for ActiveAttemptGuard {
    fn drop(&mut self) {
        let mut map = self
            .attempts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(holders) = map.get_mut(&self.key) {
            if *holders > 1 {
                *holders -= 1;
            } else {
                map.remove(&self.key);
            }
        }
    }
}

#[derive(Debug)]
enum TransferError {
    Core(CoreError),
    Permanent(String),
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(error) => error.fmt(f),
            Self::Permanent(message) => f.write_str(message),
        }
    }
}

impl From<CoreError> for TransferError {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

fn map_core_error(error: CoreError) -> ServiceError {
    match error {
        CoreError::Cancelled => ServiceError::Cancelled,
        other => failure(&other.to_string()),
    }
}
