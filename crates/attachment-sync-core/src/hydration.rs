use std::future::Future;
use std::path::{Path, PathBuf};

use anlg_db_app::{
    ATTACHMENT_LOCAL_PRESENT_SQL, RETENTION_EVICTED_AUDIO_SQL, UPLOAD_JOB_PROMOTED_BY_ATTEMPT_SQL,
    clear_upload_job_promoted_by_attempt, enqueue_orphan_upload_delete,
    has_upload_job_promoted_by_attempt, reconcile_backed_up_session_audio_retention_exemptions,
    set_upload_job_promoted_by_attempt,
};
use anlg_e2ee::{
    AttachmentBlobCiphertextMetadata, AttachmentBlobContext, AttachmentBlobMetadata, WorkspaceKey,
};
use chrono::{SecondsFormat, Utc};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::cache::{
    CacheFileGuard, cached_shared_attachment_path, commit_shared_cache_entry, ensure_file_size,
    file_matches_async, private_cache_path, read_range, read_shared_cache_metadata,
    shared_cache_id, shared_cache_matches_async, shared_cache_metadata_path, valid_cache_id,
    valid_sha256, validate_range,
};
use crate::control::DownloadOperation;
use crate::download::{
    DownloadObject, download_to_path, persist_staged_attachment, require_configured_supabase_url,
    stage_attachment_restore, validate_signed_download_url,
};
use crate::error::{Error, Result};
use crate::layout::TransferPaths;
use crate::models::{
    AttachmentLocalPresence, AttachmentTransferDirection, AttachmentTransferJob,
    AttachmentTransferPhase, LocalAttachment, PreparedUpload, ReconcileTransferAction,
    RestoredAttachment, SharedAttachmentCacheResult, UploadCommitOutcome, UploadCommitOwnership,
    UploadDescriptor, UploadReservationState, UploadStepOutcome,
};
use crate::private_transfer::seal_attachment_to_cache;
use crate::validation::{
    FORMAT_VERSION, MAX_CIPHERTEXT_BYTES, MAX_PLAINTEXT_BYTES, attachment_backup_refs,
    plaintext_metadata, validate_object_identity, validate_opaque_id, validate_uuid_v4,
};

const ACTIVE_PHASES_SQL: &str = "'preparing', 'ready', 'transferring', 'finalizing'";

fn now_iso8601() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn bounded_error(value: &str) -> String {
    value.chars().take(2048).collect()
}

#[derive(Debug, Clone, FromRow)]
struct ReconcileRow {
    id: String,
    session_id: String,
    workspace_id: String,
    sha256: String,
    size_bytes: i64,
    cloud_object_key: String,
    cloud_sync_enabled: i64,
    deleted_at: Option<String>,
    local_present: i64,
    retention_evicted: i64,
}

impl ReconcileRow {
    fn presence(&self) -> AttachmentLocalPresence {
        if self.retention_evicted != 0 {
            AttachmentLocalPresence::RetentionEvicted
        } else if self.local_present != 0 {
            AttachmentLocalPresence::Present
        } else {
            AttachmentLocalPresence::Absent
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconcileMode {
    Full,
    DeleteOnly,
}

fn plan_reconcile_action(mode: ReconcileMode, row: &ReconcileRow) -> ReconcileTransferAction {
    let has_cloud_object = !row.cloud_object_key.is_empty();
    let sync_enabled = row.cloud_sync_enabled == 1;
    let presence = row.presence();

    if row.deleted_at.is_some() {
        return if has_cloud_object {
            ReconcileTransferAction::EnqueueDelete
        } else {
            ReconcileTransferAction::None
        };
    }

    match (sync_enabled, has_cloud_object, presence, mode) {
        (false, true, AttachmentLocalPresence::Present, _) => {
            ReconcileTransferAction::EnqueueDelete
        }
        (false, true, AttachmentLocalPresence::Absent, _) => {
            ReconcileTransferAction::EnqueueDownload
        }
        // Retention already evicted this local audio version; never restore it just to delete the
        // cloud backup (which would destroy both copies) and never strand an unclaimable download.
        (false, true, AttachmentLocalPresence::RetentionEvicted, _) => {
            ReconcileTransferAction::None
        }
        (false, false, _, _) => ReconcileTransferAction::None,
        (true, false, AttachmentLocalPresence::Present, ReconcileMode::Full) => {
            ReconcileTransferAction::EnqueueUpload
        }
        (true, true, AttachmentLocalPresence::Absent, ReconcileMode::Full) => {
            ReconcileTransferAction::EnqueueDownload
        }
        // Enabled retention-evicted audio is restored only on explicit user action.
        (true, true, AttachmentLocalPresence::RetentionEvicted, _) => ReconcileTransferAction::None,
        (true, _, _, _) => ReconcileTransferAction::None,
    }
}

#[derive(Debug, Clone, FromRow)]
struct ObsoleteDownloadJobRow {
    id: String,
    attempt_count: i64,
}

#[derive(Debug, Clone, FromRow)]
struct ObsoleteUploadJobRow {
    id: String,
    attempt_count: i64,
    attachment_id: String,
    session_id: String,
    workspace_id: String,
    expected_sha256: String,
    expected_size_bytes: i64,
    object_key: String,
    promoted_by_attempt: i64,
}

#[derive(Debug, Clone, FromRow)]
struct JobRow {
    id: String,
    attachment_id: String,
    session_id: String,
    workspace_id: String,
    direction: String,
    expected_sha256: String,
    expected_size_bytes: i64,
    ciphertext_sha256: String,
    ciphertext_size_bytes: i64,
    remote_object_id: String,
    object_key: String,
    cache_id: String,
    phase: String,
    attempt_count: i64,
    cloud_sync_enabled: Option<i64>,
    current_object_key: Option<String>,
    attachment_deleted: Option<i64>,
    local_present: i64,
    retention_evicted: i64,
    attachment_version_matches: Option<i64>,
}

#[derive(Debug, Clone, FromRow)]
struct TransferAttachmentRow {
    job_id: String,
    attachment_id: String,
    session_id: String,
    workspace_id: String,
    expected_sha256: String,
    expected_size_bytes: i64,
    ciphertext_sha256: String,
    ciphertext_size_bytes: i64,
    remote_object_id: String,
    object_key: String,
    cache_id: String,
    phase: String,
    relative_path: String,
    source_type: String,
    attachment_sha256: String,
    attachment_size_bytes: i64,
    attachment_cloud_object_key: String,
    cloud_sync_enabled: i64,
    retention_evicted: i64,
}

impl TransferAttachmentRow {
    fn local_attachment(&self) -> LocalAttachment {
        LocalAttachment {
            attachment_id: self.attachment_id.clone(),
            session_id: self.session_id.clone(),
            workspace_id: self.workspace_id.clone(),
            relative_path: self.relative_path.clone(),
            source_type: self.source_type.clone(),
            sha256: self.attachment_sha256.clone(),
            size_bytes: self.attachment_size_bytes,
        }
    }
}

fn delete_only_job_filter_sql() -> String {
    format!(
        "(
          attachment_transfer_jobs.direction = 'delete'
          OR (
            attachment_transfer_jobs.direction = 'download'
            AND EXISTS (
              SELECT 1
              FROM session_attachments AS attachment
              LEFT JOIN attachment_local_state AS local
                ON local.attachment_id = attachment.id
              WHERE attachment.id = attachment_transfer_jobs.attachment_id
                AND attachment.session_id = attachment_transfer_jobs.session_id
                AND attachment.workspace_id = attachment_transfer_jobs.workspace_id
                AND attachment.sha256 = attachment_transfer_jobs.expected_sha256
                AND attachment.size_bytes = attachment_transfer_jobs.expected_size_bytes
                AND attachment.cloud_object_key = attachment_transfer_jobs.object_key
                AND attachment.cloud_object_key <> ''
                AND attachment.deleted_at IS NULL
                AND attachment.cloud_sync_enabled = 0
                AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
                AND NOT {RETENTION_EVICTED_AUDIO_SQL}
            )
          )
        )"
    )
}

fn download_job_still_valid_sql() -> String {
    format!(
        "EXISTS (
           SELECT 1
           FROM session_attachments AS attachment
           LEFT JOIN attachment_local_state AS local
             ON local.attachment_id = attachment.id
           WHERE attachment.id = job.attachment_id
             AND attachment.session_id = job.session_id
             AND attachment.workspace_id = job.workspace_id
             AND attachment.sha256 = job.expected_sha256
             AND attachment.size_bytes = job.expected_size_bytes
             AND attachment.cloud_object_key = job.object_key
             AND attachment.cloud_object_key <> ''
             AND attachment.deleted_at IS NULL
             AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
             AND NOT (
               attachment.cloud_sync_enabled = 0
               AND {RETENTION_EVICTED_AUDIO_SQL}
             )
         )"
    )
}

fn upload_job_still_valid_sql() -> String {
    format!(
        "EXISTS (
           SELECT 1
           FROM session_attachments AS attachment
           LEFT JOIN attachment_local_state AS local
             ON local.attachment_id = attachment.id
           WHERE attachment.id = job.attachment_id
             AND attachment.session_id = job.session_id
             AND attachment.workspace_id = job.workspace_id
             AND attachment.sha256 = job.expected_sha256
             AND attachment.size_bytes = job.expected_size_bytes
             AND attachment.cloud_sync_enabled = 1
             AND attachment.cloud_object_key = ''
             AND attachment.deleted_at IS NULL
             AND {ATTACHMENT_LOCAL_PRESENT_SQL}
             AND NOT {RETENTION_EVICTED_AUDIO_SQL}
         )"
    )
}

async fn retire_obsolete_transfer_jobs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    now: &str,
) -> Result<u64> {
    let valid_download_sql = download_job_still_valid_sql();
    let select_downloads_sql = format!(
        "SELECT job.id, job.attempt_count
         FROM attachment_transfer_jobs AS job
         WHERE job.direction = 'download'
           AND job.phase IN ('queued', 'retry_wait', 'failed')
           AND NOT {valid_download_sql}
         ORDER BY job.created_at, job.id"
    );
    let obsolete_downloads =
        sqlx::query_as::<_, ObsoleteDownloadJobRow>(sqlx::AssertSqlSafe(select_downloads_sql))
            .fetch_all(&mut **tx)
            .await?;

    let valid_upload_sql = upload_job_still_valid_sql();
    let select_uploads_sql = format!(
        "SELECT job.id, job.attempt_count, job.attachment_id, job.session_id,
                job.workspace_id, job.expected_sha256, job.expected_size_bytes,
                job.object_key,
                CASE WHEN {UPLOAD_JOB_PROMOTED_BY_ATTEMPT_SQL} THEN 1 ELSE 0 END
                  AS promoted_by_attempt
         FROM attachment_transfer_jobs AS job
         WHERE job.direction = 'upload'
           AND job.phase IN ('queued', 'retry_wait', 'failed')
           AND NOT {valid_upload_sql}
         ORDER BY job.created_at, job.id"
    );
    let obsolete_uploads =
        sqlx::query_as::<_, ObsoleteUploadJobRow>(sqlx::AssertSqlSafe(select_uploads_sql))
            .fetch_all(&mut **tx)
            .await?;

    let mut total = 0_u64;
    let update_download_sql = format!(
        "UPDATE attachment_transfer_jobs AS job
         SET
           phase = 'completed',
           completed_at = ?,
           last_error = '',
           updated_at = ?
         WHERE job.id = ?
           AND job.attempt_count = ?
           AND job.direction = 'download'
           AND job.phase IN ('queued', 'retry_wait', 'failed')
           AND NOT {valid_download_sql}"
    );
    for job in obsolete_downloads {
        let updated = sqlx::query(sqlx::AssertSqlSafe(update_download_sql.as_str()))
            .bind(now)
            .bind(now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .execute(&mut **tx)
            .await?;
        total = total.saturating_add(updated.rows_affected());
    }

    let update_upload_sql = format!(
        "UPDATE attachment_transfer_jobs AS job
         SET
           phase = 'completed',
           cache_id = '',
           completed_at = ?,
           last_error = '',
           updated_at = ?
         WHERE job.id = ?
           AND job.attempt_count = ?
           AND job.direction = 'upload'
           AND job.phase IN ('queued', 'retry_wait', 'failed')
           AND NOT {valid_upload_sql}"
    );
    for job in obsolete_uploads {
        if job.promoted_by_attempt != 0 && !job.object_key.is_empty() {
            enqueue_orphan_upload_delete(
                tx,
                &Uuid::new_v4().to_string(),
                &job.attachment_id,
                &job.session_id,
                &job.workspace_id,
                &job.expected_sha256,
                job.expected_size_bytes,
                &job.object_key,
            )
            .await?;
        }
        let updated = sqlx::query(sqlx::AssertSqlSafe(update_upload_sql.as_str()))
            .bind(now)
            .bind(now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .execute(&mut **tx)
            .await?;
        if updated.rows_affected() == 1 {
            clear_upload_job_promoted_by_attempt(tx, &job.id).await?;
        }
        total = total.saturating_add(updated.rows_affected());
    }

    Ok(total)
}

async fn enqueue_reconcile_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    mode: ReconcileMode,
    rows: Vec<ReconcileRow>,
) -> Result<u64> {
    let mut total = 0_u64;
    for row in rows {
        let (direction, object_key) = match plan_reconcile_action(mode, &row) {
            ReconcileTransferAction::None => continue,
            ReconcileTransferAction::EnqueueUpload => (AttachmentTransferDirection::Upload, ""),
            ReconcileTransferAction::EnqueueDownload => (
                AttachmentTransferDirection::Download,
                row.cloud_object_key.as_str(),
            ),
            ReconcileTransferAction::EnqueueDelete => (
                AttachmentTransferDirection::Delete,
                row.cloud_object_key.as_str(),
            ),
        };
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&row.id)
        .bind(&row.session_id)
        .bind(&row.workspace_id)
        .bind(direction.as_str())
        .bind(&row.sha256)
        .bind(row.size_bytes)
        .bind(object_key)
        .execute(&mut **tx)
        .await?;
        total = total.saturating_add(inserted.rows_affected());
    }
    Ok(total)
}

/// Scans `session_attachments` and `attachment_local_state`, retires obsolete queued/retrying/failed
/// transfers, and enqueues missing upload, cloud hydration download, and delete jobs.
pub async fn reconcile_transfer_jobs(pool: &SqlitePool) -> Result<u64> {
    let now = now_iso8601();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let select_sql = format!(
        "SELECT
           attachment.id,
           attachment.session_id,
           attachment.workspace_id,
           attachment.sha256,
           attachment.size_bytes,
           attachment.cloud_object_key,
           attachment.cloud_sync_enabled,
           attachment.deleted_at,
           CASE WHEN {ATTACHMENT_LOCAL_PRESENT_SQL} THEN 1 ELSE 0 END AS local_present,
           CASE WHEN {RETENTION_EVICTED_AUDIO_SQL} THEN 1 ELSE 0 END AS retention_evicted
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE length(attachment.sha256) = 64
           AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
           AND (
             (
               attachment.cloud_object_key <> ''
               AND (
                 attachment.deleted_at IS NOT NULL
                 OR (
                   attachment.cloud_sync_enabled = 0
                   AND NOT {RETENTION_EVICTED_AUDIO_SQL}
                 )
               )
             )
             OR (
               attachment.deleted_at IS NULL
               AND attachment.cloud_sync_enabled = 1
               AND (
                 (
                   attachment.cloud_object_key = ''
                   AND {ATTACHMENT_LOCAL_PRESENT_SQL}
                 )
                 OR (
                   attachment.cloud_object_key <> ''
                   AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
                   AND NOT {RETENTION_EVICTED_AUDIO_SQL}
                 )
               )
             )
           )
         ORDER BY attachment.updated_at, attachment.id"
    );
    let rows = sqlx::query_as::<_, ReconcileRow>(sqlx::AssertSqlSafe(select_sql))
        .fetch_all(&mut *tx)
        .await?;

    let mut total = retire_obsolete_transfer_jobs(&mut tx, &now).await?;
    total = total.saturating_add(enqueue_reconcile_rows(&mut tx, ReconcileMode::Full, rows).await?);
    reconcile_backed_up_session_audio_retention_exemptions(&mut tx).await?;

    tx.commit().await?;
    Ok(total)
}

/// Scans `session_attachments`, retires obsolete transfers (including stale opt-out downloads for
/// retention-evicted audio), and enqueues only pending remote delete jobs for tombstoned backups
/// or locally-present opt-outs, plus preservation downloads needed before deleting an opted-out
/// attachment whose local copy is absent (and not retention-evicted), without queueing uploads or
/// ordinary hydrations.
pub async fn reconcile_delete_transfer_jobs(pool: &SqlitePool) -> Result<u64> {
    let now = now_iso8601();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let select_sql = format!(
        "SELECT
           attachment.id,
           attachment.session_id,
           attachment.workspace_id,
           attachment.sha256,
           attachment.size_bytes,
           attachment.cloud_object_key,
           attachment.cloud_sync_enabled,
           attachment.deleted_at,
           CASE WHEN {ATTACHMENT_LOCAL_PRESENT_SQL} THEN 1 ELSE 0 END AS local_present,
           CASE WHEN {RETENTION_EVICTED_AUDIO_SQL} THEN 1 ELSE 0 END AS retention_evicted
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE length(attachment.sha256) = 64
           AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
           AND attachment.cloud_object_key <> ''
           AND (
             attachment.deleted_at IS NOT NULL
             OR (
               attachment.cloud_sync_enabled = 0
               AND NOT {RETENTION_EVICTED_AUDIO_SQL}
             )
           )
         ORDER BY attachment.updated_at, attachment.id"
    );
    let rows = sqlx::query_as::<_, ReconcileRow>(sqlx::AssertSqlSafe(select_sql))
        .fetch_all(&mut *tx)
        .await?;

    let mut total = retire_obsolete_transfer_jobs(&mut tx, &now).await?;
    total = total
        .saturating_add(enqueue_reconcile_rows(&mut tx, ReconcileMode::DeleteOnly, rows).await?);

    tx.commit().await?;
    Ok(total)
}

/// Returns whether at least one remote delete job or opt-out preservation download is currently
/// due to run in `DeleteOnly` cleanup mode.
pub async fn has_due_delete_transfer_job(pool: &SqlitePool) -> Result<bool> {
    let now = now_iso8601();
    let filter_sql = delete_only_job_filter_sql();
    let sql = format!(
        "SELECT EXISTS(
           SELECT 1
           FROM attachment_transfer_jobs
           WHERE {filter_sql}
             AND phase IN ('queued', 'retry_wait')
             AND next_attempt_at <= ?
         )"
    );
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

/// Returns distinct local `workspace_id` values for all due `DeleteOnly` jobs (remote deletes and
/// opt-out preservation downloads).
pub async fn list_due_delete_transfer_workspace_ids(pool: &SqlitePool) -> Result<Vec<String>> {
    let now = now_iso8601();
    let filter_sql = delete_only_job_filter_sql();
    let sql = format!(
        "SELECT DISTINCT workspace_id
         FROM attachment_transfer_jobs
         WHERE {filter_sql}
           AND phase IN ('queued', 'retry_wait')
           AND next_attempt_at <= ?
         ORDER BY workspace_id"
    );
    let workspace_ids = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .fetch_all(pool)
        .await?;
    Ok(workspace_ids)
}

/// Enqueues a cloud hydration download job for a specific session attachment that has a
/// cloud object key and is not yet present locally, requeuing a matching failed download
/// if one already occupies the live-version slot.
pub async fn enqueue_attachment_hydration(
    pool: &SqlitePool,
    session_id: &str,
    attachment_id: &str,
) -> Result<bool> {
    validate_opaque_id(session_id)?;
    validate_opaque_id(attachment_id)?;
    let now = now_iso8601();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let insert_sql = format!(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key
         )
         SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
                'download', attachment.sha256, attachment.size_bytes, attachment.cloud_object_key
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE attachment.id = ?
           AND attachment.session_id = ?
           AND attachment.cloud_object_key <> ''
           AND attachment.deleted_at IS NULL
           AND length(attachment.sha256) = 64
           AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
           AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
           AND NOT (
             attachment.cloud_sync_enabled = 0
             AND {RETENTION_EVICTED_AUDIO_SQL}
           )"
    );
    let inserted = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(Uuid::new_v4().to_string())
        .bind(attachment_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    let requeued = if inserted == 0 {
        let requeue_sql = format!(
            "UPDATE attachment_transfer_jobs
             SET phase = 'queued',
                 attempt_count = attempt_count + 1,
                 cache_id = '',
                 remote_object_id = '',
                 next_attempt_at = ?,
                 last_error = '',
                 updated_at = ?
             WHERE attachment_id = ?
               AND session_id = ?
               AND direction = 'download'
               AND phase = 'failed'
               AND EXISTS (
                 SELECT 1
                 FROM session_attachments AS attachment
                 LEFT JOIN attachment_local_state AS local
                   ON local.attachment_id = attachment.id
                 WHERE attachment.id = attachment_transfer_jobs.attachment_id
                   AND attachment.session_id = attachment_transfer_jobs.session_id
                   AND attachment.workspace_id = attachment_transfer_jobs.workspace_id
                   AND attachment.sha256 = attachment_transfer_jobs.expected_sha256
                   AND attachment.size_bytes = attachment_transfer_jobs.expected_size_bytes
                   AND attachment.cloud_object_key = attachment_transfer_jobs.object_key
                   AND attachment.cloud_object_key <> ''
                   AND attachment.deleted_at IS NULL
                   AND length(attachment.sha256) = 64
                   AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
                   AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
                   AND NOT (
                     attachment.cloud_sync_enabled = 0
                     AND {RETENTION_EVICTED_AUDIO_SQL}
                   )
               )"
        );
        sqlx::query(sqlx::AssertSqlSafe(requeue_sql))
            .bind(&now)
            .bind(&now)
            .bind(attachment_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
    } else {
        0
    };
    tx.commit().await?;
    Ok(inserted == 1 || requeued == 1)
}

pub async fn reset_process_local_attempts(pool: &SqlitePool) -> Result<u64> {
    let now = now_iso8601();
    let sql = format!(
        "UPDATE attachment_transfer_jobs
         SET
           phase = 'retry_wait',
           attempt_count = attempt_count + 1,
           cache_id = CASE WHEN direction = 'delete' THEN cache_id ELSE '' END,
           next_attempt_at = ?,
           last_error = 'The previous process-local transfer was interrupted.',
           updated_at = ?
         WHERE phase IN ({ACTIVE_PHASES_SQL})"
    );
    let updated = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await?;
    Ok(updated.rows_affected())
}

pub async fn recover_interrupted_transfers(
    pool: &SqlitePool,
    active_attempts: &[(String, i64)],
    stale_before: &str,
) -> Result<u64> {
    let now = now_iso8601();
    let fence = if active_attempts.is_empty() {
        String::new()
    } else {
        let clauses = vec!["(id = ? AND attempt_count = ?)"; active_attempts.len()].join(" OR ");
        format!("AND NOT ({clauses})")
    };
    let sql = format!(
        "UPDATE attachment_transfer_jobs
         SET
           phase = 'retry_wait',
           attempt_count = attempt_count + 1,
           next_attempt_at = ?,
           last_error = 'The previous transfer was interrupted.',
           updated_at = ?
         WHERE phase IN ({ACTIVE_PHASES_SQL})
           AND updated_at < ?
           {fence}"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(&now)
        .bind(stale_before);
    for (id, attempt_count) in active_attempts {
        query = query.bind(id).bind(attempt_count);
    }
    let updated = query.execute(pool).await?;
    Ok(updated.rows_affected())
}

pub async fn claim_next_transfer_job(pool: &SqlitePool) -> Result<Option<AttachmentTransferJob>> {
    claim_next_transfer_job_inner(pool, false).await
}

pub async fn claim_next_delete_transfer_job(
    pool: &SqlitePool,
) -> Result<Option<AttachmentTransferJob>> {
    claim_next_transfer_job_inner(pool, true).await
}

async fn claim_next_transfer_job_inner(
    pool: &SqlitePool,
    delete_only: bool,
) -> Result<Option<AttachmentTransferJob>> {
    let now = now_iso8601();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let candidate = if delete_only {
        let filter_sql = delete_only_job_filter_sql();
        let sql = format!(
            "SELECT id, attempt_count
             FROM attachment_transfer_jobs
             WHERE {filter_sql}
               AND phase IN ('queued', 'retry_wait')
               AND next_attempt_at <= ?
             ORDER BY next_attempt_at, created_at, id
             LIMIT 1"
        );
        sqlx::query_as::<_, (String, i64)>(sqlx::AssertSqlSafe(sql))
            .bind(&now)
            .fetch_optional(&mut *tx)
            .await?
    } else {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT id, attempt_count
             FROM attachment_transfer_jobs
             WHERE phase IN ('queued', 'retry_wait')
               AND next_attempt_at <= ?
             ORDER BY next_attempt_at, created_at, id
             LIMIT 1",
        )
        .bind(&now)
        .fetch_optional(&mut *tx)
        .await?
    };
    let Some((id, attempt_count)) = candidate else {
        tx.commit().await?;
        return Ok(None);
    };
    let next_attempt_count = attempt_count + 1;
    let claimed = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET
           phase = 'preparing',
           attempt_count = ?,
           last_attempt_at = ?,
           last_error = '',
           updated_at = ?
         WHERE id = ?
           AND attempt_count = ?
           AND phase IN ('queued', 'retry_wait')
           AND next_attempt_at <= ?",
    )
    .bind(next_attempt_count)
    .bind(&now)
    .bind(&now)
    .bind(&id)
    .bind(attempt_count)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        tx.commit().await?;
        return Ok(None);
    }

    let select_job_sql = format!(
        "SELECT
           job.id,
           job.attachment_id,
           job.session_id,
           job.workspace_id,
           job.direction,
           job.expected_sha256,
           job.expected_size_bytes,
           job.ciphertext_sha256,
           job.ciphertext_size_bytes,
           job.remote_object_id,
           job.object_key,
           job.cache_id,
           job.phase,
           job.attempt_count,
           attachment.cloud_sync_enabled,
           attachment.cloud_object_key AS current_object_key,
           CASE WHEN attachment.deleted_at IS NOT NULL THEN 1 ELSE 0 END AS attachment_deleted,
           CASE WHEN {ATTACHMENT_LOCAL_PRESENT_SQL} THEN 1 ELSE 0 END AS local_present,
           CASE WHEN {RETENTION_EVICTED_AUDIO_SQL} THEN 1 ELSE 0 END AS retention_evicted,
           CASE
             WHEN attachment.sha256 = job.expected_sha256
              AND attachment.size_bytes = job.expected_size_bytes THEN 1
             ELSE 0
           END AS attachment_version_matches
         FROM attachment_transfer_jobs AS job
         LEFT JOIN session_attachments AS attachment
           ON attachment.id = job.attachment_id
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = job.attachment_id
         WHERE job.id = ?
           AND job.attempt_count = ?
           AND job.phase = 'preparing'
         LIMIT 1"
    );
    let row = sqlx::query_as::<_, JobRow>(sqlx::AssertSqlSafe(select_job_sql))
        .bind(&id)
        .bind(next_attempt_count)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;

    row.map(parse_job_row).transpose()
}

fn parse_job_row(row: JobRow) -> Result<AttachmentTransferJob> {
    let direction =
        AttachmentTransferDirection::parse(&row.direction).ok_or(Error::InvalidTransferState)?;
    let phase = AttachmentTransferPhase::parse(&row.phase).ok_or(Error::InvalidTransferState)?;
    Ok(AttachmentTransferJob {
        id: row.id,
        attachment_id: row.attachment_id,
        session_id: row.session_id,
        workspace_id: row.workspace_id,
        direction,
        expected_sha256: row.expected_sha256,
        expected_size_bytes: u64::try_from(row.expected_size_bytes)
            .map_err(|_| Error::InvalidMetadata)?,
        ciphertext_sha256: row.ciphertext_sha256,
        ciphertext_size_bytes: u64::try_from(row.ciphertext_size_bytes)
            .map_err(|_| Error::InvalidMetadata)?,
        remote_object_id: row.remote_object_id,
        object_key: row.object_key,
        cache_id: row.cache_id,
        phase,
        attempt_count: row.attempt_count,
        cloud_sync_enabled: row.cloud_sync_enabled == Some(1),
        current_object_key: row.current_object_key.unwrap_or_default(),
        attachment_deleted: row.attachment_deleted == Some(1),
        local_present: row.local_present != 0,
        retention_evicted: row.retention_evicted != 0,
        attachment_version_matches: row.attachment_version_matches == Some(1),
    })
}

fn upload_attachment_eligible_sql() -> String {
    format!(
        "EXISTS (
           SELECT 1
           FROM session_attachments AS attachment
           JOIN attachment_local_state AS local
             ON local.attachment_id = attachment.id
           WHERE attachment.id = attachment_transfer_jobs.attachment_id
             AND attachment.session_id = attachment_transfer_jobs.session_id
             AND attachment.workspace_id = attachment_transfer_jobs.workspace_id
             AND attachment.sha256 = attachment_transfer_jobs.expected_sha256
             AND attachment.size_bytes = attachment_transfer_jobs.expected_size_bytes
             AND attachment.cloud_sync_enabled = 1
             AND attachment.deleted_at IS NULL
             AND {ATTACHMENT_LOCAL_PRESENT_SQL}
             AND NOT {RETENTION_EVICTED_AUDIO_SQL}
         )"
    )
}

pub async fn set_upload_reservation(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    object_id: &str,
    object_key: &str,
    reservation_state: UploadReservationState,
) -> Result<UploadStepOutcome> {
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let eligible_sql = upload_attachment_eligible_sql();
    let already_promoted_by_attempt =
        has_upload_job_promoted_by_attempt(&mut tx, &job.id, object_key).await?;
    // Never store an observed-existing `current` object key on the upload job row unless this
    // job already durably recorded promotion ownership of that exact key in an interrupted
    // attempt; otherwise another device sharing `(owner, version_ref)` may have promoted it.
    let (stored_object_id, stored_object_key) = match reservation_state {
        UploadReservationState::Unpromoted => (object_id, object_key),
        UploadReservationState::Current if already_promoted_by_attempt => (object_id, object_key),
        UploadReservationState::Current => ("", ""),
    };
    let sql = format!(
        "UPDATE attachment_transfer_jobs
         SET remote_object_id = ?, object_key = ?, phase = 'preparing', updated_at = ?
         WHERE id = ? AND attempt_count = ? AND direction = 'upload'
           AND phase <> 'completed' AND {eligible_sql}"
    );
    let updated = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(stored_object_id)
        .bind(stored_object_key)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(UploadStepOutcome::Proceed);
    }

    let job_state: Option<(String, i64)> = sqlx::query_as(
        "SELECT phase, attempt_count
         FROM attachment_transfer_jobs
         WHERE id = ? AND direction = 'upload'
         LIMIT 1",
    )
    .bind(&job.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((phase, current_attempt)) = job_state else {
        return Err(Error::InvalidTransferState);
    };
    let is_active_attempt = current_attempt == job.attempt_count
        && matches!(
            phase.as_str(),
            "preparing" | "ready" | "transferring" | "finalizing"
        );
    let was_fenced = phase == "completed" && current_attempt > job.attempt_count;
    if !is_active_attempt && !was_fenced {
        return Err(Error::InvalidTransferState);
    }

    // Opt-out, tombstone, or retention absence happened while `client.reserve` was in flight.
    // Only enqueue orphan cleanup when this upload job already durably proved promotion ownership
    // of `object_key` on an earlier interrupted attempt. Unpromoted reservations rely on server
    // GC, and observed `current` objects without durable promotion proof may belong to another
    // device sharing `(owner, version_ref)`.
    let outcome = if already_promoted_by_attempt && !object_key.is_empty() {
        enqueue_orphan_upload_delete(
            &mut tx,
            &Uuid::new_v4().to_string(),
            &job.attachment_id,
            &job.session_id,
            &job.workspace_id,
            &job.expected_sha256,
            expected_size,
            object_key,
        )
        .await?;
        UploadStepOutcome::AbortedForCleanup
    } else {
        match reservation_state {
            UploadReservationState::Current => UploadStepOutcome::AbortedObservedExisting,
            UploadReservationState::Unpromoted => UploadStepOutcome::AbortedUnpromoted,
        }
    };
    if is_active_attempt {
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
             WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
        )
        .bind(&now)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .execute(&mut *tx)
        .await?;
    }
    clear_upload_job_promoted_by_attempt(&mut tx, &job.id).await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Durably records that this upload attempt's own `promote` call promoted `object_key`
/// (`was_promoted == true`). If the attachment became ineligible or the attempt was fenced while
/// `promote` was in flight, atomically enqueues orphan deletion for `object_key` and completes
/// the upload job.
pub async fn mark_upload_promoted_by_attempt(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    object_key: &str,
) -> Result<UploadStepOutcome> {
    if object_key.is_empty() {
        return Err(Error::InvalidMetadata);
    }
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let job_state: Option<(String, i64, String)> = sqlx::query_as(
        "SELECT phase, attempt_count, object_key
         FROM attachment_transfer_jobs
         WHERE id = ? AND direction = 'upload'
         LIMIT 1",
    )
    .bind(&job.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((current_phase, current_attempt, reserved_object_key)) = job_state else {
        return Err(Error::InvalidTransferState);
    };
    let is_active_attempt = current_attempt == job.attempt_count
        && matches!(
            current_phase.as_str(),
            "preparing" | "ready" | "transferring" | "finalizing"
        );
    let was_fenced = current_phase == "completed" && current_attempt > job.attempt_count;
    if !is_active_attempt && !was_fenced {
        return Err(Error::InvalidTransferState);
    }
    if !reserved_object_key.is_empty() && reserved_object_key != object_key {
        return Err(Error::InvalidTransferState);
    }

    if is_active_attempt {
        let eligible_sql = upload_attachment_eligible_sql();
        let sql = format!(
            "UPDATE attachment_transfer_jobs
             SET object_key = ?, phase = 'finalizing', updated_at = ?
             WHERE id = ? AND attempt_count = ? AND direction = 'upload'
               AND phase <> 'completed'
               AND (object_key = '' OR object_key = ?)
               AND {eligible_sql}"
        );
        let updated = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(object_key)
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .bind(object_key)
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() == 1 {
            set_upload_job_promoted_by_attempt(&mut tx, &job.id, &job.session_id, object_key)
                .await?;
            tx.commit().await?;
            return Ok(UploadStepOutcome::Proceed);
        }
    }

    enqueue_orphan_upload_delete(
        &mut tx,
        &Uuid::new_v4().to_string(),
        &job.attachment_id,
        &job.session_id,
        &job.workspace_id,
        &job.expected_sha256,
        expected_size,
        object_key,
    )
    .await?;
    if is_active_attempt {
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
             WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
        )
        .bind(&now)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .execute(&mut *tx)
        .await?;
    }
    clear_upload_job_promoted_by_attempt(&mut tx, &job.id).await?;
    tx.commit().await?;
    Ok(UploadStepOutcome::AbortedForCleanup)
}

pub async fn set_download_grant(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    object_id: &str,
    ciphertext_sha256: &str,
    ciphertext_size_bytes: u64,
) -> Result<()> {
    let now = now_iso8601();
    let updated = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET remote_object_id = ?, ciphertext_sha256 = ?, ciphertext_size_bytes = ?,
             phase = 'transferring', updated_at = ?
         WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
    )
    .bind(object_id)
    .bind(ciphertext_sha256)
    .bind(i64::try_from(ciphertext_size_bytes).map_err(|_| Error::InvalidMetadata)?)
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }
    Ok(())
}

pub async fn mark_transfer_phase(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    phase: AttachmentTransferPhase,
) -> Result<UploadStepOutcome> {
    let now = now_iso8601();
    if job.direction == AttachmentTransferDirection::Upload {
        let expected_size =
            i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let eligible_sql = upload_attachment_eligible_sql();
        let sql = format!(
            "UPDATE attachment_transfer_jobs
             SET phase = ?, updated_at = ?
             WHERE id = ? AND attempt_count = ? AND direction = 'upload'
               AND phase <> 'completed' AND {eligible_sql}"
        );
        let updated = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(phase.as_str())
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() == 1 {
            tx.commit().await?;
            return Ok(UploadStepOutcome::Proceed);
        }

        let job_state: Option<(String, i64, String)> = sqlx::query_as(
            "SELECT phase, attempt_count, object_key
             FROM attachment_transfer_jobs
             WHERE id = ? AND direction = 'upload'
             LIMIT 1",
        )
        .bind(&job.id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current_phase, current_attempt, current_object_key)) = job_state else {
            return Err(Error::InvalidTransferState);
        };
        let is_active_attempt = current_attempt == job.attempt_count
            && matches!(
                current_phase.as_str(),
                "preparing" | "ready" | "transferring" | "finalizing"
            );
        let was_fenced = current_phase == "completed" && current_attempt > job.attempt_count;
        if !is_active_attempt && !was_fenced {
            return Err(Error::InvalidTransferState);
        }

        let cleanup_key = if !current_object_key.is_empty() {
            current_object_key.as_str()
        } else {
            job.object_key.as_str()
        };
        let durably_promoted =
            has_upload_job_promoted_by_attempt(&mut tx, &job.id, cleanup_key).await?;
        let outcome = if durably_promoted && !cleanup_key.is_empty() {
            enqueue_orphan_upload_delete(
                &mut tx,
                &Uuid::new_v4().to_string(),
                &job.attachment_id,
                &job.session_id,
                &job.workspace_id,
                &job.expected_sha256,
                expected_size,
                cleanup_key,
            )
            .await?;
            UploadStepOutcome::AbortedForCleanup
        } else {
            UploadStepOutcome::AbortedUnpromoted
        };
        if is_active_attempt {
            sqlx::query(
                "UPDATE attachment_transfer_jobs
                 SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
                 WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
            )
            .bind(&now)
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .execute(&mut *tx)
            .await?;
        }
        clear_upload_job_promoted_by_attempt(&mut tx, &job.id).await?;
        tx.commit().await?;
        return Ok(outcome);
    }

    let updated = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = ?, updated_at = ?
         WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
    )
    .bind(phase.as_str())
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }
    Ok(UploadStepOutcome::Proceed)
}

pub async fn retry_transfer_job(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    message: &str,
    next_attempt_at: &str,
) -> Result<()> {
    let now = now_iso8601();
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'retry_wait', next_attempt_at = ?, last_error = ?, updated_at = ?
         WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
    )
    .bind(next_attempt_at)
    .bind(bounded_error(message))
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn fail_transfer_job(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    message: &str,
) -> Result<()> {
    let now = now_iso8601();
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'failed', last_error = ?, updated_at = ?
         WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
    )
    .bind(bounded_error(message))
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn complete_upload(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
    object_key: &str,
    ownership: UploadCommitOwnership,
) -> Result<UploadCommitOutcome> {
    if object_key.is_empty() {
        return Err(Error::InvalidMetadata);
    }
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let job_state: Option<(String, i64, String)> = sqlx::query_as(
        "SELECT phase, attempt_count, object_key
         FROM attachment_transfer_jobs
         WHERE id = ? AND direction = 'upload'
         LIMIT 1",
    )
    .bind(&job.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((phase, current_attempt, reserved_object_key)) = job_state else {
        return Err(Error::InvalidTransferState);
    };

    let is_active_attempt = current_attempt == job.attempt_count
        && matches!(
            phase.as_str(),
            "preparing" | "ready" | "transferring" | "finalizing"
        );
    // An in-flight upload may have been fenced by opt-out or retention/unlink absence after
    // promoting its own `object_key` on the server; still schedule remote cleanup for this
    // attempt's own promoted object so it is never orphaned, without targeting another device's
    // observed current backup.
    let was_fenced = phase == "completed" && current_attempt > job.attempt_count;
    if !is_active_attempt && !was_fenced {
        return Err(Error::InvalidTransferState);
    }

    let mut committed = false;
    if is_active_attempt {
        let update_sql = format!(
            "UPDATE session_attachments
             SET storage_kind = 'private_cloud', cloud_object_key = ?, updated_at = ?
             WHERE id = ?
               AND session_id = ?
               AND workspace_id = ?
               AND sha256 = ?
               AND size_bytes = ?
               AND cloud_sync_enabled = 1
               AND deleted_at IS NULL
               AND EXISTS (
                 SELECT 1
                 FROM attachment_local_state AS local
                 WHERE local.attachment_id = session_attachments.id
                   AND {ATTACHMENT_LOCAL_PRESENT_SQL}
               )
               AND NOT EXISTS (
                 SELECT 1
                 FROM session_attachments AS attachment
                 LEFT JOIN attachment_local_state AS local
                   ON local.attachment_id = attachment.id
                 WHERE attachment.id = session_attachments.id
                   AND {RETENTION_EVICTED_AUDIO_SQL}
               )
               AND EXISTS (
                 SELECT 1 FROM attachment_transfer_jobs AS job
                 WHERE job.id = ? AND job.attempt_count = ?
                   AND job.direction = 'upload' AND job.phase IN ({ACTIVE_PHASES_SQL})
               )"
        );
        let updated = sqlx::query(sqlx::AssertSqlSafe(update_sql))
            .bind(object_key)
            .bind(&now)
            .bind(&job.attachment_id)
            .bind(&job.session_id)
            .bind(&job.workspace_id)
            .bind(&job.expected_sha256)
            .bind(expected_size)
            .bind(&job.id)
            .bind(job.attempt_count)
            .execute(&mut *tx)
            .await?;
        committed = updated.rows_affected() == 1;
        if committed {
            anlg_db_app::clear_session_audio_retention_exempt_if_backed_up(
                &mut tx,
                &job.attachment_id,
                &job.session_id,
                &job.expected_sha256,
            )
            .await?;
        }
    }

    let durably_promoted = has_upload_job_promoted_by_attempt(&mut tx, &job.id, object_key).await?;

    let mut orphan_delete_enqueued = false;
    if !committed {
        let targets_own_object = (ownership == UploadCommitOwnership::CreatedByAttempt
            || durably_promoted)
            && (reserved_object_key.is_empty() || reserved_object_key == object_key);
        if targets_own_object {
            enqueue_orphan_upload_delete(
                &mut tx,
                &Uuid::new_v4().to_string(),
                &job.attachment_id,
                &job.session_id,
                &job.workspace_id,
                &job.expected_sha256,
                expected_size,
                object_key,
            )
            .await?;
            orphan_delete_enqueued = true;
        }
    }

    if is_active_attempt {
        let completed = sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
             WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
        )
        .bind(&now)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .execute(&mut *tx)
        .await?;
        if completed.rows_affected() != 1 {
            return Err(Error::InvalidTransferState);
        }
    }
    clear_upload_job_promoted_by_attempt(&mut tx, &job.id).await?;

    tx.commit().await?;
    Ok(if committed {
        UploadCommitOutcome::Committed
    } else if orphan_delete_enqueued {
        UploadCommitOutcome::OrphanDeleteEnqueued
    } else {
        UploadCommitOutcome::AbortedWithoutOrphanDelete
    })
}

pub async fn complete_without_transfer(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
) -> Result<()> {
    let now = now_iso8601();
    if job.direction == AttachmentTransferDirection::Upload {
        let expected_size =
            i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let select_promoted_sql = format!(
            "SELECT job.object_key
             FROM attachment_transfer_jobs AS job
             WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'upload'
               AND job.phase <> 'completed'
               AND job.object_key <> ''
               AND {UPLOAD_JOB_PROMOTED_BY_ATTEMPT_SQL}
             LIMIT 1"
        );
        let promoted_object_key: Option<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(select_promoted_sql))
                .bind(&job.id)
                .bind(job.attempt_count)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(object_key) = promoted_object_key.as_deref()
            && !object_key.is_empty()
        {
            enqueue_orphan_upload_delete(
                &mut tx,
                &Uuid::new_v4().to_string(),
                &job.attachment_id,
                &job.session_id,
                &job.workspace_id,
                &job.expected_sha256,
                expected_size,
                object_key,
            )
            .await?;
        }
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
             WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
        )
        .bind(&now)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .execute(&mut *tx)
        .await?;
        clear_upload_job_promoted_by_attempt(&mut tx, &job.id).await?;
        tx.commit().await?;
        return Ok(());
    }
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
         WHERE id = ? AND attempt_count = ? AND phase <> 'completed'",
    )
    .bind(&now)
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .execute(pool)
    .await?;
    Ok(())
}

fn delete_intent_sql() -> String {
    format!(
        "(
          NOT EXISTS (
            SELECT 1 FROM session_attachments AS attachment
            WHERE attachment.id = ? AND attachment.session_id = ? AND attachment.workspace_id = ?
          )
          OR EXISTS (
            SELECT 1 FROM session_attachments AS attachment
            LEFT JOIN attachment_local_state AS local
              ON local.attachment_id = attachment.id
            WHERE attachment.id = ? AND attachment.session_id = ? AND attachment.workspace_id = ?
              AND (
                attachment.deleted_at IS NOT NULL
                OR (
                  attachment.cloud_object_key = ?
                  AND attachment.cloud_sync_enabled = 0
                  AND {ATTACHMENT_LOCAL_PRESENT_SQL}
                  AND NOT {RETENTION_EVICTED_AUDIO_SQL}
                )
                OR (
                  attachment.cloud_object_key <> ?
                  AND (
                    attachment.cloud_sync_enabled = 0
                    OR attachment.cloud_object_key <> ''
                    OR attachment.sha256 <> ?
                    OR attachment.size_bytes <> ?
                    OR NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
                    OR {RETENTION_EVICTED_AUDIO_SQL}
                  )
                )
              )
          )
        )"
    )
}

fn bind_delete_intent<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    job: &'q AttachmentTransferJob,
    expected_size: i64,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    query
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .bind(&job.workspace_id)
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .bind(&job.workspace_id)
        .bind(&job.object_key)
        .bind(&job.object_key)
        .bind(&job.expected_sha256)
        .bind(expected_size)
}

pub async fn prepare_delete_transfer(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
) -> Result<bool> {
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let intent_sql = delete_intent_sql();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let prepare_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'finalizing', updated_at = ?
         WHERE id = ? AND attempt_count = ? AND direction = 'delete'
           AND phase IN ({ACTIVE_PHASES_SQL}) AND {intent_sql}"
    );
    let prepared = bind_delete_intent(
        sqlx::query(sqlx::AssertSqlSafe(prepare_sql))
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count),
        job,
        expected_size,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let supersede_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'finalizing', updated_at = ?
         WHERE id = ? AND attempt_count = ? AND direction = 'delete'
           AND phase IN ({ACTIVE_PHASES_SQL}) AND NOT {intent_sql}"
    );
    let superseded = bind_delete_intent(
        sqlx::query(sqlx::AssertSqlSafe(supersede_sql))
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count),
        job,
        expected_size,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    tx.commit().await?;
    match (prepared, superseded) {
        (1, 0) => Ok(true),
        (0, 1) => Ok(false),
        _ => Err(Error::InvalidTransferState),
    }
}

pub async fn complete_cancelled_delete_transfer(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
) -> Result<()> {
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let replacement_id = Uuid::new_v4().to_string();
    let intent_sql = delete_intent_sql();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let completed_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed', cache_id = '', ciphertext_sha256 = '',
             ciphertext_size_bytes = 0, completed_at = ?, updated_at = ?, last_error = ''
         WHERE id = ? AND attempt_count = ? AND direction = 'delete' AND phase = 'finalizing'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ? AND object_key = ?
           AND NOT {intent_sql}"
    );
    let completed = bind_delete_intent(
        sqlx::query(sqlx::AssertSqlSafe(completed_sql))
            .bind(&now)
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .bind(&job.attachment_id)
            .bind(&job.session_id)
            .bind(&job.workspace_id)
            .bind(&job.expected_sha256)
            .bind(expected_size)
            .bind(&job.object_key),
        job,
        expected_size,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let restarted_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed', cache_id = '', ciphertext_sha256 = '',
             ciphertext_size_bytes = 0, completed_at = ?, updated_at = ?, last_error = ''
         WHERE id = ? AND attempt_count = ? AND direction = 'delete' AND phase = 'finalizing'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ? AND object_key = ?
           AND {intent_sql}"
    );
    let restarted = bind_delete_intent(
        sqlx::query(sqlx::AssertSqlSafe(restarted_sql))
            .bind(&now)
            .bind(&now)
            .bind(&job.id)
            .bind(job.attempt_count)
            .bind(&job.attachment_id)
            .bind(&job.session_id)
            .bind(&job.workspace_id)
            .bind(&job.expected_sha256)
            .bind(expected_size)
            .bind(&job.object_key),
        job,
        expected_size,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let replacement_sql = format!(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key
         )
         SELECT ?, job.attachment_id, job.session_id, job.workspace_id,
                'delete', job.expected_sha256, job.expected_size_bytes, job.object_key
         FROM attachment_transfer_jobs AS job
         WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
           AND job.phase = 'completed' AND job.completed_at = ?
           AND job.attachment_id = ? AND job.session_id = ? AND job.workspace_id = ?
           AND job.expected_sha256 = ? AND job.expected_size_bytes = ? AND job.object_key = ?
           AND {intent_sql}"
    );
    let replacement = bind_delete_intent(
        sqlx::query(sqlx::AssertSqlSafe(replacement_sql))
            .bind(&replacement_id)
            .bind(&job.id)
            .bind(job.attempt_count)
            .bind(&now)
            .bind(&job.attachment_id)
            .bind(&job.session_id)
            .bind(&job.workspace_id)
            .bind(&job.expected_sha256)
            .bind(expected_size)
            .bind(&job.object_key),
        job,
        expected_size,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if !((completed == 1 && restarted == 0 && replacement == 0)
        || (completed == 0 && restarted == 1 && replacement == 1))
    {
        return Err(Error::InvalidTransferState);
    }
    tx.commit().await?;
    Ok(())
}

pub async fn defer_delete_for_preservation(
    pool: &SqlitePool,
    job: &AttachmentTransferJob,
) -> Result<()> {
    let now = now_iso8601();
    let expected_size =
        i64::try_from(job.expected_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    // If audio retention already evicted this local version before a delete guard could be sealed,
    // remote deletion was cancelled; finish the delete job without clearing `absent_sha256` or
    // queueing a preservation download that would restore and destroy both copies.
    let retention_evicted_sql = format!(
        "SELECT EXISTS(
           SELECT 1
           FROM attachment_transfer_jobs AS job
           JOIN session_attachments AS attachment
             ON attachment.id = job.attachment_id
            AND attachment.session_id = job.session_id
            AND attachment.workspace_id = job.workspace_id
            AND attachment.sha256 = job.expected_sha256
            AND attachment.size_bytes = job.expected_size_bytes
            AND attachment.cloud_object_key = job.object_key
            AND attachment.deleted_at IS NULL
           LEFT JOIN attachment_local_state AS local
             ON local.attachment_id = attachment.id
           WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
             AND job.phase = 'finalizing' AND job.attachment_id = ?
             AND job.session_id = ? AND job.workspace_id = ?
             AND job.expected_sha256 = ? AND job.expected_size_bytes = ?
             AND job.object_key = ?
             AND {RETENTION_EVICTED_AUDIO_SQL}
         )"
    );
    let retention_evicted: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(retention_evicted_sql))
        .bind(&job.id)
        .bind(job.attempt_count)
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .bind(&job.workspace_id)
        .bind(&job.expected_sha256)
        .bind(expected_size)
        .bind(&job.object_key)
        .fetch_one(&mut *tx)
        .await?;
    if retention_evicted {
        let completed = sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', cache_id = '', ciphertext_sha256 = '',
                 ciphertext_size_bytes = 0, completed_at = ?, updated_at = ?, last_error = ''
             WHERE id = ? AND attempt_count = ? AND direction = 'delete'
               AND phase = 'finalizing' AND attachment_id = ?
               AND session_id = ? AND workspace_id = ?
               AND expected_sha256 = ? AND expected_size_bytes = ?
               AND object_key = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(&job.id)
        .bind(job.attempt_count)
        .bind(&job.attachment_id)
        .bind(&job.session_id)
        .bind(&job.workspace_id)
        .bind(&job.expected_sha256)
        .bind(expected_size)
        .bind(&job.object_key)
        .execute(&mut *tx)
        .await?;
        if completed.rows_affected() != 1 {
            return Err(Error::InvalidTransferState);
        }
        tx.commit().await?;
        return Ok(());
    }

    sqlx::query(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key
         )
         SELECT ?, job.attachment_id, job.session_id, job.workspace_id,
                'download', job.expected_sha256, job.expected_size_bytes, job.object_key
         FROM attachment_transfer_jobs AS job
         JOIN session_attachments AS attachment
           ON attachment.id = job.attachment_id
          AND attachment.session_id = job.session_id
          AND attachment.workspace_id = job.workspace_id
          AND attachment.sha256 = job.expected_sha256
          AND attachment.size_bytes = job.expected_size_bytes
          AND attachment.cloud_object_key = job.object_key
          AND attachment.deleted_at IS NULL
         WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
           AND job.phase = 'finalizing' AND job.attachment_id = ?
           AND job.session_id = ? AND job.workspace_id = ?
           AND job.expected_sha256 = ? AND job.expected_size_bytes = ?
           AND job.object_key = ?",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&job.id)
    .bind(job.attempt_count)
    .bind(&job.attachment_id)
    .bind(&job.session_id)
    .bind(&job.workspace_id)
    .bind(&job.expected_sha256)
    .bind(expected_size)
    .bind(&job.object_key)
    .execute(&mut *tx)
    .await?;

    // If a matching preservation download previously failed, requeue it inside
    // the same transaction so the attachment is never stranded without a
    // claimable restore path after remote deletion is cancelled.
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'queued',
             attempt_count = attempt_count + 1,
             cache_id = '',
             remote_object_id = '',
             next_attempt_at = ?,
             last_error = '',
             updated_at = ?
         WHERE attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND direction = 'download'
           AND expected_sha256 = ? AND expected_size_bytes = ?
           AND object_key = ?
           AND phase = 'failed'
           AND EXISTS (
             SELECT 1
             FROM attachment_transfer_jobs AS job
             JOIN session_attachments AS attachment
               ON attachment.id = job.attachment_id
              AND attachment.session_id = job.session_id
              AND attachment.workspace_id = job.workspace_id
              AND attachment.sha256 = job.expected_sha256
              AND attachment.size_bytes = job.expected_size_bytes
              AND attachment.cloud_object_key = job.object_key
              AND attachment.deleted_at IS NULL
             WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
               AND job.phase = 'finalizing' AND job.attachment_id = ?
               AND job.session_id = ? AND job.workspace_id = ?
               AND job.expected_sha256 = ? AND job.expected_size_bytes = ?
               AND job.object_key = ?
           )",
    )
    .bind(&now)
    .bind(&now)
    .bind(&job.attachment_id)
    .bind(&job.session_id)
    .bind(&job.workspace_id)
    .bind(&job.expected_sha256)
    .bind(expected_size)
    .bind(&job.object_key)
    .bind(&job.id)
    .bind(job.attempt_count)
    .bind(&job.attachment_id)
    .bind(&job.session_id)
    .bind(&job.workspace_id)
    .bind(&job.expected_sha256)
    .bind(expected_size)
    .bind(&job.object_key)
    .execute(&mut *tx)
    .await?;

    let local_state = sqlx::query(
        "INSERT INTO attachment_local_state (
           attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink, updated_at
         )
         SELECT attachment.id, attachment.session_id, attachment.relative_path, 'absent', '', 0, ?
         FROM attachment_transfer_jobs AS job
         JOIN session_attachments AS attachment
           ON attachment.id = job.attachment_id
          AND attachment.session_id = job.session_id
          AND attachment.workspace_id = job.workspace_id
          AND attachment.sha256 = job.expected_sha256
          AND attachment.size_bytes = job.expected_size_bytes
          AND attachment.cloud_object_key = job.object_key
          AND attachment.deleted_at IS NULL
         WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
           AND job.phase = 'finalizing' AND job.attachment_id = ?
           AND job.session_id = ? AND job.workspace_id = ?
           AND job.expected_sha256 = ? AND job.expected_size_bytes = ?
           AND job.object_key = ?
           AND EXISTS (
             SELECT 1 FROM attachment_transfer_jobs AS preservation
             WHERE preservation.attachment_id = job.attachment_id
               AND preservation.session_id = job.session_id
               AND preservation.workspace_id = job.workspace_id
               AND preservation.direction = 'download'
               AND preservation.expected_sha256 = job.expected_sha256
               AND preservation.expected_size_bytes = job.expected_size_bytes
               AND preservation.object_key = job.object_key
               AND preservation.phase NOT IN ('completed', 'failed')
           )
         ON CONFLICT(attachment_id) DO UPDATE SET
           session_id = excluded.session_id,
           relative_path = excluded.relative_path,
           availability = excluded.availability,
           absent_sha256 = '',
           pending_unlink = 0,
           updated_at = excluded.updated_at",
    )
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .bind(&job.attachment_id)
    .bind(&job.session_id)
    .bind(&job.workspace_id)
    .bind(&job.expected_sha256)
    .bind(expected_size)
    .bind(&job.object_key)
    .execute(&mut *tx)
    .await?;
    if local_state.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }

    let completed = sqlx::query(
        "UPDATE attachment_transfer_jobs AS job
         SET phase = 'completed', cache_id = '', ciphertext_sha256 = '',
             ciphertext_size_bytes = 0, completed_at = ?, updated_at = ?, last_error = ''
         WHERE job.id = ? AND job.attempt_count = ? AND job.direction = 'delete'
           AND job.phase = 'finalizing' AND job.attachment_id = ?
           AND job.session_id = ? AND job.workspace_id = ?
           AND job.expected_sha256 = ? AND job.expected_size_bytes = ?
           AND job.object_key = ?
           AND EXISTS (
             SELECT 1 FROM session_attachments AS attachment
             JOIN attachment_local_state AS local
               ON local.attachment_id = attachment.id
              AND local.session_id = attachment.session_id
              AND local.relative_path = attachment.relative_path
              AND local.availability = 'absent'
             WHERE attachment.id = job.attachment_id
               AND attachment.session_id = job.session_id
               AND attachment.workspace_id = job.workspace_id
               AND attachment.sha256 = job.expected_sha256
               AND attachment.size_bytes = job.expected_size_bytes
               AND attachment.cloud_object_key = job.object_key
               AND attachment.deleted_at IS NULL
           )
           AND EXISTS (
             SELECT 1 FROM attachment_transfer_jobs AS preservation
             WHERE preservation.attachment_id = job.attachment_id
               AND preservation.session_id = job.session_id
               AND preservation.workspace_id = job.workspace_id
               AND preservation.direction = 'download'
               AND preservation.expected_sha256 = job.expected_sha256
               AND preservation.expected_size_bytes = job.expected_size_bytes
               AND preservation.object_key = job.object_key
               AND preservation.phase NOT IN ('completed', 'failed')
           )",
    )
    .bind(&now)
    .bind(&now)
    .bind(&job.id)
    .bind(job.attempt_count)
    .bind(&job.attachment_id)
    .bind(&job.session_id)
    .bind(&job.workspace_id)
    .bind(&job.expected_sha256)
    .bind(expected_size)
    .bind(&job.object_key)
    .execute(&mut *tx)
    .await?;
    if completed.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }
    tx.commit().await?;
    Ok(())
}

pub async fn describe_upload<K>(
    pool: &SqlitePool,
    workspace_key: K,
    job_id: &str,
    attempt_count: i64,
) -> Result<UploadDescriptor>
where
    K: Fn(&str) -> Result<WorkspaceKey>,
{
    let record = load_transfer_attachment(pool, job_id, attempt_count, "upload", true).await?;
    validate_upload_transfer_row(&record)?;
    let plaintext = plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
    let remote_workspace_id =
        anlg_db_app::local_library_remote_workspace(pool, &record.workspace_id).await?;
    let key = workspace_key(&remote_workspace_id)?;
    let (attachment_ref, version_ref) = attachment_backup_refs(
        &key,
        &remote_workspace_id,
        &record.attachment_id,
        &plaintext,
    )?;

    Ok(UploadDescriptor {
        attachment_ref,
        version_ref,
        ciphertext_size_bytes: key.attachment_blob_ciphertext_size(
            &remote_workspace_id,
            &record.attachment_id,
            plaintext.size_bytes,
        )?,
        format_version: FORMAT_VERSION,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare_upload<F, K>(
    pool: &SqlitePool,
    paths: &TransferPaths,
    resolve_source: F,
    workspace_key: K,
    job_id: &str,
    attempt_count: i64,
    object_id: &str,
    object_key: &str,
) -> Result<PreparedUpload>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
{
    validate_object_identity(object_id, object_key)?;
    let record = load_transfer_attachment(pool, job_id, attempt_count, "upload", true).await?;
    validate_upload_transfer_row(&record)?;
    let expected = plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
    let remote_workspace_id =
        anlg_db_app::local_library_remote_workspace(pool, &record.workspace_id).await?;
    let key = workspace_key(&remote_workspace_id)?;
    let expected_ciphertext_size = key.attachment_blob_ciphertext_size(
        &remote_workspace_id,
        &record.attachment_id,
        expected.size_bytes,
    )?;
    let cache_root = paths.private_cache_root();
    tokio::fs::create_dir_all(&cache_root).await?;

    if record.remote_object_id == object_id
        && record.object_key == object_key
        && matches!(
            record.phase.as_str(),
            "ready" | "transferring" | "finalizing"
        )
        && valid_cache_id(&record.cache_id)
        && valid_sha256(&record.ciphertext_sha256)
        && u64::try_from(record.ciphertext_size_bytes).ok() == Some(expected_ciphertext_size)
    {
        let existing_path = private_cache_path(&cache_root, &record.cache_id)?;
        if file_matches_async(
            existing_path,
            expected_ciphertext_size,
            record.ciphertext_sha256.clone(),
        )
        .await?
        {
            return Ok(PreparedUpload {
                cache_id: record.cache_id,
                ciphertext_sha256: record.ciphertext_sha256,
                ciphertext_size_bytes: expected_ciphertext_size,
            });
        }
    }

    let source_path = resolve_source(&record.local_attachment())?;
    if !source_path.is_file() {
        return Err(Error::LocalAttachmentUnavailable);
    }
    ensure_file_size(&source_path, expected.size_bytes)?;
    let cache_id = Uuid::new_v4().to_string();
    let cache_path = private_cache_path(&cache_root, &cache_id)?;
    let context = AttachmentBlobContext::new(
        remote_workspace_id.clone(),
        record.attachment_id.clone(),
        object_id.to_string(),
    )?;
    let (metadata, cache_guard) =
        seal_attachment_to_cache(key, context, source_path, cache_path, expected).await?;

    let ciphertext_sha256 = metadata.ciphertext.sha256_hex();
    let updated = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET remote_object_id = ?, object_key = ?, cache_id = ?,
             ciphertext_sha256 = ?, ciphertext_size_bytes = ?, phase = 'ready',
             last_error = '', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND direction = 'upload' AND phase <> 'completed'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ?
           AND remote_object_id = ? AND object_key = ?
           AND cache_id = ? AND phase = ? AND attempt_count = ?",
    )
    .bind(object_id)
    .bind(object_key)
    .bind(&cache_id)
    .bind(&ciphertext_sha256)
    .bind(i64::try_from(metadata.ciphertext.size_bytes).map_err(|_| Error::InvalidMetadata)?)
    .bind(job_id)
    .bind(&record.attachment_id)
    .bind(&record.session_id)
    .bind(&record.workspace_id)
    .bind(&record.expected_sha256)
    .bind(record.expected_size_bytes)
    .bind(&record.remote_object_id)
    .bind(&record.object_key)
    .bind(&record.cache_id)
    .bind(&record.phase)
    .bind(attempt_count)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }

    cache_guard.disarm();

    if record.cache_id != cache_id && valid_cache_id(&record.cache_id) {
        let old_path = private_cache_path(&cache_root, &record.cache_id)?;
        let _ = tokio::fs::remove_file(old_path).await;
    }

    Ok(PreparedUpload {
        cache_id,
        ciphertext_sha256,
        ciphertext_size_bytes: metadata.ciphertext.size_bytes,
    })
}

pub async fn read_upload_range(
    pool: &SqlitePool,
    paths: &TransferPaths,
    job_id: &str,
    attempt_count: i64,
    cache_id: &str,
    start: u64,
    end: u64,
) -> Result<Vec<u8>> {
    validate_range(start, end)?;
    if !valid_cache_id(cache_id) {
        return Err(Error::InvalidTransferState);
    }
    let record = load_transfer_attachment(pool, job_id, attempt_count, "upload", false).await?;
    validate_upload_transfer_row(&record)?;
    if !matches!(
        record.phase.as_str(),
        "ready" | "transferring" | "finalizing"
    ) || record.cache_id != cache_id
        || !valid_cache_id(&record.cache_id)
        || !valid_sha256(&record.ciphertext_sha256)
    {
        return Err(Error::InvalidTransferState);
    }
    let size = u64::try_from(record.ciphertext_size_bytes).map_err(|_| Error::InvalidMetadata)?;
    if size == 0 || size > MAX_CIPHERTEXT_BYTES || end > size {
        return Err(Error::InvalidRange);
    }
    let path = private_cache_path(&paths.private_cache_root(), &record.cache_id)?;
    read_range(path, start, end, size).await
}

#[allow(clippy::too_many_arguments)]
pub async fn download_and_restore<F, K>(
    pool: &SqlitePool,
    paths: &TransferPaths,
    supabase_url: Option<&str>,
    resolve_destination: F,
    workspace_key: K,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    object_id: &str,
    signed_url: &str,
    ciphertext_sha256: &str,
    ciphertext_size_bytes: u64,
    format_version: i16,
) -> Result<RestoredAttachment>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
{
    download_and_restore_with_commit_lock(
        pool,
        paths,
        supabase_url,
        resolve_destination,
        workspace_key,
        |_| async {},
        operation,
        job_id,
        attempt_count,
        object_id,
        signed_url,
        ciphertext_sha256,
        ciphertext_size_bytes,
        format_version,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn download_and_restore_with_commit_lock<F, K, L, LFut, Guard>(
    pool: &SqlitePool,
    paths: &TransferPaths,
    supabase_url: Option<&str>,
    resolve_destination: F,
    workspace_key: K,
    acquire_commit_lock: L,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    object_id: &str,
    signed_url: &str,
    ciphertext_sha256: &str,
    ciphertext_size_bytes: u64,
    format_version: i16,
) -> Result<RestoredAttachment>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
    L: Fn(&LocalAttachment) -> LFut,
    LFut: Future<Output = Guard>,
{
    operation.ensure_active()?;
    if format_version != FORMAT_VERSION
        || !valid_sha256(ciphertext_sha256)
        || ciphertext_size_bytes == 0
        || ciphertext_size_bytes > MAX_CIPHERTEXT_BYTES
    {
        return Err(Error::InvalidMetadata);
    }
    let record = load_transfer_attachment(pool, job_id, attempt_count, "download", false).await?;
    validate_download_transfer_row(&record)?;
    if record.object_key != record.attachment_cloud_object_key {
        return Err(Error::InvalidTransferState);
    }
    validate_object_identity(object_id, &record.object_key)?;
    if !record.remote_object_id.is_empty() && record.remote_object_id != object_id {
        return Err(Error::InvalidTransferState);
    }
    let expected_plaintext =
        plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
    let remote_workspace_id =
        anlg_db_app::local_library_remote_workspace(pool, &record.workspace_id).await?;
    let key = workspace_key(&remote_workspace_id)?;
    let predicted_size = key.attachment_blob_ciphertext_size(
        &remote_workspace_id,
        &record.attachment_id,
        expected_plaintext.size_bytes,
    )?;
    if predicted_size != ciphertext_size_bytes {
        return Err(Error::InvalidMetadata);
    }
    let download_url = validate_signed_download_url(
        signed_url,
        require_configured_supabase_url(supabase_url)?,
        DownloadObject::Private(&record.object_key),
    )?;
    let cache_root = paths.private_cache_root();
    tokio::fs::create_dir_all(&cache_root).await?;
    let cache_id = Uuid::new_v4().to_string();
    let cache_path = private_cache_path(&cache_root, &cache_id)?;
    let _cache_guard = CacheFileGuard::new(cache_path.clone());

    let updated = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET remote_object_id = ?, cache_id = ?, ciphertext_sha256 = ?,
             ciphertext_size_bytes = ?, phase = 'transferring',
             last_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND direction = 'download' AND phase <> 'completed'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ?
           AND remote_object_id = ? AND object_key = ?
           AND cache_id = ? AND phase = ? AND attempt_count = ?",
    )
    .bind(object_id)
    .bind(&cache_id)
    .bind(ciphertext_sha256)
    .bind(i64::try_from(ciphertext_size_bytes).map_err(|_| Error::InvalidMetadata)?)
    .bind(job_id)
    .bind(&record.attachment_id)
    .bind(&record.session_id)
    .bind(&record.workspace_id)
    .bind(&record.expected_sha256)
    .bind(record.expected_size_bytes)
    .bind(&record.remote_object_id)
    .bind(&record.object_key)
    .bind(&record.cache_id)
    .bind(&record.phase)
    .bind(attempt_count)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::InvalidTransferState);
    }

    if record.cache_id != cache_id && valid_cache_id(&record.cache_id) {
        let old_path = private_cache_path(&cache_root, &record.cache_id)?;
        let _ = tokio::fs::remove_file(old_path).await;
    }

    let result = async {
        download_to_path(
            download_url,
            &cache_path,
            ciphertext_size_bytes,
            ciphertext_sha256,
            true,
            operation.cancellation(),
        )
        .await?;

        let local_attachment = record.local_attachment();
        let initial_destination = resolve_destination(&local_attachment)?;
        let context = AttachmentBlobContext::new(
            remote_workspace_id.clone(),
            record.attachment_id.clone(),
            object_id.to_string(),
        )?;
        let expected_blob = AttachmentBlobMetadata {
            version: u8::try_from(format_version).map_err(|_| Error::InvalidMetadata)?,
            plaintext: expected_plaintext.clone(),
            ciphertext: AttachmentBlobCiphertextMetadata::from_hex(
                ciphertext_size_bytes,
                ciphertext_sha256,
            )?,
        };
        let cache_path_for_open = cache_path.clone();
        let destination_parent = initial_destination
            .parent()
            .ok_or(Error::LocalAttachmentUnavailable)?
            .to_path_buf();
        let staged = tokio::task::spawn_blocking(move || {
            stage_attachment_restore(
                &key,
                &context,
                &cache_path_for_open,
                &destination_parent,
                &expected_blob,
            )
        })
        .await
        .map_err(|_| Error::CacheUnavailable)??;

        let _commit_guard = tokio::select! {
            biased;
            () = operation.cancellation().cancelled() => return Err(Error::Cancelled),
            guard = acquire_commit_lock(&local_attachment) => guard,
        };
        operation.ensure_active()?;
        // Revalidate the destination under the commit lock so a concurrent retention/restore
        // cannot have moved or populated it with conflicting bytes during download/decryption.
        let destination = resolve_destination(&local_attachment)?;

        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        let canonical_sql = format!(
            "SELECT EXISTS(
               SELECT 1
               FROM session_attachments AS attachment
               LEFT JOIN attachment_local_state AS local
                 ON local.attachment_id = attachment.id
               JOIN attachment_transfer_jobs AS job
                 ON job.attachment_id = attachment.id
                AND job.session_id = attachment.session_id
                AND job.workspace_id = attachment.workspace_id
               WHERE attachment.id = ? AND attachment.session_id = ?
                 AND attachment.workspace_id = ? AND attachment.sha256 = ?
                 AND attachment.size_bytes = ? AND attachment.deleted_at IS NULL
                 AND attachment.relative_path = ? AND attachment.source_type = ?
                 AND attachment.cloud_object_key = ?
                 AND NOT (
                   attachment.cloud_sync_enabled = 0
                   AND {RETENTION_EVICTED_AUDIO_SQL}
                 )
                 AND job.id = ? AND job.direction = 'download'
                 AND job.object_key = ? AND job.remote_object_id = ?
                 AND job.cache_id = ? AND job.phase = 'transferring'
                 AND job.attempt_count = ?
             )"
        );
        let canonical: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(canonical_sql))
            .bind(&record.attachment_id)
            .bind(&record.session_id)
            .bind(&record.workspace_id)
            .bind(&record.expected_sha256)
            .bind(record.expected_size_bytes)
            .bind(&record.relative_path)
            .bind(&record.source_type)
            .bind(&record.object_key)
            .bind(job_id)
            .bind(&record.object_key)
            .bind(object_id)
            .bind(&cache_id)
            .bind(attempt_count)
            .fetch_one(&mut *transaction)
            .await?;
        if !canonical {
            return Err(Error::InvalidTransferState);
        }
        operation.begin_commit()?;
        persist_staged_attachment(staged, &destination)?;

        let local_state_sql = format!(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink, updated_at
             )
             SELECT attachment.id, attachment.session_id, attachment.relative_path, 'present', '', 0,
                    strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             FROM session_attachments AS attachment
             LEFT JOIN attachment_local_state AS local
               ON local.attachment_id = attachment.id
             WHERE attachment.id = ? AND attachment.session_id = ? AND attachment.workspace_id = ?
               AND attachment.sha256 = ? AND attachment.size_bytes = ? AND attachment.deleted_at IS NULL
               AND attachment.relative_path = ? AND attachment.source_type = ?
               AND attachment.cloud_object_key = ?
               AND NOT (
                 attachment.cloud_sync_enabled = 0
                 AND {RETENTION_EVICTED_AUDIO_SQL}
               )
             ON CONFLICT(attachment_id) DO UPDATE SET
               session_id = excluded.session_id,
               relative_path = excluded.relative_path,
               availability = excluded.availability,
               absent_sha256 = '',
               pending_unlink = 0,
               updated_at = excluded.updated_at"
        );
        let local_state = sqlx::query(sqlx::AssertSqlSafe(local_state_sql))
            .bind(&record.attachment_id)
            .bind(&record.session_id)
            .bind(&record.workspace_id)
            .bind(&record.expected_sha256)
            .bind(record.expected_size_bytes)
            .bind(&record.relative_path)
            .bind(&record.source_type)
            .bind(&record.object_key)
            .execute(&mut *transaction)
            .await?;
        let completed = sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET phase = 'completed', cache_id = '', last_error = '',
                 completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ? AND direction = 'download' AND cache_id = ?
               AND remote_object_id = ? AND phase = 'transferring'
               AND attempt_count = ?",
        )
        .bind(job_id)
        .bind(&cache_id)
        .bind(object_id)
        .bind(attempt_count)
        .execute(&mut *transaction)
        .await?;
        if local_state.rows_affected() != 1 || completed.rows_affected() != 1 {
            return Err(Error::InvalidTransferState);
        }
        transaction.commit().await?;

        Ok(RestoredAttachment {
            attachment_id: record.attachment_id.clone(),
            session_id: record.session_id.clone(),
            relative_path: record.relative_path.clone(),
            size_bytes: expected_plaintext.size_bytes,
            sha256: expected_plaintext.sha256_hex(),
        })
    }
    .await;

    let _ = tokio::fs::remove_file(&cache_path).await;
    if result.is_err() {
        let _ = sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET cache_id = '', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ? AND direction = 'download' AND cache_id = ?
               AND remote_object_id = ? AND phase = 'transferring'
               AND attempt_count = ?",
        )
        .bind(job_id)
        .bind(&cache_id)
        .bind(object_id)
        .bind(attempt_count)
        .execute(pool)
        .await;
    }

    result
}

pub async fn cleanup_transfer_cache(
    pool: &SqlitePool,
    paths: &TransferPaths,
    job_id: &str,
    attempt_count: i64,
    expected_cache_id: &str,
) -> Result<bool> {
    validate_opaque_id(job_id)?;
    if attempt_count <= 0 || !valid_cache_id(expected_cache_id) {
        return Err(Error::InvalidTransferState);
    }
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1
           FROM attachment_transfer_jobs
           WHERE id = ? AND attempt_count = ? AND cache_id = ?
         )",
    )
    .bind(job_id)
    .bind(attempt_count)
    .bind(expected_cache_id)
    .fetch_one(pool)
    .await?;
    let fenced_unreferenced = if current {
        false
    } else {
        sqlx::query_scalar(
            "SELECT
               EXISTS(
                 SELECT 1
                 FROM attachment_transfer_jobs
                 WHERE id = ? AND phase = 'completed' AND attempt_count > ? AND cache_id = ''
               )
               AND NOT EXISTS(
                 SELECT 1
                 FROM attachment_transfer_jobs
                 WHERE cache_id = ?
               )",
        )
        .bind(job_id)
        .bind(attempt_count)
        .bind(expected_cache_id)
        .fetch_one(pool)
        .await?
    };
    if !current && !fenced_unreferenced {
        return Ok(false);
    }

    let path = private_cache_path(&paths.private_cache_root(), expected_cache_id)?;
    let removed = match tokio::fs::remove_file(path).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if current {
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET cache_id = '', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ? AND attempt_count = ? AND cache_id = ?",
        )
        .bind(job_id)
        .bind(attempt_count)
        .bind(expected_cache_id)
        .execute(pool)
        .await?;
    }
    Ok(removed)
}

#[allow(clippy::too_many_arguments)]
pub async fn download_shared_attachment(
    paths: &TransferPaths,
    supabase_url: Option<&str>,
    operation: &DownloadOperation,
    scope_id: &str,
    attachment_id: &str,
    signed_url: &str,
    expected_sha256: &str,
    expected_size_bytes: u64,
) -> Result<SharedAttachmentCacheResult> {
    operation.ensure_active()?;
    validate_opaque_id(scope_id)?;
    validate_uuid_v4(attachment_id)?;
    if !valid_sha256(expected_sha256) || expected_size_bytes > MAX_PLAINTEXT_BYTES {
        return Err(Error::InvalidMetadata);
    }
    let url = validate_signed_download_url(
        signed_url,
        require_configured_supabase_url(supabase_url)?,
        DownloadObject::Shared(attachment_id),
    )?;
    let scope_path = paths.shared_scope_path(scope_id)?;
    tokio::fs::create_dir_all(&scope_path).await?;
    let cache_id = shared_cache_id(scope_id, attachment_id);
    let local_path = cached_shared_attachment_path(&scope_path, &cache_id);

    if shared_cache_matches_async(
        scope_path.clone(),
        cache_id.clone(),
        expected_size_bytes,
        expected_sha256.to_string(),
    )
    .await?
    {
        operation.ensure_active()?;
        return Ok(SharedAttachmentCacheResult {
            cache_id,
            local_path: local_path.to_string_lossy().into_owned(),
            size_bytes: expected_size_bytes,
            sha256: expected_sha256.to_string(),
        });
    }

    let temp = tempfile::NamedTempFile::new_in(&scope_path)?;
    let temp_path = temp.path().to_path_buf();
    download_to_path(
        url,
        &temp_path,
        expected_size_bytes,
        expected_sha256,
        false,
        operation.cancellation(),
    )
    .await?;
    temp.as_file().sync_all()?;
    operation.begin_commit()?;
    temp.persist(&local_path)
        .map_err(|error| Error::Io(error.error))?;
    commit_shared_cache_entry(
        &scope_path,
        &cache_id,
        &local_path,
        expected_size_bytes,
        expected_sha256,
    )?;

    Ok(SharedAttachmentCacheResult {
        cache_id,
        local_path: local_path.to_string_lossy().into_owned(),
        size_bytes: expected_size_bytes,
        sha256: expected_sha256.to_string(),
    })
}

pub async fn existing_shared_attachment_path(
    paths: &TransferPaths,
    scope_id: &str,
    attachment_id: &str,
) -> Result<Option<String>> {
    validate_opaque_id(scope_id)?;
    validate_opaque_id(attachment_id)?;
    let scope_path = paths.shared_scope_path(scope_id)?;
    let cache_id = shared_cache_id(scope_id, attachment_id);
    let Some((expected_size, expected_sha256)) =
        read_shared_cache_metadata(&scope_path, &cache_id)?
    else {
        return Ok(None);
    };
    if !shared_cache_matches_async(
        scope_path.clone(),
        cache_id.clone(),
        expected_size,
        expected_sha256,
    )
    .await?
    {
        return Ok(None);
    }
    Ok(Some(
        cached_shared_attachment_path(&scope_path, &cache_id)
            .to_string_lossy()
            .into_owned(),
    ))
}

pub async fn remove_shared_attachment(
    paths: &TransferPaths,
    scope_id: &str,
    attachment_id: &str,
) -> Result<bool> {
    validate_opaque_id(scope_id)?;
    validate_opaque_id(attachment_id)?;
    let scope_path = paths.shared_scope_path(scope_id)?;
    let cache_id = shared_cache_id(scope_id, attachment_id);
    let data_path = cached_shared_attachment_path(&scope_path, &cache_id);
    let metadata_path = shared_cache_metadata_path(&scope_path, &cache_id);
    let removed = match tokio::fs::remove_file(data_path).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    match tokio::fs::remove_file(metadata_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(removed)
}

pub async fn clear_shared_attachment_scope(paths: &TransferPaths, scope_id: &str) -> Result<u64> {
    validate_opaque_id(scope_id)?;
    let path = paths.shared_scope_path(scope_id)?;
    let mut count = 0_u64;
    let mut entries = match tokio::fs::read_dir(&path).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let file_type = entry.file_type().await?;
        if (file_type.is_file() || file_type.is_symlink())
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "bin")
        {
            count = count.saturating_add(1);
        }
    }
    drop(entries);
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(count)
}

pub async fn clear_shared_attachment_preview_scopes_at(path: &Path) -> Result<bool> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        tokio::fs::remove_dir_all(path).await?;
    } else {
        tokio::fs::remove_file(path).await?;
    }
    Ok(true)
}

async fn load_transfer_attachment(
    pool: &SqlitePool,
    job_id: &str,
    attempt_count: i64,
    direction: &str,
    require_local: bool,
) -> Result<TransferAttachmentRow> {
    validate_opaque_id(job_id)?;
    if attempt_count <= 0 {
        return Err(Error::InvalidTransferState);
    }
    let select_sql = format!(
        "SELECT
           job.id AS job_id,
           job.attachment_id,
           job.session_id,
           job.workspace_id,
           job.expected_sha256,
           job.expected_size_bytes,
           job.ciphertext_sha256,
           job.ciphertext_size_bytes,
           job.remote_object_id,
           job.object_key,
           job.cache_id,
           job.phase,
           attachment.relative_path,
           attachment.source_type,
           attachment.sha256 AS attachment_sha256,
           attachment.size_bytes AS attachment_size_bytes,
           attachment.cloud_object_key AS attachment_cloud_object_key,
           attachment.cloud_sync_enabled,
           CASE WHEN {RETENTION_EVICTED_AUDIO_SQL} THEN 1 ELSE 0 END AS retention_evicted
         FROM attachment_transfer_jobs AS job
         JOIN session_attachments AS attachment
           ON attachment.id = job.attachment_id
          AND attachment.session_id = job.session_id
          AND attachment.workspace_id = job.workspace_id
          AND attachment.deleted_at IS NULL
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE job.id = ? AND job.attempt_count = ?
           AND job.direction = ? AND job.phase <> 'completed'
           AND (? = 0 OR {ATTACHMENT_LOCAL_PRESENT_SQL})
         LIMIT 1"
    );
    let record = sqlx::query_as::<_, TransferAttachmentRow>(sqlx::AssertSqlSafe(select_sql))
        .bind(job_id)
        .bind(attempt_count)
        .bind(direction)
        .bind(i64::from(require_local))
        .fetch_optional(pool)
        .await?;
    record.ok_or(if require_local {
        Error::LocalAttachmentUnavailable
    } else {
        Error::InvalidTransferState
    })
}

fn validate_transfer_row(record: &TransferAttachmentRow) -> Result<()> {
    if record.job_id.is_empty()
        || record.expected_sha256 != record.attachment_sha256
        || record.expected_size_bytes != record.attachment_size_bytes
        || !matches!(record.cloud_sync_enabled, 0 | 1)
    {
        return Err(Error::InvalidTransferState);
    }
    plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
    Ok(())
}

fn validate_upload_transfer_row(record: &TransferAttachmentRow) -> Result<()> {
    validate_transfer_row(record)?;
    if record.cloud_sync_enabled != 1 || record.retention_evicted != 0 {
        return Err(Error::InvalidTransferState);
    }
    Ok(())
}

fn validate_download_transfer_row(record: &TransferAttachmentRow) -> Result<()> {
    validate_transfer_row(record)?;
    if record.cloud_sync_enabled == 0 && record.retention_evicted != 0 {
        return Err(Error::InvalidTransferState);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> anlg_db_core::Db {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, workspace_id, title) VALUES ('s1', 'ws1', 'Note')")
            .execute(db.pool())
            .await
            .unwrap();
        db
    }

    #[tokio::test]
    async fn reconcile_enqueues_hydration_upload_and_delete_jobs_and_claims_fifo() {
        let db = test_db().await;
        let sha = "a".repeat(64);
        let obj_key =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";

        // 1. Remote-only synced attachment -> hydration download job.
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('att-hydrate', 'ws1', 's1', 'a.pdf', 'attachments/a.pdf', 'application/pdf',
                       128, ?, 'private_cloud', ?, 1, 'note_upload', 'a.pdf')",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(db.pool())
        .await
        .unwrap();

        // 2. Local present, cloud sync enabled, not yet uploaded -> upload job.
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('att-up', 'ws1', 's1', 'b.pdf', 'attachments/b.pdf', 'application/pdf',
                       256, ?, 'local_file', '', 1, 'note_upload', 'b.pdf')",
        )
        .bind(&sha)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
             VALUES ('att-up', 's1', 'attachments/b.pdf', 'present')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        // 3. Tombstoned cloud attachment -> delete job.
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id, deleted_at
             ) VALUES ('att-del', 'ws1', 's1', 'c.pdf', 'attachments/c.pdf', 'application/pdf',
                       64, ?, 'private_cloud', ?, 1, 'note_upload', 'c.pdf', '2026-07-18T00:00:00.000Z')",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(db.pool())
        .await
        .unwrap();

        let enqueued = reconcile_transfer_jobs(db.pool()).await.unwrap();
        assert_eq!(enqueued, 3);

        let mut claimed = Vec::new();
        while let Some(job) = claim_next_transfer_job(db.pool()).await.unwrap() {
            claimed.push((job.attachment_id.clone(), job.direction, job.attempt_count));
        }
        assert_eq!(claimed.len(), 3);
        assert!(claimed.contains(&(
            "att-hydrate".to_string(),
            AttachmentTransferDirection::Download,
            1
        )));
        assert!(claimed.contains(&("att-up".to_string(), AttachmentTransferDirection::Upload, 1)));
        assert!(claimed.contains(&(
            "att-del".to_string(),
            AttachmentTransferDirection::Delete,
            1
        )));

        // Resetting process-local active attempts puts them back into retry_wait.
        let reset = reset_process_local_attempts(db.pool()).await.unwrap();
        assert_eq!(reset, 3);
    }

    #[tokio::test]
    async fn prepare_delete_preserves_un_uploaded_or_cloud_enabled_attachments() {
        let db = test_db().await;
        let sha = "b".repeat(64);
        let obj_key =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";

        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('att-1', 'ws1', 's1', 'a.pdf', 'attachments/a.pdf', 'application/pdf',
                       128, ?, 'private_cloud', ?, 1, 'note_upload', 'a.pdf')",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key
             ) VALUES ('job-del', 'att-1', 's1', 'ws1', 'delete', ?, 128, ?)",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(db.pool())
        .await
        .unwrap();

        let job = claim_next_transfer_job(db.pool()).await.unwrap().unwrap();
        // Still cloud_sync_enabled = 1 and not deleted -> delete is superseded (must NOT delete).
        assert!(!prepare_delete_transfer(db.pool(), &job).await.unwrap());
        complete_cancelled_delete_transfer(db.pool(), &job)
            .await
            .unwrap();

        let phase: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(phase, "completed");
    }

    #[tokio::test]
    async fn enqueue_attachment_hydration_targets_missing_local_cloud_attachment() {
        let db = test_db().await;
        let sha = "c".repeat(64);
        let obj_key =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";

        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('att-cloud', 'ws1', 's1', 'a.pdf', 'attachments/a.pdf', 'application/pdf',
                       64, ?, 'private_cloud', ?, 0, 'note_upload', 'a.pdf')",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(db.pool())
        .await
        .unwrap();

        assert!(
            enqueue_attachment_hydration(db.pool(), "s1", "att-cloud")
                .await
                .unwrap()
        );
        // Duplicate hydration enqueue is ignored by unique index.
        assert!(
            !enqueue_attachment_hydration(db.pool(), "s1", "att-cloud")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn defer_delete_for_preservation_requeues_failed_download_and_accepts_running() {
        let db = test_db().await;
        let sha = "d".repeat(64);
        let obj_key_1 =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";
        let obj_key_2 =
            "11111111-1111-4111-8111-111111111111/33333333-3333-4333-8333-333333333333.anb1";

        for (att_id, path, obj_key, del_id, dl_id, dl_phase) in [
            (
                "att-1",
                "attachments/a.pdf",
                obj_key_1,
                "job-del-1",
                "job-dl-1",
                "failed",
            ),
            (
                "att-2",
                "attachments/b.pdf",
                obj_key_2,
                "job-del-2",
                "job-dl-2",
                "transferring",
            ),
        ] {
            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES (?, 'ws1', 's1', 'a.pdf', ?, 'application/pdf',
                           64, ?, 'private_cloud', ?, 0, 'note_upload', 'a.pdf')",
            )
            .bind(att_id)
            .bind(path)
            .bind(&sha)
            .bind(obj_key)
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES (?, 's1', ?, 'present')",
            )
            .bind(att_id)
            .bind(path)
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, object_key, phase, attempt_count
                 ) VALUES (?, ?, 's1', 'ws1', 'delete', ?, 64, ?, 'finalizing', 1)",
            )
            .bind(del_id)
            .bind(att_id)
            .bind(&sha)
            .bind(obj_key)
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, object_key, phase, attempt_count
                 ) VALUES (?, ?, 's1', 'ws1', 'download', ?, 64, ?, ?, 1)",
            )
            .bind(dl_id)
            .bind(att_id)
            .bind(&sha)
            .bind(obj_key)
            .bind(dl_phase)
            .execute(db.pool())
            .await
            .unwrap();
        }

        let make_delete_job = |id: &str, att_id: &str, obj_key: &str| AttachmentTransferJob {
            id: id.to_string(),
            attachment_id: att_id.to_string(),
            session_id: "s1".to_string(),
            workspace_id: "ws1".to_string(),
            direction: AttachmentTransferDirection::Delete,
            expected_sha256: sha.clone(),
            expected_size_bytes: 64,
            ciphertext_sha256: String::new(),
            ciphertext_size_bytes: 0,
            remote_object_id: String::new(),
            object_key: obj_key.to_string(),
            cache_id: String::new(),
            phase: AttachmentTransferPhase::Finalizing,
            attempt_count: 1,
            cloud_sync_enabled: false,
            current_object_key: obj_key.to_string(),
            attachment_deleted: false,
            local_present: true,
            retention_evicted: false,
            attachment_version_matches: true,
        };

        // A failed matching preservation download is requeued atomically so the
        // remote copy stays preserved and a real production claim can restore it.
        let del_job_1 = make_delete_job("job-del-1", "att-1", obj_key_1);
        defer_delete_for_preservation(db.pool(), &del_job_1)
            .await
            .unwrap();

        let del_phase_1: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del-1'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        let avail_1: String = sqlx::query_scalar(
            "SELECT availability FROM attachment_local_state WHERE attachment_id = 'att-1'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        let (dl_phase_1, dl_attempts_1): (String, i64) = sqlx::query_as(
            "SELECT phase, attempt_count FROM attachment_transfer_jobs WHERE id = 'job-dl-1'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(del_phase_1, "completed");
        assert_eq!(avail_1, "absent");
        assert_eq!(dl_phase_1, "queued");
        assert_eq!(dl_attempts_1, 2);

        let claimed = claim_next_transfer_job(db.pool())
            .await
            .unwrap()
            .expect("requeued preservation download must be claimable");
        assert_eq!(claimed.id, "job-dl-1");
        assert_eq!(claimed.direction, AttachmentTransferDirection::Download);
        assert_eq!(claimed.attempt_count, 3);

        // If that download fails again later, explicit hydration enqueue also requeues it.
        fail_transfer_job(db.pool(), &claimed, "transient failure")
            .await
            .unwrap();
        assert!(
            enqueue_attachment_hydration(db.pool(), "s1", "att-1")
                .await
                .unwrap()
        );
        let claimed_again = claim_next_transfer_job(db.pool())
            .await
            .unwrap()
            .expect("hydration enqueue must requeue a failed download");
        assert_eq!(claimed_again.id, "job-dl-1");
        assert_eq!(claimed_again.attempt_count, 5);

        // Running (transferring) matching download is also accepted.
        let del_job_2 = make_delete_job("job-del-2", "att-2", obj_key_2);
        defer_delete_for_preservation(db.pool(), &del_job_2)
            .await
            .unwrap();
        let del_phase_2: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del-2'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        let avail_2: String = sqlx::query_scalar(
            "SELECT availability FROM attachment_local_state WHERE attachment_id = 'att-2'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(del_phase_2, "completed");
        assert_eq!(avail_2, "absent");
    }

    #[tokio::test]
    async fn reconcile_excludes_retention_removed_session_audio_while_allowing_explicit_restore() {
        let db = test_db().await;
        let sha = "e".repeat(64);
        let key_retained_on =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444444.anb1";
        let key_retained_off =
            "11111111-1111-4111-8111-111111111111/55555555-5555-4555-8555-555555555555.anb1";
        let key_remote_new =
            "11111111-1111-4111-8111-111111111111/66666666-6666-4666-8666-666666666666.anb1";
        let key_tombstoned =
            "11111111-1111-4111-8111-111111111111/77777777-7777-4777-8777-777777777777.anb1";

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, title) VALUES
               ('s-retained-on', 'ws1', 'Retained On'),
               ('s-retained-off', 'ws1', 'Retained Off'),
               ('s-remote-new', 'ws1', 'Remote New'),
               ('s-tombstoned', 'ws1', 'Tombstoned')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        // 1. Retention-removed backed-up session_audio (cloud_sync_enabled = 1, local = 'absent'
        // matching current sha256).
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('session-audio:s-retained-on', 'ws1', 's-retained-on', 'audio.mp3', 'audio.mp3',
                       'audio/mpeg', 512, ?, 'private_cloud', ?, 1, 'session_audio', 'primary')",
        )
        .bind(&sha)
        .bind(key_retained_on)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability, absent_sha256)
             VALUES ('session-audio:s-retained-on', 's-retained-on', 'audio.mp3', 'absent', ?)",
        )
        .bind(&sha)
        .execute(db.pool())
        .await
        .unwrap();

        // 2. Retention-removed disabled session_audio (cloud_sync_enabled = 0, local = 'absent'
        // matching current sha256).
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('session-audio:s-retained-off', 'ws1', 's-retained-off', 'audio.mp3', 'audio.mp3',
                       'audio/mpeg', 512, ?, 'private_cloud', ?, 0, 'session_audio', 'primary')",
        )
        .bind(&sha)
        .bind(key_retained_off)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability, absent_sha256)
             VALUES ('session-audio:s-retained-off', 's-retained-off', 'audio.mp3', 'absent', ?)",
        )
        .bind(&sha)
        .execute(db.pool())
        .await
        .unwrap();

        // 3. Newly synced remote session_audio with no local state row yet.
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES ('session-audio:s-remote-new', 'ws1', 's-remote-new', 'audio.mp3', 'audio.mp3',
                       'audio/mpeg', 512, ?, 'private_cloud', ?, 1, 'session_audio', 'primary')",
        )
        .bind(&sha)
        .bind(key_remote_new)
        .execute(db.pool())
        .await
        .unwrap();

        // 4. Tombstoned backed-up session_audio (local = 'absent') still schedules cloud delete.
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id, deleted_at
             ) VALUES ('session-audio:s-tombstoned', 'ws1', 's-tombstoned', 'audio.mp3', 'audio.mp3',
                       'audio/mpeg', 512, ?, 'private_cloud', ?, 1, 'session_audio', 'primary',
                       '2026-07-18T00:00:00.000Z')",
        )
        .bind(&sha)
        .bind(key_tombstoned)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
             VALUES ('session-audio:s-tombstoned', 's-tombstoned', 'audio.mp3', 'absent')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        let enqueued = reconcile_transfer_jobs(db.pool()).await.unwrap();
        assert_eq!(enqueued, 2);

        let jobs: Vec<(String, String)> = sqlx::query_as(
            "SELECT attachment_id, direction FROM attachment_transfer_jobs ORDER BY attachment_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            jobs,
            vec![
                (
                    "session-audio:s-remote-new".to_string(),
                    "download".to_string(),
                ),
                (
                    "session-audio:s-tombstoned".to_string(),
                    "delete".to_string(),
                ),
            ]
        );

        // Explicit user restore still queues a download for retention-removed audio and survives
        // subsequent reconciliation passes.
        assert!(
            enqueue_attachment_hydration(
                db.pool(),
                "s-retained-on",
                "session-audio:s-retained-on",
            )
            .await
            .unwrap()
        );
        assert_eq!(reconcile_transfer_jobs(db.pool()).await.unwrap(), 0);
        let explicit_phase: String = sqlx::query_scalar(
            "SELECT phase FROM attachment_transfer_jobs
             WHERE attachment_id = 'session-audio:s-retained-on' AND direction = 'download'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(explicit_phase, "queued");

        // When a newer recording version arrives (e.g. recorded on mobile with a different sha256)
        // under the same primary audio attachment id, the earlier versioned absence marker must
        // NOT block automatic hydration.
        let new_sha = "f".repeat(64);
        let new_key =
            "11111111-1111-4111-8111-111111111111/88888888-8888-4888-8888-888888888888.anb1";
        sqlx::query(
            "UPDATE session_attachments
             SET sha256 = ?, cloud_object_key = ?, cloud_sync_enabled = 1
             WHERE id = 'session-audio:s-retained-off'",
        )
        .bind(&new_sha)
        .bind(new_key)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(reconcile_transfer_jobs(db.pool()).await.unwrap(), 1);
        let hydrated_new: Option<(String, String)> = sqlx::query_as(
            "SELECT direction, expected_sha256 FROM attachment_transfer_jobs
             WHERE attachment_id = 'session-audio:s-retained-off' AND phase = 'queued'",
        )
        .fetch_optional(db.pool())
        .await
        .unwrap();
        assert_eq!(hydrated_new, Some(("download".to_string(), new_sha)));
    }

    #[tokio::test]
    async fn retention_absence_blocks_inflight_restore_while_allowing_subsequent_explicit_restore()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
        let dest = dir.path().join("vault/sessions/s1/audio.mp3");

        let plaintext = b"recorded meeting audio payload".to_vec();
        let sha = crate::cache::hex_digest(&{
            use sha2::Digest;
            sha2::Sha256::digest(&plaintext)
        });
        let owner_id = "11111111-1111-4111-8111-111111111111";
        let object_id = "22222222-2222-4222-8222-222222222222";
        let object_key = format!("{owner_id}/{object_id}.anb1");
        let attachment_id = "session-audio:s1";

        let key = anlg_e2ee::RecoveryKey::parse(
            "anarlog-e2ee-v1:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
        )
        .unwrap()
        .workspace_key("ws1")
        .unwrap();
        let plaintext_path = dir.path().join("source.mp3");
        std::fs::write(&plaintext_path, &plaintext).unwrap();
        let sealed_path = dir.path().join("sealed.anb1");
        let context = AttachmentBlobContext::new("ws1", attachment_id, object_id).unwrap();
        let expected_plain = plaintext_metadata(&sha, plaintext.len() as i64).unwrap();
        let (blob_meta, guard) = seal_attachment_to_cache(
            key.clone(),
            context,
            plaintext_path,
            sealed_path.clone(),
            expected_plain,
        )
        .await
        .unwrap();
        guard.disarm();
        let ciphertext = std::fs::read(&sealed_path).unwrap();
        let ct_sha = blob_meta.ciphertext.sha256_hex();
        let ct_size = blob_meta.ciphertext.size_bytes;

        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES (?, 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                       ?, ?, 'private_cloud', ?, 1, 'session_audio', 'primary')",
        )
        .bind(attachment_id)
        .bind(plaintext.len() as i64)
        .bind(&sha)
        .bind(&object_key)
        .execute(db.pool())
        .await
        .unwrap();

        // Start a local HTTP server that pauses the first response until retention runs,
        // simulating an in-flight `transferring` restore racing with retention cleanup.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let supabase_url = format!("http://{addr}");
        let signed_url = format!(
            "{supabase_url}/storage/v1/object/sign/attachment-backups/{object_key}?token=test-tok"
        );
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let ct_for_server = ciphertext.clone();
        let server = tokio::spawn(async move {
            let mut first_started_tx = Some(first_started_tx);
            let mut release_first_rx = Some(release_first_rx);
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 2048];
                let _ = stream.read(&mut buf).await.unwrap();
                if let Some(tx) = first_started_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_first_rx.take() {
                    let _ = rx.await;
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    ct_for_server.len()
                );
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&ct_for_server).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        assert!(
            enqueue_attachment_hydration(db.pool(), "s1", attachment_id)
                .await
                .unwrap()
        );
        let first_job = claim_next_transfer_job(db.pool()).await.unwrap().unwrap();
        set_download_grant(db.pool(), &first_job, object_id, &ct_sha, ct_size)
            .await
            .unwrap();

        let control = crate::DownloadControl::default();
        let op1_id = uuid::Uuid::new_v4().to_string();
        control.begin(&op1_id, None).unwrap();
        let op1 = control.start(&op1_id, None).unwrap();
        let pool1 = db.pool().clone();
        let paths1 = paths.clone();
        let supabase1 = supabase_url.clone();
        let signed1 = signed_url.clone();
        let dest1 = dest.clone();
        let key1 = key.clone();
        let ct_sha1 = ct_sha.clone();
        let job_id1 = first_job.id.clone();
        let attempt1 = first_job.attempt_count;
        let inflight = tokio::spawn(async move {
            download_and_restore(
                &pool1,
                &paths1,
                Some(&supabase1),
                move |_| Ok(dest1.clone()),
                move |_| Ok(key1.clone()),
                &op1,
                &job_id1,
                attempt1,
                object_id,
                &signed1,
                &ct_sha1,
                ct_size,
                FORMAT_VERSION,
            )
            .await
        });

        // Wait until the first restore is actively transferring, then run retention absence write.
        first_started_rx.await.unwrap();
        anlg_db_app::mark_session_audio_absent(db.pool(), "s1", &sha)
            .await
            .unwrap();
        release_first_tx.send(()).unwrap();

        let inflight_err = inflight.await.unwrap().unwrap_err();
        assert!(matches!(inflight_err, Error::InvalidTransferState));
        assert!(
            !dest.exists(),
            "invalidated in-flight restore must not publish recording"
        );
        let (avail_after_race, absent_sha): (String, String) = sqlx::query_as(
            "SELECT availability, absent_sha256 FROM attachment_local_state WHERE attachment_id = ?",
        )
        .bind(attachment_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(avail_after_race, "absent");
        assert_eq!(absent_sha, sha);

        // A subsequent explicit restore after retention cleanup must succeed cleanly.
        assert!(
            enqueue_attachment_hydration(db.pool(), "s1", attachment_id)
                .await
                .unwrap()
        );
        let second_job = claim_next_transfer_job(db.pool()).await.unwrap().unwrap();
        assert_ne!(second_job.id, first_job.id);
        set_download_grant(db.pool(), &second_job, object_id, &ct_sha, ct_size)
            .await
            .unwrap();
        let op2_id = uuid::Uuid::new_v4().to_string();
        control.begin(&op2_id, None).unwrap();
        let op2 = control.start(&op2_id, None).unwrap();
        let dest_for_restore = dest.clone();
        let restored = download_and_restore(
            db.pool(),
            &paths,
            Some(&supabase_url),
            move |_| Ok(dest_for_restore.clone()),
            move |_| Ok(key.clone()),
            &op2,
            &second_job.id,
            second_job.attempt_count,
            object_id,
            &signed_url,
            &ct_sha,
            ct_size,
            FORMAT_VERSION,
        )
        .await
        .unwrap();
        assert_eq!(restored.attachment_id, attachment_id);
        assert_eq!(std::fs::read(&dest).unwrap(), plaintext);
        let (avail_after_restore, cleared_sha): (String, String) = sqlx::query_as(
            "SELECT availability, absent_sha256 FROM attachment_local_state WHERE attachment_id = ?",
        )
        .bind(attachment_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(avail_after_restore, "present");
        assert_eq!(cleared_sha, "");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn delete_only_reconcile_and_claim_allow_opt_out_preservation_while_ignoring_general_transfers()
     {
        let db = test_db().await;
        let sha = "a".repeat(64);
        let obj_key_del =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";
        let obj_key_dl =
            "11111111-1111-4111-8111-111111111111/33333333-3333-4333-8333-333333333333.anb1";
        let obj_key_preserve =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444444.anb1";
        let obj_key_evicted_audio =
            "11111111-1111-4111-8111-111111111111/55555555-5555-4555-8555-555555555555.anb1";

        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES
               ('att-up', 'ws1', 's1', 'a.pdf', 'attachments/a.pdf', 'application/pdf',
                64, ?, 'local_file', '', 1, 'note_upload', 'a.pdf'),
               ('att-dl', 'ws1', 's1', 'b.pdf', 'attachments/b.pdf', 'application/pdf',
                64, ?, 'private_cloud', ?, 1, 'note_upload', 'b.pdf'),
               ('att-optout', 'ws1', 's1', 'c.pdf', 'attachments/c.pdf', 'application/pdf',
                64, ?, 'private_cloud', ?, 0, 'note_upload', 'c.pdf'),
               ('att-preserve', 'ws1', 's1', 'd.pdf', 'attachments/d.pdf', 'application/pdf',
                64, ?, 'private_cloud', ?, 0, 'note_upload', 'd.pdf'),
               ('session-audio:s1', 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                64, ?, 'private_cloud', ?, 0, 'session_audio', 'primary')",
        )
        .bind(&sha)
        .bind(&sha)
        .bind(obj_key_dl)
        .bind(&sha)
        .bind(obj_key_del)
        .bind(&sha)
        .bind(obj_key_preserve)
        .bind(&sha)
        .bind(obj_key_evicted_audio)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256
             ) VALUES
               ('att-up', 's1', 'attachments/a.pdf', 'present', ''),
               ('att-optout', 's1', 'attachments/c.pdf', 'present', ''),
               ('att-preserve', 's1', 'attachments/d.pdf', 'absent', ''),
               ('session-audio:s1', 's1', 'audio.mp3', 'absent', ?)",
        )
        .bind(&sha)
        .execute(db.pool())
        .await
        .unwrap();
        // Pre-existing ordinary hydration download for an enabled attachment must NOT be claimed.
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key
             ) VALUES ('job-ordinary-dl', 'att-dl', 's1', 'ws1', 'download', ?, 64, ?)",
        )
        .bind(&sha)
        .bind(obj_key_dl)
        .execute(db.pool())
        .await
        .unwrap();

        assert_eq!(reconcile_delete_transfer_jobs(db.pool()).await.unwrap(), 2);
        assert!(has_due_delete_transfer_job(db.pool()).await.unwrap());
        assert_eq!(
            list_due_delete_transfer_workspace_ids(db.pool())
                .await
                .unwrap(),
            vec!["ws1".to_string()]
        );
        let mut claimed = Vec::new();
        while let Some(job) = claim_next_delete_transfer_job(db.pool()).await.unwrap() {
            claimed.push((job.attachment_id, job.direction));
        }
        claimed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            claimed,
            vec![
                (
                    "att-optout".to_string(),
                    AttachmentTransferDirection::Delete
                ),
                (
                    "att-preserve".to_string(),
                    AttachmentTransferDirection::Download,
                ),
            ]
        );
        assert!(!has_due_delete_transfer_job(db.pool()).await.unwrap());
    }

    #[tokio::test]
    async fn migrated_legacy_evicted_audio_skips_unchanged_and_hydrates_replacement() {
        let migration_id = "20261129120000_attachment_local_state_absent_version";
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::migrate_before_step(&db, migration_id)
            .await
            .unwrap();

        let sha_old = "a".repeat(64);
        let sha_new = "b".repeat(64);
        let key_old =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";
        let key_new =
            "11111111-1111-4111-8111-111111111111/33333333-3333-4333-8333-333333333333.anb1";
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES (
               'session-audio:s-legacy', 'ws1', 's-legacy', 'audio.mp3', 'audio.mp3',
               'audio/mpeg', 512, ?, 'private_cloud', ?, 1, 'session_audio', 'primary'
             )",
        )
        .bind(&sha_old)
        .bind(key_old)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability
             ) VALUES ('session-audio:s-legacy', 's-legacy', 'audio.mp3', 'absent')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        anlg_db_app::prepare_schema(&db).await.unwrap();

        // Unchanged cloud recording that was previously evicted must NOT be requeued on upgrade.
        assert_eq!(reconcile_transfer_jobs(db.pool()).await.unwrap(), 0);

        // Once a replacement recording arrives with a different sha256, reconciliation queues it.
        sqlx::query(
            "UPDATE session_attachments
             SET sha256 = ?, cloud_object_key = ?
             WHERE id = 'session-audio:s-legacy'",
        )
        .bind(&sha_new)
        .bind(key_new)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(reconcile_transfer_jobs(db.pool()).await.unwrap(), 1);
        let queued: (String, String) = sqlx::query_as(
            "SELECT direction, expected_sha256
             FROM attachment_transfer_jobs
             WHERE attachment_id = 'session-audio:s-legacy' AND phase = 'queued'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(queued, ("download".to_string(), sha_new));
    }

    #[tokio::test]
    async fn opt_out_of_retention_evicted_audio_obsoletes_stale_downloads_and_defers_delete() {
        let db = test_db().await;
        let pool = db.pool();
        let sha = "a".repeat(64);
        let obj_key =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";

        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id
             ) VALUES (
               'session-audio:s1', 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
               512, ?, 'private_cloud', ?, 0, 'session_audio', 'primary'
             )",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256
             ) VALUES ('session-audio:s1', 's1', 'audio.mp3', 'absent', ?)",
        )
        .bind(&sha)
        .execute(pool)
        .await
        .unwrap();

        // 1. Full mode: a stale queued disabled-download job is obsoleted and never claimed.
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase
             ) VALUES (
               'job-stale-dl-2', 'session-audio:s1', 's1', 'ws1', 'download', ?, 512, ?, 'queued'
             )",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(pool)
        .await
        .unwrap();

        assert_eq!(reconcile_transfer_jobs(pool).await.unwrap(), 1);
        assert!(claim_next_transfer_job(pool).await.unwrap().is_none());
        let phase_2: String = sqlx::query_scalar(
            "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-stale-dl-2'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(phase_2, "completed");

        // Explicit hydration refuses to queue a download while opted-out + retention-evicted.
        assert!(
            !enqueue_attachment_hydration(pool, "s1", "session-audio:s1")
                .await
                .unwrap()
        );

        // 2. `defer_delete_for_preservation` on retention-evicted audio completes the finalizing
        // delete job without clearing `absent_sha256` or queueing a preservation download.
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase, attempt_count
             ) VALUES (
               'job-del-evicted', 'session-audio:s1', 's1', 'ws1', 'delete',
               ?, 512, ?, 'finalizing', 1
             )",
        )
        .bind(&sha)
        .bind(obj_key)
        .execute(pool)
        .await
        .unwrap();
        let del_job = AttachmentTransferJob {
            id: "job-del-evicted".to_string(),
            attachment_id: "session-audio:s1".to_string(),
            session_id: "s1".to_string(),
            workspace_id: "ws1".to_string(),
            direction: AttachmentTransferDirection::Delete,
            expected_sha256: sha.clone(),
            expected_size_bytes: 512,
            ciphertext_sha256: String::new(),
            ciphertext_size_bytes: 0,
            remote_object_id: String::new(),
            object_key: obj_key.to_string(),
            cache_id: String::new(),
            phase: AttachmentTransferPhase::Finalizing,
            attempt_count: 1,
            cloud_sync_enabled: false,
            current_object_key: obj_key.to_string(),
            attachment_deleted: false,
            local_present: false,
            retention_evicted: true,
            attachment_version_matches: true,
        };
        defer_delete_for_preservation(pool, &del_job).await.unwrap();

        let del_phase: String = sqlx::query_scalar(
            "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del-evicted'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(del_phase, "completed");
        let pending_downloads: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attachment_transfer_jobs
             WHERE attachment_id = 'session-audio:s1' AND direction = 'download' AND phase <> 'completed'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(pending_downloads, 0);
        let (avail, absent_sha): (String, String) = sqlx::query_as(
            "SELECT availability, absent_sha256 FROM attachment_local_state
             WHERE attachment_id = 'session-audio:s1'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(avail, "absent");
        assert_eq!(absent_sha, sha);
    }

    #[tokio::test]
    async fn complete_upload_enqueues_orphan_delete_when_opted_out_tombstoned_or_fenced() {
        let db = test_db().await;
        let pool = db.pool();
        let sha = "b".repeat(64);
        let key_optout =
            "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1";
        let key_tombstone =
            "11111111-1111-4111-8111-111111111111/33333333-3333-4333-8333-333333333333.anb1";
        let key_fenced =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444444.anb1";
        let key_reserved_current =
            "11111111-1111-4111-8111-111111111111/55555555-5555-4555-8555-555555555555.anb1";
        let key_reserved_unpromoted =
            "11111111-1111-4111-8111-111111111111/66666666-6666-4666-8666-666666666666.anb1";

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, title) VALUES
               ('s-optout', 'ws1', 'OptOut'),
               ('s-tomb', 'ws1', 'Tomb'),
               ('s-fenced', 'ws1', 'Fenced'),
               ('s-reserve-current', 'ws1', 'ReserveCurrent'),
               ('s-reserve-unpromoted', 'ws1', 'ReserveUnpromoted')",
        )
        .execute(pool)
        .await
        .unwrap();

        for (att_id, sess_id, rel, source_type, source_id, enabled, deleted_at, job_id) in [
            (
                "att-optout",
                "s-optout",
                "attachments/a.pdf",
                "note_upload",
                "a.pdf",
                1_i64,
                None::<&str>,
                "job-up-optout",
            ),
            (
                "att-tomb",
                "s-tomb",
                "attachments/b.pdf",
                "note_upload",
                "b.pdf",
                1_i64,
                None::<&str>,
                "job-up-tomb",
            ),
            (
                "session-audio:s-fenced",
                "s-fenced",
                "audio.mp3",
                "session_audio",
                "primary",
                1_i64,
                None::<&str>,
                "job-up-fenced",
            ),
            (
                "att-reserve-current",
                "s-reserve-current",
                "attachments/c.pdf",
                "note_upload",
                "c.pdf",
                1_i64,
                None::<&str>,
                "job-up-reserve-current",
            ),
            (
                "att-reserve-unpromoted",
                "s-reserve-unpromoted",
                "attachments/d.pdf",
                "note_upload",
                "d.pdf",
                1_i64,
                None::<&str>,
                "job-up-reserve-unpromoted",
            ),
        ] {
            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id, deleted_at
                 ) VALUES (?, 'ws1', ?, 'file', ?, 'application/octet-stream',
                           256, ?, 'local_file', '', ?, ?, ?, ?)",
            )
            .bind(att_id)
            .bind(sess_id)
            .bind(rel)
            .bind(&sha)
            .bind(enabled)
            .bind(source_type)
            .bind(source_id)
            .bind(deleted_at)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES (?, ?, ?, 'present')",
            )
            .bind(att_id)
            .bind(sess_id)
            .bind(rel)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, phase
                 ) VALUES (?, ?, ?, 'ws1', 'upload', ?, 256, 'queued')",
            )
            .bind(job_id)
            .bind(att_id)
            .bind(sess_id)
            .bind(&sha)
            .execute(pool)
            .await
            .unwrap();
        }

        let mut jobs = Vec::new();
        while let Some(job) = claim_next_transfer_job(pool).await.unwrap() {
            if !matches!(
                job.id.as_str(),
                "job-up-reserve-current" | "job-up-reserve-unpromoted"
            ) {
                assert_eq!(
                    mark_transfer_phase(pool, &job, AttachmentTransferPhase::Finalizing)
                        .await
                        .unwrap(),
                    UploadStepOutcome::Proceed
                );
            }
            jobs.push(job);
        }
        let job_optout = jobs.iter().find(|j| j.id == "job-up-optout").unwrap();
        let job_tomb = jobs.iter().find(|j| j.id == "job-up-tomb").unwrap();
        let job_fenced = jobs.iter().find(|j| j.id == "job-up-fenced").unwrap();
        let job_reserve_current = jobs
            .iter()
            .find(|j| j.id == "job-up-reserve-current")
            .unwrap();
        let job_reserve_unpromoted = jobs
            .iter()
            .find(|j| j.id == "job-up-reserve-unpromoted")
            .unwrap();

        // 1. Direct CloudSync opt-out while upload is finalizing.
        sqlx::query(
            "UPDATE session_attachments SET cloud_sync_enabled = 0 WHERE id = 'att-optout'",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            complete_upload(
                pool,
                job_optout,
                key_optout,
                UploadCommitOwnership::CreatedByAttempt,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::OrphanDeleteEnqueued
        );

        // 2. Tombstone while upload is finalizing.
        sqlx::query(
            "UPDATE session_attachments SET deleted_at = '2026-11-30T00:00:00.000Z' WHERE id = 'att-tomb'",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            complete_upload(
                pool,
                job_tomb,
                key_tombstone,
                UploadCommitOwnership::CreatedByAttempt,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::OrphanDeleteEnqueued
        );

        // 3. Retention absence fences the active upload after promote_upload already produced `key_fenced`.
        anlg_db_app::begin_session_audio_unlink(pool, "s-fenced", &sha)
            .await
            .unwrap();
        assert_eq!(
            complete_upload(
                pool,
                job_fenced,
                key_fenced,
                UploadCommitOwnership::CreatedByAttempt,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::OrphanDeleteEnqueued
        );

        // 4. Opt-out fences an upload while `client.reserve` is in flight:
        //    - already-promoted `current` objects returned by `reserve` are `ObservedExisting`
        //      (potentially promoted by another device sharing `(owner, version_ref)`) and must
        //      never enqueue orphan deletion;
        //    - unpromoted (`reserved` / `ready`) objects rely on server GC lease expiry.
        assert!(
            anlg_db_app::set_attachment_cloud_sync_enabled(
                pool,
                "s-reserve-current",
                "att-reserve-current",
                false,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            set_upload_reservation(
                pool,
                job_reserve_current,
                "55555555-5555-4555-8555-555555555555",
                key_reserved_current,
                UploadReservationState::Current,
            )
            .await
            .unwrap(),
            UploadStepOutcome::AbortedObservedExisting
        );

        assert!(
            anlg_db_app::set_attachment_cloud_sync_enabled(
                pool,
                "s-reserve-unpromoted",
                "att-reserve-unpromoted",
                false,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            set_upload_reservation(
                pool,
                job_reserve_unpromoted,
                "66666666-6666-4666-8666-666666666666",
                key_reserved_unpromoted,
                UploadReservationState::Unpromoted,
            )
            .await
            .unwrap(),
            UploadStepOutcome::AbortedUnpromoted
        );

        // None of the five attachments may receive a cloud_object_key.
        for att_id in [
            "att-optout",
            "att-tomb",
            "session-audio:s-fenced",
            "att-reserve-current",
            "att-reserve-unpromoted",
        ] {
            let stored_key: String =
                sqlx::query_scalar("SELECT cloud_object_key FROM session_attachments WHERE id = ?")
                    .bind(att_id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert!(
                stored_key.is_empty(),
                "{att_id} must not attach cloud_object_key"
            );
        }

        // Only objects directly promoted by this attempt get a delete job; already-current
        // reservations and unpromoted reservations do not.
        let mut claimed_keys = Vec::new();
        while let Some(del_job) = claim_next_delete_transfer_job(pool).await.unwrap() {
            assert_eq!(del_job.direction, AttachmentTransferDirection::Delete);
            assert!(
                prepare_delete_transfer(pool, &del_job).await.unwrap(),
                "orphan delete for {} must be approved for remote deletion",
                del_job.object_key
            );
            claimed_keys.push(del_job.object_key);
        }
        claimed_keys.sort();
        let mut expected_keys = vec![
            key_optout.to_string(),
            key_tombstone.to_string(),
            key_fenced.to_string(),
        ];
        expected_keys.sort();
        assert_eq!(claimed_keys, expected_keys);
    }

    #[tokio::test]
    async fn complete_upload_never_enqueues_orphan_delete_for_foreign_observed_key() {
        let db = test_db().await;
        let pool = db.pool();
        let sha = "c".repeat(64);
        let own_reserved_key =
            "11111111-1111-4111-8111-111111111111/77777777-7777-4777-8777-777777777777.anb1";
        let foreign_current_key =
            "11111111-1111-4111-8111-111111111111/88888888-8888-4888-8888-888888888888.anb1";
        let shared_retry_key =
            "11111111-1111-4111-8111-111111111111/aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.anb1";

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, title) VALUES
               ('s-observed', 'ws1', 'Observed'),
               ('s-mismatch', 'ws1', 'Mismatch'),
               ('s-retried-current', 'ws1', 'RetriedCurrent')",
        )
        .execute(pool)
        .await
        .unwrap();

        for (att_id, sess_id, job_id) in [
            ("session-audio:s-observed", "s-observed", "job-up-observed"),
            ("session-audio:s-mismatch", "s-mismatch", "job-up-mismatch"),
            (
                "session-audio:s-retried-current",
                "s-retried-current",
                "job-up-retried-current",
            ),
        ] {
            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES (?, 'ws1', ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                           512, ?, 'local_file', '', 1, 'session_audio', 'primary')",
            )
            .bind(att_id)
            .bind(sess_id)
            .bind(&sha)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES (?, ?, 'audio.mp3', 'present')",
            )
            .bind(att_id)
            .bind(sess_id)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, phase
                 ) VALUES (?, ?, ?, 'ws1', 'upload', ?, 512, 'queued')",
            )
            .bind(job_id)
            .bind(att_id)
            .bind(sess_id)
            .bind(&sha)
            .execute(pool)
            .await
            .unwrap();
        }
        // Simulate a retried upload that still carries the shared key from a prior attempt.
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET object_key = ?, remote_object_id = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'
             WHERE id = 'job-up-retried-current'",
        )
        .bind(shared_retry_key)
        .execute(pool)
        .await
        .unwrap();

        let job_observed = claim_next_transfer_job(pool).await.unwrap().unwrap();
        let job_mismatch = claim_next_transfer_job(pool).await.unwrap().unwrap();
        let job_retried_current = claim_next_transfer_job(pool).await.unwrap().unwrap();
        assert_eq!(job_retried_current.object_key, shared_retry_key);

        assert_eq!(
            set_upload_reservation(
                pool,
                &job_observed,
                "77777777-7777-4777-8777-777777777777",
                own_reserved_key,
                UploadReservationState::Unpromoted,
            )
            .await
            .unwrap(),
            UploadStepOutcome::Proceed
        );
        assert_eq!(
            mark_transfer_phase(pool, &job_observed, AttachmentTransferPhase::Finalizing)
                .await
                .unwrap(),
            UploadStepOutcome::Proceed
        );
        assert_eq!(
            set_upload_reservation(
                pool,
                &job_mismatch,
                "99999999-9999-4999-8999-999999999999",
                "11111111-1111-4111-8111-111111111111/99999999-9999-4999-8999-999999999999.anb1",
                UploadReservationState::Unpromoted,
            )
            .await
            .unwrap(),
            UploadStepOutcome::Proceed
        );
        assert_eq!(
            mark_transfer_phase(pool, &job_mismatch, AttachmentTransferPhase::Finalizing)
                .await
                .unwrap(),
            UploadStepOutcome::Proceed
        );
        // Observing `Current` on retry clears any previously stored `object_key` on the job row so
        // an immediate opt-out before `complete_upload` cannot treat that shared key as attempt-owned.
        assert_eq!(
            set_upload_reservation(
                pool,
                &job_retried_current,
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                shared_retry_key,
                UploadReservationState::Current,
            )
            .await
            .unwrap(),
            UploadStepOutcome::Proceed
        );
        let cleared_job_key: String = sqlx::query_scalar(
            "SELECT object_key FROM attachment_transfer_jobs WHERE id = 'job-up-retried-current'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(cleared_job_key.is_empty());

        // Simulate direct retention/opt-out state change before complete_upload runs.
        sqlx::query(
            "UPDATE attachment_local_state
             SET availability = 'absent', absent_sha256 = ?
             WHERE attachment_id IN ('session-audio:s-observed', 'session-audio:s-mismatch')",
        )
        .bind(&sha)
        .execute(pool)
        .await
        .unwrap();
        assert!(
            anlg_db_app::set_attachment_cloud_sync_enabled(
                pool,
                "s-retried-current",
                "session-audio:s-retried-current",
                false,
            )
            .await
            .unwrap()
        );

        // 1. Explicit `ObservedExisting` (head or 409 retry returned another device's key).
        assert_eq!(
            complete_upload(
                pool,
                &job_observed,
                foreign_current_key,
                UploadCommitOwnership::ObservedExisting,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::AbortedWithoutOrphanDelete
        );

        // 2. Defense in depth: even if a caller passes `CreatedByAttempt`, a key different from
        //    this attempt's persisted reservation key must never be enqueued for orphan deletion.
        assert_eq!(
            complete_upload(
                pool,
                &job_mismatch,
                foreign_current_key,
                UploadCommitOwnership::CreatedByAttempt,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::AbortedWithoutOrphanDelete
        );

        // 3. Retried job observing `Current` with matching prior `job.object_key` opted out before
        //    commit must not enqueue an orphan delete for the shared key.
        assert_eq!(
            complete_upload(
                pool,
                &job_retried_current,
                shared_retry_key,
                UploadCommitOwnership::ObservedExisting,
            )
            .await
            .unwrap(),
            UploadCommitOutcome::AbortedWithoutOrphanDelete
        );

        let delete_keys: Vec<String> = sqlx::query_scalar(
            "SELECT object_key FROM attachment_transfer_jobs WHERE direction = 'delete'",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(
            delete_keys.is_empty(),
            "foreign current key, shared retried current key, and unpromoted reservation keys must not enqueue orphan deletes, got {delete_keys:?}"
        );
    }

    #[tokio::test]
    async fn upload_orphan_cleanup_requires_durable_promotion_ownership() {
        let db = test_db().await;
        let pool = db.pool();
        let sha = "e".repeat(64);
        let k_unpromoted_retire =
            "11111111-1111-4111-8111-111111111111/10000000-0000-4000-8000-000000000001.anb1";
        let k_unpromoted_optout =
            "11111111-1111-4111-8111-111111111111/10000000-0000-4000-8000-000000000002.anb1";
        let k_unpromoted_noop =
            "11111111-1111-4111-8111-111111111111/10000000-0000-4000-8000-000000000003.anb1";
        let k_promoted_retire =
            "11111111-1111-4111-8111-111111111111/20000000-0000-4000-8000-000000000001.anb1";
        let k_promoted_optout =
            "11111111-1111-4111-8111-111111111111/20000000-0000-4000-8000-000000000002.anb1";
        let k_promoted_retry_current =
            "11111111-1111-4111-8111-111111111111/20000000-0000-4000-8000-000000000003.anb1";

        let cases = [
            (
                "s-unp-retire",
                "att-unp-retire",
                "job-unp-retire",
                "10000000-0000-4000-8000-000000000001",
                k_unpromoted_retire,
                false,
            ),
            (
                "s-unp-optout",
                "att-unp-optout",
                "job-unp-optout",
                "10000000-0000-4000-8000-000000000002",
                k_unpromoted_optout,
                false,
            ),
            (
                "s-unp-noop",
                "att-unp-noop",
                "job-unp-noop",
                "10000000-0000-4000-8000-000000000003",
                k_unpromoted_noop,
                false,
            ),
            (
                "s-pro-retire",
                "att-pro-retire",
                "job-pro-retire",
                "20000000-0000-4000-8000-000000000001",
                k_promoted_retire,
                true,
            ),
            (
                "s-pro-optout",
                "att-pro-optout",
                "job-pro-optout",
                "20000000-0000-4000-8000-000000000002",
                k_promoted_optout,
                true,
            ),
            (
                "s-pro-retry-current",
                "att-pro-retry-current",
                "job-pro-retry-current",
                "20000000-0000-4000-8000-000000000003",
                k_promoted_retry_current,
                true,
            ),
        ];

        for (sess_id, att_id, job_id, _, _, _) in cases {
            sqlx::query("INSERT INTO sessions (id, workspace_id, title) VALUES (?, 'ws1', ?)")
                .bind(sess_id)
                .bind(sess_id)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES (?, 'ws1', ?, 'a.pdf', 'attachments/a.pdf', 'application/pdf',
                           256, ?, 'local_file', '', 1, 'note_upload', 'a.pdf')",
            )
            .bind(att_id)
            .bind(sess_id)
            .bind(&sha)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES (?, ?, 'attachments/a.pdf', 'present')",
            )
            .bind(att_id)
            .bind(sess_id)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, phase, next_attempt_at
                 ) VALUES (?, ?, ?, 'ws1', 'upload', ?, 256, 'queued', '2000-01-01T00:00:00.000Z')",
            )
            .bind(job_id)
            .bind(att_id)
            .bind(sess_id)
            .bind(&sha)
            .execute(pool)
            .await
            .unwrap();
        }

        let mut claimed = std::collections::HashMap::new();
        while let Some(job) = claim_next_transfer_job(pool).await.unwrap() {
            claimed.insert(job.id.clone(), job);
        }

        for (_, _, job_id, obj_id, obj_key, promoted) in cases {
            let job = claimed.get(job_id).unwrap();
            assert_eq!(
                set_upload_reservation(
                    pool,
                    job,
                    obj_id,
                    obj_key,
                    UploadReservationState::Unpromoted,
                )
                .await
                .unwrap(),
                UploadStepOutcome::Proceed
            );
            if promoted {
                assert_eq!(
                    mark_upload_promoted_by_attempt(pool, job, obj_key)
                        .await
                        .unwrap(),
                    UploadStepOutcome::Proceed
                );
            } else {
                assert_eq!(
                    mark_transfer_phase(pool, job, AttachmentTransferPhase::Transferring)
                        .await
                        .unwrap(),
                    UploadStepOutcome::Proceed
                );
            }
        }

        // 1. Unpromoted reservation enters retry_wait (e.g., transient head error), then becomes
        //    obsolete (Device B promoted K or attachment opted out/tombstoned) -> retire MUST NOT
        //    enqueue orphan delete.
        retry_transfer_job(
            pool,
            claimed.get("job-unp-retire").unwrap(),
            "transient head failure",
            "2099-01-01T00:00:00.000Z",
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE session_attachments SET cloud_sync_enabled = 0 WHERE id = 'att-unp-retire'",
        )
        .execute(pool)
        .await
        .unwrap();

        // 2. Unpromoted reservation in transferring phase opted out -> ZERO orphan delete.
        assert!(
            anlg_db_app::set_attachment_cloud_sync_enabled(
                pool,
                "s-unp-optout",
                "att-unp-optout",
                false,
            )
            .await
            .unwrap()
        );

        // 3. Unpromoted reservation claimed and completed as no-op -> ZERO orphan delete.
        sqlx::query(
            "UPDATE session_attachments
             SET deleted_at = '2026-11-30T00:00:00.000Z'
             WHERE id = 'att-unp-noop'",
        )
        .execute(pool)
        .await
        .unwrap();
        complete_without_transfer(pool, claimed.get("job-unp-noop").unwrap())
            .await
            .unwrap();

        // 4. Durably promoted upload crashes before complete_upload -> reset moves it to retry_wait
        //    -> attachment becomes obsolete -> retire MUST enqueue orphan delete and clear marker.
        retry_transfer_job(
            pool,
            claimed.get("job-pro-retire").unwrap(),
            "crash before commit",
            "2099-01-01T00:00:00.000Z",
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE session_attachments
             SET deleted_at = '2026-11-30T00:00:00.000Z'
             WHERE id = 'att-pro-retire'",
        )
        .execute(pool)
        .await
        .unwrap();

        // 5. Durably promoted upload opted out before complete_upload -> MUST enqueue orphan delete.
        assert!(
            anlg_db_app::set_attachment_cloud_sync_enabled(
                pool,
                "s-pro-optout",
                "att-pro-optout",
                false,
            )
            .await
            .unwrap()
        );

        // 6. Durably promoted upload crashes before complete_upload; on retry, server returns
        //    `Current` for K while attachment became ineligible -> set_upload_reservation MUST
        //    recognize durable promotion ownership and enqueue orphan delete.
        retry_transfer_job(
            pool,
            claimed.get("job-pro-retry-current").unwrap(),
            "crash before commit",
            "2000-01-01T00:00:00.000Z",
        )
        .await
        .unwrap();
        let retried_promoted = claim_next_transfer_job(pool).await.unwrap().unwrap();
        assert_eq!(retried_promoted.id, "job-pro-retry-current");
        sqlx::query(
            "UPDATE session_attachments
             SET cloud_sync_enabled = 0
             WHERE id = 'att-pro-retry-current'",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            set_upload_reservation(
                pool,
                &retried_promoted,
                "20000000-0000-4000-8000-000000000003",
                k_promoted_retry_current,
                UploadReservationState::Current,
            )
            .await
            .unwrap(),
            UploadStepOutcome::AbortedForCleanup
        );

        // Run retirement reconciliation for cases 1 & 4.
        reconcile_transfer_jobs(pool).await.unwrap();

        let mut delete_keys: Vec<String> = sqlx::query_scalar(
            "SELECT object_key FROM attachment_transfer_jobs
             WHERE direction = 'delete' AND phase <> 'completed'
             ORDER BY object_key",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        delete_keys.sort();
        assert_eq!(
            delete_keys,
            vec![
                k_promoted_retire.to_string(),
                k_promoted_optout.to_string(),
                k_promoted_retry_current.to_string(),
            ]
        );

        // Every completed upload job must have cleared its durable promotion marker.
        for (_, _, job_id, _, _, _) in cases {
            assert_eq!(
                anlg_db_app::get_upload_job_promoted_object_key(pool, job_id)
                    .await
                    .unwrap(),
                None,
                "{job_id} promotion marker should be cleared after completion"
            );
        }
    }

    #[tokio::test]
    async fn reconcile_transfer_jobs_clears_retention_exemption_for_synced_backup_matching_sha() {
        let db = test_db().await;
        let pool = db.pool();
        let sha_recovered = "a".repeat(64);
        let sha_other = "b".repeat(64);
        let synced_key =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444444.anb1";
        let disabled_key =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444445.anb1";
        let diff_sha_key =
            "11111111-1111-4111-8111-111111111111/44444444-4444-4444-8444-444444444446.anb1";
        let pending_delete_key =
            "11111111-1111-4111-8111-111111111111/55555555-5555-4555-8555-555555555555.anb1";

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, title) VALUES
               ('s-synced', 'ws1', 'Synced'),
               ('s-disabled', 'ws1', 'Disabled'),
               ('s-diff-sha', 'ws1', 'DiffSha'),
               ('s-pending-del', 'ws1', 'PendingDel')",
        )
        .execute(pool)
        .await
        .unwrap();

        for (sess_id, sha, obj_key, enabled) in [
            ("s-synced", &sha_recovered, synced_key, 1_i64),
            ("s-disabled", &sha_recovered, disabled_key, 0_i64),
            ("s-diff-sha", &sha_other, diff_sha_key, 1_i64),
            ("s-pending-del", &sha_recovered, pending_delete_key, 1_i64),
        ] {
            let att_id = format!("session-audio:{sess_id}");
            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES (?, 'ws1', ?, 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                           512, ?, 'private_cloud', ?, ?, 'session_audio', 'primary')",
            )
            .bind(&att_id)
            .bind(sess_id)
            .bind(sha)
            .bind(obj_key)
            .bind(enabled)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES (?, ?, 'audio.mp3', 'present')",
            )
            .bind(&att_id)
            .bind(sess_id)
            .execute(pool)
            .await
            .unwrap();
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            anlg_db_app::set_session_audio_retention_exempt(&mut tx, sess_id, &sha_recovered)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase
             ) VALUES (
               'job-del-pending', 'session-audio:s-pending-del', 's-pending-del', 'ws1', 'delete',
               ?, 512, ?, 'queued'
             )",
        )
        .bind(&sha_recovered)
        .bind(pending_delete_key)
        .execute(pool)
        .await
        .unwrap();

        reconcile_transfer_jobs(pool).await.unwrap();

        // Matching live enabled backup with no pending delete clears the exemption without
        // needing `complete_upload` to run on this device.
        assert_eq!(
            anlg_db_app::get_session_audio_retention_exempt_sha(pool, "s-synced")
                .await
                .unwrap(),
            None
        );
        // Disabled sync, mismatched SHA, and pending delete must all preserve the exemption.
        assert_eq!(
            anlg_db_app::get_session_audio_retention_exempt_sha(pool, "s-disabled")
                .await
                .unwrap(),
            Some(sha_recovered.clone())
        );
        assert_eq!(
            anlg_db_app::get_session_audio_retention_exempt_sha(pool, "s-diff-sha")
                .await
                .unwrap(),
            Some(sha_recovered.clone())
        );
        assert_eq!(
            anlg_db_app::get_session_audio_retention_exempt_sha(pool, "s-pending-del")
                .await
                .unwrap(),
            Some(sha_recovered)
        );
    }
}
