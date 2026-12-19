use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;

pub const DEVICE_HOME_SETTING_ID: &str = "device_home_workspace_id";
const NOTE_HOME_DEFAULT_SETTING_ID: &str = "note_home_default";
const SESSION_CHILD_TABLES: &[&str] = &[
    "action_items",
    "session_attachments",
    "session_document_versions",
    "session_documents",
    "session_participants",
    "session_proposals",
    "session_tags",
    "transcripts",
];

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
    pub folder_path: Option<&'a str>,
}

#[derive(Debug, Error)]
pub enum NoteHomeError {
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error("Unknown note home")]
    UnknownHome,
    #[error("Invalid note home rule")]
    InvalidRule,
    #[error("Unknown note")]
    UnknownNote,
    #[error("Unknown folder")]
    UnknownFolder,
    #[error("Notes with backed-up attachments can't move to another home yet")]
    AttachmentBackups,
    #[error("Stop sharing this note before keeping it on this device")]
    Shared,
    #[error("Some of this note's files aren't on this device")]
    NotOnThisDevice,
}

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

pub async fn resolve_note_home(
    conn: &mut SqliteConnection,
    origin: NewNoteOrigin<'_>,
) -> Result<String, NoteHomeError> {
    if let Some(home) = origin.home {
        return Ok(known_home(conn, home).await?.workspace_id);
    }
    if let Some(folder_path) = origin.folder_path.filter(|path| !path.is_empty())
        && let Some(home) = sqlx::query_scalar::<_, String>(
            "SELECT workspace_id FROM new_note_folder_homes
             WHERE workspace_id IS NOT NULL
               AND (folder_path = ?1 OR substr(?1, 1, length(folder_path) + 1) = folder_path || '/')
             ORDER BY length(folder_path) DESC LIMIT 1",
        )
        .bind(folder_path)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(home);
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

pub async fn set_note_home_folder_rule(
    conn: &mut SqliteConnection,
    folder_path: &str,
    workspace_id: Option<&str>,
) -> Result<(), NoteHomeError> {
    let Some(workspace_id) = workspace_id else {
        sqlx::query(
            "DELETE FROM note_home_folder_rules
             WHERE folder_id IN (SELECT id FROM folders WHERE path = ?)",
        )
        .bind(folder_path)
        .execute(&mut *conn)
        .await?;
        return Ok(());
    };
    let home = known_home(conn, workspace_id).await?;
    let folder_id: String = sqlx::query_scalar(
        "SELECT id FROM folders WHERE path = ? AND path <> '' AND deleted_at IS NULL
         ORDER BY id LIMIT 1",
    )
    .bind(folder_path)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(NoteHomeError::UnknownFolder)?;
    sqlx::query(
        "INSERT INTO note_home_folder_rules (folder_id, home_workspace_id) VALUES (?, ?)
         ON CONFLICT(folder_id) DO UPDATE SET
           home_workspace_id = excluded.home_workspace_id,
           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(folder_id)
    .bind(&home.workspace_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn move_session_home(
    pool: &SqlitePool,
    session_id: &str,
    target: &str,
) -> Result<(), NoteHomeError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    move_session(&mut transaction, session_id, target).await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn move_folder_home(
    pool: &SqlitePool,
    from: &str,
    folder_path: &str,
    target: &str,
) -> Result<(), NoteHomeError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let from = known_home(&mut transaction, from).await?.workspace_id;
    let target = known_home(&mut transaction, target).await?.workspace_id;
    let in_folder = |column: &str| {
        format!("({column} = ?2 OR substr({column}, 1, length(?2) + 1) = ?2 || '/')")
    };
    let sessions: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM sessions
         WHERE workspace_id = ?1 AND deleted_at IS NULL AND {}",
        in_folder("folder_path")
    )))
    .bind(&from)
    .bind(folder_path)
    .fetch_all(&mut *transaction)
    .await?;
    for session_id in sessions {
        move_session(&mut transaction, &session_id, &target).await?;
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE folders SET workspace_id = ?3
         WHERE workspace_id = ?1 AND deleted_at IS NULL AND {}",
        in_folder("path")
    )))
    .bind(&from)
    .bind(folder_path)
    .bind(&target)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

const ATTACHMENT_BACKUPS_SQL: &str = "SELECT EXISTS(SELECT 1 FROM session_attachments
       WHERE session_id = ?1 AND deleted_at IS NULL
         AND (cloud_sync_enabled = 1 OR cloud_object_key <> ''))
     OR EXISTS(SELECT 1 FROM attachment_transfer_jobs
       WHERE session_id = ?1 AND phase <> 'completed')";
const LIBRARY_ATTACHMENT_BACKUPS_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM local_library_attachment_state AS state
       JOIN session_attachments AS attachment ON attachment.id = state.attachment_id
       WHERE attachment.session_id = ?1 AND attachment.deleted_at IS NULL
         AND (state.cloud_sync_enabled = 1 OR state.cloud_object_key <> ''))";

async fn has_backups(
    conn: &mut SqliteConnection,
    session_id: &str,
    sql: &'static str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(sql)
        .bind(session_id)
        .fetch_one(&mut *conn)
        .await
}

fn not_on_this_device_sql() -> String {
    format!(
        "SELECT EXISTS(SELECT 1 FROM session_attachments AS attachment
           LEFT JOIN attachment_local_state AS local ON local.attachment_id = attachment.id
           WHERE attachment.session_id = ? AND attachment.deleted_at IS NULL
             AND NOT {present}
             AND (attachment.cloud_object_key = '' OR {evicted}))",
        present = crate::ATTACHMENT_LOCAL_PRESENT_SQL,
        evicted = crate::RETENTION_EVICTED_AUDIO_SQL,
    )
}

async fn not_on_this_device(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(not_on_this_device_sql()))
        .bind(session_id)
        .fetch_one(&mut *conn)
        .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeMovePreview {
    pub backed_up_attachments: i64,
    pub shared: bool,
    pub not_on_this_device: bool,
}

pub async fn preview_session_home_move(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<HomeMovePreview, sqlx::Error> {
    let backed_up_attachments = sqlx::query_scalar(
        "SELECT COUNT(*) FROM session_attachments
         WHERE session_id = ? AND deleted_at IS NULL
           AND (cloud_sync_enabled = 1 OR cloud_object_key <> '')",
    )
    .bind(session_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(HomeMovePreview {
        backed_up_attachments,
        shared: is_shared(conn, session_id).await?,
        not_on_this_device: not_on_this_device(conn, session_id).await?,
    })
}

async fn is_shared(conn: &mut SqliteConnection, session_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM shared_session_cache
           WHERE session_id = ?1 AND manage_access = 1)
         OR EXISTS(SELECT 1 FROM app_settings
           WHERE id LIKE 'gpui.share.%' AND id NOT LIKE 'gpui.share.audio.%'
             AND substr(id, -length(?1) - 1) = '.' || ?1)",
    )
    .bind(session_id)
    .fetch_one(&mut *conn)
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeMove {
    Moved,
    Pending,
}

pub async fn begin_session_home_move(
    pool: &SqlitePool,
    session_id: &str,
    target: &str,
    clean_up_remote: bool,
) -> Result<HomeMove, NoteHomeError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let home = known_home(&mut transaction, target).await?;
    let from: String =
        sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id = ? AND deleted_at IS NULL")
            .bind(session_id)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(NoteHomeError::UnknownNote)?;
    known_home(&mut transaction, &from).await?;
    sqlx::query("DELETE FROM note_home_moves WHERE session_id = ? AND phase = 'attachments'")
        .bind(session_id)
        .execute(&mut *transaction)
        .await?;
    if home.kind != NoteHomeKind::Device {
        move_session(&mut transaction, session_id, &home.workspace_id).await?;
        restore_attachment_backups(&mut transaction, session_id).await?;
        transaction.commit().await?;
        return Ok(HomeMove::Moved);
    }
    if from != home.workspace_id
        && has_backups(&mut transaction, session_id, ATTACHMENT_BACKUPS_SQL).await?
    {
        if has_backups(&mut transaction, session_id, LIBRARY_ATTACHMENT_BACKUPS_SQL).await? {
            return Err(NoteHomeError::AttachmentBackups);
        }
        if is_shared(&mut transaction, session_id).await? {
            return Err(NoteHomeError::Shared);
        }
        if not_on_this_device(&mut transaction, session_id).await? {
            return Err(NoteHomeError::NotOnThisDevice);
        }
        turn_off_attachment_backups(&mut transaction, session_id, "").await?;
        if has_backups(&mut transaction, session_id, ATTACHMENT_BACKUPS_SQL).await? {
            if !clean_up_remote {
                return Err(NoteHomeError::AttachmentBackups);
            }
            sqlx::query(
                "INSERT INTO note_home_moves (id, session_id, from_workspace_id, to_workspace_id, phase)
                 VALUES (?, ?, ?, ?, 'attachments')",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(session_id)
            .bind(&from)
            .bind(&home.workspace_id)
            .execute(&mut *transaction)
            .await?;
            transaction.commit().await?;
            return Ok(HomeMove::Pending);
        }
    }
    move_session(&mut transaction, session_id, &home.workspace_id).await?;
    transaction.commit().await?;
    Ok(HomeMove::Moved)
}

pub async fn resume_session_home_moves(pool: &SqlitePool) -> Result<usize, NoteHomeError> {
    let pending: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, session_id, to_workspace_id FROM note_home_moves
         WHERE phase = 'attachments' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut moved = 0;
    for (id, session_id, target) in pending {
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM note_home_moves WHERE id = ? AND phase = 'attachments')
               AND EXISTS(SELECT 1 FROM sessions WHERE id = ? AND deleted_at IS NULL)",
        )
        .bind(&id)
        .bind(&session_id)
        .fetch_one(&mut *transaction)
        .await?;
        if live && not_on_this_device(&mut transaction, &session_id).await? {
            transaction.commit().await?;
            continue;
        }
        if live {
            turn_off_attachment_backups(
                &mut transaction,
                &session_id,
                "AND cloud_sync_enabled = 1",
            )
            .await?;
            match move_session(&mut transaction, &session_id, &target).await {
                Ok(()) => moved += 1,
                Err(
                    NoteHomeError::Shared
                    | NoteHomeError::AttachmentBackups
                    | NoteHomeError::NotOnThisDevice
                    | NoteHomeError::UnknownHome,
                ) => {
                    transaction.commit().await?;
                    continue;
                }
                Err(NoteHomeError::UnknownNote) => {
                    forget_backups_off(&mut transaction, &session_id).await?
                }
                Err(error) => return Err(error),
            }
        } else {
            forget_backups_off(&mut transaction, &session_id).await?;
        }
        sqlx::query(
            "UPDATE note_home_moves SET phase = 'done',
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ? AND phase = 'attachments'",
        )
        .bind(&id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
    }
    Ok(moved)
}

pub async fn cancel_session_home_move(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<usize, sqlx::Error> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM note_home_moves WHERE session_id = ? AND phase = 'attachments'")
        .bind(session_id)
        .execute(&mut *transaction)
        .await?;
    let restored = restore_attachment_backups(&mut transaction, session_id).await?;
    transaction.commit().await?;
    Ok(restored)
}

async fn restore_attachment_backups(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<usize, sqlx::Error> {
    let now: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
        .fetch_one(&mut *conn)
        .await?;
    let attachments: Vec<String> = sqlx::query_scalar(
        "SELECT attachment.id FROM note_home_backups_off AS off
         JOIN session_attachments AS attachment
           ON attachment.id = off.attachment_id AND attachment.session_id = off.session_id
         WHERE off.session_id = ? AND attachment.deleted_at IS NULL
           AND attachment.cloud_sync_enabled = 0
         ORDER BY attachment.id",
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut restored = 0;
    for attachment in attachments {
        if crate::set_attachment_cloud_sync_enabled_in_tx(conn, session_id, &attachment, true, &now)
            .await?
        {
            restored += 1;
        }
    }
    forget_backups_off(conn, session_id).await?;
    Ok(restored)
}

async fn forget_backups_off(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM note_home_backups_off WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn pending_session_home_move(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT to_workspace_id FROM note_home_moves
         WHERE session_id = ? AND phase = 'attachments'
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await
}

async fn turn_off_attachment_backups(
    conn: &mut SqliteConnection,
    session_id: &str,
    filter: &'static str,
) -> Result<(), sqlx::Error> {
    let now: String = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
        .fetch_one(&mut *conn)
        .await?;
    let attachments: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM session_attachments
         WHERE session_id = ? AND deleted_at IS NULL
           AND (cloud_sync_enabled = 1 OR cloud_object_key <> '') {filter}
         ORDER BY id"
    )))
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    for attachment in attachments {
        let was_on: bool = sqlx::query_scalar(
            "SELECT cloud_sync_enabled = 1 FROM session_attachments WHERE id = ?",
        )
        .bind(&attachment)
        .fetch_one(&mut *conn)
        .await?;
        crate::set_attachment_cloud_sync_enabled_in_tx(conn, session_id, &attachment, false, &now)
            .await?;
        if was_on {
            sqlx::query(
                "INSERT OR IGNORE INTO note_home_backups_off (session_id, attachment_id)
                 VALUES (?, ?)",
            )
            .bind(session_id)
            .bind(&attachment)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

async fn move_session(
    conn: &mut SqliteConnection,
    session_id: &str,
    target: &str,
) -> Result<(), NoteHomeError> {
    let NoteHome {
        workspace_id: target,
        kind,
    } = known_home(conn, target).await?;
    let (from, owner): (String, String) = sqlx::query_as(
        "SELECT workspace_id, owner_user_id FROM sessions WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(NoteHomeError::UnknownNote)?;
    known_home(conn, &from).await?;
    if from == target {
        return Ok(());
    }
    if has_backups(conn, session_id, ATTACHMENT_BACKUPS_SQL).await?
        || has_backups(conn, session_id, LIBRARY_ATTACHMENT_BACKUPS_SQL).await?
    {
        return Err(NoteHomeError::AttachmentBackups);
    }
    if kind == NoteHomeKind::Device && is_shared(conn, session_id).await? {
        return Err(NoteHomeError::Shared);
    }
    if kind == NoteHomeKind::Device && not_on_this_device(conn, session_id).await? {
        return Err(NoteHomeError::NotOnThisDevice);
    }

    let humans: Vec<String> = sqlx::query_scalar(
        "SELECT human_id FROM session_participants WHERE session_id = ?1 AND human_id NOT IN ('', ?2)
         UNION SELECT assignee_human_id FROM action_items
         WHERE session_id = ?1 AND assignee_human_id NOT IN ('', ?2)",
    )
    .bind(session_id)
    .bind(&owner)
    .fetch_all(&mut *conn)
    .await?;
    for human in humans {
        let Some(copy) = copy_into_home(conn, "humans", "email", &human, &target).await? else {
            continue;
        };
        for (table, column) in [
            ("session_participants", "human_id"),
            ("action_items", "assignee_human_id"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET {column} = ? WHERE session_id = ? AND {column} = ?"
            )))
            .bind(&copy)
            .bind(session_id)
            .bind(&human)
            .execute(&mut *conn)
            .await?;
        }
    }
    let tags: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT tag_id FROM session_tags WHERE session_id = ? AND tag_id <> ''",
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    for tag in tags {
        if let Some(copy) = copy_into_home(conn, "tags", "name", &tag, &target).await? {
            sqlx::query("UPDATE session_tags SET tag_id = ? WHERE session_id = ? AND tag_id = ?")
                .bind(&copy)
                .bind(session_id)
                .bind(&tag)
                .execute(&mut *conn)
                .await?;
        }
    }

    sqlx::query("UPDATE sessions SET workspace_id = ? WHERE id = ?")
        .bind(&target)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    for table in SESSION_CHILD_TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET workspace_id = ? WHERE session_id = ?"
        )))
        .bind(&target)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    }
    let note_rows = SESSION_CHILD_TABLES
        .iter()
        .map(|table| {
            format!("(table_name = '{table}' AND row_id IN (SELECT id FROM {table} WHERE session_id = ?1))")
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    let conflicts: Vec<(String, String, String, String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, workspace_id, table_name, field_name, value_json FROM e2ee_field_conflicts
             WHERE resolved_at IS NULL AND workspace_id != ?2
               AND ((table_name = 'sessions' AND row_id = ?1) OR {note_rows})"
        )))
        .bind(session_id)
        .bind(&target)
        .fetch_all(&mut *conn)
        .await?;
    for (id, workspace_id, table, field, value_json) in conflicts {
        let value_json = match serde_json::from_str::<Value>(&value_json) {
            Ok(value) => {
                let value =
                    crate::e2ee::local_conflict_value(conn, &workspace_id, &table, &field, value)
                        .await?;
                relink_into_home(conn, &table, &field, value, &target, &owner)
                    .await?
                    .to_string()
            }
            Err(_) => value_json,
        };
        sqlx::query(
            "UPDATE e2ee_field_conflicts SET workspace_id = ?1, value_json = ?2 WHERE id = ?3",
        )
        .bind(&target)
        .bind(value_json)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "UPDATE entity_mentions SET workspace_id = ?1
         WHERE source_type = 'session' AND source_id = ?2",
    )
    .bind(&target)
    .bind(session_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE voiceprint_candidates SET workspace_id = ?1 WHERE source_session_id = ?2")
        .bind(&target)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO note_home_moves (id, session_id, from_workspace_id, to_workspace_id)
         VALUES (?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(session_id)
    .bind(&from)
    .bind(&target)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn relink_into_home(
    conn: &mut SqliteConnection,
    table: &str,
    field: &str,
    value: Value,
    home: &str,
    owner: &str,
) -> Result<Value, sqlx::Error> {
    let (linked_table, match_column) = match (table, field) {
        ("session_participants", "human_id") | ("action_items", "assignee_human_id") => {
            ("humans", "email")
        }
        ("session_tags", "tag_id") => ("tags", "name"),
        _ => return Ok(value),
    };
    let Some(linked_id) = value.as_str().filter(|id| !id.is_empty() && *id != owner) else {
        return Ok(value);
    };
    let copy = copy_into_home(conn, linked_table, match_column, linked_id, home).await?;
    Ok(copy.map_or(value, Value::from))
}

pub(crate) async fn follow_moved_note(
    conn: &mut SqliteConnection,
    workspace_id: &str,
    table: &str,
    row_id: &str,
) -> Result<(), sqlx::Error> {
    if table == "organizations" {
        let members: Vec<(String, String)> = sqlx::query_as(
            "SELECT human.id, human.workspace_id FROM humans AS human
             WHERE human.organization_id = ?1 AND human.workspace_id != ?2
               AND EXISTS(SELECT 1 FROM note_home_moves
                          WHERE from_workspace_id = ?2 AND to_workspace_id = human.workspace_id)",
        )
        .bind(row_id)
        .bind(workspace_id)
        .fetch_all(&mut *conn)
        .await?;
        for (human_id, home) in members {
            if let Some(copy) = copy_into_home(conn, "organizations", "name", row_id, &home).await?
            {
                sqlx::query("UPDATE humans SET organization_id = ?1 WHERE id = ?2")
                    .bind(copy)
                    .bind(human_id)
                    .execute(&mut *conn)
                    .await?;
            }
        }
        return Ok(());
    }
    let links: &[(&str, &str)] = match table {
        "humans" => &[
            ("session_participants", "human_id"),
            ("action_items", "assignee_human_id"),
        ],
        "tags" => &[("session_tags", "tag_id")],
        _ => &[],
    };
    for (link_table, column) in links {
        let linking: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT row.id, session.workspace_id, session.owner_user_id
             FROM {link_table} AS row JOIN sessions AS session ON session.id = row.session_id
             WHERE row.{column} = ?1 AND row.workspace_id = session.workspace_id
               AND session.workspace_id != ?2
               AND EXISTS(SELECT 1 FROM note_home_moves
                          WHERE session_id = session.id AND from_workspace_id = ?2)"
        )))
        .bind(row_id)
        .bind(workspace_id)
        .fetch_all(&mut *conn)
        .await?;
        for (linking_id, home, owner) in linking {
            let relinked =
                relink_into_home(conn, link_table, column, Value::from(row_id), &home, &owner)
                    .await?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {link_table} SET {column} = ?1 WHERE id = ?2"
            )))
            .bind(relinked.as_str().unwrap_or(row_id))
            .bind(linking_id)
            .execute(&mut *conn)
            .await?;
        }
    }
    if table == "session_attachments" || !SESSION_CHILD_TABLES.contains(&table) {
        return Ok(());
    }
    let Some((home, owner)): Option<(String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT session.workspace_id, session.owner_user_id
             FROM {table} AS row JOIN sessions AS session ON session.id = row.session_id
             WHERE row.id = ?1 AND row.workspace_id = ?2 AND session.workspace_id != ?2
               AND EXISTS(SELECT 1 FROM note_home_moves
                          WHERE session_id = session.id AND from_workspace_id = ?2)"
        )))
        .bind(row_id)
        .bind(workspace_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(());
    };
    let link = match table {
        "session_participants" => Some("human_id"),
        "action_items" => Some("assignee_human_id"),
        "session_tags" => Some("tag_id"),
        _ => None,
    };
    if let Some(column) = link {
        let linked: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {column} FROM {table} WHERE id = ?"
        )))
        .bind(row_id)
        .fetch_one(&mut *conn)
        .await?;
        let relinked =
            relink_into_home(conn, table, column, Value::from(linked), &home, &owner).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column} = ?1 WHERE id = ?2"
        )))
        .bind(relinked.as_str().unwrap_or_default())
        .bind(row_id)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {table} SET workspace_id = ?1 WHERE id = ?2"
    )))
    .bind(&home)
    .bind(row_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn copy_into_home(
    conn: &mut SqliteConnection,
    table: &str,
    match_column: &str,
    source_id: &str,
    target: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Some((workspace_id, matched, organization_id)): Option<(String, String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT workspace_id, {match_column}, {} FROM {table} WHERE id = ?",
            if table == "humans" {
                "organization_id"
            } else {
                "''"
            }
        )))
        .bind(source_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    if workspace_id == target {
        return Ok(None);
    }
    if !matched.is_empty()
        && let Some(existing) = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM {table}
             WHERE workspace_id = ? AND {match_column} = ? AND deleted_at IS NULL
             ORDER BY id LIMIT 1"
        )))
        .bind(target)
        .bind(&matched)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(Some(existing));
    }
    if matched.is_empty() {
        let candidates: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM {table}
             WHERE workspace_id = ?1 AND {match_column} = '' AND deleted_at IS NULL"
        )))
        .bind(target)
        .fetch_all(&mut *conn)
        .await?;
        if let Some(original) = candidates
            .into_iter()
            .find(|candidate| copy_id(&workspace_id, candidate) == source_id)
        {
            return Ok(Some(original));
        }
    }
    let organization_id = if organization_id.is_empty() {
        organization_id
    } else {
        Box::pin(copy_into_home(
            conn,
            "organizations",
            "name",
            &organization_id,
            target,
        ))
        .await?
        .unwrap_or(organization_id)
    };
    let copy_id = copy_id(target, source_id);
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    let values = columns
        .iter()
        .map(|column| match column.as_str() {
            "id" => "?1",
            "workspace_id" => "?2",
            "organization_id" => "?3",
            column => column,
        })
        .collect::<Vec<_>>()
        .join(", ");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} ({}) SELECT {values} FROM {table} WHERE id = ?4
         ON CONFLICT(id) DO UPDATE SET deleted_at = NULL",
        columns.join(", ")
    )))
    .bind(&copy_id)
    .bind(target)
    .bind(&organization_id)
    .bind(source_id)
    .execute(&mut *conn)
    .await?;
    Ok(Some(copy_id))
}

fn copy_id(target: &str, source_id: &str) -> String {
    uuid::Uuid::from_slice(&Sha256::digest(format!("{target}\0{source_id}"))[..16])
        .expect("a 16-byte slice")
        .to_string()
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

    #[tokio::test]
    async fn moving_a_note_back_and_forth_reuses_its_contact_and_tag_copies() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO organizations (id, workspace_id, name) VALUES ('acme', 'me', 'Acme');
             INSERT INTO humans (id, workspace_id, name, email, organization_id) VALUES
               ('me', 'me', 'Me', '', ''), ('ada', 'me', 'Ada', 'ada@acme.com', 'acme'),
               ('cy', 'me', 'Cy', '', '');
             UPDATE humans SET created_at = '2026-01-01T00:00:00Z' WHERE id = 'cy';
             INSERT INTO humans (id, workspace_id, name, email, created_at)
               VALUES ('cy-twin', 'me', 'Cy', '', '2026-01-01T00:00:00Z');
             INSERT INTO tags (id, workspace_id, name) VALUES ('urgent', 'me', 'Urgent');
             INSERT INTO sessions (id, workspace_id, owner_user_id, title)
               VALUES ('note', 'me', 'me', 'Plan'), ('team', 'team-workspace', 'me', 'Team');
             INSERT INTO session_documents (id, workspace_id, session_id, body)
               VALUES ('doc', 'me', 'note', 'Agenda');
             INSERT INTO session_participants (id, workspace_id, session_id, human_id)
               VALUES ('with-me', 'me', 'note', 'me'), ('with-ada', 'me', 'note', 'ada'),
                 ('with-cy', 'me', 'note', 'cy'), ('with-cy-twin', 'me', 'note', 'cy-twin');
             INSERT INTO action_items (id, workspace_id, session_id, assignee_human_id)
               VALUES ('task', 'me', 'note', 'ada');
             INSERT INTO session_tags (id, workspace_id, session_id, tag_id)
               VALUES ('tagged', 'me', 'note', 'urgent');
             INSERT INTO entity_mentions (id, workspace_id, source_type, source_id)
               VALUES ('mention', 'me', 'session', 'note');
             INSERT INTO voiceprint_candidates (
               id, workspace_id, keyring_key, model_provider, model_version, capture_domain,
               source_session_id, source_transcript_id, source_attachment_id,
               source_speaker_label, source_end_ms, expires_at
             ) VALUES (
               'candidate', 'me', 'candidate', 'model', '1', 'meeting',
               'note', 'transcript', 'audio', 'Speaker 1', 1, '2027-01-01T00:00:00Z'
             );
             INSERT INTO sessions (id, workspace_id, owner_user_id, title)
               VALUES ('recorded', 'me', 'me', 'Recorded');
             INSERT INTO session_attachments (id, workspace_id, session_id, cloud_sync_enabled)
               VALUES ('audio', 'me', 'recorded', 1);
             INSERT INTO sessions (id, workspace_id, owner_user_id, title)
               VALUES ('switched', 'me', 'me', 'Switched');
             INSERT INTO session_attachments (id, workspace_id, session_id)
               VALUES ('old-audio', 'me', 'switched');
             INSERT INTO local_library_attachment_state (account_user_id, attachment_id, cloud_object_key)
               VALUES ('earlier-account', 'old-audio', 'objects/old-audio');
             INSERT INTO e2ee_field_conflicts (
               id, workspace_id, table_name, row_id, field_name, lost_side, writer_id, revision, value_json
             ) VALUES
               ('ada-conflict', 'me', 'session_participants', 'with-ada', 'human_id', 'remote', 'w', 1, '\"ada\"'),
               ('doc-conflict', 'me', 'session_documents', 'doc', 'body', 'remote', 'w', 1, '\"Other agenda\"'),
               ('owner-conflict', 'account-b', 'session_participants', 'with-me', 'human_id', 'remote', 'w', 1, '\"account-b\"');
             INSERT INTO local_library_connections (account_user_id, library_workspace_id)
               VALUES ('account-b', 'me');",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let links = || async {
            sqlx::query_as::<_, (String, String, String, String, String, String)>(
                "SELECT
                   (SELECT group_concat(DISTINCT workspace_id) FROM (
                      SELECT workspace_id FROM sessions WHERE id = 'note'
                      UNION ALL SELECT workspace_id FROM session_documents WHERE session_id = 'note'
                      UNION ALL SELECT workspace_id FROM session_participants WHERE session_id = 'note'
                      UNION ALL SELECT workspace_id FROM action_items WHERE session_id = 'note'
                      UNION ALL SELECT workspace_id FROM session_tags WHERE session_id = 'note'
                      UNION ALL SELECT workspace_id FROM entity_mentions WHERE source_id = 'note'
                      UNION ALL SELECT workspace_id FROM voiceprint_candidates
                        WHERE source_session_id = 'note')),
                   (SELECT human_id FROM session_participants WHERE id = 'with-me'),
                   (SELECT human_id FROM session_participants WHERE id = 'with-ada'),
                   (SELECT assignee_human_id FROM action_items WHERE id = 'task'),
                   (SELECT tag_id FROM session_tags WHERE id = 'tagged'),
                   (SELECT organization_id FROM humans
                    WHERE id = (SELECT human_id FROM session_participants WHERE id = 'with-ada'))",
            )
            .fetch_one(db.pool())
            .await
            .unwrap()
        };

        move_session_home(db.pool(), "note", &device).await.unwrap();
        let (home, me, ada, assignee, tag, organization) = links().await;
        assert_eq!(home, device);
        assert_eq!(me, "me");
        assert_ne!(ada, "ada");
        assert_eq!(assignee, ada);
        let conflicts: Vec<(String, String)> =
            sqlx::query_as("SELECT workspace_id, value_json FROM e2ee_field_conflicts ORDER BY id")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            conflicts,
            [
                (device.clone(), serde_json::json!(ada).to_string()),
                (device.clone(), "\"Other agenda\"".to_string()),
                (device.clone(), "\"me\"".to_string())
            ]
        );
        assert!(
            crate::restore_e2ee_field_conflict(db.pool(), "doc-conflict")
                .await
                .unwrap()
        );
        let body: String =
            sqlx::query_scalar("SELECT body FROM session_documents WHERE id = 'doc'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(body, "Other agenda");
        let copies: Vec<(String, String)> = sqlx::query_as(
            "SELECT workspace_id, name FROM humans WHERE id = ?1
             UNION ALL SELECT workspace_id, name FROM organizations WHERE id = ?2
             UNION ALL SELECT workspace_id, name FROM tags WHERE id = ?3",
        )
        .bind(&ada)
        .bind(&organization)
        .bind(&tag)
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            copies,
            [
                ("Ada", device.as_str()),
                ("Acme", &device),
                ("Urgent", &device)
            ]
            .map(|(name, home)| (home.to_string(), name.to_string()))
        );

        let with_cy = || async {
            sqlx::query_as::<_, (String, String)>(
                "SELECT (SELECT human_id FROM session_participants WHERE id = 'with-cy'),
                        (SELECT human_id FROM session_participants WHERE id = 'with-cy-twin')",
            )
            .fetch_one(db.pool())
            .await
            .unwrap()
        };
        let cy_copies = with_cy().await;
        assert!(![cy_copies.0.as_str(), "cy", "cy-twin"].contains(&cy_copies.1.as_str()));
        move_session_home(db.pool(), "note", "me").await.unwrap();
        assert_eq!(with_cy().await, ("cy".to_string(), "cy-twin".to_string()));
        move_session_home(db.pool(), "note", &device).await.unwrap();
        assert_eq!(with_cy().await, cy_copies);
        let (home, _, again, _, tag_again, _) = links().await;
        assert_eq!((home, again, tag_again), (device.clone(), ada, tag));
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM humans), (SELECT count(*) FROM organizations),
                    (SELECT count(*) FROM tags), (SELECT count(*) FROM note_home_moves)",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(counts, (7, 2, 2, 3));
        assert!(matches!(
            move_session_home(db.pool(), "team", &device).await,
            Err(NoteHomeError::UnknownHome)
        ));
        for backed_up in ["recorded", "switched"] {
            assert!(matches!(
                move_session_home(db.pool(), backed_up, &device).await,
                Err(NoteHomeError::AttachmentBackups)
            ));
        }
    }

    #[tokio::test]
    async fn a_shared_note_stays_synced_until_its_share_stops() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, owner_user_id, title)
               VALUES ('note', 'me', 'me', 'Plan');
             INSERT INTO shared_session_cache (
               share_id, viewer_user_id, workspace_id, session_id, content_revision,
               manage_access, access_version, published_at
             ) VALUES ('share', 'me', 'me', 'note', 1, 1, 1, '2026-12-19T00:00:00Z')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        assert!(matches!(
            move_session_home(db.pool(), "note", &device).await,
            Err(NoteHomeError::Shared)
        ));
        sqlx::query("DELETE FROM shared_session_cache")
            .execute(db.pool())
            .await
            .unwrap();
        move_session_home(db.pool(), "note", &device).await.unwrap();
    }

    #[tokio::test]
    async fn a_note_whose_first_share_is_still_publishing_stays_synced() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, owner_user_id, title) VALUES
               ('note', 'me', 'me', 'Plan'), ('other', 'me', 'me', 'Other');
             INSERT INTO app_settings (id, value_json) VALUES
               ('gpui.share.me.note', '{}'),
               ('gpui.share.me.xother', '{}'),
               ('gpui.share.audio.me.other', '{}')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        assert!(matches!(
            move_session_home(db.pool(), "note", &device).await,
            Err(NoteHomeError::Shared)
        ));
        assert!(matches!(
            begin_session_home_move(db.pool(), "note", &device, true).await,
            Err(NoteHomeError::Shared)
        ));
        let mut conn = db.pool().acquire().await.unwrap();
        assert!(
            preview_session_home_move(&mut conn, "note")
                .await
                .unwrap()
                .shared
        );
        drop(conn);
        move_session_home(db.pool(), "other", &device)
            .await
            .unwrap();
        sqlx::query("DELETE FROM app_settings WHERE id = 'gpui.share.me.note'")
            .execute(db.pool())
            .await
            .unwrap();
        move_session_home(db.pool(), "note", &device).await.unwrap();
    }

    #[tokio::test]
    async fn moving_a_folder_takes_its_subfolders_and_notes_but_not_lookalikes() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO folders (id, workspace_id, path) VALUES
               ('q1', 'me', 'Q1'), ('notes', 'me', 'Q1/Notes'), ('lookalike', 'me', 'Q1 2026');
             INSERT INTO sessions (id, workspace_id, owner_user_id, folder_path) VALUES
               ('top', 'me', 'me', 'Q1'), ('nested', 'me', 'me', 'Q1/Notes'),
               ('other', 'me', 'me', 'Q1 2026'), ('loose', 'me', 'me', '')",
        )
        .execute(db.pool())
        .await
        .unwrap();

        move_folder_home(db.pool(), "me", "Q1", &device)
            .await
            .unwrap();

        let on_device: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM folders WHERE workspace_id = ?1
             UNION ALL SELECT id FROM sessions WHERE workspace_id = ?1 ORDER BY 1",
        )
        .bind(&device)
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(on_device, ["nested", "notes", "q1", "top"]);
    }

    async fn homes_of(conn: &mut SqliteConnection) -> (String, String) {
        let homes = list_note_homes(conn).await.unwrap();
        let [personal, device] = [NoteHomeKind::Personal, NoteHomeKind::Device].map(|kind| {
            homes
                .iter()
                .find(|home| home.kind == kind)
                .unwrap()
                .workspace_id
                .clone()
        });
        (personal, device)
    }

    #[tokio::test]
    async fn a_note_created_in_a_folder_takes_its_rule_before_calendar_rules() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO calendars (id, provider, connection_id) VALUES
               ('work', 'google', 'connection-1'), ('standups', 'google', 'connection-1');
             INSERT INTO events (id, calendar_id) VALUES ('review', 'work'), ('standup', 'standups');
             INSERT INTO folders (id, path) VALUES
               ('clients', 'Clients'), ('acme', 'Clients/Acme'), ('globex', 'Clients/Globex'),
               ('lookalike', 'Clients 2'), ('archive', 'Archive')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let (personal, device) = homes_of(&mut conn).await;
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::CalendarAccount,
            "google:connection-1",
            Some(&device),
        )
        .await
        .unwrap();
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::Calendar,
            "standups",
            Some(&personal),
        )
        .await
        .unwrap();
        set_note_home_folder_rule(&mut conn, "Clients", Some(&device))
            .await
            .unwrap();
        set_note_home_folder_rule(&mut conn, "Clients/Acme", Some(&personal))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO note_home_folder_rules (folder_id, home_workspace_id)
             VALUES ('archive', 'a-home-that-is-gone')",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        let origin = |folder_path, event_id| NewNoteOrigin {
            folder_path,
            event_id,
            ..Default::default()
        };

        for (folder, event, home) in [
            (None, None, &personal),
            (None, Some("review"), &device),
            (None, Some("standup"), &personal),
            (Some("Clients"), Some("standup"), &device),
            (Some("Clients/Globex"), None, &device),
            (Some("Clients/Initech/Q1"), None, &device),
            (Some("Clients/Acme"), Some("review"), &personal),
            (Some("Clients 2"), None, &personal),
            (Some("Archive"), Some("review"), &device),
            (Some("Not a folder"), Some("standup"), &personal),
        ] {
            assert_eq!(
                &resolve_note_home(&mut conn, origin(folder, event))
                    .await
                    .unwrap(),
                home,
                "{folder:?} {event:?}"
            );
        }

        sqlx::query(
            "UPDATE folders SET path = 'Customers' || substr(path, 8)
             WHERE path = 'Clients' OR path LIKE 'Clients/%'",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        for (folder, home) in [
            ("Customers/Globex", &device),
            ("Customers/Acme", &personal),
            ("Clients", &personal),
        ] {
            assert_eq!(
                &resolve_note_home(&mut conn, origin(Some(folder), None))
                    .await
                    .unwrap(),
                home,
                "{folder}"
            );
        }

        sqlx::query("UPDATE folders SET deleted_at = '2026-12-19T00:00:00Z' WHERE id = 'clients'")
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, origin(Some("Customers/Globex"), Some("standup")))
                .await
                .unwrap(),
            personal
        );
        set_note_home_folder_rule(&mut conn, "Customers/Acme", None)
            .await
            .unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, origin(Some("Customers/Acme"), Some("review")))
                .await
                .unwrap(),
            device
        );
        assert!(matches!(
            set_note_home_folder_rule(&mut conn, "Customers", Some(&device)).await,
            Err(NoteHomeError::UnknownFolder)
        ));
        assert!(matches!(
            set_note_home_folder_rule(&mut conn, "Archive", Some("a-home-that-is-gone")).await,
            Err(NoteHomeError::UnknownHome)
        ));

        set_note_home_folder_rule(&mut conn, "Archive", Some(&personal))
            .await
            .unwrap();
        drop(conn);
        crate::claim_cloudsync_workspace(db.pool(), "account-a")
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        set_note_home_default(&mut conn, &device).await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, origin(Some("Archive"), None))
                .await
                .unwrap(),
            "account-a"
        );
    }

    #[tokio::test]
    async fn folder_rules_never_move_or_change_the_backup_of_existing_notes() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let (personal, device) = homes_of(&mut conn).await;
        sqlx::query(
            "INSERT INTO folders (id, path) VALUES ('clients', 'Clients'), ('archive', 'Archive');
             INSERT INTO sessions (id, workspace_id, folder_path) VALUES
               ('filed', ?1, 'Clients'), ('loose', ?1, ''), ('kept', ?2, 'Archive');
             INSERT INTO session_attachments
               (id, workspace_id, session_id, filename, relative_path, content_type, size_bytes,
                sha256, storage_kind, cloud_object_key, cloud_sync_enabled, source_type, source_id)
             VALUES ('audio', ?1, 'loose', 'a.mp3', 'a.mp3', 'audio/mpeg', 1, '', 'private_cloud',
                     'key', 1, 'session_audio', 'primary')",
        )
        .bind(&personal)
        .bind(&device)
        .execute(&mut *conn)
        .await
        .unwrap();
        let snapshot = "SELECT
             (SELECT group_concat(id || ':' || workspace_id || ':' || folder_path, ',')
              FROM (SELECT * FROM sessions ORDER BY id)),
             (SELECT group_concat(id || ':' || workspace_id || ':' || cloud_sync_enabled || ':'
                                  || cloud_object_key, ',')
              FROM session_attachments),
             (SELECT count(*) FROM attachment_transfer_jobs),
             (SELECT count(*) FROM note_home_moves)";
        let before: (String, String, i64, i64) = sqlx::query_as(snapshot)
            .fetch_one(&mut *conn)
            .await
            .unwrap();

        set_note_home_folder_rule(&mut conn, "Clients", Some(&device))
            .await
            .unwrap();
        set_note_home_folder_rule(&mut conn, "Archive", Some(&personal))
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET folder_path = 'Clients' WHERE id = 'loose'")
            .execute(&mut *conn)
            .await
            .unwrap();
        set_note_home_folder_rule(&mut conn, "Clients", Some(&personal))
            .await
            .unwrap();
        set_note_home_folder_rule(&mut conn, "Archive", None)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET folder_path = '' WHERE id = 'loose'")
            .execute(&mut *conn)
            .await
            .unwrap();

        let after: (String, String, i64, i64) = sqlx::query_as(snapshot)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn folder_rules_upgrade_restart_and_survive_an_older_build() {
        const STEP: &str = "20261219100000_note_home_folder_rules";
        const OLD_QUERY: &str =
            "SELECT event_id, workspace_id FROM new_note_homes ORDER BY event_id";
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.sqlite");

        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::migrate_before_step(&db, STEP).await.unwrap();
        crate::ensure_cloudsync_workspace_binding(db.pool())
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO calendars (id, provider, connection_id) VALUES
               ('work', 'google', 'connection-1'), ('standups', 'google', 'connection-1');
             INSERT INTO events (id, calendar_id) VALUES
               ('review', 'work'), ('standup', 'standups'), ('loose', '');
             INSERT INTO folders (id, path) VALUES ('clients', 'Clients');
             INSERT INTO note_home_rules (id, match_kind, match_value, home_workspace_id) VALUES
               ('account', 'calendar_account', 'google:connection-1', ?1)",
        )
        .bind(&device)
        .execute(db.pool())
        .await
        .unwrap();
        let old_homes: Vec<(String, Option<String>)> = sqlx::query_as(OLD_QUERY)
            .fetch_all(db.pool())
            .await
            .unwrap();
        db.pool().close().await;

        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let homes: Vec<(String, Option<String>)> = sqlx::query_as(OLD_QUERY)
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(homes, old_homes);
        let mut conn = db.pool().acquire().await.unwrap();
        let (personal, _) = homes_of(&mut conn).await;
        set_note_home_rule(
            &mut conn,
            NoteHomeRuleKind::Calendar,
            "standups",
            Some(&personal),
        )
        .await
        .unwrap();
        set_note_home_folder_rule(&mut conn, "Clients", Some(&personal))
            .await
            .unwrap();
        let homes: Vec<(String, Option<String>)> = sqlx::query_as(OLD_QUERY)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        db.pool().close().await;

        let in_clients = NewNoteOrigin {
            folder_path: Some("Clients"),
            event_id: Some("review"),
            ..Default::default()
        };
        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, in_clients).await.unwrap(),
            personal
        );
        drop(conn);
        db.pool().close().await;

        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::migrate_before_step(&db, STEP).await.unwrap();
        let older: Vec<(String, Option<String>)> = sqlx::query_as(OLD_QUERY)
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(older, homes);
        db.pool().close().await;

        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        assert_eq!(
            resolve_note_home(&mut conn, in_clients).await.unwrap(),
            personal
        );
    }

    #[tokio::test]
    async fn attachments_of_a_device_home_note_never_queue_a_backup() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, owner_user_id) VALUES
               ('local', ?1, 'me'), ('synced', 'me', 'me');
             INSERT INTO session_attachments (id, workspace_id, session_id, sha256, size_bytes)
               VALUES ('local-file', ?1, 'local', ?2, 1), ('synced-file', 'me', 'synced', ?2, 1);
             INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
               VALUES ('local-file', 'local', 'attachments/a'),
                 ('synced-file', 'synced', 'attachments/b')",
        )
        .bind(&device)
        .bind("a".repeat(64))
        .execute(db.pool())
        .await
        .unwrap();

        for (session, attachment, enabled) in [
            ("local", "local-file", false),
            ("synced", "synced-file", true),
        ] {
            assert_eq!(
                crate::set_attachment_cloud_sync_enabled(db.pool(), session, attachment, true)
                    .await
                    .unwrap(),
                enabled
            );
        }
        sqlx::query("UPDATE session_attachments SET cloud_sync_enabled = 1")
            .execute(db.pool())
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        crate::enqueue_attachment_upload_by_id(&mut conn, "late", "local", "local-file")
            .await
            .unwrap();

        let uploads: Vec<String> = sqlx::query_scalar(
            "SELECT attachment_id FROM attachment_transfer_jobs WHERE direction = 'upload'",
        )
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        assert_eq!(uploads, ["synced-file"]);
    }

    async fn note_with_recording(
        key: &str,
        upload_phase: Option<&str>,
    ) -> (anlg_db_core::Db, String) {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        crate::claim_cloudsync_workspace(db.pool(), "me")
            .await
            .unwrap();
        let device = ensure_device_home(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, owner_user_id) VALUES ('note', 'me', 'me');
             INSERT INTO session_attachments (
               id, workspace_id, session_id, sha256, size_bytes, cloud_sync_enabled, cloud_object_key
             ) VALUES ('audio', 'me', 'note', ?1, 1, 1, ?2);
             INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
               VALUES ('audio', 'note', 'audio.wav')",
        )
        .bind("a".repeat(64))
        .bind(key)
        .execute(db.pool())
        .await
        .unwrap();
        if let Some(phase) = upload_phase {
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, phase
                 ) VALUES ('upload', 'audio', 'note', 'me', 'upload', ?, 1, ?)",
            )
            .bind("a".repeat(64))
            .bind(phase)
            .execute(db.pool())
            .await
            .unwrap();
        }
        (db, device)
    }

    async fn note_home_of(db: &anlg_db_core::Db) -> String {
        sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id = 'note'")
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn pending_of(db: &anlg_db_core::Db) -> Option<String> {
        pending_session_home_move(&mut db.pool().acquire().await.unwrap(), "note")
            .await
            .unwrap()
    }

    async fn finish_cloud_deletes(db: &anlg_db_core::Db) {
        sqlx::query(
            "UPDATE attachment_transfer_jobs SET phase = 'completed';
             UPDATE session_attachments SET cloud_object_key = '', storage_kind = 'local_file'",
        )
        .execute(db.pool())
        .await
        .unwrap();
    }

    async fn add_attachment(db: &anlg_db_core::Db, id: &str, enabled: i64, key: &str, local: bool) {
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, sha256, size_bytes, cloud_sync_enabled, cloud_object_key
             ) VALUES (?1, 'me', 'note', ?2, 1, ?3, ?4)",
        )
        .bind(id)
        .bind("b".repeat(64))
        .bind(enabled)
        .bind(key)
        .execute(db.pool())
        .await
        .unwrap();
        if local {
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
                 VALUES (?1, 'note', ?1 || '.bin')",
            )
            .bind(id)
            .execute(db.pool())
            .await
            .unwrap();
        }
        if !key.is_empty() && enabled == 0 {
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, object_key, attempt_count, phase
                 ) VALUES (?1 || '-delete', ?1, 'note', 'me', 'delete', ?2, 1, ?3, 1, 'retry_wait')",
            )
            .bind(id)
            .bind("b".repeat(64))
            .bind(key)
            .execute(db.pool())
            .await
            .unwrap();
        }
    }

    async fn backup_flags(db: &anlg_db_core::Db) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT id || ':' || cloud_sync_enabled FROM session_attachments ORDER BY id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    async fn unfinished_jobs(db: &anlg_db_core::Db) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT attachment_id || ':' || direction FROM attachment_transfer_jobs
             WHERE phase <> 'completed' ORDER BY attachment_id, direction",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn keeping_a_backed_up_note_on_this_device_waits_for_its_cloud_copies() {
        let (db, device) = note_with_recording("objects/audio", None).await;

        assert_eq!(
            begin_session_home_move(db.pool(), "note", &device, true)
                .await
                .unwrap(),
            HomeMove::Pending
        );
        let jobs: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT job.direction, job.workspace_id, job.object_key, attachment.cloud_sync_enabled
             FROM attachment_transfer_jobs AS job
             JOIN session_attachments AS attachment ON attachment.id = job.attachment_id
             WHERE job.phase <> 'completed'",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            jobs,
            [(
                "delete".to_string(),
                "me".to_string(),
                "objects/audio".to_string(),
                0
            )]
        );
        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(pending_of(&db).await, Some(device.clone()));

        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");

        finish_cloud_deletes(&db).await;
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, device);
        assert_eq!(pending_of(&db).await, None);
    }

    #[tokio::test]
    async fn a_flagged_recording_that_never_uploaded_moves_at_once() {
        let (db, device) = note_with_recording("", Some("retry_wait")).await;

        assert_eq!(
            begin_session_home_move(db.pool(), "note", &device, false)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        let jobs: Vec<(String, String)> =
            sqlx::query_as("SELECT direction, phase FROM attachment_transfer_jobs")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(jobs, [("upload".to_string(), "completed".to_string())]);
        assert_eq!(note_home_of(&db).await, device);
        assert_eq!(pending_of(&db).await, None);
    }

    #[tokio::test]
    async fn cancelling_a_pending_move_turns_backup_back_on_only_where_it_was_on() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        add_attachment(&db, "kept-off", 0, "objects/kept-off", true).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        assert_eq!(
            unfinished_jobs(&db).await,
            ["audio:delete", "kept-off:delete"]
        );

        assert_eq!(
            cancel_session_home_move(db.pool(), "note").await.unwrap(),
            1
        );

        assert_eq!(pending_of(&db).await, None);
        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(backup_flags(&db).await, ["audio:1", "kept-off:0"]);
        assert_eq!(unfinished_jobs(&db).await, ["kept-off:delete"]);
        finish_cloud_deletes(&db).await;
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");
    }

    #[tokio::test]
    async fn moving_back_to_personal_turns_backup_back_on_for_what_the_move_turned_off() {
        let (db, device) = note_with_recording("", None).await;
        add_attachment(&db, "kept-off", 0, "", true).await;
        assert_eq!(
            begin_session_home_move(db.pool(), "note", &device, true)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        assert_eq!(backup_flags(&db).await, ["audio:0", "kept-off:0"]);

        begin_session_home_move(db.pool(), "note", "me", true)
            .await
            .unwrap();

        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(backup_flags(&db).await, ["audio:1", "kept-off:0"]);
    }

    #[tokio::test]
    async fn a_file_that_is_only_on_another_device_blocks_the_move_and_changes_nothing() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        add_attachment(&db, "elsewhere", 1, "", false).await;
        let before = (backup_flags(&db).await, unfinished_jobs(&db).await);

        assert!(matches!(
            begin_session_home_move(db.pool(), "note", &device, true).await,
            Err(NoteHomeError::NotOnThisDevice)
        ));
        assert_eq!(
            (backup_flags(&db).await, unfinished_jobs(&db).await),
            before
        );
        assert_eq!(note_home_of(&db).await, "me");

        sqlx::query("UPDATE session_attachments SET cloud_sync_enabled = 0, cloud_object_key = ''")
            .execute(db.pool())
            .await
            .unwrap();
        assert!(matches!(
            move_session_home(db.pool(), "note", &device).await,
            Err(NoteHomeError::NotOnThisDevice)
        ));
        assert_eq!(note_home_of(&db).await, "me");
    }

    #[tokio::test]
    async fn a_recording_only_in_cloud_backup_downloads_before_its_cloud_copy_goes() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        sqlx::query("UPDATE attachment_local_state SET availability = 'absent'")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(
            begin_session_home_move(db.pool(), "note", &device, true)
                .await
                .unwrap(),
            HomeMove::Pending
        );
        assert_eq!(unfinished_jobs(&db).await, ["audio:download"]);
        sqlx::query(
            "UPDATE attachment_transfer_jobs SET phase = 'completed';
             UPDATE session_attachments SET cloud_object_key = ''",
        )
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(pending_of(&db).await, Some(device.clone()));

        sqlx::query("UPDATE attachment_local_state SET availability = 'present'")
            .execute(db.pool())
            .await
            .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);
    }

    #[tokio::test]
    async fn a_move_waits_while_offline_or_signed_into_another_account() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE attachment_transfer_jobs SET phase = 'retry_wait', attempt_count = 3,
               last_error = 'offline'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(pending_of(&db).await, Some(device.clone()));

        finish_cloud_deletes(&db).await;
        let binding = |account: &'static str| {
            sqlx::query(
                "UPDATE app_settings SET value_json = json_set(value_json, '$.workspace_id', ?)
                 WHERE id = 'cloudsync_workspace_binding'",
            )
            .bind(account)
            .execute(db.pool())
        };
        binding("someone-else").await.unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(pending_of(&db).await, Some(device.clone()));
        assert_eq!(note_home_of(&db).await, "me");

        binding("me").await.unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);
    }

    #[tokio::test]
    async fn a_move_waits_while_signed_out() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        finish_cloud_deletes(&db).await;
        let binding: String = sqlx::query_scalar(
            "SELECT value_json FROM app_settings WHERE id = 'cloudsync_workspace_binding'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        sqlx::query("DELETE FROM app_settings WHERE id = 'cloudsync_workspace_binding'")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(pending_of(&db).await, Some(device.clone()));
        assert_eq!(note_home_of(&db).await, "me");

        sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES ('cloudsync_workspace_binding', ?)",
        )
        .bind(binding)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);
    }

    #[tokio::test]
    async fn a_recording_another_device_adds_while_waiting_downloads_before_the_move() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        finish_cloud_deletes(&db).await;
        add_attachment(&db, "synced", 1, "objects/synced", false).await;

        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(pending_of(&db).await, Some(device.clone()));
        assert_eq!(backup_flags(&db).await, ["audio:0", "synced:0"]);
        assert_eq!(unfinished_jobs(&db).await, ["synced:download"]);

        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
             VALUES ('synced', 'note', 'synced.bin')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        finish_cloud_deletes(&db).await;
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);

        assert_eq!(
            begin_session_home_move(db.pool(), "note", "me", true)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        assert_eq!(backup_flags(&db).await, ["audio:1", "synced:1"]);
    }

    #[tokio::test]
    async fn a_recording_another_device_has_not_uploaded_keeps_its_backup_while_the_move_waits() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        finish_cloud_deletes(&db).await;
        add_attachment(&db, "elsewhere", 1, "", false).await;

        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");
        assert_eq!(pending_of(&db).await, Some(device.clone()));
        assert_eq!(backup_flags(&db).await, ["audio:0", "elsewhere:1"]);
        assert!(unfinished_jobs(&db).await.is_empty());

        sqlx::query("UPDATE session_attachments SET cloud_object_key = 'objects/elsewhere' WHERE id = 'elsewhere'")
            .execute(db.pool())
            .await
            .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(backup_flags(&db).await, ["audio:0", "elsewhere:0"]);
        assert_eq!(unfinished_jobs(&db).await, ["elsewhere:download"]);
    }

    #[tokio::test]
    async fn a_pending_move_survives_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("library.sqlite");
        let device = {
            let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
            crate::prepare_schema(&db).await.unwrap();
            crate::claim_cloudsync_workspace(db.pool(), "me")
                .await
                .unwrap();
            let device = ensure_device_home(db.pool()).await.unwrap();
            sqlx::query(
                "INSERT INTO sessions (id, workspace_id, owner_user_id) VALUES ('note', 'me', 'me');
                 INSERT INTO session_attachments (
                   id, workspace_id, session_id, sha256, size_bytes, cloud_sync_enabled, cloud_object_key
                 ) VALUES ('audio', 'me', 'note', ?1, 1, 1, 'objects/audio');
                 INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
                   VALUES ('audio', 'note', 'audio.wav')",
            )
            .bind("a".repeat(64))
            .execute(db.pool())
            .await
            .unwrap();
            begin_session_home_move(db.pool(), "note", &device, true)
                .await
                .unwrap();
            db.pool().close().await;
            device
        };

        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        assert_eq!(pending_of(&db).await, Some(device.clone()));
        finish_cloud_deletes(&db).await;
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);
    }

    #[tokio::test]
    async fn a_note_deleted_while_waiting_closes_its_pending_move() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();

        sqlx::query("UPDATE sessions SET deleted_at = '2026-12-19T00:00:00Z'")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        let phases: Vec<String> = sqlx::query_scalar("SELECT phase FROM note_home_moves")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(phases, ["done"]);
    }

    #[tokio::test]
    async fn moving_into_personal_never_waits_and_replaces_a_pending_move() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();

        assert_eq!(
            begin_session_home_move(db.pool(), "note", "me", true)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        assert_eq!(pending_of(&db).await, None);
        finish_cloud_deletes(&db).await;
        assert_eq!(
            begin_session_home_move(db.pool(), "note", &device, true)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        assert_eq!(
            begin_session_home_move(db.pool(), "note", "me", true)
                .await
                .unwrap(),
            HomeMove::Moved
        );
        assert_eq!(note_home_of(&db).await, "me");
    }

    #[tokio::test]
    async fn a_recording_added_while_waiting_stays_out_of_backup_too() {
        let (db, device) = note_with_recording("objects/audio", None).await;
        begin_session_home_move(db.pool(), "note", &device, true)
            .await
            .unwrap();
        finish_cloud_deletes(&db).await;
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, sha256, size_bytes, cloud_sync_enabled
             ) VALUES ('later', 'me', 'note', ?1, 1, 1);
             INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes
             ) VALUES ('later-upload', 'later', 'note', 'me', 'upload', ?1, 1)",
        )
        .bind("a".repeat(64))
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 0);
        assert_eq!(note_home_of(&db).await, "me");

        sqlx::query(
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
             VALUES ('later', 'note', 'later.wav')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(resume_session_home_moves(db.pool()).await.unwrap(), 1);
        assert_eq!(note_home_of(&db).await, device);
    }

    #[tokio::test]
    async fn a_local_only_move_that_needs_cloud_cleanup_changes_nothing() {
        let (db, device) = note_with_recording("objects/audio", Some("failed")).await;
        let snapshot = || async {
            sqlx::query_as::<_, (String, String, String, i64)>(
                "SELECT
                   (SELECT workspace_id FROM sessions WHERE id = 'note'),
                   (SELECT group_concat(id || ':' || cloud_sync_enabled || ':' || cloud_object_key || ':' || updated_at)
                      FROM session_attachments),
                   (SELECT group_concat(id || ':' || direction || ':' || phase) FROM attachment_transfer_jobs),
                   (SELECT count(*) FROM note_home_moves)",
            )
            .fetch_one(db.pool())
            .await
            .unwrap()
        };
        let before = snapshot().await;

        assert!(matches!(
            begin_session_home_move(db.pool(), "note", &device, false).await,
            Err(NoteHomeError::AttachmentBackups)
        ));
        assert_eq!(snapshot().await, before);
    }
}
