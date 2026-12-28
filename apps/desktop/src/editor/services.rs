use desktop_runtime::{
    CancellationToken, DocumentId, DocumentSnapshot, DocumentWatch, DocumentWatchEvent,
    RuntimeHandle, ServiceError,
};
use futures::{SinkExt, channel::mpsc};

use super::menu::{MentionCandidate, MentionTarget};
use crate::chat::search::readable_mentions;

pub(super) async fn mentions(
    runtime: RuntimeHandle,
    query: String,
    cancel: CancellationToken,
) -> Result<Vec<MentionCandidate>, String> {
    runtime.read(cancel, move |services| async move {
        let rows = readable_mentions(
            &services,
            "SELECT id, label, kind FROM (
              SELECT id, name AS label, 'human' AS kind FROM humans WHERE deleted_at IS NULL
              UNION ALL SELECT id, title AS label, 'session' AS kind FROM sessions WHERE deleted_at IS NULL
              UNION ALL SELECT id, name AS label, 'organization' AS kind FROM organizations WHERE deleted_at IS NULL
            ) WHERE instr(lower(label), lower(?2)) > 0 ORDER BY label COLLATE NOCASE, kind, id LIMIT ?1",
            Some(&query),
            |label| !label.trim().is_empty(),
        ).await?;
        Ok(rows.into_iter().filter_map(|(id, label, kind)| {
            let target = match kind.as_str() {
                "human" => MentionTarget::Human(id),
                "session" => MentionTarget::Session(id),
                "organization" => MentionTarget::Organization(id),
                _ => return None,
            };
            Some(MentionCandidate { label, target })
        }).collect())
    }).map_err(|error| error.to_string())?.receive().await.map_err(|error| error.to_string())
}

pub(super) async fn stored(
    runtime: RuntimeHandle,
    document: DocumentSnapshot,
) -> Result<DocumentWatchEvent, ServiceError> {
    if document.is_unsaved() {
        return Ok(
            match runtime
                .open_session(document.session_id, CancellationToken::new())?
                .receive()
                .await?
                .note
            {
                Some(note) => DocumentWatchEvent::Present(note),
                None => DocumentWatchEvent::Absent { observed_seq: None },
            },
        );
    }
    runtime
        .load_document_observation(
            document.id,
            Some(document.session_id),
            CancellationToken::new(),
        )?
        .receive()
        .await
}

pub(super) async fn watch(
    runtime: RuntimeHandle,
    document: DocumentId,
    cancel: CancellationToken,
    mut sender: mpsc::Sender<Result<DocumentWatchEvent, String>>,
) {
    let result = async {
        let watch = runtime.watch_document_by_id(document)?.receive().await?;
        let mut watch = DocumentWatch(watch);
        loop {
            let snapshot = watch
                .snapshot_and_update()
                .map_err(|error| error.to_string());
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                sent = sender.send(snapshot) => if sent.is_err() { break; },
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                error = watch.0.errors.recv() => {
                    if let Some(error) = error {
                        tokio::select! {
                            _ = cancel.cancelled() => {},
                            _ = sender.send(Err(error.to_string())) => {},
                        }
                    }
                    break;
                },
                changed = watch.0.snapshots.changed() => {
                    if changed.is_err() || watch.0.terminal_error().is_some() {
                        if let Some(error) = watch.0.terminal_error() {
                            tokio::select! {
                                _ = cancel.cancelled() => {},
                                _ = sender.send(Err(error.to_string())) => {},
                            }
                        }
                        break;
                    }
                },
            }
        }
        watch.unsubscribe().await
    }
    .await;
    if let Err(error) = result {
        tokio::select! {
            _ = cancel.cancelled() => {},
            _ = sender.send(Err(error.to_string())) => {},
        }
    }
}
