use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

pub const DEFAULT_USER_ID: &str = "00000000-0000-0000-0000-000000000000";

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AppSettingRow {
    pub id: String,
    pub value_json: String,
}

pub async fn list_app_setting_rows(
    conn: &mut SqliteConnection,
    ids: &[&str],
) -> Result<Vec<AppSettingRow>, sqlx::Error> {
    let mut builder: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT id, value_json
          FROM app_settings
          WHERE id IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for id in ids {
            separated.push_bind(*id);
        }
    }
    builder.push(")");
    builder
        .build_query_as::<AppSettingRow>()
        .fetch_all(&mut *conn)
        .await
}

pub async fn update_app_setting_value(
    conn: &mut SqliteConnection,
    id: &str,
    next_json: &str,
    now: &str,
    expected_json: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE app_settings
                SET value_json = ?, updated_at = ?
                WHERE id = ? AND value_json = ?",
    )
    .bind(next_json)
    .bind(now)
    .bind(id)
    .bind(expected_json)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

pub async fn insert_app_setting(
    conn: &mut SqliteConnection,
    id: &str,
    next_json: &str,
    now: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO app_settings (id, value_json, updated_at)
                VALUES (?, ?, ?)
                ON CONFLICT(id) DO NOTHING",
    )
    .bind(id)
    .bind(next_json)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}
