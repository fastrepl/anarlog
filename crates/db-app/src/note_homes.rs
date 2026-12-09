use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;

pub const DEVICE_HOME_SETTING_ID: &str = "device_home_workspace_id";
const NOTE_HOME_DEFAULT_SETTING_ID: &str = "note_home_default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteHomeKind {
    Personal,
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteHome {
    pub workspace_id: String,
    pub kind: NoteHomeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteHomeRuleKind {
    CalendarAccount,
    Calendar,
}

impl NoteHomeRuleKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::CalendarAccount => "calendar_account",
            Self::Calendar => "calendar",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NewNoteOrigin<'a> {
    pub home: Option<&'a str>,
    pub event_id: Option<&'a str>,
}

#[derive(Debug, Error)]
pub enum NoteHomeError {
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error("Unknown note home")]
    UnknownHome,
    #[error("Invalid note home rule")]
    InvalidRule,
}

/// The device home has its own id, never the sync binding's: older builds claim
/// rows that carry the binding id, and no keyring ever holds a key for this one.
pub async fn ensure_device_home(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    sqlx::query(
        "INSERT INTO app_settings (id, value_json) VALUES (?, json_quote(?))
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(DEVICE_HOME_SETTING_ID)
    .bind(uuid::Uuid::new_v4().to_string())
    .execute(pool)
    .await?;
    sqlx::query_scalar("SELECT json_extract(value_json, '$') FROM app_settings WHERE id = ?")
        .bind(DEVICE_HOME_SETTING_ID)
        .fetch_one(pool)
        .await
}

/// Personal is the library's sync workspace: what every new note got before
/// homes existed, and what an unclaimed library becomes on its first sync.
pub async fn list_note_homes(conn: &mut SqliteConnection) -> Result<Vec<NoteHome>, sqlx::Error> {
    let (personal, device): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT
           NULLIF((SELECT json_extract(value_json, '$.workspace_id') FROM app_settings
                   WHERE id = 'cloudsync_workspace_binding'), ''),
           NULLIF((SELECT json_extract(value_json, '$') FROM app_settings WHERE id = ?), '')",
    )
    .bind(DEVICE_HOME_SETTING_ID)
    .fetch_one(&mut *conn)
    .await?;
    Ok([
        personal.map(|workspace_id| NoteHome {
            workspace_id,
            kind: NoteHomeKind::Personal,
        }),
        device.map(|workspace_id| NoteHome {
            workspace_id,
            kind: NoteHomeKind::Device,
        }),
    ]
    .into_iter()
    .flatten()
    .collect())
}

/// An explicit home must exist. Otherwise `new_note_homes` applies the rules
/// and the default; a note for an unknown event gets the default.
pub async fn resolve_note_home(
    conn: &mut SqliteConnection,
    origin: NewNoteOrigin<'_>,
) -> Result<String, NoteHomeError> {
    if let Some(home) = origin.home {
        return Ok(known_home(conn, home).await?.workspace_id);
    }
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT workspace_id FROM new_note_homes WHERE event_id IN (?, '')
         ORDER BY event_id = '' LIMIT 1",
    )
    .bind(origin.event_id.unwrap_or_default())
    .fetch_optional(&mut *conn)
    .await?
    .flatten()
    .ok_or(NoteHomeError::UnknownHome)
}

/// Personal is stored as no default, so the choice survives the first sync
/// changing Personal's id.
pub async fn set_note_home_default(
    conn: &mut SqliteConnection,
    workspace_id: &str,
) -> Result<(), NoteHomeError> {
    let home = known_home(conn, workspace_id).await?;
    if home.kind == NoteHomeKind::Personal {
        sqlx::query("DELETE FROM app_settings WHERE id = ?")
            .bind(NOTE_HOME_DEFAULT_SETTING_ID)
            .execute(&mut *conn)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO app_settings (id, value_json) VALUES (?, json_quote(?))
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json,
           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(NOTE_HOME_DEFAULT_SETTING_ID)
    .bind(&home.workspace_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `None` removes the rule.
pub async fn set_note_home_rule(
    conn: &mut SqliteConnection,
    kind: NoteHomeRuleKind,
    match_value: &str,
    workspace_id: Option<&str>,
) -> Result<(), NoteHomeError> {
    if match_value.is_empty() || match_value.chars().count() > 512 {
        return Err(NoteHomeError::InvalidRule);
    }
    let Some(workspace_id) = workspace_id else {
        sqlx::query("DELETE FROM note_home_rules WHERE match_kind = ? AND match_value = ?")
            .bind(kind.as_str())
            .bind(match_value)
            .execute(&mut *conn)
            .await?;
        return Ok(());
    };
    let home = known_home(conn, workspace_id).await?;
    sqlx::query(
        "INSERT INTO note_home_rules (id, match_kind, match_value, home_workspace_id)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(match_kind, match_value) DO UPDATE SET
           home_workspace_id = excluded.home_workspace_id,
           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(kind.as_str())
    .bind(match_value)
    .bind(&home.workspace_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn known_home(
    conn: &mut SqliteConnection,
    workspace_id: &str,
) -> Result<NoteHome, NoteHomeError> {
    list_note_homes(conn)
        .await?
        .into_iter()
        .find(|home| home.workspace_id == workspace_id)
        .ok_or(NoteHomeError::UnknownHome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn routing_to_personal_survives_the_first_sync() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO calendars (id, provider, connection_id, source) VALUES
               ('work', 'google', 'connection-1', ''), ('standups', 'google', 'connection-1', ''),
               ('icloud', 'apple', 'apple', 'iCloud');
             INSERT INTO events (id, calendar_id) VALUES
               ('review', 'work'), ('standup', 'standups'), ('gym', 'icloud')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let homes = list_note_homes(&mut conn).await.unwrap();
        let [personal, device] = [NoteHomeKind::Personal, NoteHomeKind::Device].map(|kind| {
            homes
                .iter()
                .find(|home| home.kind == kind)
                .unwrap()
                .workspace_id
                .clone()
        });
        let for_event = |event_id| NewNoteOrigin {
            event_id: Some(event_id),
            ..Default::default()
        };

        assert_eq!(
            resolve_note_home(&mut conn, for_event("review"))
                .await
                .unwrap(),
            personal
        );
        set_note_home_default(&mut conn, &device).await.unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::CalendarAccount,
            "google:connection-1",
            Some(&personal),
        )
        .await
        .unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::Calendar,
            "standups",
            Some(&device),
        )
        .await
        .unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::CalendarAccount,
            "apple:iCloud",
            Some(&personal),
        )
        .await
        .unwrap();
        for (origin, home) in [
            (NewNoteOrigin::default(), &device),
            (for_event("gone"), &device),
            (for_event("standup"), &device),
            (for_event("review"), &personal),
            (for_event("gym"), &personal),
        ] {
            assert_eq!(&resolve_note_home(&mut conn, origin).await.unwrap(), home);
        }
        drop(conn);

        crate::claim_cloudsync_workspace(db.pool(), "account-a")
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, for_event("review"))
                .await
                .unwrap(),
            "account-a"
        );
        assert_eq!(
            resolve_note_home(&mut conn, NewNoteOrigin::default())
                .await
                .unwrap(),
            device
        );
        assert!(matches!(
            resolve_note_home(
                &mut conn,
                NewNoteOrigin {
                    home: Some(&personal),
                    ..Default::default()
                }
            )
            .await,
            Err(NoteHomeError::UnknownHome)
        ));
        drop(conn);

        crate::claim_cloudsync_workspace(db.pool(), "account-b")
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, for_event("review"))
                .await
                .unwrap(),
            "account-b"
        );
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::Calendar,
            &"é".repeat(512),
            Some(&device),
        )
        .await
        .unwrap();
    }
}
