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

/// Shipping's `useOwnerUserId` (the local library's owner), preceded by the chosen self contact.
pub const SELF_ID_SQL: &str = "SELECT user_id FROM (
    SELECT h.id AS user_id, '' AS updated_at, -1 AS source_priority FROM humans h
      WHERE h.deleted_at IS NULL AND h.id = (SELECT json_extract(value_json, '$') FROM app_settings
        WHERE id = 'self_contact_id' AND json_valid(value_json) AND json_type(value_json) = 'text')
    UNION ALL SELECT owner_user_id AS user_id, updated_at, 0 AS source_priority FROM sessions
      WHERE owner_user_id <> '' AND deleted_at IS NULL
    UNION ALL SELECT id AS user_id, updated_at, 1 FROM humans
      WHERE id = owner_user_id AND id <> '' AND deleted_at IS NULL
    UNION ALL SELECT owner_user_id AS user_id, updated_at, 2 FROM chat_groups
      WHERE owner_user_id <> '' AND deleted_at IS NULL
  ) ORDER BY source_priority, updated_at DESC, user_id LIMIT 1";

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

/// `self_id` and `self_name` columns: the user's own record ([`SELF_ID_SQL`]) and its name.
pub fn self_columns() -> String {
    format!(
        "(SELECT user_id FROM ({SELF_ID_SQL})) AS self_id,
         (SELECT name FROM humans WHERE deleted_at IS NULL AND id = (SELECT user_id FROM ({SELF_ID_SQL}))) AS self_name"
    )
}

/// The user's own id from a row with [`self_columns`] (the default local owner without one),
/// named in `humans` so the transcript renderer can label the microphone in calls.
pub fn self_human(
    row: Option<&serde_json::Value>,
    humans: &mut Vec<anlg_transcript::RenderTranscriptHuman>,
) -> String {
    let field = |key: &str| {
        row.and_then(|row| row[key].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let id = field("self_id")
        .unwrap_or(anlg_db_app::DEFAULT_USER_ID)
        .to_owned();
    if let Some(name) = field("self_name") {
        humans.retain(|human| human.human_id != id);
        humans.push(anlg_transcript::RenderTranscriptHuman {
            human_id: id.clone(),
            name: name.to_owned(),
        });
    }
    id
}
