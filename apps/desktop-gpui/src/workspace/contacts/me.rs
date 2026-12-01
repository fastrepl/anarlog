//! "This is me": the contact the user picked as themselves.
//!
//! The choice lives in the device-local `self_contact_id` app setting. While that contact
//! exists it is "you" everywhere the library owner's record was: the top of the contact list,
//! the Account page's profile card, and the microphone's speaker in recorded calls. Without a
//! choice (or once that contact is deleted), the library owner's record stays "you".

use desktop_runtime::{Result, ServiceError};
use serde_json::json;
use sqlx::SqliteConnection;

pub const SELF_CONTACT_KEY: &str = "self_contact_id";

/// The chosen self contact's id as one `id` column; no row without a choice or once that
/// contact is deleted. Usable as a scalar subquery.
pub const CHOSEN_SELF_ID_SQL: &str = "SELECT h.id FROM humans h WHERE h.deleted_at IS NULL AND h.id = (SELECT json_extract(value_json, '$') FROM app_settings WHERE id = 'self_contact_id' AND json_valid(value_json) AND json_type(value_json) = 'text')";

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

/// The chosen self contact's id while that contact exists.
pub async fn chosen(conn: &mut SqliteConnection) -> Result<Option<String>> {
    sqlx::query_scalar(CHOSEN_SELF_ID_SQL)
        .fetch_optional(&mut *conn)
        .await
        .map_err(failure)
}

/// "This is me": `id` becomes the self contact.
pub async fn set_self(conn: &mut SqliteConnection, id: &str) -> Result<()> {
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM humans WHERE id = ? AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
    if exists.is_none() {
        return Err(failure("That contact no longer exists"));
    }
    sqlx::query(
        "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
    )
    .bind(SELF_CONTACT_KEY)
    .bind(json!(id).to_string())
    .execute(&mut *conn)
    .await
    .map_err(failure)?;
    Ok(())
}
