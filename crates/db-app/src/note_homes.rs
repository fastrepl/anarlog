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
    pub calendar_id: Option<&'a str>,
    pub calendar_account: Option<&'a str>,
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

/// An explicit home wins. Otherwise the calendar's rule, the calendar account's
/// rule, then the default apply; a rule or default whose home is gone falls
/// back to Personal.
pub async fn resolve_note_home(
    conn: &mut SqliteConnection,
    origin: NewNoteOrigin<'_>,
) -> Result<String, NoteHomeError> {
    let homes = list_note_homes(conn).await?;
    if let Some(home) = origin.home {
        return homes
            .into_iter()
            .find(|known| known.workspace_id == home)
            .map(|known| known.workspace_id)
            .ok_or(NoteHomeError::UnknownHome);
    }
    let mut candidates = Vec::new();
    for (kind, value) in [
        (NoteHomeRuleKind::Calendar, origin.calendar_id),
        (NoteHomeRuleKind::CalendarAccount, origin.calendar_account),
    ] {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        candidates.extend(
            sqlx::query_scalar::<_, String>(
                "SELECT home_workspace_id FROM note_home_rules
                 WHERE match_kind = ? AND match_value = ?",
            )
            .bind(kind.as_str())
            .bind(value)
            .fetch_optional(&mut *conn)
            .await?,
        );
    }
    candidates.extend(
        sqlx::query_scalar::<_, String>(
            "SELECT json_extract(value_json, '$') FROM app_settings WHERE id = ?",
        )
        .bind(NOTE_HOME_DEFAULT_SETTING_ID)
        .fetch_optional(&mut *conn)
        .await?,
    );
    candidates
        .into_iter()
        .find(|candidate| homes.iter().any(|home| &home.workspace_id == candidate))
        .or_else(|| {
            homes
                .into_iter()
                .find(|home| home.kind == NoteHomeKind::Personal)
                .map(|home| home.workspace_id)
        })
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
    if match_value.is_empty() || match_value.len() > 512 {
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
        let work = NewNoteOrigin {
            calendar_account: Some("google:work"),
            ..Default::default()
        };
        let standup = NewNoteOrigin {
            calendar_id: Some("standup"),
            ..work
        };

        assert_eq!(resolve_note_home(&mut conn, work).await.unwrap(), personal);
        set_note_home_default(&mut conn, &device).await.unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::CalendarAccount,
            "google:work",
            Some(&personal),
        )
        .await
        .unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::Calendar,
            "standup",
            Some(&device),
        )
        .await
        .unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, NewNoteOrigin::default())
                .await
                .unwrap(),
            device
        );
        assert_eq!(resolve_note_home(&mut conn, standup).await.unwrap(), device);
        drop(conn);

        crate::claim_cloudsync_workspace(db.pool(), "account-a")
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, work).await.unwrap(),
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
    }
}
