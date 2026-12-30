use sqlx::{SqliteConnection, SqlitePool};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoogleContactRow {
    pub resource_name: String,
    pub name: String,
    pub emails_json: String,
    pub organization: String,
    pub job_title: String,
    pub photo_url: String,
}

pub async fn begin_google_contacts_import(
    conn: &mut SqliteConnection,
    account_id: &str,
    connection_id: &str,
    import_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO local_google_contact_sources (account_id, connection_id, import_id)
         VALUES (?, ?, ?)
         ON CONFLICT(account_id) DO UPDATE SET
           connection_id = excluded.connection_id, import_id = excluded.import_id",
    )
    .bind(account_id)
    .bind(connection_id)
    .bind(import_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn finish_google_contacts_import(
    pool: &SqlitePool,
    account_id: &str,
    import_id: &str,
    contacts: &[GoogleContactRow],
    synced_at: &str,
    still_applies: impl Fn() -> bool,
) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    secure_delete(&mut conn, true).await?;
    let mut tx = sqlx::Connection::begin_with(&mut *conn, "BEGIN IMMEDIATE").await?;
    let current = still_applies()
        && sqlx::query(
            "UPDATE local_google_contact_sources SET synced_at = ?
         WHERE account_id = ? AND import_id = ?",
        )
        .bind(synced_at)
        .bind(account_id)
        .bind(import_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
    if current {
        sqlx::query("DELETE FROM local_google_contacts WHERE account_id = ?")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        for contact in contacts {
            sqlx::query(
                "INSERT INTO local_google_contacts
                   (id, account_id, name, emails_json, organization, job_title, photo_url)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(format!("{account_id}:{}", contact.resource_name))
            .bind(account_id)
            .bind(&contact.name)
            .bind(&contact.emails_json)
            .bind(&contact.organization)
            .bind(&contact.job_title)
            .bind(&contact.photo_url)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    secure_delete(&mut conn, false).await?;
    Ok(current)
}

pub async fn delete_google_contacts(
    pool: &SqlitePool,
    account_id: &str,
    import_id: Option<&str>,
    still_applies: impl Fn() -> bool,
) -> Result<(), sqlx::Error> {
    delete_where(
        pool,
        "account_id = ?1 AND (?2 IS NULL OR account_id IN (
           SELECT account_id FROM local_google_contact_sources WHERE import_id = ?2))",
        account_id,
        import_id,
        still_applies,
    )
    .await
}

pub async fn retain_google_contacts(
    pool: &SqlitePool,
    account_id: &str,
    still_applies: impl Fn() -> bool,
) -> Result<Option<(String, String)>, sqlx::Error> {
    delete_where(pool, "account_id <> ?1", account_id, None, still_applies).await?;
    sqlx::query_as(
        "SELECT connection_id, import_id FROM local_google_contact_sources WHERE account_id = ?",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
}

async fn delete_where(
    pool: &SqlitePool,
    condition: &'static str,
    account_id: &str,
    import_id: Option<&str>,
    still_applies: impl Fn() -> bool,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM local_google_contacts WHERE {condition})
           OR EXISTS(SELECT 1 FROM local_google_contact_sources WHERE {condition})"
    )))
    .bind(account_id)
    .bind(import_id)
    .fetch_one(&mut *conn)
    .await?;
    if !found {
        return Ok(());
    }
    secure_delete(&mut conn, true).await?;
    let mut tx = sqlx::Connection::begin_with(&mut *conn, "BEGIN IMMEDIATE").await?;
    if !still_applies() {
        tx.rollback().await?;
        secure_delete(&mut conn, false).await?;
        return Ok(());
    }
    for table in ["local_google_contacts", "local_google_contact_sources"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE {condition}"
        )))
        .bind(account_id)
        .bind(import_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    secure_delete(&mut conn, false).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn secure_delete(conn: &mut SqliteConnection, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(if on {
        "PRAGMA secure_delete=ON"
    } else {
        "PRAGMA secure_delete=OFF"
    })
    .execute(&mut *conn)
    .await?;
    Ok(())
}
