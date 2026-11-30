use sqlx::SqliteConnection;

use crate::session_audio_ops::{
    clear_session_audio_retention_exempt, clear_session_audio_retention_exempt_if_sha_differs,
};

/// Canonical SQL predicate matching a `session_audio` row whose current version
/// has been locally evicted (or has an unfinished local unlink) by audio retention.
///
/// Expects table aliases `attachment` (`session_attachments`) and `local`
/// (`attachment_local_state`).
pub const RETENTION_EVICTED_AUDIO_SQL: &str = "(
  attachment.source_type = 'session_audio'
  AND (
    COALESCE(local.availability, '') = 'absent'
    OR COALESCE(local.pending_unlink, 0) <> 0
  )
  AND COALESCE(local.absent_sha256, '') <> ''
  AND COALESCE(local.absent_sha256, '') = attachment.sha256
)";

/// Canonical SQL predicate matching an attachment whose local copy is present on disk
/// and not pending unlink.
///
/// Expects table alias `local` (`attachment_local_state`).
pub const ATTACHMENT_LOCAL_PRESENT_SQL: &str = "(
  COALESCE(local.availability, 'absent') = 'present'
  AND COALESCE(local.pending_unlink, 0) = 0
)";

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct OrphanUploadCandidate {
    pub attachment_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub expected_sha256: String,
    pub expected_size_bytes: i64,
    pub object_key: String,
}

const REPLACED_ATTACHMENT_DELETE_BY_PATH_SQL: &str =
    "INSERT OR IGNORE INTO attachment_transfer_jobs (
  id, attachment_id, session_id, workspace_id, direction,
  expected_sha256, expected_size_bytes, object_key
)
SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
  'delete', attachment.sha256, attachment.size_bytes, attachment.cloud_object_key
FROM session_attachments AS attachment
WHERE attachment.session_id = ?
  AND attachment.relative_path = ?
  AND (attachment.sha256 <> ? OR attachment.size_bytes <> ?)
  AND attachment.cloud_object_key <> ''
ORDER BY attachment.deleted_at IS NULL DESC, attachment.updated_at DESC, attachment.id
LIMIT 1";

const REPLACED_ATTACHMENT_DELETE_BY_ID_SQL: &str =
    "INSERT OR IGNORE INTO attachment_transfer_jobs (
  id, attachment_id, session_id, workspace_id, direction,
  expected_sha256, expected_size_bytes, object_key
)
SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
  'delete', attachment.sha256, attachment.size_bytes, attachment.cloud_object_key
FROM session_attachments AS attachment
WHERE attachment.session_id = ?
  AND attachment.id = ?
  AND (attachment.sha256 <> ? OR attachment.size_bytes <> ?)
  AND attachment.cloud_object_key <> ''
ORDER BY attachment.deleted_at IS NULL DESC, attachment.updated_at DESC, attachment.id
LIMIT 1";

const ATTACHMENT_UPLOAD_BY_PATH_SQL: &str = "INSERT OR IGNORE INTO attachment_transfer_jobs (
  id, attachment_id, session_id, workspace_id, direction,
  expected_sha256, expected_size_bytes
)
SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
  'upload', attachment.sha256, attachment.size_bytes
FROM session_attachments AS attachment
JOIN attachment_local_state AS local
  ON local.attachment_id = attachment.id
  AND local.availability = 'present'
  AND local.pending_unlink = 0
WHERE attachment.session_id = ?
  AND attachment.relative_path = ?
  AND attachment.cloud_sync_enabled = 1
  AND attachment.cloud_object_key = ''
  AND attachment.deleted_at IS NULL
ORDER BY attachment.updated_at DESC, attachment.id
LIMIT 1";

const ATTACHMENT_UPLOAD_BY_ID_SQL: &str = "INSERT OR IGNORE INTO attachment_transfer_jobs (
  id, attachment_id, session_id, workspace_id, direction,
  expected_sha256, expected_size_bytes
)
SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
  'upload', attachment.sha256, attachment.size_bytes
FROM session_attachments AS attachment
JOIN attachment_local_state AS local
  ON local.attachment_id = attachment.id
  AND local.availability = 'present'
  AND local.pending_unlink = 0
WHERE attachment.session_id = ?
  AND attachment.id = ?
  AND attachment.cloud_sync_enabled = 1
  AND attachment.cloud_object_key = ''
  AND attachment.deleted_at IS NULL
ORDER BY attachment.updated_at DESC, attachment.id
LIMIT 1";

pub async fn enqueue_replaced_attachment_delete_by_path(
    conn: &mut SqliteConnection,
    job_id: &str,
    session_id: &str,
    relative_path: &str,
    next_sha256: &str,
    next_size_bytes: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(REPLACED_ATTACHMENT_DELETE_BY_PATH_SQL)
        .bind(job_id)
        .bind(session_id)
        .bind(relative_path)
        .bind(next_sha256)
        .bind(next_size_bytes)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_replaced_attachment_delete_by_id(
    conn: &mut SqliteConnection,
    job_id: &str,
    session_id: &str,
    attachment_id: &str,
    next_sha256: &str,
    next_size_bytes: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(REPLACED_ATTACHMENT_DELETE_BY_ID_SQL)
        .bind(job_id)
        .bind(session_id)
        .bind(attachment_id)
        .bind(next_sha256)
        .bind(next_size_bytes)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

#[allow(clippy::too_many_arguments)]
pub async fn update_note_attachment(
    conn: &mut SqliteConnection,
    filename: &str,
    content_type: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: &str,
    session_id: &str,
    relative_path: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE session_attachments
        SET
          filename = ?,
          content_type = ?,
          size_bytes = ?,
          cloud_object_key = CASE
            WHEN session_attachments.sha256 = ?
              AND session_attachments.size_bytes = ? THEN cloud_object_key
            ELSE ''
          END,
          storage_kind = CASE
            WHEN session_attachments.sha256 = ?
              AND session_attachments.size_bytes = ? THEN storage_kind
            ELSE 'local_file'
          END,
          sha256 = ?,
          source_type = 'note_upload',
          source_id = ?,
          updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
          deleted_at = NULL
        WHERE id = (
          SELECT attachment.id
          FROM session_attachments AS attachment
          JOIN sessions AS session
            ON session.id = attachment.session_id
            AND session.deleted_at IS NULL
          WHERE attachment.session_id = ?
            AND attachment.relative_path = ?
          ORDER BY attachment.deleted_at IS NULL DESC,
            attachment.updated_at DESC,
            attachment.id
          LIMIT 1
        )",
    )
    .bind(filename)
    .bind(content_type)
    .bind(size_bytes)
    .bind(sha256)
    .bind(size_bytes)
    .bind(sha256)
    .bind(size_bytes)
    .bind(sha256)
    .bind(source_id)
    .bind(session_id)
    .bind(relative_path)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_note_attachment(
    conn: &mut SqliteConnection,
    id: &str,
    filename: &str,
    relative_path: &str,
    content_type: &str,
    size_bytes: i64,
    sha256: &str,
    source_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO session_attachments (
          id,
          workspace_id,
          session_id,
          filename,
          relative_path,
          content_type,
          size_bytes,
          sha256,
          storage_kind,
          cloud_object_key,
          source_type,
          source_id,
          metadata_json
        )
        SELECT
          ?,
          session.workspace_id,
          session.id,
          ?,
          ?,
          ?,
          ?,
          ?,
          'local_file',
          '',
          'note_upload',
          ?,
          '{}'
        FROM sessions AS session
        WHERE session.id = ?
          AND session.deleted_at IS NULL
          AND NOT EXISTS (
            SELECT 1
            FROM session_attachments AS attachment
            WHERE attachment.session_id = session.id
              AND attachment.relative_path = ?
              AND attachment.deleted_at IS NULL
          )",
    )
    .bind(id)
    .bind(filename)
    .bind(relative_path)
    .bind(content_type)
    .bind(size_bytes)
    .bind(sha256)
    .bind(source_id)
    .bind(session_id)
    .bind(relative_path)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

pub async fn upsert_attachment_local_state_by_path(
    conn: &mut SqliteConnection,
    session_id: &str,
    relative_path: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO attachment_local_state (
          attachment_id,
          session_id,
          relative_path,
          availability,
          absent_sha256,
          pending_unlink,
          updated_at
        )
        SELECT
          attachment.id,
          attachment.session_id,
          attachment.relative_path,
          'present',
          '',
          0,
          strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        FROM session_attachments AS attachment
        WHERE attachment.session_id = ?
          AND attachment.relative_path = ?
          AND attachment.deleted_at IS NULL
        ORDER BY attachment.updated_at DESC, attachment.id
        LIMIT 1
        ON CONFLICT(attachment_id) DO UPDATE SET
          session_id = excluded.session_id,
          relative_path = excluded.relative_path,
          availability = excluded.availability,
          absent_sha256 = '',
          pending_unlink = 0,
          updated_at = excluded.updated_at",
    )
    .bind(session_id)
    .bind(relative_path)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

pub async fn upsert_attachment_local_state_by_id(
    conn: &mut SqliteConnection,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO attachment_local_state (
          attachment_id,
          session_id,
          relative_path,
          availability,
          absent_sha256,
          pending_unlink,
          updated_at
        )
        SELECT
          attachment.id,
          attachment.session_id,
          attachment.relative_path,
          'present',
          '',
          0,
          strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        FROM session_attachments AS attachment
        WHERE attachment.id = ?
          AND attachment.session_id = ?
          AND attachment.deleted_at IS NULL
        ON CONFLICT(attachment_id) DO UPDATE SET
          session_id = excluded.session_id,
          relative_path = excluded.relative_path,
          availability = excluded.availability,
          absent_sha256 = '',
          pending_unlink = 0,
          updated_at = excluded.updated_at",
    )
    .bind(attachment_id)
    .bind(session_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_attachment_upload_by_path(
    conn: &mut SqliteConnection,
    job_id: &str,
    session_id: &str,
    relative_path: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(ATTACHMENT_UPLOAD_BY_PATH_SQL)
        .bind(job_id)
        .bind(session_id)
        .bind(relative_path)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_attachment_upload_by_id(
    conn: &mut SqliteConnection,
    job_id: &str,
    session_id: &str,
    attachment_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(ATTACHMENT_UPLOAD_BY_ID_SQL)
        .bind(job_id)
        .bind(session_id)
        .bind(attachment_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

#[allow(clippy::too_many_arguments)]
pub async fn update_session_audio_attachment(
    conn: &mut SqliteConnection,
    filename: &str,
    content_type: &str,
    size_bytes: i64,
    sha256: &str,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE session_attachments
        SET
          filename = ?,
          relative_path = ?,
          content_type = ?,
          size_bytes = ?,
          cloud_object_key = CASE
            WHEN session_attachments.sha256 = ?
              AND session_attachments.size_bytes = ? THEN cloud_object_key
            ELSE ''
          END,
          storage_kind = CASE
            WHEN session_attachments.sha256 = ?
              AND session_attachments.size_bytes = ? THEN storage_kind
            ELSE 'local_file'
          END,
          sha256 = ?,
          source_type = 'session_audio',
          source_id = 'primary',
          metadata_json = json_set(
            CASE
              WHEN json_valid(metadata_json) THEN metadata_json
              ELSE '{}'
            END,
            '$.transcript_status',
            'processing'
          ),
          updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
          deleted_at = NULL
        WHERE id = ?
          AND session_id = ?
          AND EXISTS (
            SELECT 1
            FROM sessions AS session
            WHERE session.id = ?
              AND session.deleted_at IS NULL
          )",
    )
    .bind(filename)
    .bind(filename)
    .bind(content_type)
    .bind(size_bytes)
    .bind(sha256)
    .bind(size_bytes)
    .bind(sha256)
    .bind(size_bytes)
    .bind(sha256)
    .bind(attachment_id)
    .bind(session_id)
    .bind(session_id)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() > 0 {
        clear_session_audio_retention_exempt_if_sha_differs(conn, session_id, sha256).await?;
    }
    Ok(result.rows_affected())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_session_audio_attachment(
    conn: &mut SqliteConnection,
    attachment_id: &str,
    filename: &str,
    content_type: &str,
    size_bytes: i64,
    sha256: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO session_attachments (
          id,
          workspace_id,
          session_id,
          filename,
          relative_path,
          content_type,
          size_bytes,
          sha256,
          storage_kind,
          cloud_object_key,
          source_type,
          source_id,
          metadata_json
        )
        SELECT
          ?,
          session.workspace_id,
          session.id,
          ?,
          ?,
          ?,
          ?,
          ?,
          'local_file',
          '',
          'session_audio',
          'primary',
          json_object('transcript_status', 'processing')
        FROM sessions AS session
        WHERE session.id = ?
          AND session.deleted_at IS NULL
          AND NOT EXISTS (
            SELECT 1
            FROM session_attachments AS attachment
            WHERE attachment.id = ?
          )",
    )
    .bind(attachment_id)
    .bind(filename)
    .bind(filename)
    .bind(content_type)
    .bind(size_bytes)
    .bind(sha256)
    .bind(session_id)
    .bind(attachment_id)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() > 0 {
        clear_session_audio_retention_exempt_if_sha_differs(conn, session_id, sha256).await?;
    }
    Ok(result.rows_affected())
}

pub async fn set_attachment_cloud_sync_flag(
    conn: &mut SqliteConnection,
    enabled: i64,
    now: &str,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE session_attachments
        SET cloud_sync_enabled = ?, updated_at = ?
        WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
    )
    .bind(enabled)
    .bind(now)
    .bind(attachment_id)
    .bind(session_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

const CATALOGED_DELETE_JOB_SQL: &str = "EXISTS (
  SELECT 1
  FROM session_attachments AS attachment
  WHERE attachment.id = attachment_transfer_jobs.attachment_id
    AND attachment.session_id = attachment_transfer_jobs.session_id
    AND attachment.workspace_id = attachment_transfer_jobs.workspace_id
    AND attachment.deleted_at IS NULL
    AND attachment.cloud_object_key <> ''
    AND attachment.cloud_object_key = attachment_transfer_jobs.object_key
)";

pub async fn complete_attachment_delete_jobs(
    conn: &mut SqliteConnection,
    now: &str,
    attachment_id: &str,
) -> Result<u64, sqlx::Error> {
    // Only complete delete jobs targeting the attachment's currently cataloged `cloud_object_key`.
    // Orphan delete jobs for unattached/reserved object keys are the sole record capable of
    // deleting those remote objects and must survive re-enable.
    let sql = format!(
        "UPDATE attachment_transfer_jobs
        SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
        WHERE attachment_id = ?
          AND direction IN ('delete')
          AND phase IN ('queued', 'retry_wait', 'failed')
          AND (attempt_count = 0 OR phase = 'failed')
          AND {CATALOGED_DELETE_JOB_SQL}"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(now)
        .bind(attachment_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn complete_failed_attachment_delete_jobs(
    conn: &mut SqliteConnection,
    now: &str,
    attachment_id: &str,
) -> Result<u64, sqlx::Error> {
    // Only complete failed delete jobs for the cataloged `cloud_object_key` (which
    // `enqueue_attachment_delete_job_disabled` recreates). Failed orphan delete jobs for reserved
    // keys are recreated separately so opt-out retries never strand them.
    let sql = format!(
        "UPDATE attachment_transfer_jobs
        SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
        WHERE attachment_id = ?
          AND direction = 'delete'
          AND phase = 'failed'
          AND {CATALOGED_DELETE_JOB_SQL}"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(now)
        .bind(attachment_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

async fn requeue_failed_orphan_delete_jobs(
    conn: &mut SqliteConnection,
    now: &str,
    attachment_id: &str,
) -> Result<u64, sqlx::Error> {
    let select_sql = format!(
        "SELECT attachment_id, session_id, workspace_id,
                expected_sha256, expected_size_bytes, object_key
         FROM attachment_transfer_jobs
         WHERE attachment_id = ?
           AND direction = 'delete'
           AND phase = 'failed'
           AND object_key <> ''
           AND NOT {CATALOGED_DELETE_JOB_SQL}
         ORDER BY created_at, id"
    );
    let failed_orphans =
        sqlx::query_as::<_, OrphanUploadCandidate>(sqlx::AssertSqlSafe(select_sql))
            .bind(attachment_id)
            .fetch_all(&mut *conn)
            .await?;
    if failed_orphans.is_empty() {
        return Ok(0);
    }

    let complete_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed', cache_id = '', completed_at = ?, updated_at = ?, last_error = ''
         WHERE attachment_id = ?
           AND direction = 'delete'
           AND phase = 'failed'
           AND object_key <> ''
           AND NOT {CATALOGED_DELETE_JOB_SQL}"
    );
    sqlx::query(sqlx::AssertSqlSafe(complete_sql))
        .bind(now)
        .bind(now)
        .bind(attachment_id)
        .execute(&mut *conn)
        .await?;

    let mut recreated = 0_u64;
    for candidate in failed_orphans {
        recreated = recreated.saturating_add(
            enqueue_orphan_upload_delete(
                conn,
                &uuid::Uuid::new_v4().to_string(),
                &candidate.attachment_id,
                &candidate.session_id,
                &candidate.workspace_id,
                &candidate.expected_sha256,
                candidate.expected_size_bytes,
                &candidate.object_key,
            )
            .await?,
        );
    }
    Ok(recreated)
}

/// Schedules deletion of a reserved or uploaded private-cloud object that will not be
/// attached to any live, sync-enabled `session_attachments` row.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_orphan_upload_delete(
    conn: &mut SqliteConnection,
    job_id: &str,
    attachment_id: &str,
    session_id: &str,
    workspace_id: &str,
    expected_sha256: &str,
    expected_size_bytes: i64,
    object_key: &str,
) -> Result<u64, sqlx::Error> {
    if object_key.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key
         )
         SELECT ?, ?, ?, ?, 'delete', ?, ?, ?
         WHERE NOT EXISTS (
           SELECT 1
           FROM session_attachments AS attachment
           WHERE attachment.id = ?
             AND attachment.session_id = ?
             AND attachment.workspace_id = ?
             AND attachment.sha256 = ?
             AND attachment.size_bytes = ?
             AND attachment.cloud_object_key = ?
             AND attachment.cloud_sync_enabled = 1
             AND attachment.deleted_at IS NULL
         )",
    )
    .bind(job_id)
    .bind(attachment_id)
    .bind(session_id)
    .bind(workspace_id)
    .bind(expected_sha256)
    .bind(expected_size_bytes)
    .bind(object_key)
    .bind(attachment_id)
    .bind(session_id)
    .bind(workspace_id)
    .bind(expected_sha256)
    .bind(expected_size_bytes)
    .bind(object_key)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

pub async fn complete_attachment_upload_download_jobs(
    conn: &mut SqliteConnection,
    now: &str,
    attachment_id: &str,
) -> Result<u64, sqlx::Error> {
    // Schedule cleanup for any in-flight or retried upload that already reserved a remote
    // object before fencing it, so opting out never orphans a private-cloud object.
    let orphan_uploads = sqlx::query_as::<_, OrphanUploadCandidate>(
        "SELECT attachment_id, session_id, workspace_id,
                expected_sha256, expected_size_bytes, object_key
         FROM attachment_transfer_jobs
         WHERE attachment_id = ?
           AND direction = 'upload'
           AND phase <> 'completed'
           AND object_key <> ''
         ORDER BY created_at, id",
    )
    .bind(attachment_id)
    .fetch_all(&mut *conn)
    .await?;
    for candidate in orphan_uploads {
        enqueue_orphan_upload_delete(
            conn,
            &uuid::Uuid::new_v4().to_string(),
            &candidate.attachment_id,
            &candidate.session_id,
            &candidate.workspace_id,
            &candidate.expected_sha256,
            candidate.expected_size_bytes,
            &candidate.object_key,
        )
        .await?;
    }

    let sql = format!(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed',
             attempt_count = attempt_count + 1,
             cache_id = '',
             completed_at = ?,
             updated_at = ?,
             last_error = ''
         WHERE attachment_id = ?
           AND phase <> 'completed'
           AND (
             direction = 'upload'
             OR (
               direction = 'download'
               AND (
                 phase IN ('queued', 'retry_wait', 'failed')
                 OR EXISTS (
                   SELECT 1
                   FROM session_attachments AS attachment
                   LEFT JOIN attachment_local_state AS local
                     ON local.attachment_id = attachment.id
                   WHERE attachment.id = attachment_transfer_jobs.attachment_id
                     AND {RETENTION_EVICTED_AUDIO_SQL}
                 )
               )
             )
           )"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(now)
        .bind(attachment_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_attachment_download_job_enabled(
    conn: &mut SqliteConnection,
    job_id: &str,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let sql = format!(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
          id,
          attachment_id,
          session_id,
          workspace_id,
          direction,
          expected_sha256,
          expected_size_bytes,
          object_key
        )
        SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
          'download', attachment.sha256, attachment.size_bytes,
          attachment.cloud_object_key
        FROM session_attachments AS attachment
        LEFT JOIN attachment_local_state AS local
          ON local.attachment_id = attachment.id
        WHERE attachment.id = ?
          AND attachment.session_id = ?
          AND attachment.cloud_sync_enabled = 1
          AND attachment.cloud_object_key <> ''
          AND attachment.deleted_at IS NULL
          AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
          AND NOT {RETENTION_EVICTED_AUDIO_SQL}"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(attachment_id)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_attachment_download_job_disabled(
    conn: &mut SqliteConnection,
    job_id: &str,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let sql = format!(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
          id,
          attachment_id,
          session_id,
          workspace_id,
          direction,
          expected_sha256,
          expected_size_bytes,
          object_key
        )
        SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
          'download', attachment.sha256, attachment.size_bytes,
          attachment.cloud_object_key
        FROM session_attachments AS attachment
        LEFT JOIN attachment_local_state AS local
          ON local.attachment_id = attachment.id
        WHERE attachment.id = ?
          AND attachment.session_id = ?
          AND attachment.cloud_sync_enabled = 0
          AND attachment.cloud_object_key <> ''
          AND attachment.deleted_at IS NULL
          AND NOT {ATTACHMENT_LOCAL_PRESENT_SQL}
          AND NOT {RETENTION_EVICTED_AUDIO_SQL}"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(attachment_id)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn enqueue_attachment_delete_job_disabled(
    conn: &mut SqliteConnection,
    job_id: &str,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let sql = format!(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
          id,
          attachment_id,
          session_id,
          workspace_id,
          direction,
          expected_sha256,
          expected_size_bytes,
          object_key
        )
        SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
          'delete', attachment.sha256, attachment.size_bytes,
          attachment.cloud_object_key
        FROM session_attachments AS attachment
        JOIN attachment_local_state AS local
          ON local.attachment_id = attachment.id
        WHERE attachment.id = ?
          AND attachment.session_id = ?
          AND attachment.cloud_sync_enabled = 0
          AND attachment.cloud_object_key <> ''
          AND attachment.deleted_at IS NULL
          AND {ATTACHMENT_LOCAL_PRESENT_SQL}
          AND NOT {RETENTION_EVICTED_AUDIO_SQL}"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(attachment_id)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub async fn set_attachment_cloud_sync_enabled(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    attachment_id: &str,
    enabled: bool,
) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let now: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
        .fetch_one(&mut *transaction)
        .await?;
    let updated = set_attachment_cloud_sync_enabled_in_tx(
        &mut transaction,
        session_id,
        attachment_id,
        enabled,
        &now,
    )
    .await?;
    transaction.commit().await?;
    Ok(updated)
}

pub async fn set_attachment_cloud_sync_enabled_at(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    attachment_id: &str,
    enabled: bool,
    now: &str,
) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let updated = set_attachment_cloud_sync_enabled_in_tx(
        &mut transaction,
        session_id,
        attachment_id,
        enabled,
        now,
    )
    .await?;
    transaction.commit().await?;
    Ok(updated)
}

async fn set_attachment_cloud_sync_enabled_in_tx(
    conn: &mut SqliteConnection,
    session_id: &str,
    attachment_id: &str,
    enabled: bool,
    now: &str,
) -> Result<bool, sqlx::Error> {
    let updated =
        set_attachment_cloud_sync_flag(conn, i64::from(enabled), now, attachment_id, session_id)
            .await?;
    if updated != 1 {
        return Ok(false);
    }

    if enabled {
        complete_attachment_delete_jobs(conn, now, attachment_id).await?;
        requeue_failed_orphan_delete_jobs(conn, now, attachment_id).await?;
        enqueue_attachment_upload_by_id(
            conn,
            &uuid::Uuid::new_v4().to_string(),
            session_id,
            attachment_id,
        )
        .await?;
        enqueue_attachment_download_job_enabled(
            conn,
            &uuid::Uuid::new_v4().to_string(),
            attachment_id,
            session_id,
        )
        .await?;
    } else {
        complete_failed_attachment_delete_jobs(conn, now, attachment_id).await?;
        requeue_failed_orphan_delete_jobs(conn, now, attachment_id).await?;
        complete_attachment_upload_download_jobs(conn, now, attachment_id).await?;
        enqueue_attachment_download_job_disabled(
            conn,
            &uuid::Uuid::new_v4().to_string(),
            attachment_id,
            session_id,
        )
        .await?;
        enqueue_attachment_delete_job_disabled(
            conn,
            &uuid::Uuid::new_v4().to_string(),
            attachment_id,
            session_id,
        )
        .await?;
    }

    Ok(true)
}

pub async fn tombstone_session_audio_attachment(
    conn: &mut SqliteConnection,
    attachment_id: &str,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE session_attachments
        SET
          updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
          deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        WHERE id = ?
          AND session_id = ?
          AND deleted_at IS NULL",
    )
    .bind(attachment_id)
    .bind(session_id)
    .execute(&mut *conn)
    .await?;
    clear_session_audio_retention_exempt(conn, session_id).await?;
    Ok(result.rows_affected())
}
