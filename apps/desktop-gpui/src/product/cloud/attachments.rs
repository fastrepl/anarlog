//! Cloud attachment backup and hydration runner built on `anlg-attachment-sync-core`.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anlg_attachment_sync_core::{
    AttachmentBackupClient, AttachmentBackupDeleteRequest, AttachmentTransferDirection,
    AttachmentTransferJob, AttachmentTransferPhase, ClaimedTransferDecision,
    CommitDeleteGuardOutcome, DeleteGuardOutcome, DownloadControl, DownloadOperation,
    Error as CoreError, GrantAttachmentBackupUploadRequest, LocalAttachment,
    PrivateAttachmentUpload, PromoteAttachmentBackupRequest, ReserveAttachmentBackupRequest,
    RestoredAttachment, ScheduledAttachmentBackupDelete, TransferPaths, TusUploadConfig,
    UploadCommitOutcome, UploadReservationState, UploadStepOutcome, claim_next_delete_transfer_job,
    claim_next_transfer_job, cleanup_linked_delete_guard, cleanup_transfer_cache,
    commit_delete_guard, complete_cancelled_delete_transfer, complete_upload,
    complete_without_transfer, defer_delete_for_preservation, describe_upload,
    download_and_restore_with_commit_lock, fail_transfer_job, is_backup_not_found,
    is_delete_cancelled, is_delete_too_late, is_dependency_appeared,
    list_due_delete_transfer_workspace_ids, mark_transfer_phase, prepare_delete_guard,
    prepare_delete_transfer, prepare_upload, read_upload_range, reconcile_delete_guards,
    reconcile_delete_transfer_jobs, reconcile_transfer_jobs, recover_expired_delete_guard,
    recover_interrupted_transfers, reset_process_local_attempts, retry_transfer_job,
    set_download_grant, set_upload_reservation, upload_private_attachment_with_config,
    valid_sha256, validate_attachment_relative_path,
};
use anlg_e2ee::WorkspaceKey;
use anlg_fs_sync_core::FsSyncCore;
use chrono::{SecondsFormat, Utc};
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use gpui::Global;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{CloudServices, auth::SecureAuthProvider, transport::failure};
use crate::meeting::retention::SessionAudioLocks;

pub const MAX_JOBS_PER_PASS: usize = 4;
const STALE_ACTIVE_MINUTES: i64 = 15;
const MAX_RETRY_DELAY_MS: u64 = 15 * 60 * 1000;
const DELETE_GUARD_RECONCILE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Generation counter bumped whenever one or more cloud attachments finish syncing or change
/// private backup state so open editors and audio players can re-resolve their attachments.
#[derive(Default)]
pub struct AttachmentsSynced(pub u64);

impl Global for AttachmentsSynced {}

/// Wakes the background attachment sync watcher immediately after a user-driven change such as
/// toggling per-file cloud backup.
#[derive(Clone)]
pub struct AttachmentSyncTrigger(pub futures::channel::mpsc::UnboundedSender<()>);

impl Global for AttachmentSyncTrigger {}

/// Cached device-wide `cloud_sync_enabled` preference (defaults to `true` to match
/// `Sync::enabled`). Updated whenever cloud sync loads, refreshes, or is toggled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudSyncPreference(pub bool);

impl Default for CloudSyncPreference {
    fn default() -> Self {
        Self(true)
    }
}

impl Global for CloudSyncPreference {}

pub fn cloud_sync_enabled(cx: &gpui::App) -> bool {
    cx.try_global::<CloudSyncPreference>()
        .is_none_or(|pref| pref.0)
}

pub fn set_cloud_sync_enabled(enabled: bool, cx: &mut gpui::App) {
    if cx.try_global::<CloudSyncPreference>().map(|pref| pref.0) != Some(enabled) {
        cx.set_global(CloudSyncPreference(enabled));
    }
}

/// Bumps `AttachmentsSynced` and updates `AttachmentService`'s process-wide generation so open
/// editors and audio players refresh their attachment state.
pub fn bump_attachments_synced(cx: &mut gpui::App) -> u64 {
    let current = cx
        .try_global::<AttachmentsSynced>()
        .map_or(0, |global| global.0);
    let next = crate::editor::AttachmentService::bump_sync_generation(current);
    cx.set_global(AttachmentsSynced(next));
    next
}

/// Bumps `AttachmentsSynced` and wakes the background attachment sync runner after a user-driven
/// attachment backup change.
pub fn notify_attachment_sync_changed(cx: &mut gpui::App) -> u64 {
    let next = bump_attachments_synced(cx);
    if let Some(trigger) = cx.try_global::<AttachmentSyncTrigger>() {
        let _ = trigger.0.unbounded_send(());
    }
    next
}

/// Visual state of a catalogued note attachment's private cloud backup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentBackupStatus {
    LocalOnly,
    Syncing,
    BackedUp,
    Removing,
    Failed,
}

/// Private cloud backup state for a local owner `session_attachments` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentCloudBackup {
    /// Primary key (`session_attachments.id`) used by `set_attachment_cloud_sync_enabled`.
    pub catalog_id: String,
    pub enabled: bool,
    pub backed_up: bool,
    pub uploading: bool,
    pub upload_failed: bool,
    pub removing: bool,
    pub delete_failed: bool,
}

impl AttachmentCloudBackup {
    pub fn status(&self) -> AttachmentBackupStatus {
        if !self.enabled {
            if self.backed_up {
                if self.delete_failed && !self.removing {
                    AttachmentBackupStatus::Failed
                } else {
                    AttachmentBackupStatus::Removing
                }
            } else {
                AttachmentBackupStatus::LocalOnly
            }
        } else if self.backed_up && !self.uploading {
            AttachmentBackupStatus::BackedUp
        } else if self.upload_failed && !self.uploading {
            AttachmentBackupStatus::Failed
        } else {
            AttachmentBackupStatus::Syncing
        }
    }

    /// True when an opt-out cloud backup removal (or its required preservation download)
    /// reached a terminal failure while the remote backup is still present.
    pub fn removal_failed(&self) -> bool {
        !self.enabled && self.backed_up && self.delete_failed && !self.removing
    }
}

/// Execution mode for `AttachmentSyncRunner::run_pass_with_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentSyncPassMode {
    /// Full upload, hydration download, and delete-guarded removal pass.
    Full,
    /// Processes only pending remote delete / opt-out cleanup jobs (e.g. after downgrading from Pro
    /// or while device-wide cloud sync is disabled).
    DeleteOnly,
}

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
    pub backup: Option<AttachmentCloudBackup>,
}

/// Summary of one `AttachmentSyncRunner::run_pass` execution.
#[derive(Clone, Debug, Default)]
pub struct AttachmentSyncPassReport {
    pub processed: usize,
    pub queued: usize,
    pub uploaded: usize,
    pub deleted: usize,
    pub failed: usize,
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

fn file_matches_sha256(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> anlg_attachment_sync_core::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size {
            return Ok(false);
        }
        hasher.update(&buffer[..read]);
    }
    if total != expected_size {
        return Ok(false);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(digest == expected_sha256)
}

/// Resolves a restore destination inside `vault` only when the path is vacant or already holds the
/// exact verified bytes for `attachment`, preventing background restores from overwriting another
/// attachment's file.
pub(crate) fn resolve_restore_destination_path(
    vault: &Path,
    attachment: &LocalAttachment,
) -> anlg_attachment_sync_core::Result<PathBuf> {
    let path = resolve_local_attachment_path(vault, attachment, false)?;
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(_) => Err(CoreError::LocalAttachmentUnavailable),
        Ok(meta) => {
            if !meta.is_file() {
                return Err(CoreError::LocalAttachmentUnavailable);
            }
            let expected_size =
                u64::try_from(attachment.size_bytes).map_err(|_| CoreError::InvalidMetadata)?;
            if meta.len() != expected_size
                || !file_matches_sha256(&path, expected_size, &attachment.sha256)?
            {
                return Err(CoreError::LocalAttachmentUnavailable);
            }
            Ok(path)
        }
    }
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

/// Starts the backup of an attachment just added to a note, when it qualifies for automatic
/// backup. Returns whether a backup was queued.
pub async fn start_note_attachment_backup(
    runtime: &RuntimeHandle,
    attachment_id: String,
) -> Result<bool> {
    runtime
        .submit(move |services| async move {
            enable_automatic_backups(services.db.pool(), &[attachment_id], false)
                .await
                .map(|queued| queued > 0)
                .map_err(|error| failure(&error.to_string()))
        })?
        .receive()
        .await
}

/// Note attachments that back up without a click while Cloud Sync is on. Only files this device
/// never queued for backup qualify, so one someone removed from backup stays local; meeting
/// screen captures and notes in the Device home never leave the computer on their own.
/// `referenced` also requires an image or file node in a live note, summary, or template output
/// to show the local attachment rather than a shared copy.
fn automatic_backup_sql(referenced: bool) -> String {
    let referenced = if referenced {
        "AND EXISTS (
           SELECT 1
           FROM session_documents AS document,
             json_tree(CASE WHEN json_valid(document.body) THEN document.body ELSE '{}' END)
               AS node
           WHERE document.session_id = attachment.session_id
             AND document.kind IN ('note', 'summary', 'template_output')
             AND document.deleted_at IS NULL
             AND node.type = 'object'
             AND json_extract(node.value, '$.type') IN ('image', 'fileAttachment')
             AND json_extract(node.value, '$.attrs.attachmentId')
               IN (attachment.id, substr(attachment.relative_path, 13))
             AND COALESCE(json_extract(node.value, '$.attrs.sharedAttachmentId'), '') = ''
         )"
    } else {
        ""
    };
    format!(
        "attachment.source_type = 'note_upload'
         AND attachment.cloud_sync_enabled = 0
         AND attachment.cloud_object_key = ''
         AND attachment.deleted_at IS NULL
         AND EXISTS (
           SELECT 1 FROM attachment_local_state AS local
           WHERE local.attachment_id = attachment.id AND {local_present}
         )
         AND EXISTS (
           SELECT 1 FROM sessions AS session
           WHERE session.id = attachment.session_id AND session.deleted_at IS NULL
         )
         AND NOT EXISTS (
           SELECT 1 FROM app_settings
           WHERE id = '{device_home}'
             AND json_extract(value_json, '$') = attachment.workspace_id
         )
         AND NOT EXISTS (
           SELECT 1 FROM attachment_transfer_jobs AS job
           WHERE job.attachment_id = attachment.id
         )
         AND NOT EXISTS (
           SELECT 1 FROM session_documents AS capture
           WHERE capture.id = attachment.session_id || ':meeting-screen:'
             || substr(attachment.relative_path, 13)
         )
         {referenced}",
        local_present = anlg_db_app::ATTACHMENT_LOCAL_PRESENT_SQL,
        device_home = anlg_db_app::DEVICE_HOME_SETTING_ID,
    )
}

/// Enables and queues the given attachments that still qualify, in one write so a note deleted
/// or an attachment opted out since they were found keeps them local.
async fn enable_automatic_backups(
    pool: &SqlitePool,
    ids: &[String],
    referenced: bool,
) -> sqlx::Result<usize> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let enabled: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE session_attachments AS attachment
         SET cloud_sync_enabled = 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE attachment.id IN (SELECT value FROM json_each(?))
           AND {}
         RETURNING id, session_id",
        automatic_backup_sql(referenced),
    )))
    .bind(json!(ids).to_string())
    .fetch_all(&mut *transaction)
    .await?;
    for (attachment_id, session_id) in &enabled {
        anlg_db_app::enqueue_attachment_upload_by_id(
            &mut transaction,
            &Uuid::new_v4().to_string(),
            session_id,
            attachment_id,
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(enabled.len())
}

/// Backs up attachments already in notes. The search reads without the write lock; the write
/// checks every condition again.
async fn enable_note_attachment_backups(pool: &SqlitePool) -> Result<usize> {
    let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT attachment.id FROM session_attachments AS attachment WHERE {}",
        automatic_backup_sql(true),
    )))
    .fetch_all(pool)
    .await
    .map_err(|error| failure(&error.to_string()))?;
    if ids.is_empty() {
        return Ok(0);
    }
    enable_automatic_backups(pool, &ids, true)
        .await
        .map_err(|error| failure(&error.to_string()))
}

/// Runs private E2EE attachment upload, download, and delete-guarded removal passes against
/// `CloudServices`.
#[derive(Clone)]
pub struct AttachmentSyncRunner {
    cloud: CloudServices,
    vault: Arc<PathBuf>,
    paths: TransferPaths,
    tus_config: TusUploadConfig,
    session_audio_locks: SessionAudioLocks,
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
            session_audio_locks: SessionAudioLocks::default(),
            initialized: Arc::new(AtomicBool::new(false)),
            last_guard_reconcile: Arc::new(Mutex::new(None)),
            active_attempts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_session_audio_locks(mut self, session_audio_locks: SessionAudioLocks) -> Self {
        self.session_audio_locks = session_audio_locks;
        self
    }

    pub fn with_tus_config(mut self, tus_config: TusUploadConfig) -> Self {
        self.tus_config = tus_config;
        self
    }

    pub fn paths(&self) -> &TransferPaths {
        &self.paths
    }

    pub async fn run_pass(&self, cancel: &CancellationToken) -> Result<AttachmentSyncPassReport> {
        self.run_pass_with_mode(AttachmentSyncPassMode::Full, cancel)
            .await
    }

    pub async fn run_pass_with_mode(
        &self,
        mode: AttachmentSyncPassMode,
        cancel: &CancellationToken,
    ) -> Result<AttachmentSyncPassReport> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let Some(account_id) = self.cloud.identity().account_id else {
            return Ok(AttachmentSyncPassReport::default());
        };
        let runner = self.clone();
        let cancel = cancel.clone();
        self.cloud
            .runtime()
            .service(move |services| async move {
                let (cancel, _shutdown_bridge) =
                    link_cancel_tokens(&services.shutdown_requested, &cancel);
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let sync_enabled = runner.cloud.core.sync.enabled(&services).await?;
                let delete_only = mode == AttachmentSyncPassMode::DeleteOnly || !sync_enabled;
                if !delete_only && !runner.cloud.e2ee_unlocked() {
                    return Ok(AttachmentSyncPassReport::default());
                }
                let pool = services.db.pool();

                runner.ensure_startup_maintenance(pool).await?;
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }

                let active = runner.active_attempts_snapshot();
                let stale_before = (Utc::now() - chrono::Duration::minutes(STALE_ACTIVE_MINUTES))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                recover_interrupted_transfers(pool, &active, &stale_before)
                    .await
                    .map_err(map_core_error)?;
                let required_remote_workspaces = if delete_only {
                    reconcile_delete_transfer_jobs(pool)
                        .await
                        .map_err(map_core_error)?;
                    let local_workspaces = list_due_delete_transfer_workspace_ids(pool)
                        .await
                        .map_err(map_core_error)?;
                    if local_workspaces.is_empty() {
                        return Ok(AttachmentSyncPassReport::default());
                    }
                    let mut remote_workspaces = Vec::with_capacity(local_workspaces.len());
                    for local_ws in local_workspaces {
                        let remote_ws =
                            anlg_db_app::local_library_remote_workspace(pool, &local_ws)
                                .await
                                .map_err(|error| failure(&error.to_string()))?;
                        if !remote_workspaces.contains(&remote_ws) {
                            remote_workspaces.push(remote_ws);
                        }
                    }
                    remote_workspaces
                } else {
                    let queued = enable_note_attachment_backups(pool).await?;
                    reconcile_transfer_jobs(pool)
                        .await
                        .map_err(map_core_error)?;
                    if queued > 0 {
                        // Report new backups before any transfer so open notes show them syncing
                        // right away; the next pass starts their uploads.
                        return Ok(AttachmentSyncPassReport {
                            queued,
                            ..Default::default()
                        });
                    }
                    Vec::new()
                };

                let lease = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
                    lease = runner.cloud.core.auth.lease(&account_id, false) => lease?,
                };
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                if delete_only
                    && !runner
                        .cloud
                        .core
                        .sync
                        .ensure_attachment_cleanup_keys(
                            &runner.cloud.core,
                            &lease,
                            &required_remote_workspaces,
                        )
                        .await?
                {
                    return Ok(AttachmentSyncPassReport::default());
                }
                let access_token = lease.access_token()?.to_owned();
                let client =
                    AttachmentBackupClient::new(runner.cloud.api_url().as_str(), access_token)
                        .map_err(|error| failure(&error.to_string()))?;

                let mut report = AttachmentSyncPassReport::default();
                while report.processed < MAX_JOBS_PER_PASS && !cancel.is_cancelled() {
                    // Turning Cloud Sync off ends the batch; only the transfer in flight finishes.
                    if !delete_only && !runner.cloud.core.sync.enabled(&services).await? {
                        break;
                    }
                    let next_job = if delete_only {
                        claim_next_delete_transfer_job(pool).await
                    } else {
                        claim_next_transfer_job(pool).await
                    };
                    let Some(job) = next_job.map_err(map_core_error)? else {
                        break;
                    };
                    let _attempt = ActiveAttemptGuard::register(
                        runner.active_attempts.clone(),
                        job.id.clone(),
                        job.attempt_count,
                    );
                    match runner.run_job(pool, &client, &job, &cancel).await {
                        Ok(JobOutcome::Restored(restored)) => {
                            report.restored.push(restored);
                            if delete_only {
                                // A preservation download restored the local copy; immediately
                                // reconcile so its deferred remote delete can finish cleanly.
                                reconcile_delete_transfer_jobs(pool)
                                    .await
                                    .map_err(map_core_error)?;
                            }
                        }
                        Ok(JobOutcome::Uploaded) => report.uploaded += 1,
                        Ok(JobOutcome::Deleted) => report.deleted += 1,
                        Ok(JobOutcome::NoOp) => {}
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
                            if persist_transfer_failure(pool, &job, &error, cancel.is_cancelled())
                                .await
                            {
                                report.failed += 1;
                            }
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
    ) -> std::result::Result<JobOutcome, TransferError> {
        if cancel.is_cancelled() {
            return Err(TransferError::Core(CoreError::Cancelled));
        }
        match job.direction {
            AttachmentTransferDirection::Upload => {
                if self.run_upload(pool, client, job, cancel).await? {
                    Ok(JobOutcome::Uploaded)
                } else {
                    Ok(JobOutcome::NoOp)
                }
            }
            AttachmentTransferDirection::Download => {
                match self.run_download(pool, client, job, cancel).await? {
                    Some(restored) => Ok(JobOutcome::Restored(restored)),
                    None => Ok(JobOutcome::NoOp),
                }
            }
            AttachmentTransferDirection::Delete => {
                if self.run_delete(pool, client, job, cancel).await? {
                    Ok(JobOutcome::Deleted)
                } else {
                    Ok(JobOutcome::NoOp)
                }
            }
        }
    }

    async fn run_upload(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, TransferError> {
        if job.upload_decision() == ClaimedTransferDecision::CompleteNoOp {
            complete_without_transfer(pool, job).await?;
            return Ok(false);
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
        if set_upload_reservation(
            pool,
            job,
            &reservation.object_id,
            &reservation.object_key,
            UploadReservationState::from_object_state(&reservation.object_state),
        )
        .await?
            != UploadStepOutcome::Proceed
        {
            cleanup_cache_best_effort(pool, &self.paths, job, &job.cache_id).await;
            return Ok(false);
        }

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
                let committed = matches!(
                    complete_upload(pool, job, &object_key).await?,
                    UploadCommitOutcome::Committed
                );
                Ok::<bool, TransferError>(committed)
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
                if mark_transfer_phase(pool, job, AttachmentTransferPhase::Transferring).await?
                    != UploadStepOutcome::Proceed
                {
                    return Ok::<bool, TransferError>(false);
                }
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

            if mark_transfer_phase(pool, job, AttachmentTransferPhase::Finalizing).await?
                != UploadStepOutcome::Proceed
            {
                return Ok::<bool, TransferError>(false);
            }
            client.finalize(&reservation.object_key, cancel).await?;
            let object_key = promote_upload(
                client,
                &descriptor.attachment_ref,
                &descriptor.version_ref,
                &reservation.object_key,
                cancel,
            )
            .await?;
            let committed = matches!(
                complete_upload(pool, job, &object_key).await?,
                UploadCommitOutcome::Committed
            );
            Ok::<bool, TransferError>(committed)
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
        if job.download_decision() == ClaimedTransferDecision::CompleteNoOp {
            complete_without_transfer(pool, job).await?;
            return Ok(None);
        }

        self.ensure_restore_path_available(pool, job).await?;
        if cancel.is_cancelled() {
            return Err(TransferError::Core(CoreError::Cancelled));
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
        let session_audio_locks = self.session_audio_locks.clone();
        let restored = download_and_restore_with_commit_lock(
            pool,
            &self.paths,
            Some(supabase_url.as_str()),
            |att| resolve_restore_destination_path(&self.vault, att),
            |ws| self.workspace_key_or_err(ws),
            move |att| {
                let locks = session_audio_locks.clone();
                let session_id =
                    (att.source_type == "session_audio").then(|| att.session_id.clone());
                async move {
                    match session_id {
                        Some(id) => Some(locks.lock(&id).await),
                        None => None,
                    }
                }
            },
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

    async fn ensure_restore_path_available(
        &self,
        pool: &SqlitePool,
        job: &AttachmentTransferJob,
    ) -> std::result::Result<(), TransferError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT relative_path, source_type
             FROM session_attachments
             WHERE id = ? AND session_id = ? AND deleted_at IS NULL
             LIMIT 1",
        )
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .fetch_optional(pool)
        .await
        .map_err(CoreError::from)?;
        let Some((relative_path, source_type)) = row else {
            return Err(CoreError::InvalidTransferState.into());
        };
        let expected_size =
            i64::try_from(job.expected_size_bytes).map_err(|_| CoreError::InvalidMetadata)?;
        let conflicting_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS(
               SELECT 1
               FROM session_attachments AS other
               WHERE other.session_id = ?
                 AND other.relative_path = ?
                 AND other.id <> ?
                 AND other.deleted_at IS NULL
                 AND (other.sha256 <> ? OR other.size_bytes <> ?)
             )",
        )
        .bind(&job.session_id)
        .bind(&relative_path)
        .bind(&job.attachment_id)
        .bind(&job.expected_sha256)
        .bind(expected_size)
        .fetch_one(pool)
        .await
        .map_err(CoreError::from)?;
        if conflicting_owner {
            return Err(TransferError::Permanent(
                "Cannot restore attachment because another live attachment owns this file path."
                    .into(),
            ));
        }
        let local = LocalAttachment {
            attachment_id: job.attachment_id.clone(),
            session_id: job.session_id.clone(),
            workspace_id: job.workspace_id.clone(),
            relative_path,
            source_type,
            sha256: job.expected_sha256.clone(),
            size_bytes: expected_size,
        };
        let vault = self.vault.clone();
        let path_check =
            tokio::task::spawn_blocking(move || resolve_restore_destination_path(&vault, &local))
                .await
                .map_err(|_| CoreError::CacheUnavailable)?;
        match path_check {
            Ok(_) => Ok(()),
            Err(CoreError::LocalAttachmentUnavailable) => Err(TransferError::Permanent(
                "Cannot restore attachment because the destination path already contains different bytes."
                    .into(),
            )),
            Err(error) => Err(error.into()),
        }
    }

    async fn run_delete(
        &self,
        pool: &SqlitePool,
        client: &AttachmentBackupClient,
        job: &AttachmentTransferJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, TransferError> {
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
            match client.cancel_delete(&request, cancel).await {
                Ok(_) => {}
                Err(error)
                    if is_backup_not_found(&error) && job.current_object_key != job.object_key => {}
                Err(error) if is_delete_too_late(&error) => {
                    return self
                        .handle_cancel_delete_too_late(
                            pool,
                            job,
                            (!job.cache_id.is_empty()).then_some(job.cache_id.as_str()),
                            error,
                            cancel,
                        )
                        .await;
                }
                Err(error) => return Err(error.into()),
            }
            complete_cancelled_delete_transfer(pool, job).await?;
            cleanup_linked_delete_guard(&self.paths, &job.cache_id).await;
            return Ok(false);
        }
        if matches!(guard.outcome, DeleteGuardOutcome::Skip) {
            match client.cancel_delete(&request, cancel).await {
                Ok(_) => {}
                Err(error) if is_delete_too_late(&error) => {
                    return self
                        .handle_cancel_delete_too_late(
                            pool,
                            job,
                            (!job.cache_id.is_empty()).then_some(job.cache_id.as_str()),
                            error,
                            cancel,
                        )
                        .await;
                }
                Err(error) => return Err(error.into()),
            }
            defer_delete_for_preservation(pool, job).await?;
            cleanup_linked_delete_guard(&self.paths, &job.cache_id).await;
            return Ok(false);
        }

        match client.schedule_delete(&request, cancel).await {
            Ok(Some(scheduled)) => validate_scheduled_delete(&scheduled, &request)?,
            Ok(None) => {}
            Err(error) if is_delete_cancelled(&error) => {
                complete_cancelled_delete_transfer(pool, job).await?;
                if let DeleteGuardOutcome::DeleteWithGuard { guard_id } = &guard.outcome {
                    cleanup_linked_delete_guard(&self.paths, guard_id).await;
                }
                return Ok(false);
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
        let outcome = self
            .commit_delete_guard_for_job(pool, job, guard_id, cancel)
            .await?;
        match outcome {
            CommitDeleteGuardOutcome::Committed => Ok(true),
            CommitDeleteGuardOutcome::RetentionEvictedNeedsCancel => {
                // Local audio was retention-evicted while remote deletion was in flight. Keep
                // cloud_object_key, retention absence markers, sealed guard, and retryable job
                // state intact until cancelling the exact server delete request succeeds; if the
                // server delete lease already expired, recover from the linked guard instead.
                match client.cancel_delete(&request, cancel).await {
                    Ok(_) => {
                        complete_cancelled_delete_transfer(pool, job).await?;
                        if let Some(guard_id) = guard_id {
                            cleanup_linked_delete_guard(&self.paths, guard_id).await;
                        }
                        Ok(false)
                    }
                    Err(error) if is_delete_too_late(&error) => {
                        self.handle_cancel_delete_too_late(pool, job, guard_id, error, cancel)
                            .await
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    async fn delete_guard_audio_session_id(
        &self,
        pool: &SqlitePool,
        job: &AttachmentTransferJob,
    ) -> std::result::Result<Option<String>, TransferError> {
        let is_session_audio: bool = sqlx::query_scalar(
            "SELECT EXISTS(
               SELECT 1 FROM session_attachments
               WHERE id = ? AND session_id = ? AND source_type = 'session_audio'
             )",
        )
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .fetch_one(pool)
        .await
        .map_err(CoreError::from)?;
        Ok(
            (is_session_audio || job.attachment_id.starts_with("session-audio:"))
                .then(|| job.session_id.clone()),
        )
    }

    async fn commit_delete_guard_for_job(
        &self,
        pool: &SqlitePool,
        job: &AttachmentTransferJob,
        guard_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> std::result::Result<CommitDeleteGuardOutcome, TransferError> {
        let (commit_op, _commit_bridge) =
            start_controlled_operation(self.cloud.download_control(), None, cancel)?;
        let write_guard = self.cloud.synced_write_guard();
        let session_audio_locks = self.session_audio_locks.clone();
        let audio_session_id = self.delete_guard_audio_session_id(pool, job).await?;
        let outcome = commit_delete_guard(
            pool,
            &self.paths,
            |att| resolve_local_attachment_path(&self.vault, att, false),
            |ws| self.workspace_key_or_err(ws),
            move || {
                let lock = write_guard.clone();
                let audio_locks = session_audio_locks.clone();
                let audio_session_id = audio_session_id.clone();
                async move {
                    // Lock order matches retention: session audio lock -> synced write guard -> SQLite.
                    let audio_guard = match audio_session_id {
                        Some(id) => Some(audio_locks.lock(&id).await),
                        None => None,
                    };
                    (audio_guard, lock.read_owned().await)
                }
            },
            &commit_op,
            &job.id,
            job.attempt_count,
            guard_id,
        )
        .await?;
        drop(_commit_bridge);
        drop(commit_op);
        Ok(outcome)
    }

    async fn handle_cancel_delete_too_late(
        &self,
        pool: &SqlitePool,
        job: &AttachmentTransferJob,
        guard_id: Option<&str>,
        too_late_error: CoreError,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, TransferError> {
        let (recover_op, _recover_bridge) =
            start_controlled_operation(self.cloud.download_control(), None, cancel)?;
        let write_guard = self.cloud.synced_write_guard();
        let session_audio_locks = self.session_audio_locks.clone();
        let audio_session_id = self.delete_guard_audio_session_id(pool, job).await?;
        let recovered = recover_expired_delete_guard(
            pool,
            &self.paths,
            |att| resolve_local_attachment_path(&self.vault, att, false),
            |ws| self.workspace_key_or_err(ws),
            move || {
                let lock = write_guard.clone();
                let audio_locks = session_audio_locks.clone();
                let audio_session_id = audio_session_id.clone();
                async move {
                    // Lock order matches retention: session audio lock -> synced write guard -> SQLite.
                    let audio_guard = match audio_session_id {
                        Some(id) => Some(audio_locks.lock(&id).await),
                        None => None,
                    };
                    (audio_guard, lock.read_owned().await)
                }
            },
            &recover_op,
            &job.id,
            job.attempt_count,
            guard_id,
        )
        .await;
        drop(_recover_bridge);
        drop(recover_op);
        match recovered {
            Ok(()) => Ok(true),
            Err(CoreError::DeleteGuardChanged) if guard_id.is_none() => Err(too_late_error.into()),
            Err(error) => Err(error.into()),
        }
    }
}

enum JobOutcome {
    Uploaded,
    Deleted,
    Restored(RestoredAttachment),
    NoOp,
}

async fn confirm_current_backup(
    client: &AttachmentBackupClient,
    object_key: &str,
    version_ref: &str,
    cancel: &CancellationToken,
) -> std::result::Result<String, TransferError> {
    // Confirm an already-`current` object through `PUT /head` so any scheduled server delete
    // fence on that object is invalidated before this device adopts it locally.
    let promoted = client
        .promote(
            &PromoteAttachmentBackupRequest {
                object_key: object_key.to_owned(),
                expected_current_object_key: None,
            },
            cancel,
        )
        .await?;
    if promoted.current_version_ref != version_ref {
        return Err(TransferError::Permanent(
            "The promoted attachment version did not match the local attachment.".into(),
        ));
    }
    Ok(promoted.current_object_key)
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
        return confirm_current_backup(client, &current.object_key, version_ref, cancel).await;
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
                return confirm_current_backup(client, &raced.object_key, version_ref, cancel)
                    .await;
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
) -> bool {
    let message = error.to_string();
    let (terminal, result) =
        if aborted || matches!(error, TransferError::Core(CoreError::Cancelled)) {
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            (
                false,
                retry_transfer_job(pool, job, "Attachment transfer paused.", &now).await,
            )
        } else if is_permanent_failure(error) {
            (true, fail_transfer_job(pool, job, &message).await)
        } else {
            let next = retry_at_iso8601(job.attempt_count, error);
            (false, retry_transfer_job(pool, job, &message, &next).await)
        };
    if let Err(persist_error) = result {
        tracing::warn!(
            %persist_error,
            job_id = %job.id,
            "failed to persist attachment transfer failure"
        );
        return false;
    }
    terminal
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

/// Derives a cancellation token that cancels immediately when either `parent` (such as runtime
/// `shutdown_requested`) or `other` (such as a caller/lifecycle token) cancels.
pub(super) fn link_cancel_tokens(
    parent: &CancellationToken,
    other: &CancellationToken,
) -> (CancellationToken, CancelBridge) {
    let linked = parent.child_token();
    if other.is_cancelled() {
        linked.cancel();
    }
    let target = linked.clone();
    let other = other.clone();
    let bridge = tokio::spawn(async move {
        tokio::select! {
            _ = target.cancelled() => {}
            _ = other.cancelled() => target.cancel(),
        }
    })
    .abort_handle();
    (linked, CancelBridge(bridge))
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
