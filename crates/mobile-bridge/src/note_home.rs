use anlg_db_app::{HomeMove, NoteHome, NoteHomeError, NoteHomeKind};
use serde::Serialize;
use sqlx::SqlitePool;

use crate::error::{BridgeError, serialization_error};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NoteHomeJson {
    workspace_id: String,
    kind: &'static str,
    is_default: bool,
}

fn note_home_json(home: NoteHome, default_workspace_id: &str) -> NoteHomeJson {
    NoteHomeJson {
        is_default: home.workspace_id == default_workspace_id,
        kind: match home.kind {
            NoteHomeKind::Personal => "personal",
            NoteHomeKind::Device => "device",
        },
        workspace_id: home.workspace_id,
    }
}

pub(crate) async fn list_note_homes(pool: &SqlitePool) -> Result<String, BridgeError> {
    let mut conn = pool.acquire().await.map_err(note_home_error)?;
    let homes = anlg_db_app::list_note_homes(&mut conn)
        .await
        .map_err(note_home_error)?;
    let default_workspace_id = anlg_db_app::resolve_note_home(&mut conn, Default::default())
        .await
        .map_err(note_home_error)?;
    let homes: Vec<_> = homes
        .into_iter()
        .map(|home| note_home_json(home, &default_workspace_id))
        .collect();
    serde_json::to_string(&homes).map_err(serialization_error)
}

pub(crate) async fn session_note_home(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<String, BridgeError> {
    let mut conn = pool.acquire().await.map_err(note_home_error)?;
    let workspace_id: Option<String> =
        sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id = ? AND deleted_at IS NULL")
            .bind(session_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(note_home_error)?;
    let default_workspace_id = anlg_db_app::resolve_note_home(&mut conn, Default::default())
        .await
        .map_err(note_home_error)?;
    let home = match workspace_id {
        Some(workspace_id) => anlg_db_app::list_note_homes(&mut conn)
            .await
            .map_err(note_home_error)?
            .into_iter()
            .find(|home| home.workspace_id == workspace_id)
            .map(|home| note_home_json(home, &default_workspace_id)),
        None => None,
    };
    serde_json::to_string(&home).map_err(serialization_error)
}

pub(crate) async fn set_note_home_default(
    pool: &SqlitePool,
    workspace_id: &str,
) -> Result<(), BridgeError> {
    let mut conn = pool.acquire().await.map_err(note_home_error)?;
    anlg_db_app::set_note_home_default(&mut conn, workspace_id)
        .await
        .map_err(note_home_error)
}

pub(crate) async fn move_session_home(
    pool: &SqlitePool,
    session_id: &str,
    workspace_id: &str,
) -> Result<String, BridgeError> {
    match anlg_db_app::begin_session_home_move(pool, session_id, workspace_id, false).await {
        Ok(HomeMove::Moved) => Ok("moved".to_string()),
        Ok(HomeMove::Pending) => Err(note_home_error("note move is still pending")),
        Err(NoteHomeError::AttachmentBackups) => Ok("attachment_backups".to_string()),
        Err(NoteHomeError::Shared) => Ok("shared".to_string()),
        Err(NoteHomeError::NotOnThisDevice) => Ok("not_on_this_device".to_string()),
        Err(error) => Err(note_home_error(error)),
    }
}

fn note_home_error(error: impl std::fmt::Display) -> BridgeError {
    BridgeError::QueryFailed {
        reason: error.to_string(),
    }
}
