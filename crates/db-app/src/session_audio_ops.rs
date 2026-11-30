use sqlx::{SqliteConnection, SqlitePool};

use crate::CAPTURE_LIFECYCLE_SETTING_PREFIX;
use crate::attachment_ops::{
    OrphanUploadCandidate, UPLOAD_JOB_PROMOTED_BY_ATTEMPT_SQL, enqueue_orphan_upload_delete,
};

const SESSION_AUDIO_ATTACHMENT_PREFIX: &str = "session-audio:";
pub const SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX: &str = "session_audio_retention_exempt:";

pub fn session_audio_retention_exempt_setting_id(session_id: &str) -> String {
    format!("{SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX}{session_id}")
}

/// Persists a durable device-local retention exemption for a recovered `(session_id, sha256)`
/// primary recording version so retention sweeps do not delete the only remaining copy.
pub async fn set_session_audio_retention_exempt(
    conn: &mut SqliteConnection,
    session_id: &str,
    sha256: &str,
) -> Result<u64, sqlx::Error> {
    if session_id.is_empty() || sha256.is_empty() {
        return Ok(0);
    }
    let id = session_audio_retention_exempt_setting_id(session_id);
    let result = sqlx::query(
        "INSERT INTO app_settings (id, value_json, updated_at)
         VALUES (?, json_object('sha256', ?), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(id) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
    )
    .bind(id)
    .bind(sha256)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// Clears any durable retention exemption for `session_id`.
pub async fn clear_session_audio_retention_exempt(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    if session_id.is_empty() {
        return Ok(0);
    }
    let id = session_audio_retention_exempt_setting_id(session_id);
    let result = sqlx::query("DELETE FROM app_settings WHERE id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

/// Clears any durable retention exemption for `session_id` whose exempt SHA-256 differs from
/// `sha256` (for example when the session's primary audio is replaced by a different recording).
pub async fn clear_session_audio_retention_exempt_if_sha_differs(
    conn: &mut SqliteConnection,
    session_id: &str,
    sha256: &str,
) -> Result<u64, sqlx::Error> {
    if session_id.is_empty() {
        return Ok(0);
    }
    let id = session_audio_retention_exempt_setting_id(session_id);
    let result = sqlx::query(
        "DELETE FROM app_settings
         WHERE id = ?
           AND (
             NOT json_valid(value_json)
             OR json_type(value_json, '$.sha256') <> 'text'
             OR json_extract(value_json, '$.sha256') <> ?
           )",
    )
    .bind(id)
    .bind(sha256)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// Clears a durable retention exemption for `(session_id, sha256)` once a fresh cloud backup for
/// that exact primary `session_audio` version is confirmed in `session_attachments`.
pub async fn clear_session_audio_retention_exempt_if_backed_up(
    conn: &mut SqliteConnection,
    attachment_id: &str,
    session_id: &str,
    sha256: &str,
) -> Result<u64, sqlx::Error> {
    if attachment_id.is_empty() || session_id.is_empty() || sha256.is_empty() {
        return Ok(0);
    }
    let id = session_audio_retention_exempt_setting_id(session_id);
    let result = sqlx::query(
        "DELETE FROM app_settings
         WHERE id = ?
           AND json_valid(value_json)
           AND json_type(value_json, '$.sha256') = 'text'
           AND json_extract(value_json, '$.sha256') = ?
           AND EXISTS (
             SELECT 1
             FROM session_attachments AS attachment
             WHERE attachment.id = ?
               AND attachment.session_id = ?
               AND attachment.source_type = 'session_audio'
               AND attachment.source_id = 'primary'
               AND attachment.sha256 = ?
               AND attachment.cloud_object_key <> ''
               AND attachment.deleted_at IS NULL
           )",
    )
    .bind(id)
    .bind(sha256)
    .bind(attachment_id)
    .bind(session_id)
    .bind(sha256)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// Clears durable retention exemptions for sessions whose live primary `session_audio`
/// attachment has `cloud_sync_enabled = 1`, a non-empty `cloud_object_key` matching the
/// exact exempt `sha256`, and no pending delete job targeting that `cloud_object_key`.
pub async fn reconcile_backed_up_session_audio_retention_exemptions(
    conn: &mut SqliteConnection,
) -> Result<u64, sqlx::Error> {
    let prefix = SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX;
    let prefix_len = i64::try_from(prefix.len()).unwrap_or(0);
    let result = sqlx::query(
        "DELETE FROM app_settings
         WHERE id GLOB ?1
           AND json_valid(value_json)
           AND json_type(value_json, '$.sha256') = 'text'
           AND json_extract(value_json, '$.sha256') <> ''
           AND EXISTS (
             SELECT 1
             FROM session_attachments AS attachment
             WHERE attachment.session_id = substr(app_settings.id, ?2 + 1)
               AND attachment.source_type = 'session_audio'
               AND attachment.source_id = 'primary'
               AND attachment.deleted_at IS NULL
               AND attachment.cloud_sync_enabled = 1
               AND attachment.cloud_object_key <> ''
               AND attachment.sha256 = json_extract(app_settings.value_json, '$.sha256')
               AND NOT EXISTS (
                 SELECT 1
                 FROM attachment_transfer_jobs AS job
                 WHERE job.direction = 'delete'
                   AND job.phase <> 'completed'
                   AND job.object_key = attachment.cloud_object_key
               )
           )",
    )
    .bind(format!("{prefix}*"))
    .bind(prefix_len)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// Returns the retention-exempt recording SHA-256 for `session_id`, if one is stored.
pub async fn get_session_audio_retention_exempt_sha(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    if session_id.is_empty() {
        return Ok(None);
    }
    let id = session_audio_retention_exempt_setting_id(session_id);
    sqlx::query_scalar(
        "SELECT NULLIF(json_extract(value_json, '$.sha256'), '')
         FROM app_settings
         WHERE id = ?
           AND json_valid(value_json)
           AND json_type(value_json, '$.sha256') = 'text'
         LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(Option::flatten)
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionAudioRetentionCandidate {
    pub session_id: String,
    pub created_at_ms: Option<i64>,
    pub has_words: bool,
}

pub async fn get_app_setting_json(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
}

macro_rules! session_audio_retention_candidates_sql {
    ($tail:literal) => {
        concat!(
            "SELECT
           session.id AS session_id,
           CAST(round((julianday(session.created_at) - 2440587.5) * 86400000.0) AS INTEGER)
             AS created_at_ms,
           EXISTS(
             SELECT 1
             FROM transcripts AS transcript
             WHERE transcript.session_id = session.id
               AND transcript.deleted_at IS NULL
               AND json_valid(transcript.words_json)
               AND json_array_length(transcript.words_json) > 0
           ) AS has_words
         FROM sessions AS session
         WHERE session.deleted_at IS NULL
           AND NOT EXISTS(
             SELECT 1
             FROM session_attachments AS audio
             WHERE audio.session_id = session.id
               AND audio.source_type = 'session_audio'
               AND audio.source_id = 'primary'
               AND audio.deleted_at IS NULL
               AND json_valid(audio.metadata_json)
               AND json_extract(audio.metadata_json, '$.transcript_status') = 'processing'
           )
           AND NOT EXISTS(
             SELECT 1
             FROM app_settings AS capture
             WHERE capture.id = ? || session.id
           )
           AND NOT EXISTS(
             SELECT 1
             FROM session_attachments AS audio
             JOIN app_settings AS exempt
               ON exempt.id = ? || session.id
             WHERE audio.session_id = session.id
               AND audio.source_type = 'session_audio'
               AND audio.source_id = 'primary'
               AND audio.deleted_at IS NULL
               AND audio.sha256 <> ''
               AND json_valid(exempt.value_json)
               AND json_type(exempt.value_json, '$.sha256') = 'text'
               AND json_extract(exempt.value_json, '$.sha256') = audio.sha256
           ) ",
            $tail
        )
    };
}

/// Live sessions whose local audio is not held by transcript processing, a
/// pending capture lifecycle marker, or a durable retention exemption.
pub async fn list_session_audio_retention_candidates(
    pool: &SqlitePool,
) -> Result<Vec<SessionAudioRetentionCandidate>, sqlx::Error> {
    sqlx::query_as(session_audio_retention_candidates_sql!(
        "ORDER BY session.created_at, session.id"
    ))
    .bind(CAPTURE_LIFECYCLE_SETTING_PREFIX)
    .bind(SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX)
    .fetch_all(pool)
    .await
}

pub async fn get_session_audio_retention_candidate(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<SessionAudioRetentionCandidate>, sqlx::Error> {
    sqlx::query_as(session_audio_retention_candidates_sql!(
        "AND session.id = ?"
    ))
    .bind(CAPTURE_LIFECYCLE_SETTING_PREFIX)
    .bind(SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX)
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionAudioEvictionState {
    pub catalog_sha256: String,
    pub deleted: bool,
    pub local_present: bool,
    pub absent_sha256: String,
    pub pending_unlink: bool,
}

/// Reads the current catalog and local-state eviction metadata for a session's
/// primary audio attachment, if one is cataloged.
pub async fn get_session_audio_eviction_state(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<SessionAudioEvictionState>, sqlx::Error> {
    sqlx::query_as(
        "SELECT
           attachment.sha256 AS catalog_sha256,
           attachment.deleted_at IS NOT NULL AS deleted,
           COALESCE(local.availability, '') = 'present' AS local_present,
           COALESCE(local.absent_sha256, '') AS absent_sha256,
           COALESCE(local.pending_unlink, 0) != 0 AS pending_unlink
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE attachment.session_id = ?
           AND attachment.source_type = 'session_audio'
           AND attachment.source_id = 'primary'
         ORDER BY attachment.updated_at DESC, attachment.id
         LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

/// Sessions whose primary audio attachment is tombstoned or has an unfinished
/// local unlink that may still exist on this device.
pub async fn list_logically_deleted_session_audio(
    pool: &SqlitePool,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT attachment.session_id
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE attachment.source_type = 'session_audio'
           AND attachment.source_id = 'primary'
           AND (
             (
               attachment.deleted_at IS NOT NULL
               AND (
                 COALESCE(local.availability, 'present') != 'absent'
                 OR COALESCE(local.pending_unlink, 0) != 0
               )
             )
             OR COALESCE(local.pending_unlink, 0) != 0
           )
         ORDER BY attachment.session_id",
    )
    .fetch_all(pool)
    .await
}

pub async fn session_audio_is_logically_deleted(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1
           FROM session_attachments AS attachment
           LEFT JOIN attachment_local_state AS local
             ON local.attachment_id = attachment.id
           WHERE attachment.session_id = ?
             AND attachment.source_type = 'session_audio'
             AND attachment.source_id = 'primary'
             AND (
               (
                 attachment.deleted_at IS NOT NULL
                 AND (
                   COALESCE(local.availability, 'present') != 'absent'
                   OR COALESCE(local.pending_unlink, 0) != 0
                 )
               )
               OR COALESCE(local.pending_unlink, 0) != 0
             )
         )",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await
}

/// The session has transcript words and no primary audio transcription in progress.
pub async fn session_audio_is_processed(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT
           EXISTS(
             SELECT 1
             FROM transcripts
             WHERE session_id = ?
               AND deleted_at IS NULL
               AND json_valid(words_json)
               AND json_array_length(words_json) > 0
           )
           AND NOT EXISTS(
             SELECT 1
             FROM session_attachments
             WHERE session_id = ?
               AND source_type = 'session_audio'
               AND source_id = 'primary'
               AND deleted_at IS NULL
               AND json_valid(metadata_json)
               AND json_extract(metadata_json, '$.transcript_status') = 'processing'
           )",
    )
    .bind(session_id)
    .bind(session_id)
    .fetch_one(pool)
    .await
}

async fn record_session_audio_absence(
    pool: &SqlitePool,
    session_id: &str,
    expected_sha256: &str,
    pending_unlink: bool,
) -> Result<bool, sqlx::Error> {
    let attachment_id = session_audio_attachment_id(session_id);
    let pending_flag = i64::from(pending_unlink);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Only record a versioned absence marker for the specific version selected for eviction,
    // never overwriting an earlier eviction marker with a newer replacement catalog hash on an
    // empty/stale sweep and never suppressing future recordings on text-only notes.
    let marked = sqlx::query(
        "INSERT INTO attachment_local_state (
           attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink, updated_at
         )
         SELECT
           attachment.id,
           attachment.session_id,
           attachment.relative_path,
           'absent',
           ?2,
           ?3,
           strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM session_attachments AS attachment
         WHERE attachment.session_id = ?1
           AND attachment.source_type = 'session_audio'
           AND attachment.source_id = 'primary'
           AND (
             (
               ?2 <> ''
               AND (
                 attachment.sha256 = ?2
                 OR attachment.sha256 = ''
                 OR attachment.deleted_at IS NOT NULL
                 OR EXISTS (
                   SELECT 1
                   FROM attachment_local_state AS existing
                   WHERE existing.attachment_id = attachment.id
                     AND (
                       existing.availability = 'present'
                       OR existing.absent_sha256 = ?2
                     )
                 )
               )
             )
             OR (
               ?2 = ''
               AND attachment.sha256 = ''
               AND (
                 attachment.deleted_at IS NOT NULL
                 OR NOT EXISTS (
                   SELECT 1
                   FROM attachment_local_state AS existing
                   WHERE existing.attachment_id = attachment.id
                     AND existing.availability = 'absent'
                     AND existing.absent_sha256 <> ''
                 )
               )
             )
           )
         ON CONFLICT(attachment_id) DO UPDATE SET
           session_id = excluded.session_id,
           relative_path = excluded.relative_path,
           availability = excluded.availability,
           absent_sha256 = excluded.absent_sha256,
           pending_unlink = excluded.pending_unlink,
           updated_at = excluded.updated_at
         WHERE attachment_local_state.availability != excluded.availability
            OR attachment_local_state.absent_sha256 != excluded.absent_sha256
            OR attachment_local_state.pending_unlink != excluded.pending_unlink
            OR attachment_local_state.relative_path != excluded.relative_path",
    )
    .bind(session_id)
    .bind(expected_sha256)
    .bind(pending_flag)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Schedule cleanup only for matching uploads whose object key was durably promoted by this
    // attempt; unpromoted reservation keys may be shared across devices and rely on server GC.
    let select_orphans_sql = format!(
        "SELECT job.attachment_id, job.session_id, job.workspace_id,
                job.expected_sha256, job.expected_size_bytes, job.object_key
         FROM attachment_transfer_jobs AS job
         WHERE job.session_id = ?1
           AND job.direction = 'upload'
           AND job.phase <> 'completed'
           AND job.object_key <> ''
           AND {UPLOAD_JOB_PROMOTED_BY_ATTEMPT_SQL}
           AND (
             (?2 <> '' AND job.expected_sha256 = ?2)
             OR EXISTS (
               SELECT 1
               FROM session_attachments AS attachment
               WHERE attachment.id = job.attachment_id
                 AND attachment.session_id = ?1
                 AND attachment.source_type = 'session_audio'
                 AND attachment.source_id = 'primary'
                 AND attachment.deleted_at IS NOT NULL
             )
           )
           AND (
             job.attachment_id = ?3
             OR job.attachment_id IN (
               SELECT id FROM session_attachments
               WHERE session_id = ?1
                 AND source_type = 'session_audio'
                 AND source_id = 'primary'
             )
           )
         ORDER BY job.created_at, job.id"
    );
    let orphan_uploads =
        sqlx::query_as::<_, OrphanUploadCandidate>(sqlx::AssertSqlSafe(select_orphans_sql))
            .bind(session_id)
            .bind(expected_sha256)
            .bind(&attachment_id)
            .fetch_all(&mut *tx)
            .await?;
    for candidate in orphan_uploads {
        enqueue_orphan_upload_delete(
            &mut tx,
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

    sqlx::query(
        "DELETE FROM app_settings
         WHERE id IN (
           SELECT 'attachment_upload_promoted:' || job.id
           FROM attachment_transfer_jobs AS job
           WHERE job.session_id = ?1
             AND job.direction = 'upload'
             AND job.phase <> 'completed'
             AND (
               (?2 <> '' AND job.expected_sha256 = ?2)
               OR EXISTS (
                 SELECT 1
                 FROM session_attachments AS attachment
                 WHERE attachment.id = job.attachment_id
                   AND attachment.session_id = ?1
                   AND attachment.source_type = 'session_audio'
                   AND attachment.source_id = 'primary'
                   AND attachment.deleted_at IS NOT NULL
               )
             )
             AND (
               job.attachment_id = ?3
               OR job.attachment_id IN (
                 SELECT id FROM session_attachments
                 WHERE session_id = ?1
                   AND source_type = 'session_audio'
                   AND source_id = 'primary'
               )
             )
         )",
    )
    .bind(session_id)
    .bind(expected_sha256)
    .bind(&attachment_id)
    .execute(&mut *tx)
    .await?;

    // Invalidate queued, retrying, failed, and active (preparing/ready/transferring/finalizing)
    // uploads and downloads for the exact evicted version and bump `attempt_count` so neither an
    // in-flight restore nor an in-flight upload can commit stale state after unlink, without
    // cancelling transfers for newer replacement versions.
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed',
             attempt_count = attempt_count + 1,
             cache_id = '',
             completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE session_id = ?1
           AND direction IN ('upload', 'download')
           AND phase <> 'completed'
           AND (
             (?2 <> '' AND expected_sha256 = ?2)
             OR EXISTS (
               SELECT 1
               FROM session_attachments AS attachment
               WHERE attachment.id = attachment_transfer_jobs.attachment_id
                 AND attachment.session_id = ?1
                 AND attachment.source_type = 'session_audio'
                 AND attachment.source_id = 'primary'
                 AND attachment.deleted_at IS NOT NULL
             )
           )
           AND (
             attachment_id = ?3
             OR attachment_id IN (
               SELECT id FROM session_attachments
               WHERE session_id = ?1
                 AND source_type = 'session_audio'
                 AND source_id = 'primary'
             )
           )",
    )
    .bind(session_id)
    .bind(expected_sha256)
    .bind(&attachment_id)
    .execute(&mut *tx)
    .await?;

    // Clear any durable retention exemption when unlinking a tombstoned primary recording
    // (including tombstones synced from another device).
    let exempt_id = session_audio_retention_exempt_setting_id(session_id);
    sqlx::query(
        "DELETE FROM app_settings
         WHERE id = ?1
           AND EXISTS (
             SELECT 1
             FROM session_attachments AS attachment
             WHERE attachment.session_id = ?2
               AND attachment.source_type = 'session_audio'
               AND attachment.source_id = 'primary'
               AND attachment.deleted_at IS NOT NULL
           )",
    )
    .bind(&exempt_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(marked > 0)
}

/// Commits the pre-unlink restore fence (`availability = 'absent'`, `pending_unlink = 1`) and
/// invalidates in-flight download jobs for `expected_sha256` before unlinking on disk.
/// Call `finish_session_audio_unlink` only after unlink succeeds or confirms the file is absent.
pub async fn begin_session_audio_unlink(
    pool: &SqlitePool,
    session_id: &str,
    expected_sha256: &str,
) -> Result<bool, sqlx::Error> {
    record_session_audio_absence(pool, session_id, expected_sha256, true).await
}

/// Clears `pending_unlink` once local audio unlink succeeds or confirms no file remains on disk.
pub async fn finish_session_audio_unlink(
    pool: &SqlitePool,
    session_id: &str,
    expected_sha256: &str,
) -> Result<bool, sqlx::Error> {
    let attachment_id = session_audio_attachment_id(session_id);
    let updated = sqlx::query(
        "UPDATE attachment_local_state
         SET pending_unlink = 0,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE session_id = ?1
           AND availability = 'absent'
           AND pending_unlink = 1
           AND absent_sha256 = ?2
           AND (
             attachment_id = ?3
             OR attachment_id IN (
               SELECT id FROM session_attachments
               WHERE session_id = ?1
                 AND source_type = 'session_audio'
                 AND source_id = 'primary'
             )
           )",
    )
    .bind(session_id)
    .bind(expected_sha256)
    .bind(&attachment_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated > 0)
}

/// Records confirmed local absence (`pending_unlink = 0`) for `expected_sha256` and invalidates
/// any in-flight downloads for that version.
pub async fn mark_session_audio_absent(
    pool: &SqlitePool,
    session_id: &str,
    expected_sha256: &str,
) -> Result<(), sqlx::Error> {
    record_session_audio_absence(pool, session_id, expected_sha256, false).await?;
    Ok(())
}

fn session_audio_attachment_id(session_id: &str) -> String {
    format!("{SESSION_AUDIO_ATTACHMENT_PREFIX}{session_id}")
}
