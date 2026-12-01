use std::{path::PathBuf, sync::Arc};

use desktop_runtime::{
    CancellationToken, OpenSession, RenameSession, Reply, Result, RuntimeHandle, ServiceError,
    SessionId,
};
use serde_json::json;

use super::mutations::{NOW, failure, statement, transaction};

/// Deletion lives in `undo_delete`, which tombstones notes so they can be restored.
#[derive(Clone)]
pub enum NoteCommand {
    Move {
        ids: Arc<[SessionId]>,
        folder: Arc<str>,
    },
}

pub fn directory(runtime: &RuntimeHandle, session: SessionId) -> Result<Reply<PathBuf>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT id FROM sessions WHERE id=? AND deleted_at IS NULL".into(),
                vec![json!(session)],
            )
            .await
            .map_err(failure)?;
        if rows.is_empty() {
            return Err(failure("This note is unavailable."));
        }
        let fs = super::folders::filesystem(&services.vault);
        tokio::task::spawn_blocking(move || {
            let path = fs.resolve_session_dir(&session.0).map_err(failure)?;
            let metadata = path
                .metadata()
                .map_err(|error| failure(format!("Note folder is unavailable: {error}")))?;
            if !metadata.is_dir() {
                return Err(failure("The note folder path is not a directory."));
            }
            Ok(path)
        })
        .await
        .map_err(failure)?
    })
}

/// Renames a note by id. The rename is conditional on the stored row, so it reads that row
/// first and retries once when a concurrent write, such as a live recording's, moved it.
pub async fn rename(
    runtime: &RuntimeHandle,
    id: SessionId,
    title: Arc<str>,
) -> Result<OpenSession> {
    let title: Arc<str> = title.trim().into();
    if title.is_empty() {
        return Err(failure("A note title cannot be empty."));
    }
    let mut retried = false;
    loop {
        let base = runtime
            .open_session(id.clone(), CancellationToken::new())?
            .receive()
            .await?;
        if base.summary.title == title {
            return Ok(base);
        }
        let renamed = runtime
            .rename_session(RenameSession {
                base: base.summary,
                title: title.clone(),
            })?
            .receive()
            .await;
        match renamed {
            Err(ServiceError::Conflict) if !retried => retried = true,
            result => return result,
        }
    }
}

pub fn select_template(
    runtime: &RuntimeHandle,
    session: SessionId,
    template: Arc<str>,
) -> Result<Reply<String>> {
    runtime.submit(move |services| async move {
        transaction(&services.executor,vec![statement(format!("UPDATE session_documents SET template_id=?1,updated_at={NOW} WHERE id=(SELECT id FROM session_documents WHERE session_id=?2 AND kind='note' AND deleted_at IS NULL ORDER BY CASE WHEN id=?2 THEN 0 ELSE 1 END,created_at,id LIMIT 1) AND EXISTS(SELECT 1 FROM templates WHERE id=?1) AND EXISTS(SELECT 1 FROM sessions WHERE id=?2 AND deleted_at IS NULL)"),vec![json!(template),json!(session.0)],Some(1))]).await?;
        Ok("Template selected for this note.".into())
    })
}

pub fn dispatch(runtime: &RuntimeHandle, command: NoteCommand) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let NoteCommand::Move { ids, folder } = command;
        if ids.is_empty() || ids.len() > 100 {
            return Err(failure("Select between 1 and 100 notes"));
        }
        let values = ids.iter().map(|id| json!(id.0)).collect::<Vec<_>>();
        super::folders::move_notes(&services.executor, &services.vault, &values, &folder).await
    })
}
