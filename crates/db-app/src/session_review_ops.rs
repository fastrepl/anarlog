use sqlx::SqliteConnection;

const NOTE_CONFLICT_FIELDS_SQL: &str = "
  (table_name = 'session_documents' AND field_name = 'body')
  OR (table_name = 'sessions' AND field_name = 'title')
";

pub async fn resolve_session_note_conflicts(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<u64, sqlx::Error> {
    let sql = format!(
        "UPDATE e2ee_field_conflicts
        SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        WHERE row_id = ?
          AND resolved_at IS NULL
          AND ({NOTE_CONFLICT_FIELDS_SQL})"
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(session_id)
        .execute(&mut *conn)
        .await?;

    Ok(result.rows_affected())
}

pub async fn resolve_session_conflict(
    conn: &mut SqliteConnection,
    conflict_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE e2ee_field_conflicts
        SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        WHERE id = ? AND resolved_at IS NULL",
    )
    .bind(conflict_id)
    .execute(&mut *conn)
    .await?;

    Ok(result.rows_affected())
}

/// Keeps the note body as stored now in its version history, even inside a local editing
/// session that already has a version, so replacing the whole body (a restore) can be taken
/// back. A body that is already the newest version, in the same format, is not kept twice.
pub async fn keep_session_document_version(
    conn: &mut SqliteConnection,
    document_id: &str,
) -> Result<u64, sqlx::Error> {
    let kept = sqlx::query(
        "INSERT INTO session_document_versions (
           id, workspace_id, document_id, session_id, body_format, body, source
         )
         SELECT lower(hex(randomblob(16))), doc.workspace_id, doc.id, doc.session_id,
           doc.body_format, doc.body, 'local'
         FROM session_documents AS doc
         WHERE doc.id = ?1
           AND doc.body <> ''
           AND (doc.body, doc.body_format) IS NOT (
             SELECT body, body_format FROM session_document_versions
             WHERE document_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1
           )",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    sqlx::query(
        "DELETE FROM session_document_versions
         WHERE document_id = ?1
           AND id NOT IN (
             SELECT id FROM session_document_versions
             WHERE document_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 50
           )",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    Ok(kept)
}
