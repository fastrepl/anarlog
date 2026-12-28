use std::{sync::Arc, time::Duration};

use desktop_runtime::{
    CancellationToken, DocumentId, DocumentSnapshot, DocumentWatch, DocumentWatchEvent,
    RuntimeHandle, ServiceError,
};
use futures::{FutureExt, SinkExt, channel::mpsc, future::OptionFuture};
use gpui::{BackgroundExecutor, Task};
use tokio::sync::Notify;

use super::menu::{MentionCandidate, MentionTarget};
use crate::chat::search::readable_mentions;

const WATCH_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const WATCH_NOTICE_DELAY: Duration = Duration::from_secs(8);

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
    resume: Arc<Notify>,
    executor: BackgroundExecutor,
    mut sender: mpsc::Sender<Result<DocumentWatchEvent, String>>,
) {
    let mut delays = WATCH_RETRY_DELAYS.iter();
    let mut unreported = None;
    loop {
        let _ = resume.notified().now_or_never();
        let mut read = false;
        let Err(error) = follow(
            &runtime,
            &document,
            &cancel,
            &mut unreported,
            &mut read,
            &mut sender,
        )
        .await
        else {
            return;
        };
        let retryable = matches!(error, ServiceError::Busy | ServiceError::Failed(_));
        let error = error.to_string();
        if read {
            delays = WATCH_RETRY_DELAYS.iter();
        }
        if delays.len() == WATCH_RETRY_DELAYS.len() {
            unreported = Some((executor.timer(WATCH_NOTICE_DELAY), error.clone()));
        }
        if let Some(delay) = delays.next().filter(|_| retryable) {
            let timer = executor.timer(*delay);
            if report_overdue(timer, &cancel, &mut unreported, &mut sender)
                .await
                .is_none()
            {
                return;
            }
            continue;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            sent = sender.send(Err(error.clone())) => if sent.is_err() || !retryable { return; },
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = resume.notified() => unreported = Some((executor.timer(WATCH_NOTICE_DELAY), error)),
        }
    }
}

async fn follow(
    runtime: &RuntimeHandle,
    document: &DocumentId,
    cancel: &CancellationToken,
    unreported: &mut Option<(Task<()>, String)>,
    read: &mut bool,
    sender: &mut mpsc::Sender<Result<DocumentWatchEvent, String>>,
) -> Result<(), ServiceError> {
    let opening = async {
        runtime
            .watch_document_by_id(document.clone())?
            .receive()
            .await
    };
    let Some(watch) = report_overdue(opening, cancel, unreported, sender).await else {
        return Ok(());
    };
    let watch = watch?;
    let mut watch = DocumentWatch(watch);
    let result = loop {
        let snapshot = watch.snapshot_and_update();
        if let Some(error) = watch.0.terminal_error() {
            break Err(error);
        }
        *read |= snapshot.is_ok();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Ok(()),
            sent = sender.send(snapshot.map_err(|error| error.to_string())) => {
                if sent.is_err() {
                    break Ok(());
                }
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Ok(()),
            error = watch.0.errors.recv() => {
                break error.or_else(|| watch.0.terminal_error()).map_or(Ok(()), Err);
            }
            changed = watch.0.snapshots.changed() => if changed.is_err() {
                break watch.0.terminal_error().map_or(Ok(()), Err);
            },
        }
    };
    let unsubscribed = watch.unsubscribe().await;
    result.and(unsubscribed)
}

async fn report_overdue<T>(
    work: impl Future<Output = T>,
    cancel: &CancellationToken,
    unreported: &mut Option<(Task<()>, String)>,
    sender: &mut mpsc::Sender<Result<DocumentWatchEvent, String>>,
) -> Option<T> {
    tokio::pin!(work);
    loop {
        let overdue = OptionFuture::from(unreported.as_mut().map(|(notice, _)| notice));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            done = &mut work => return Some(done),
            Some(()) = overdue => {}
        }
        if let Some((_, error)) = unreported.take() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                sent = sender.send(Err(error)) => if sent.is_err() { return None; },
            }
        }
    }
}
