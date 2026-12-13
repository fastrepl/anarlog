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
