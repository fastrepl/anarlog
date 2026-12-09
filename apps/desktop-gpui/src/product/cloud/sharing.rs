use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
    time::{Duration, Instant},
};

use desktop_runtime::{CancellationToken, Result, ServiceError, Services, SessionId};
use futures::{channel::mpsc, future::BoxFuture};
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row as _, SqlitePool};
use tokio::sync::{MutexGuard, Notify};
use zeroize::Zeroizing;

use super::{
    CloudHost, CloudServices, Core, account,
    auth::AuthLease,
    choice, field,
    sync::SyncTicket,
    target,
    transport::{Transport, failure, first, text, uuid},
};
use crate::{
    editor::comment_anchors::{CommentAnchor, MAX_ANCHOR_CONTEXT_BYTES, MAX_ANCHOR_EXACT_BYTES},
    product::{
        services::{Action, Mutation, Operation, Scope},
        sharing::{
            AccessEntry, Capability, EntryKind, GeneralAccess, ManagedShare,
            comments::{
                AutoPublishOutcome, MAX_COMMENT_BODY_BYTES, ManagedShareSnapshotInput,
                PublishedShareSnapshot, ReconciliationOutcome, ShareComment,
                SharedNoteConflictRecovery, SharedNoteDraft, SharedNoteSaveSnapshot,
                SharedNoteSaveUpdate, WebEditBase, WebEditOutcome, hash_share_projection,
            },
            recap_invitees,
        },
    },
};

/// Outcome of flushing editor drafts via `CloudHost::flush_editor` before entering a
/// `Core::mutations` or `ShareReconciliationCoordinator` critical section. Keeping draft flushes
/// outside `Core::mutations` prevents lock cycles with the single-threaded host dispatcher during
/// `pause_writers` / `cloud.shutdown()`, while the snapshotted edit epoch ensures unsaved edits
/// arriving after the flush cannot be clobbered or omitted.
pub(super) struct EditorFlush {
    session: Option<SessionId>,
    result: Option<Result<u64>>,
}

impl EditorFlush {
    pub(super) async fn run(host: &dyn CloudHost, session: &SessionId) -> Self {
        let epoch_before = host.editor_edit_epoch(session);
        let result = host
            .flush_editor(session.clone())
            .await
            .map(|()| epoch_before);
        Self {
            session: Some(session.clone()),
            result: Some(result),
        }
    }

    pub(super) fn ok() -> Self {
        Self {
            session: None,
            result: Some(Ok(0)),
        }
    }

    pub(super) fn is_ok(&self) -> bool {
        matches!(self.result, Some(Ok(_)))
    }

    pub(super) fn is_current(&self, host: &dyn CloudHost, session: &SessionId) -> bool {
        match &self.result {
            Some(Ok(flushed_epoch)) => match &self.session {
                Some(flushed_session) => {
                    flushed_session == session && host.editor_edit_epoch(session) == *flushed_epoch
                }
                None => true,
            },
            Some(Err(_)) | None => false,
        }
    }

    pub(super) fn check(&mut self, host: &dyn CloudHost, session: &SessionId) -> Result<()> {
        match &self.result {
            Some(Ok(flushed_epoch)) => {
                if let Some(flushed_session) = &self.session
                    && (flushed_session != session
                        || host.editor_edit_epoch(session) != *flushed_epoch)
                {
                    return Err(ServiceError::Busy);
                }
                Ok(())
            }
            Some(Err(_)) => match self.result.take() {
                Some(Err(error)) => Err(error),
                _ => unreachable!(),
            },
            None => Err(ServiceError::Busy),
        }
    }
}

const INTERACTIVE_REFLUSH_REACQUIRE_TIMEOUT: Duration = Duration::from_millis(250);
const AUTO_PUBLISH_STALE_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_AUTO_PUBLISH_STALE_RETRIES: u8 = 4;
const MAX_INITIAL_SHARE_REFLUSH_ATTEMPTS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReflushOutcome {
    Acquired,
    Contended,
}

pub(super) struct AutoPublishFollowUp {
    account_id: String,
    session_id: SessionId,
    delay: Duration,
}

async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn ticket_cancelled_or_pending(ticket: Option<&SyncTicket>) {
    match ticket {
        Some(ticket) => ticket.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Holds the active `Core::mutations` guard alongside the cancellation/account context needed to
/// temporarily drop `Core::mutations` for a fresh host editor flush (such as after replaying a
/// pending share snapshot or creating a share) without risking host-dispatcher lock cycles.
pub(super) struct MutationSession<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    cancel: Option<&'a CancellationToken>,
    ticket: Option<&'a SyncTicket>,
    expected_account: Option<Arc<str>>,
    blocking: bool,
    auto_publish_follow_up: Option<AutoPublishFollowUp>,
}

impl<'a> MutationSession<'a> {
    pub(super) fn locked(guard: MutexGuard<'a, ()>) -> Self {
        Self {
            guard: Some(guard),
            cancel: None,
            ticket: None,
            expected_account: None,
            blocking: false,
            auto_publish_follow_up: None,
        }
    }

    pub(super) fn interactive(
        guard: MutexGuard<'a, ()>,
        cancel: Option<&'a CancellationToken>,
        ticket: Option<&'a SyncTicket>,
        expected_account: Option<Arc<str>>,
    ) -> Self {
        Self {
            guard: Some(guard),
            cancel,
            ticket,
            expected_account,
            blocking: false,
            auto_publish_follow_up: None,
        }
    }

    pub(super) fn blocking(
        guard: MutexGuard<'a, ()>,
        ticket: Option<&'a SyncTicket>,
        expected_account: Option<Arc<str>>,
    ) -> Self {
        Self {
            guard: Some(guard),
            cancel: None,
            ticket,
            expected_account,
            blocking: true,
            auto_publish_follow_up: None,
        }
    }

    fn is_locked(&self) -> bool {
        self.guard.is_some()
    }

    fn request_auto_publish_follow_up(
        &mut self,
        account_id: &str,
        session: &SessionId,
        delay: Duration,
    ) {
        self.auto_publish_follow_up = Some(AutoPublishFollowUp {
            account_id: account_id.to_owned(),
            session_id: session.clone(),
            delay,
        });
    }

    pub(super) fn take_auto_publish_follow_up(&mut self) -> Option<AutoPublishFollowUp> {
        self.auto_publish_follow_up.take()
    }

    /// Releases `Core::mutations`, performs a fresh `EditorFlush::run` outside all cloud locks,
    /// re-acquires `Core::mutations`, and revalidates shutdown, cancellation, teardown ticket, and
    /// signed-in account before returning. Callers must drop any `ShareReconciliationGuard` first.
    ///
    /// Interactive callers use a bounded blocking reacquire and return `ReflushOutcome::Contended`
    /// if another mutation keeps `Core::mutations` busy, so an already-committed retried snapshot
    /// is never reported to the user as `ServiceError::Busy`.
    async fn reflush_editor(
        &mut self,
        core: &'a Core,
        services: &Services,
        session: &SessionId,
        flush: &mut EditorFlush,
    ) -> Result<ReflushOutcome> {
        drop(self.guard.take());

        if services.shutdown_requested.is_cancelled()
            || self.cancel.is_some_and(CancellationToken::is_cancelled)
            || self.ticket.is_some_and(|t| t.check(&core.sync).is_err())
        {
            return Err(ServiceError::Cancelled);
        }

        let next_flush = tokio::select! {
            biased;
            _ = cancelled_or_pending(self.cancel) => return Err(ServiceError::Cancelled),
            _ = services.shutdown_requested.cancelled() => return Err(ServiceError::Cancelled),
            _ = ticket_cancelled_or_pending(self.ticket) => return Err(ServiceError::Cancelled),
            res = EditorFlush::run(core.host.as_ref(), session) => res,
        };

        let guard = if self.blocking {
            tokio::select! {
                biased;
                _ = cancelled_or_pending(self.cancel) => return Err(ServiceError::Cancelled),
                _ = services.shutdown_requested.cancelled() => return Err(ServiceError::Cancelled),
                _ = ticket_cancelled_or_pending(self.ticket) => return Err(ServiceError::Cancelled),
                guard = core.mutations.lock() => Some(guard),
            }
        } else {
            tokio::select! {
                biased;
                _ = cancelled_or_pending(self.cancel) => return Err(ServiceError::Cancelled),
                _ = services.shutdown_requested.cancelled() => return Err(ServiceError::Cancelled),
                _ = ticket_cancelled_or_pending(self.ticket) => return Err(ServiceError::Cancelled),
                guard = core.mutations.lock() => Some(guard),
                _ = tokio::time::sleep(INTERACTIVE_REFLUSH_REACQUIRE_TIMEOUT) => None,
            }
        };

        if services.shutdown_requested.is_cancelled()
            || self.cancel.is_some_and(CancellationToken::is_cancelled)
            || self.ticket.is_some_and(|t| t.check(&core.sync).is_err())
            || self.expected_account.as_deref().is_some_and(|expected| {
                core.auth.identity().account_id.as_deref() != Some(expected)
            })
        {
            return Err(ServiceError::Cancelled);
        }

        let Some(guard) = guard else {
            return Ok(ReflushOutcome::Contended);
        };

        self.guard = Some(guard);
        *flush = next_flush;
        Ok(ReflushOutcome::Acquired)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct LocalSourceBaseline {
    pub title: String,
    pub body: Value,
    pub participants: Vec<String>,
    pub meeting_at: String,
}

impl From<&ShareSource> for LocalSourceBaseline {
    fn from(source: &ShareSource) -> Self {
        Self {
            title: source.title.clone(),
            body: source.body.clone(),
            participants: source.participants.clone(),
            meeting_at: source.meeting_at.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct KeptWebSnapshot {
    pub revision: u64,
    pub title: String,
    pub body: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Publication {
    pub share_id: String,
    pub workspace_id: String,
    pub revision: u64,
    pub pending: Option<Value>,
    /// Local desktop draft baseline captured when `pending` carries a kept web snapshot
    /// (such as an audio toggle after Keep Web), so both replay paths preserve the
    /// unchanged-draft fingerprint instead of fingerprinting the web payload.
    #[serde(default)]
    pub pending_local_baseline: Option<LocalSourceBaseline>,
    pub conflict: Option<Value>,
    #[serde(default)]
    pub attachments: Vec<Value>,
    /// Fingerprint of the local content last published or kept, so sharing actions republish
    /// only after the note changes.
    #[serde(default)]
    pub source: Option<String>,
    /// Local summary document ID confirmed as the published snapshot's source.
    #[serde(default)]
    pub summary_id: Option<String>,
    /// Local summary document ID captured when constructing `pending`.
    #[serde(default)]
    pub pending_summary_id: Option<String>,
    /// Durable copy of the accepted web snapshot at `revision` when Keep Web diverged from the
    /// local desktop draft, surviving ephemeral shared-cache eviction across account switches.
    #[serde(default)]
    pub kept_web_snapshot: Option<KeptWebSnapshot>,
    /// Monotonic local journal version used for optimistic CAS writes to `app_settings`.
    #[serde(default)]
    pub journal_version: u64,
}

type ShareReconciliationLocks = HashMap<(String, String), Weak<tokio::sync::Mutex<()>>>;

#[derive(Default)]
pub(super) struct ShareReconciliationCoordinator {
    per_share: StdMutex<ShareReconciliationLocks>,
    #[cfg(test)]
    contentions: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    contended: Notify,
}

pub(super) struct ShareReconciliationGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl ShareReconciliationCoordinator {
    pub(super) async fn lock(&self, account_id: &str, share_id: &str) -> ShareReconciliationGuard {
        let mutex = {
            let mut map = self.per_share.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, weak| weak.strong_count() > 0);
            let key = (account_id.to_owned(), share_id.to_owned());
            if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key, Arc::downgrade(&created));
                created
            }
        };
        let guard = match mutex.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                #[cfg(test)]
                {
                    self.contentions
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    self.contended.notify_waiters();
                }
                mutex.lock_owned().await
            }
        };
        ShareReconciliationGuard { _guard: guard }
    }

    #[cfg(test)]
    pub(super) fn contentions(&self) -> usize {
        self.contentions.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) async fn wait_for_contention_after(&self, previous: usize) {
        loop {
            let notified = self.contended.notified();
            if self.contentions() > previous {
                return;
            }
            notified.await;
        }
    }
}

pub(super) struct ShareSource {
    pub summary_id: String,
    pub title: String,
    pub body: Value,
    pub workspace: String,
    pub participants: Vec<String>,
    pub meeting_at: String,
}

pub(super) enum ConflictSource {
    Available(ShareSource),
    RecordedSummaryDeleted { title: String },
}

enum PublishTrackOutcome {
    Published,
    PublishedNeedsFollowUp,
    Unchanged { matched_hash: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingAutoPublishAction {
    Clear,
    Persist,
}

enum InternalAutoPublishOutcome {
    Completed(AutoPublishOutcome),
    PublishedNeedsFollowUp,
}

impl Core {
    pub(super) async fn share_comments(&self, lease: &AuthLease, share: &str) -> Result<Value> {
        let mut comments = Vec::new();
        let mut bytes = 0usize;
        let mut cursor = (Value::Null, Value::Null);
        loop {
            let page = self.rpc(lease, "list_session_share_comments", json!({"p_share_id": share, "p_before_created_at": cursor.0, "p_before_comment_id": cursor.1, "p_limit": 30})).await?;
            let page = page
                .as_array()
                .filter(|rows| rows.len() <= 30)
                .ok_or_else(|| failure("Invalid comments page"))?;
            super::transport::check_directory_size(comments.len(), page, &mut bytes)?;
            comments.extend(page.iter().cloned());
            if page.len() < 30 {
                comments.reverse();
                return Ok(Value::Array(comments));
            }
            let last = page
                .last()
                .ok_or_else(|| failure("Missing comment cursor"))?;
            let next = (last["created_at"].clone(), last["comment_id"].clone());
            if next == cursor || next.0.as_str().is_none() || next.1.as_str().is_none() {
                return Err(failure("Invalid comment cursor"));
            }
            cursor = next;
        }
    }
    pub(super) async fn share_state(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
    ) -> Result<Option<Publication>> {
        self.share_state_for_account(services, account(lease)?, session)
            .await
    }

    pub(super) async fn share_state_for_account(
        &self,
        services: &Services,
        account_id: &str,
        session: &SessionId,
    ) -> Result<Option<Publication>> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                .bind(journal_id(account_id, session))
                .fetch_optional(services.db.pool())
                .await
                .map_err(|_| failure("Cannot load share publication journal"))?;
        value
            .map(|value| {
                serde_json::from_str(&value).map_err(|_| {
                    failure("Share publication journal is damaged; original data retained")
                })
            })
            .transpose()
    }

    pub(super) async fn save_share_state(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        publication: &mut Publication,
    ) -> Result<()> {
        lease.check()?;
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| failure("Cannot save publication state; retry without closing the app"))?;
        save_share_state_tx(&mut tx, account(lease)?, session, publication).await?;
        tx.commit()
            .await
            .map_err(|_| failure("Cannot save publication state; retry without closing the app"))?;
        Ok(())
    }

    pub(super) async fn share_source(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        flush: &mut EditorFlush,
    ) -> Result<ShareSource> {
        self.share_source_for_summary(services, lease, scope, None, flush)
            .await
    }

    pub(super) async fn share_source_for_summary(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        preferred_summary_id: Option<&str>,
        flush: &mut EditorFlush,
    ) -> Result<ShareSource> {
        match self
            .conflict_source_for_summary(services, lease, scope, preferred_summary_id, flush)
            .await?
        {
            ConflictSource::Available(source) => Ok(source),
            ConflictSource::RecordedSummaryDeleted { .. } => Err(failure(
                "The summary backing this shared note is no longer available",
            )),
        }
    }

    pub(super) async fn conflict_source_for_summary(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        preferred_summary_id: Option<&str>,
        flush: &mut EditorFlush,
    ) -> Result<ConflictSource> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Open a meeting to share"))?;
        flush.check(self.host.as_ref(), session)?;
        lease.check()?;
        let session_row = sqlx::query(
            "SELECT workspace_id, owner_user_id, title,
               CASE WHEN datetime(started_at) IS NOT NULL THEN started_at ELSE created_at END AS meeting_at
             FROM sessions
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(session.0.as_ref())
        .fetch_optional(services.db.pool())
        .await
        .map_err(|_| failure("Cannot read meeting"))?
        .ok_or_else(|| {
            if preferred_summary_id.is_some() {
                failure("The summary backing this shared note is no longer available")
            } else {
                failure("This meeting has no summary to share")
            }
        })?;
        let workspace: String = session_row
            .try_get("workspace_id")
            .map_err(|_| failure("Invalid meeting workspace"))?;
        let owner: String = session_row
            .try_get("owner_user_id")
            .map_err(|_| failure("Invalid meeting owner"))?;
        // Workspace owners and admins share any note; other active members share their own.
        let local_access: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM workspace_memberships m JOIN workspaces w ON w.id = m.workspace_id WHERE m.workspace_id = ? AND m.user_id = ? AND (m.role IN ('owner', 'admin') OR (w.kind = 'shared' AND m.role <> '' AND ?)) AND m.deleted_at IS NULL AND w.deleted_at IS NULL)")
            .bind(&workspace).bind(account(lease)?).bind(owner == account(lease)?).fetch_one(services.db.pool()).await
            .map_err(|_| failure("Cannot verify workspace membership"))?;
        let routed = anlg_db_app::local_library_remote_workspace(services.db.pool(), &workspace)
            .await
            .map_err(|_| failure("Cannot verify local library routing"))?;
        let personal = routed == account(lease)?;
        if !local_access
            && !(personal
                && (owner == account(lease)? || owner == "00000000-0000-0000-0000-000000000000"))
        {
            return Err(failure("This account does not own this meeting"));
        }
        let remote_workspace = scope.workspace_id.as_deref().unwrap_or(&routed).to_owned();
        uuid(&remote_workspace)?;
        if remote_workspace != routed {
            let can_share: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspace_memberships m JOIN workspaces w ON w.id = m.workspace_id WHERE m.workspace_id = ? AND m.user_id = ? AND m.role IN ('owner', 'admin') AND m.deleted_at IS NULL AND w.deleted_at IS NULL)")
                .bind(&remote_workspace).bind(account(lease)?).fetch_one(services.db.pool()).await.map_err(|_| failure("Cannot verify destination workspace"))?;
            if !can_share {
                return Err(failure(
                    "This account cannot publish into the selected workspace",
                ));
            }
        }
        let title = session_row
            .try_get::<String, _>("title")
            .map_err(|_| failure("Invalid meeting title"))?;
        let doc_row = match preferred_summary_id {
            Some(target_summary_id) => {
                let Some(row) = sqlx::query(
                    "SELECT id AS summary_id, body, body_format
                     FROM session_documents
                     WHERE id = ? AND session_id = ? AND deleted_at IS NULL
                       AND kind IN ('summary', 'template_output')",
                )
                .bind(target_summary_id)
                .bind(session.0.as_ref())
                .fetch_optional(services.db.pool())
                .await
                .map_err(|_| failure("Cannot read meeting"))?
                else {
                    return Ok(ConflictSource::RecordedSummaryDeleted { title });
                };
                row
            }
            None => sqlx::query(
                "SELECT id AS summary_id, body, body_format
                 FROM session_documents
                 WHERE session_id = ? AND deleted_at IS NULL
                   AND kind IN ('summary', 'template_output')
                 ORDER BY sort_order, id LIMIT 1",
            )
            .bind(session.0.as_ref())
            .fetch_optional(services.db.pool())
            .await
            .map_err(|_| failure("Cannot read meeting"))?
            .ok_or_else(|| failure("This meeting has no summary to share"))?,
        };
        let body: String = doc_row
            .try_get("body")
            .map_err(|_| failure("Invalid meeting body"))?;
        let format: String = doc_row
            .try_get("body_format")
            .map_err(|_| failure("Invalid meeting format"))?;
        if body.len() > 2 * 1024 * 1024 {
            return Err(failure("Meeting exceeds sharing size limit"));
        }
        let document = match format.as_str() {
            "prosemirror_json" => {
                serde_json::from_str(&body).map_err(|_| failure("Meeting document is malformed"))?
            }
            "markdown" => anlg_tiptap::md_to_tiptap_json(&body)
                .map_err(|_| failure("Meeting markdown is malformed"))?,
            _ => return Err(failure("Meeting document format cannot be shared")),
        };
        validate_document(&document)?;
        if document["content"].as_array().is_none_or(Vec::is_empty) {
            return Err(failure("Generate a summary before sharing"));
        }
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT COALESCE(NULLIF(h.name, ''), p.display_name)
             FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
             WHERE p.session_id = ? AND p.human_id <> '' AND p.source <> 'excluded' AND p.deleted_at IS NULL
             ORDER BY p.created_at, p.id LIMIT 1025",
        ).bind(session.0.as_ref()).fetch_all(services.db.pool()).await.map_err(|_| failure("Cannot read meeting participants"))?;
        if names.len() > 1024 {
            return Err(failure("Meeting exceeds participant limit"));
        }
        let mut participants = Vec::new();
        for name in names {
            let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
            if !name.is_empty()
                && name.encode_utf16().count() <= 100
                && !participants.contains(&name)
            {
                participants.push(name);
                if participants.len() == 32 {
                    break;
                }
            }
        }
        let summary_id: String = doc_row
            .try_get("summary_id")
            .map_err(|_| failure("Invalid meeting summary id"))?;
        Ok(ConflictSource::Available(ShareSource {
            summary_id,
            title,
            body: document,
            workspace: remote_workspace,
            participants,
            meeting_at: session_row
                .try_get("meeting_at")
                .map_err(|_| failure("Invalid meeting timestamp"))?,
        }))
    }

    pub(super) async fn share_action<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        mutation: &Mutation,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Open a meeting to share"))?;
        let existing = self.share_state(services, lease, session).await?;
        if mutation.operation.action == Action::CreateShare {
            let workspace = self
                .share_source_for_summary(
                    services,
                    lease,
                    scope,
                    existing.as_ref().and_then(|p| p.summary_id.as_deref()),
                    flush,
                )
                .await?
                .workspace;
            let value = self
                .rpc(
                    lease,
                    "create_session_share",
                    json!({"p_workspace_id": workspace, "p_session_id": session.0.as_ref()}),
                )
                .await?;
            let share = uuid(text(first(&value)?, "share_id")?)?;
            let viewer = account(lease)?.to_owned();
            let mut share_guard = Some(self.share_reconciliation.lock(&viewer, share).await);
            let existing = self.share_state(services, lease, session).await?;
            if existing
                .as_ref()
                .is_some_and(|old| old.share_id != share && old.pending.is_some())
            {
                return Err(failure(
                    "Existing publication has pending changes; resolve it before creating another share",
                ));
            }
            let mut publication = existing.unwrap_or(Publication {
                share_id: share.into(),
                workspace_id: workspace,
                revision: 0,
                pending: None,
                pending_local_baseline: None,
                conflict: None,
                attachments: Vec::new(),
                source: None,
                summary_id: None,
                pending_summary_id: None,
                kept_web_snapshot: None,
                journal_version: 0,
            });
            self.save_share_state(services, lease, session, &mut publication)
                .await?;
            return self
                .publish_created_share_locked(
                    services,
                    lease,
                    scope,
                    session,
                    &viewer,
                    publication,
                    &mut share_guard,
                    flush,
                    mutation_session,
                )
                .await;
        }
        let publication = existing.ok_or_else(|| failure("Create a share first"))?;
        let share = &publication.share_id;
        let id = || uuid(target(mutation)?);
        let (rpc, body) = match mutation.operation.action {
            Action::PublishShare => {
                let viewer = account(lease)?.to_owned();
                let mut share_guard = Some(self.share_reconciliation.lock(&viewer, share).await);
                let publication = self
                    .share_state(services, lease, session)
                    .await?
                    .ok_or_else(|| failure("Create a share first"))?;
                return self
                    .publish_locked(
                        services,
                        lease,
                        scope,
                        publication,
                        &mut share_guard,
                        flush,
                        mutation_session,
                    )
                    .await;
            }
            Action::SetShareScope => {
                let next = choice(mutation, "scope", &["restricted", "workspace", "public"])?;
                (
                    "set_session_share_scope",
                    json!({"p_share_id": share, "p_general_scope": next,
                    "p_general_workspace_id": if next == "workspace" { Some(uuid(field(mutation, "workspace")?)?) } else { None }}),
                )
            }
            Action::SetShareRole => (
                "update_session_access_grant",
                json!({"p_grant_id": id()?, "p_capability": choice(mutation, "role", &["viewer", "commenter", "editor"])?}),
            ),
            Action::RespondShareRequest => {
                let decision = choice(mutation, "decision", &["approved", "denied"])?;
                (
                    "review_session_access_request",
                    json!({"p_request_id": id()?, "p_decision": decision,
                    "p_capability": if decision == "approved" { Some(choice(mutation, "role", &["viewer", "commenter", "editor"])?) } else { None }}),
                )
            }
            Action::AddComment => (
                "create_session_share_comment",
                json!({"p_share_id": share, "p_body": field(mutation, "comment")?,
                "p_anchor_quote_exact": null, "p_anchor_quote_prefix": null, "p_anchor_quote_suffix": null,
                "p_anchor_from_hint": null, "p_anchor_to_hint": null}),
            ),
            Action::DeleteComment => (
                "delete_session_share_comment",
                json!({"p_comment_id": id()?}),
            ),
            Action::RevokeShareLink => (
                "set_session_share_scope",
                json!({"p_share_id": share, "p_general_scope": "restricted", "p_general_workspace_id": null}),
            ),
            Action::RevokeInvitation => (
                "revoke_session_access_invitation",
                json!({"p_invitation_id": id()?}),
            ),
            Action::DeleteShare => {
                let viewer = account(lease)?.to_owned();
                let _share_guard = self.share_reconciliation.lock(&viewer, share).await;
                self.rpc(lease, "delete_session_share_by_session", json!({"p_workspace_id": publication.workspace_id, "p_session_id": session.0.as_ref()})).await?;
                sqlx::query("DELETE FROM app_settings WHERE id = ?")
                    .bind(journal_id(account(lease)?, session))
                    .execute(services.db.pool())
                    .await
                    .map_err(|_| {
                        failure("Share deleted remotely; local journal cleanup needs retry")
                    })?;
                let mut tx = services
                    .db
                    .pool()
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .map_err(|_| {
                        failure("Share deleted remotely; local cache cleanup needs retry")
                    })?;
                sqlx::query(
                    "DELETE FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
                )
                .bind(account(lease)?)
                .bind(share)
                .execute(&mut *tx)
                .await
                .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
                super::shared_view::clear_provisional_web_edit_base_tx(
                    &mut tx,
                    account(lease)?,
                    share,
                )
                .await
                .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
                sqlx::query("DELETE FROM app_settings WHERE id = ?")
                    .bind(pending_auto_publish_key(
                        account(lease)?,
                        session.0.as_ref(),
                    ))
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| {
                        failure("Share deleted remotely; local cache cleanup needs retry")
                    })?;
                tx.commit().await.map_err(|_| {
                    failure("Share deleted remotely; local cache cleanup needs retry")
                })?;
                return Ok(());
            }
            Action::EnableShareLink | Action::RotateShareLink | Action::CopyShareLink => {
                let rpc = if mutation.operation.action == Action::RotateShareLink {
                    "rotate_session_share_link"
                } else {
                    "enable_session_share_link"
                };
                let response = self.rpc(lease, rpc, json!({"p_share_id": share})).await?;
                let row = first(&response)?;
                let link = uuid(text(row, "link_id")?)?;
                let slot = self.auth.secrets().share_link(account(lease)?, share);
                let url = if let Some(token) = row["link_token"].as_str() {
                    let url = self.capability_url(&format!("/t/{link}/"), token)?;
                    self.auth
                        .store
                        .write(slot.clone(), Zeroizing::new(url.clone()))
                        .await?;
                    url
                } else {
                    self.auth.store.read(slot).await?.ok_or_else(|| failure("Link token exists on another device. Rotate the link to copy a new one"))?.to_string()
                };
                self.host.copy_text(Zeroizing::new(url)).await?;
                return Ok(());
            }
            Action::InviteToShare | Action::ResendInvitation => {
                return self
                    .invite_to_share(
                        services,
                        lease,
                        scope,
                        share,
                        publication.summary_id.as_deref(),
                        None,
                        mutation,
                        flush,
                    )
                    .await
                    .map(|_| ());
            }
            _ => return Err(failure("Invalid sharing action")),
        };
        self.rpc(lease, rpc, body).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn invite_to_share(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        share: &str,
        summary_id: Option<&str>,
        preloaded_title: Option<&str>,
        mutation: &Mutation,
        flush: &mut EditorFlush,
    ) -> Result<&'static str> {
        let id = || uuid(target(mutation)?);
        let title = match preloaded_title {
            Some(title) => title.to_owned(),
            None => {
                self.share_source_for_summary(services, lease, scope, summary_id, flush)
                    .await?
                    .title
            }
        };
        let mut response = if mutation.operation.action == Action::InviteToShare {
            self.rpc(
                lease,
                "create_session_access_invitation",
                json!({"p_share_id": share,
                "p_invitee_email": field(mutation, "email")?.to_lowercase(),
                "p_capability": choice(mutation, "role", &["viewer", "commenter", "editor"])?}),
            )
            .await?
        } else {
            self.rpc(
                lease,
                "resend_session_access_invitation",
                json!({"p_invitation_id": id()?}),
            )
            .await?
        };
        let invitation = uuid(text(first(&response)?, "invitation_id")?)?.to_owned();
        if first(&response)?["invite_token"].as_str().is_none() {
            response = self
                .rpc(
                    lease,
                    "resend_session_access_invitation",
                    json!({"p_invitation_id":invitation}),
                )
                .await?;
        }
        let token = text(first(&response)?, "invite_token")?;
        let url = self.capability_url(&format!("/share/invite/{invitation}/"), token)?;
        let sent = self.api(lease, Method::POST, &format!("/shared-notes/invitations/{invitation}/email"),
            Some(&json!({"shareId":share,"inviteToken":token,"noteTitle":title,"fromName":lease.identity.email.as_deref().unwrap_or_default()}))).await;
        if sent.is_err() {
            lease.check()?;
            if self.host.copy_text(Zeroizing::new(url)).await.is_err() {
                self.rpc(
                    lease,
                    "revoke_session_access_invitation",
                    json!({"p_invitation_id": invitation}),
                )
                .await?;
                return Err(failure("Could not deliver invitation; invitation revoked"));
            }
            *self.notice.lock().await =
                Some("Email unavailable. Invitation link copied instead".into());
            return Ok("clipboard");
        }
        Ok("email")
    }

    pub(super) fn capability_url(&self, path: &str, token: &str) -> Result<String> {
        if token.len() != 43
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(failure("Invalid invitation/link capability"));
        }
        let mut url = self
            .auth
            .transport
            .config
            .web
            .join(path)
            .map_err(|_| failure("Invalid sharing URL"))?;
        url.set_fragment(Some(&format!("token={token}")));
        if self.auth.transport.config.callback.scheme() != "anarlog" {
            url.query_pairs_mut()
                .append_pair("scheme", self.auth.transport.config.callback.scheme());
        }
        Ok(url.to_string())
    }

    /// Builds the outbound snapshot payload from a pre-read `ShareSource` and its projected body
    /// (with local `attachmentId` values mapped back to `sharedAttachmentId`).
    pub(super) fn draft_from_projected_body(
        source: &ShareSource,
        projected_body: Value,
        state: &Publication,
    ) -> Result<Value> {
        let ids = state
            .attachments
            .iter()
            .map(|attachment| text(attachment, "id").and_then(uuid))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "baseRevision": state.revision,
            "mutationId": uuid::Uuid::new_v4().to_string(),
            "title": source.title,
            "body": projected_body,
            "attachmentIds": ids,
            "participants": source.participants,
            "meetingAt": source.meeting_at,
        }))
    }

    fn legacy_raw_fingerprint(source: &ShareSource, state: &Publication) -> Result<String> {
        let ids = state
            .attachments
            .iter()
            .map(|attachment| text(attachment, "id").and_then(uuid))
            .collect::<Result<Vec<_>>>()?;
        Ok(fingerprint(&json!({
            "title": source.title,
            "body": source.body,
            "attachmentIds": ids,
            "participants": source.participants,
            "meetingAt": source.meeting_at,
        })))
    }

    /// The snapshot `publish` would send for the note's current local content, paired with its
    /// legacy raw-body fingerprint and the summary document ID it came from.
    async fn draft_with_legacy_fingerprint(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        state: &Publication,
        flush: &mut EditorFlush,
    ) -> Result<(Value, String, String)> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Select a meeting"))?;
        let source = self
            .share_source_for_summary(services, lease, scope, state.summary_id.as_deref(), flush)
            .await?;
        let legacy_raw_fingerprint = Self::legacy_raw_fingerprint(&source, state)?;
        let projected_body = self
            .project_local_body(services, session, &source.body, &state.attachments)
            .await?;
        let draft = Self::draft_from_projected_body(&source, projected_body, state)?;
        Ok((draft, legacy_raw_fingerprint, source.summary_id))
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_created_share_locked<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        session: &SessionId,
        viewer: &str,
        mut publication: Publication,
        share_guard: &mut Option<ShareReconciliationGuard>,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        let expected_share_id = publication.share_id.clone();
        let mut reflush_attempts: u8 = 0;
        let mut persisted_continuation = false;
        loop {
            if !flush.is_current(self.host.as_ref(), session) {
                if !persisted_continuation {
                    persist_pending_auto_publish(services.db.pool(), viewer, session).await?;
                    persisted_continuation = true;
                }
                if reflush_attempts >= MAX_INITIAL_SHARE_REFLUSH_ATTEMPTS {
                    mutation_session.request_auto_publish_follow_up(
                        viewer,
                        session,
                        AUTO_PUBLISH_STALE_RETRY_DELAY,
                    );
                    return Err(ServiceError::Busy);
                }
                reflush_attempts += 1;
                drop(share_guard.take());
                match mutation_session
                    .reflush_editor(self, services, session, flush)
                    .await
                {
                    Ok(ReflushOutcome::Acquired) => {}
                    Ok(ReflushOutcome::Contended) => {
                        mutation_session.request_auto_publish_follow_up(
                            viewer,
                            session,
                            Duration::ZERO,
                        );
                        return Err(ServiceError::Busy);
                    }
                    Err(error) => return Err(error),
                }
                lease.check()?;
                *share_guard = Some(
                    self.share_reconciliation
                        .lock(viewer, &expected_share_id)
                        .await,
                );
                let Some(reloaded) = self.share_state(services, lease, session).await? else {
                    clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                    return Err(ServiceError::Cancelled);
                };
                if reloaded.share_id != expected_share_id {
                    return Err(ServiceError::Conflict);
                }
                if reloaded.conflict.is_some() {
                    clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                    return Err(failure(
                        "The web copy changed. Review the saved remote snapshot before retrying; your local draft is intact",
                    ));
                }
                publication = reloaded;
                if !flush.is_ok() {
                    mutation_session.request_auto_publish_follow_up(
                        viewer,
                        session,
                        AUTO_PUBLISH_STALE_RETRY_DELAY,
                    );
                    return flush.check(self.host.as_ref(), session);
                }
                if !flush.is_current(self.host.as_ref(), session) {
                    continue;
                }
            }

            match self
                .publish_tracking_send_locked(
                    services,
                    lease,
                    scope,
                    publication,
                    None,
                    share_guard,
                    flush,
                    mutation_session,
                )
                .await
            {
                Ok(
                    PublishTrackOutcome::Published | PublishTrackOutcome::PublishedNeedsFollowUp,
                ) => {
                    return Ok(());
                }
                Ok(PublishTrackOutcome::Unchanged { .. }) => {
                    if persisted_continuation {
                        clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                    }
                    return Ok(());
                }
                Err(ServiceError::Busy) if !flush.is_current(self.host.as_ref(), session) => {
                    if !persisted_continuation {
                        persist_pending_auto_publish(services.db.pool(), viewer, session).await?;
                        persisted_continuation = true;
                    }
                    if reflush_attempts >= MAX_INITIAL_SHARE_REFLUSH_ATTEMPTS {
                        mutation_session.request_auto_publish_follow_up(
                            viewer,
                            session,
                            AUTO_PUBLISH_STALE_RETRY_DELAY,
                        );
                        return Err(ServiceError::Busy);
                    }
                    let Some(reloaded) = self.share_state(services, lease, session).await? else {
                        clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                        return Err(ServiceError::Cancelled);
                    };
                    if reloaded.share_id != expected_share_id {
                        return Err(ServiceError::Conflict);
                    }
                    if reloaded.conflict.is_some() {
                        clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                        return Err(failure(
                            "The web copy changed. Review the saved remote snapshot before retrying; your local draft is intact",
                        ));
                    }
                    publication = reloaded;
                }
                Err(ServiceError::Conflict) => {
                    if persisted_continuation {
                        clear_persisted_auto_publish(services.db.pool(), viewer, session).await;
                    }
                    return Err(ServiceError::Conflict);
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish_locked<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        state: Publication,
        guard: &mut Option<ShareReconciliationGuard>,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        self.publish_tracking_send_locked(
            services,
            lease,
            scope,
            state,
            None,
            guard,
            flush,
            mutation_session,
        )
        .await
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_tracking_send_locked<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        mut state: Publication,
        mut initial_source: Option<(ShareSource, Value)>,
        share_guard: &mut Option<ShareReconciliationGuard>,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<PublishTrackOutcome> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Select a meeting"))?;
        if state.conflict.is_some() {
            return Err(failure(
                "The web copy changed. Review the saved remote snapshot before retrying; your local draft is intact",
            ));
        }
        // A mutation left pending by a failed attempt is retried as it was, then we perform a
        // fresh editor flush outside `Core::mutations` and `share_reconciliation` before checking
        // whether edits made while the retry was in flight still need to be published.
        let mut sent_any = false;
        loop {
            let retried = state.pending.is_some();
            if retried {
                // Re-read the local source after an HTTP retry so edits made in flight are not missed.
                initial_source = None;
            } else {
                let (pending, legacy_raw_fingerprint, summary_id) =
                    if let Some((source, projected_body)) = initial_source.take() {
                        let legacy_fp = Self::legacy_raw_fingerprint(&source, &state)?;
                        let draft =
                            Self::draft_from_projected_body(&source, projected_body, &state)?;
                        (draft, legacy_fp, source.summary_id)
                    } else {
                        match self
                            .draft_with_legacy_fingerprint(services, lease, scope, &state, flush)
                            .await
                        {
                            Ok(draft) => draft,
                            Err(error) => {
                                if sent_any
                                    && !mutation_session.blocking
                                    && (!flush.is_ok()
                                        || !flush.is_current(self.host.as_ref(), session))
                                    && let Ok(viewer) = account(lease)
                                {
                                    mutation_session.request_auto_publish_follow_up(
                                        viewer,
                                        session,
                                        AUTO_PUBLISH_STALE_RETRY_DELAY,
                                    );
                                }
                                return Err(error);
                            }
                        }
                    };
                if state.source.as_deref() == Some(fingerprint(&pending).as_str())
                    || state.source.as_deref() == Some(legacy_raw_fingerprint.as_str())
                {
                    if sent_any {
                        clear_persisted_auto_publish(services.db.pool(), account(lease)?, session)
                            .await;
                    }
                    return Ok(if sent_any {
                        PublishTrackOutcome::Published
                    } else {
                        let matched_hash = hash_share_projection(
                            pending["title"].as_str().unwrap_or_default(),
                            &pending["body"],
                        );
                        PublishTrackOutcome::Unchanged { matched_hash }
                    });
                }
                state.pending = Some(pending);
                state.pending_local_baseline = None;
                state.pending_summary_id = Some(summary_id);
                self.save_share_state(services, lease, session, &mut state)
                    .await?;
            }
            self.send_pending(services, lease, session, &mut state, retried)
                .await?;
            sent_any = true;
            if !retried {
                return Ok(PublishTrackOutcome::Published);
            }
            let expected_share_id = state.share_id.clone();
            let viewer = account(lease)?.to_owned();
            drop(share_guard.take());
            if mutation_session
                .reflush_editor(self, services, session, flush)
                .await?
                == ReflushOutcome::Contended
            {
                mutation_session.request_auto_publish_follow_up(&viewer, session, Duration::ZERO);
                return Ok(PublishTrackOutcome::PublishedNeedsFollowUp);
            }
            lease.check()?;
            *share_guard = Some(
                self.share_reconciliation
                    .lock(&viewer, &expected_share_id)
                    .await,
            );
            let Some(reloaded) = self.share_state(services, lease, session).await? else {
                clear_persisted_auto_publish(services.db.pool(), &viewer, session).await;
                return Ok(PublishTrackOutcome::Published);
            };
            if reloaded.share_id != expected_share_id {
                return Ok(PublishTrackOutcome::Published);
            }
            if reloaded.conflict.is_some() {
                clear_persisted_auto_publish(services.db.pool(), &viewer, session).await;
                return Err(failure(
                    "The web copy changed. Review the saved remote snapshot before retrying; your local draft is intact",
                ));
            }
            state = reloaded;
        }
    }

    /// Publishes the desktop copy to resolve a reviewed conflict while keeping the reviewed
    /// snapshot and retryable mutation intact until the snapshot PUT returns 200 OK.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish_conflict_resolution_locked<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        mut state: Publication,
        reviewed_revision: u64,
        remote_attachments: Vec<Value>,
        guard: &mut Option<ShareReconciliationGuard>,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Select a meeting"))?;
        let retried = state
            .pending
            .as_ref()
            .and_then(|pending| pending["baseRevision"].as_u64())
            == Some(reviewed_revision);
        if !retried {
            let mut draft_state = state.clone();
            draft_state.revision = reviewed_revision;
            draft_state.attachments = remote_attachments;
            let (pending, _legacy_fp, summary_id) = self
                .draft_with_legacy_fingerprint(services, lease, scope, &draft_state, flush)
                .await?;
            state.pending = Some(pending);
            state.pending_local_baseline = None;
            state.pending_summary_id = Some(summary_id);
            self.save_share_state(services, lease, session, &mut state)
                .await?;
        }
        self.send_pending(services, lease, session, &mut state, retried)
            .await?;
        if retried {
            let expected_share_id = state.share_id.clone();
            let viewer = account(lease)?.to_owned();
            drop(guard.take());
            if mutation_session
                .reflush_editor(self, services, session, flush)
                .await?
                == ReflushOutcome::Contended
            {
                mutation_session.request_auto_publish_follow_up(&viewer, session, Duration::ZERO);
                return Ok(());
            }
            lease.check()?;
            *guard = Some(
                self.share_reconciliation
                    .lock(&viewer, &expected_share_id)
                    .await,
            );
            let Some(reloaded) = self.share_state(services, lease, session).await? else {
                clear_persisted_auto_publish(services.db.pool(), &viewer, session).await;
                return Ok(());
            };
            if reloaded.share_id != expected_share_id {
                return Ok(());
            }
            match self
                .publish_tracking_send_locked(
                    services,
                    lease,
                    scope,
                    reloaded,
                    None,
                    guard,
                    flush,
                    mutation_session,
                )
                .await?
            {
                PublishTrackOutcome::Published | PublishTrackOutcome::PublishedNeedsFollowUp => {}
                PublishTrackOutcome::Unchanged { .. } => {
                    clear_persisted_auto_publish(services.db.pool(), &viewer, session).await;
                }
            }
        }
        Ok(())
    }

    async fn send_pending(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        state: &mut Publication,
        retain_follow_up: bool,
    ) -> Result<()> {
        let url = self
            .auth
            .transport
            .config
            .api
            .join(&format!("/sync/shares/{}/snapshot", state.share_id))
            .map_err(|_| failure("Invalid share route"))?;
        let response = self
            .auth
            .transport
            .send(
                Method::PUT,
                url,
                Some(lease.access_token()?),
                state.pending.as_ref(),
                &[],
            )
            .await?;
        lease.check()?;
        if response.status == StatusCode::CONFLICT {
            if response.body["code"] != "snapshot_conflict" {
                return Err(failure("Share conflict response is malformed"));
            }
            validate_snapshot(&response.body["snapshot"], &state.share_id)?;
            state.conflict = Some(response.body["snapshot"].clone());
            self.save_share_state(services, lease, session, state)
                .await?;
            return Err(desktop_runtime::ServiceError::Conflict);
        }
        let snapshot = Transport::checked(response)?;
        validate_snapshot(&snapshot, &state.share_id)?;
        let mut next_state = state.clone();
        next_state.revision = snapshot["contentRevision"]
            .as_u64()
            .ok_or_else(|| failure("Invalid published revision"))?;
        let sent_pending = next_state.pending.take();
        let pending_local_baseline = next_state.pending_local_baseline.take();
        let sent_summary_id = next_state.pending_summary_id.take();
        next_state.conflict = None;
        next_state.attachments = snapshot["attachments"]
            .as_array()
            .cloned()
            .ok_or_else(|| failure("Invalid attachment list"))?;
        if let Some(summary_id) = sent_summary_id {
            next_state.summary_id = Some(summary_id);
        }
        next_state.source = super::shared_attachments::published_source_fingerprint(
            services.db.pool(),
            session.0.as_ref(),
            sent_pending.as_ref(),
            pending_local_baseline.as_ref(),
            &next_state.attachments,
        )
        .await?;
        next_state.kept_web_snapshot = if pending_local_baseline.is_some() {
            Some(KeptWebSnapshot {
                revision: next_state.revision,
                title: snapshot["title"].as_str().unwrap_or_default().to_owned(),
                body: snapshot["body"].clone(),
            })
        } else {
            None
        };
        let baseline_hash = match pending_local_baseline.as_ref() {
            Some(baseline) => {
                self.projected_local_hash(
                    services,
                    session,
                    &baseline.title,
                    &baseline.body,
                    &next_state.attachments,
                )
                .await?
            }
            None => {
                let (baseline_title, baseline_body) = match sent_pending.as_ref() {
                    Some(pending) => (
                        pending["title"].as_str().unwrap_or_default(),
                        &pending["body"],
                    ),
                    None => (
                        snapshot["title"].as_str().unwrap_or_default(),
                        &snapshot["body"],
                    ),
                };
                self.projected_local_hash(
                    services,
                    session,
                    baseline_title,
                    baseline_body,
                    &next_state.attachments,
                )
                .await?
            }
        };
        self.commit_publication_receipt_with_auto_publish(
            services,
            lease,
            session,
            &mut next_state,
            &snapshot,
            &baseline_hash,
            false,
            if retain_follow_up {
                PendingAutoPublishAction::Persist
            } else {
                PendingAutoPublishAction::Clear
            },
        )
        .await?;
        if let Ok(account_id) = account(lease) {
            super::shared_attachments::sync_audio_marker_best_effort(
                services.db.pool(),
                account_id,
                session.0.as_ref(),
                &next_state.attachments,
            )
            .await;
        }
        *state = next_state;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn commit_publication_receipt(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        publication: &mut Publication,
        snapshot: &Value,
        baseline_hash: &str,
        allow_overwrite_pending_at_same_revision: bool,
    ) -> Result<()> {
        self.commit_publication_receipt_with_auto_publish(
            services,
            lease,
            session,
            publication,
            snapshot,
            baseline_hash,
            allow_overwrite_pending_at_same_revision,
            PendingAutoPublishAction::Clear,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_publication_receipt_with_auto_publish(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        publication: &mut Publication,
        snapshot: &Value,
        baseline_hash: &str,
        allow_overwrite_pending_at_same_revision: bool,
        auto_publish_action: PendingAutoPublishAction,
    ) -> Result<()> {
        lease.check()?;
        let viewer = account(lease)?;
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| failure("Cannot commit share publication receipt"))?;
        persist_snapshot_tx(
            &mut tx,
            viewer,
            session,
            &publication.workspace_id,
            snapshot,
            allow_overwrite_pending_at_same_revision,
        )
        .await?;
        save_share_state_tx(&mut tx, viewer, session, publication).await?;
        upsert_sync_state_tx(
            &mut tx,
            viewer,
            &publication.share_id,
            session.0.as_ref(),
            publication.revision,
            baseline_hash,
            "clean",
        )
        .await?;
        match auto_publish_action {
            PendingAutoPublishAction::Clear => {
                sqlx::query("DELETE FROM app_settings WHERE id = ?")
                    .bind(pending_auto_publish_key(viewer, session.0.as_ref()))
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| {
                        failure(
                            "Share published but local receipt could not be saved. Retry to reconcile",
                        )
                    })?;
            }
            PendingAutoPublishAction::Persist => {
                persist_pending_auto_publish_tx(&mut tx, viewer, session)
                    .await
                    .map_err(|_| {
                        failure(
                            "Share published but local receipt could not be saved. Retry to reconcile",
                        )
                    })?;
            }
        }
        tx.commit().await.map_err(|_| {
            failure("Share published but local receipt could not be saved. Retry to reconcile")
        })?;
        Ok(())
    }
}

/// The published fields of a pending snapshot, without its revision base or mutation id.
pub(super) fn fingerprint(pending: &Value) -> String {
    use sha2::{Digest, Sha256};
    let fields = json!([
        pending["title"],
        pending["body"],
        pending["attachmentIds"],
        pending["participants"],
        pending["meetingAt"]
    ]);
    Sha256::digest(fields.to_string())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn journal_id(account: &str, session: &SessionId) -> String {
    format!("gpui.share.{account}.{}", session.0.as_ref())
}

pub(super) fn validate_document(value: &Value) -> Result<()> {
    if value["type"] != "doc" {
        return Err(failure("Invalid document root"));
    }
    let mut stack = vec![(value, 0usize)];
    let mut count = 0;
    while let Some((node, depth)) = stack.pop() {
        count += 1;
        if count > 50_000 || depth > 64 || !node.is_object() || node["type"].as_str().is_none() {
            return Err(failure("Invalid or excessively complex document"));
        }
        if let Some(children) = node.get("content") {
            let children = children
                .as_array()
                .ok_or_else(|| failure("Invalid document content"))?;
            stack.extend(children.iter().map(|child| (child, depth + 1)));
        }
    }
    Ok(())
}

fn validate_snapshot(value: &Value, share: &str) -> Result<()> {
    if value["shareId"] != share
        || value["schemaVersion"] != 1
        || value["contentRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
        || value["accessVersion"]
            .as_u64()
            .is_none_or(|version| version == 0)
        || value["publishedAt"].as_str().is_none()
        || value["attachments"]
            .as_array()
            .is_none_or(|rows| rows.len() > 64)
        || value["webEditable"].as_bool().is_none()
    {
        return Err(failure("Invalid published snapshot"));
    }
    validate_document(&value["body"])
}

async fn read_share_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account: &str,
    session: &SessionId,
) -> Result<Option<Publication>> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
            .bind(journal_id(account, session))
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| failure("Cannot load share publication journal"))?;
    value
        .map(|value| {
            serde_json::from_str(&value).map_err(|_| {
                failure("Share publication journal is damaged; original data retained")
            })
        })
        .transpose()
}

async fn save_share_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account: &str,
    session: &SessionId,
    publication: &mut Publication,
) -> Result<()> {
    let existing = read_share_state_tx(tx, account, session).await?;
    let next_version = match existing {
        Some(existing) if existing.share_id == publication.share_id => {
            if publication.revision < existing.revision
                || publication.journal_version != existing.journal_version
            {
                return Err(ServiceError::Conflict);
            }
            if publication.revision == existing.revision
                && let Some(incoming_conflict) = &publication.conflict
            {
                let incoming_conflict_rev =
                    incoming_conflict["contentRevision"].as_u64().unwrap_or(0);
                let existing_conflict_rev = existing
                    .conflict
                    .as_ref()
                    .and_then(|c| c["contentRevision"].as_u64())
                    .unwrap_or(0);
                if incoming_conflict_rev < existing.revision
                    || incoming_conflict_rev < existing_conflict_rev
                {
                    return Err(ServiceError::Conflict);
                }
            }
            existing.journal_version.saturating_add(1)
        }
        _ => 1,
    };
    let mut persisted = publication.clone();
    persisted.journal_version = next_version;
    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json")
        .bind(journal_id(account, session))
        .bind(serde_json::to_string(&persisted).map_err(|_| failure("Cannot serialize share publication"))?)
        .execute(&mut **tx)
        .await
        .map_err(|_| failure("Cannot save publication state; retry without closing the app"))?;
    publication.journal_version = next_version;
    Ok(())
}

async fn read_sync_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    viewer: &str,
    share_id: &str,
) -> Result<Option<SyncStateRow>> {
    let row = sqlx::query(
        "SELECT acknowledged_content_revision, baseline_source_hash, status
         FROM session_share_sync_state
         WHERE viewer_user_id = ? AND share_id = ?",
    )
    .bind(viewer)
    .bind(share_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| failure("Cannot read share sync state"))?;
    Ok(row.map(|row| SyncStateRow {
        acknowledged_content_revision: row
            .try_get::<i64, _>("acknowledged_content_revision")
            .unwrap_or(1)
            .max(1) as u64,
        baseline_source_hash: row
            .try_get::<String, _>("baseline_source_hash")
            .unwrap_or_default(),
        status: row
            .try_get::<String, _>("status")
            .unwrap_or_else(|_| "clean".into()),
    }))
}

async fn upsert_sync_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    viewer: &str,
    share_id: &str,
    session_id: &str,
    acknowledged_content_revision: u64,
    baseline_source_hash: &str,
    status: &str,
) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO session_share_sync_state
           (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
           session_id = excluded.session_id,
           acknowledged_content_revision = excluded.acknowledged_content_revision,
           baseline_source_hash = excluded.baseline_source_hash,
           status = excluded.status,
           updated_at = excluded.updated_at",
    )
    .bind(viewer)
    .bind(share_id)
    .bind(session_id)
    .bind(acknowledged_content_revision as i64)
    .bind(baseline_source_hash)
    .bind(status)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|_| failure("Cannot write share sync state"))?;
    Ok(())
}

async fn persist_snapshot_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account: &str,
    session: &SessionId,
    workspace: &str,
    value: &Value,
    allow_overwrite_pending_at_same_revision: bool,
) -> Result<()> {
    let share_id = text(value, "shareId")?;
    let content_revision = value["contentRevision"]
        .as_i64()
        .filter(|rev| *rev > 0)
        .ok_or_else(|| failure("Invalid published revision"))?;
    let access_version = value["accessVersion"]
        .as_i64()
        .filter(|ver| *ver > 0)
        .ok_or_else(|| failure("Invalid published snapshot"))?;
    let parsed_attachments = super::shared_view::parse_attachments(&value["attachments"]).ok();

    // A strictly newer desktop publish clears server-side pending web edits; an explicit conflict
    // review may also persist the reviewed remote revision while clearing its pending web-edit base.
    let sql = if allow_overwrite_pending_at_same_revision {
        "INSERT INTO shared_session_cache
          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision, title, body_json, capability, manage_access, access_version, published_at, attachments_json, web_editable)
          VALUES (?, ?, ?, ?, 1, ?, ?, ?, 'editor', 1, ?, ?, ?, ?)
          ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
          content_revision = excluded.content_revision, title = excluded.title, body_json = excluded.body_json,
          access_version = excluded.access_version, published_at = excluded.published_at, attachments_json = excluded.attachments_json, web_editable = excluded.web_editable,
          web_edit_base_content_revision = NULL, web_edit_base_title = NULL, web_edit_base_body_json = NULL
          WHERE shared_session_cache.content_revision <= excluded.content_revision"
    } else {
        "INSERT INTO shared_session_cache
          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision, title, body_json, capability, manage_access, access_version, published_at, attachments_json, web_editable)
          VALUES (?, ?, ?, ?, 1, ?, ?, ?, 'editor', 1, ?, ?, ?, ?)
          ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
          content_revision = excluded.content_revision, title = excluded.title, body_json = excluded.body_json,
          access_version = excluded.access_version, published_at = excluded.published_at, attachments_json = excluded.attachments_json, web_editable = excluded.web_editable,
          web_edit_base_content_revision = NULL, web_edit_base_title = NULL, web_edit_base_body_json = NULL
          WHERE shared_session_cache.content_revision < excluded.content_revision
             OR (shared_session_cache.content_revision = excluded.content_revision AND shared_session_cache.web_edit_base_content_revision IS NULL)"
    };
    let written = sqlx::query(sql)
        .bind(share_id)
        .bind(account)
        .bind(workspace)
        .bind(session.0.as_ref())
        .bind(content_revision)
        .bind(value["title"].as_str().unwrap_or_default())
        .bind(
            serde_json::to_string(&value["body"])
                .map_err(|_| failure("Cannot persist snapshot"))?,
        )
        .bind(access_version)
        .bind(text(value, "publishedAt")?)
        .bind(value["attachments"].to_string())
        .bind(value["webEditable"].as_bool().unwrap_or(false))
        .execute(&mut **tx)
        .await
        .map_err(|_| {
            failure("Share published but local receipt could not be saved. Retry to reconcile")
        })?;
    if written.rows_affected() == 0 {
        return Err(failure(
            "A newer or edited shared cache exists. Its draft was retained; reconcile it before publishing again",
        ));
    }
    super::shared_view::clear_provisional_web_edit_base_up_to_tx(
        &mut *tx,
        account,
        share_id,
        content_revision,
    )
    .await
    .map_err(|_| {
        failure("Share published but local receipt could not be saved. Retry to reconcile")
    })?;
    if let Some(attachments) = parsed_attachments.as_deref() {
        super::shared_view::reconcile_attachment_cache_tx(
            &mut *tx,
            account,
            share_id,
            access_version,
            attachments,
        )
        .await
        .map_err(|_| {
            failure("Share published but local receipt could not be saved. Retry to reconcile")
        })?;
    }
    Ok(())
}

/// One change from the note's share popover.
#[derive(Clone, Debug)]
pub enum ShareCommand {
    /// Invites each address as a viewer.
    Invite(Vec<String>),
    CopyLink,
    Access(GeneralAccess),
    SetCapability(AccessEntry, Capability),
    Remove(AccessEntry),
    Resend(AccessEntry),
    Review(AccessEntry, bool),
    /// Publishes the desktop copy over the web edits that paused sharing.
    KeepDesktop,
    /// Opens the shared note's web copy in the browser.
    OpenWebCopy,
    /// Invites each address that has no access yet as a viewer, then emails the published
    /// summary to every address (`deliverSessionShareRecapEmail`), ending with the
    /// "Made with Anarlog" line when `footer` is set.
    EmailRecap {
        recipients: Vec<String>,
        footer: bool,
    },
}

pub const RECAP_INVITE_FAILED: &str =
    "Could not invite everyone, so the meeting notes were not sent.";
pub const RECAP_RECIPIENT_NOT_INVITED: &str =
    "Some recipients don't have access to this note yet. Invite them, then email the notes.";
pub const EMAIL_QUOTA_EXCEEDED: &str = "You've reached today's email limit. Try again tomorrow.";

impl CloudServices {
    /// Starts browser sign-in, as the share surfaces' Sign in buttons do.
    pub fn sign_in(&self) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |_| async move {
                    let url = this.core.auth.begin_sign_in().await?;
                    this.core
                        .host
                        .hand_off(url, super::host::Handoff::SignIn)
                        .await
                })?
                .receive()
                .await
        })
    }

    /// The note's published share as its owner manages it, or `None` before it is shared.
    pub fn share_overview(&self, scope: Scope) -> BoxFuture<'static, Result<Option<ManagedShare>>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let lease = this.core.lease(&scope).await?;
                    let session = scope
                        .session_id
                        .as_ref()
                        .ok_or_else(|| failure("Open a meeting to share"))?;
                    this.core.managed_share(&services, &lease, session).await
                })?
                .receive()
                .await
        })
    }

    /// Of the recipients, those a recap of the note reaches without an invitation, none before
    /// the note is shared. `None` when the API predates that rule, so nobody is invited.
    pub fn recap_recipients(
        &self,
        scope: Scope,
        recipients: Vec<String>,
    ) -> BoxFuture<'static, Result<Option<Vec<String>>>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let lease = this.core.lease(&scope).await?;
                    let session = scope
                        .session_id
                        .as_ref()
                        .ok_or_else(|| failure("Open a meeting to share"))?;
                    let Some(publication) =
                        this.core.share_state(&services, &lease, session).await?
                    else {
                        return Ok(Some(Vec::new()));
                    };
                    this.core
                        .recap_recipients(&lease, &publication.share_id, &recipients)
                        .await
                })?
                .receive()
                .await
        })
    }

    /// Shipping's draft panel shares the note on its first action; later actions manage it.
    /// The outer result is the command's; the inner one is the share read back after it, whose
    /// failure doesn't undo a command that already took effect, such as a sent email.
    pub fn share_command(
        &self,
        scope: Scope,
        command: ShareCommand,
    ) -> BoxFuture<'static, Result<Result<Option<ManagedShare>>>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .service(move |services| async move {
                    if services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if this.core.mutations.try_lock().is_err() {
                        return Err(ServiceError::Busy);
                    }
                    let ticket = this.core.sync.begin_ticket();
                    let needs_flush = match (&scope.account_id, &scope.session_id) {
                        (Some(account_id), Some(session)) => match &command {
                            ShareCommand::Remove(_)
                            | ShareCommand::Review(_, false)
                            | ShareCommand::Access(
                                GeneralAccess::Restricted | GeneralAccess::Public,
                            )
                            | ShareCommand::OpenWebCopy => this
                                .core
                                .share_state_for_account(&services, account_id, session)
                                .await?
                                .is_none(),
                            _ => true,
                        },
                        _ => false,
                    };
                    let mut flush = if needs_flush && let Some(session) = &scope.session_id {
                        tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                return Err(ServiceError::Cancelled);
                            }
                            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                            flush = EditorFlush::run(this.core.host.as_ref(), session) => flush,
                        }
                    } else {
                        EditorFlush::ok()
                    };
                    let guard = this
                        .core
                        .mutations
                        .try_lock()
                        .map_err(|_| ServiceError::Busy)?;
                    if services.shutdown_requested.is_cancelled()
                        || ticket.check(&this.core.sync).is_err()
                    {
                        return Err(ServiceError::Cancelled);
                    }
                    let mut mutation_session = MutationSession::interactive(
                        guard,
                        None,
                        Some(&ticket),
                        scope.account_id.clone(),
                    );
                    let lease = this.core.lease(&scope).await?;
                    let command_result = this
                        .core
                        .share_command(
                            &services,
                            &lease,
                            &scope,
                            command,
                            &mut flush,
                            &mut mutation_session,
                        )
                        .await;
                    let follow_up = mutation_session.take_auto_publish_follow_up();
                    let result = match command_result {
                        Ok(()) => match scope
                            .session_id
                            .as_ref()
                            .ok_or_else(|| failure("Open a meeting to share"))
                        {
                            Ok(session) => {
                                Ok(this.core.managed_share(&services, &lease, session).await)
                            }
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    };
                    drop(mutation_session);
                    if let Some(follow_up) = follow_up {
                        this.schedule_auto_publish_follow_up(&services, follow_up, Some(&ticket));
                    }
                    result
                })?
                .receive()
                .await
        })
    }
}

impl CloudServices {
    /// Shipping's `revokeManagedShare`: deletes the published shares and cached copies of
    /// deleted notes, once their undo window has ended. Admitted now, behind the notes' queued
    /// database work, so quitting still waits for it. Nothing is revoked while signed out or for
    /// a note that is no longer deleted. Every note is tried; the first failure is returned.
    pub fn revoke_deleted_shares(
        &self,
        sessions: Vec<SessionId>,
    ) -> Result<desktop_runtime::Reply<()>> {
        let deleted = self.runtime.flush()?;
        let this = self.clone();
        self.runtime.service(move |services| async move {
            deleted.receive().await?;
            if this.scope().account_id.is_none() {
                return Ok(());
            }
            let mut result = Ok(());
            for session in sessions {
                let revoked = this.revoke_deleted_share(&services, session).await;
                result = result.and(revoked);
            }
            result
        })
    }

    async fn revoke_deleted_share(&self, services: &Services, session: SessionId) -> Result<()> {
        let workspace: Option<String> = sqlx::query_scalar(
            "SELECT workspace_id FROM sessions WHERE id = ? AND deleted_at IS NOT NULL",
        )
        .bind(session.0.as_ref())
        .fetch_optional(services.db.pool())
        .await
        .map_err(|_| failure("Cannot read the deleted note"))?;
        let Some(workspace) = workspace else {
            return Ok(());
        };
        let scope = Scope {
            session_id: Some(session.clone()),
            ..self.scope()
        };
        let guard = self.core.mutations.lock().await;
        let mut mutation_session = MutationSession::locked(guard);
        let lease = self.core.lease(&scope).await?;
        if self
            .core
            .share_state(services, &lease, &session)
            .await?
            .is_some()
        {
            let delete = Mutation {
                operation: super::panels::operation(Action::DeleteShare, "Delete share"),
                fields: Arc::from([]),
            };
            return self
                .core
                .share_action(
                    services,
                    &lease,
                    &scope,
                    &delete,
                    &mut EditorFlush::ok(),
                    &mut mutation_session,
                )
                .await;
        }
        // Only the publishing device keeps a journal, so the server finds a share published from
        // another device by its note. A note outside a cloud workspace was never shared.
        let workspace = anlg_db_app::local_library_remote_workspace(services.db.pool(), &workspace)
            .await
            .map_err(|_| failure("Cannot verify local library routing"))?;
        if uuid(&workspace).is_err() {
            return Ok(());
        }
        // Best effort: without a journal this device doesn't know the note was ever shared (shipping
        // wouldn't ask the server at all), so a failure, such as being offline, is only logged
        // rather than warning on every deletion.
        if let Err(error) = self
            .core
            .rpc(
                &lease,
                "delete_session_share_by_session",
                json!({"p_workspace_id": workspace, "p_session_id": session.0.as_ref()}),
            )
            .await
        {
            tracing::warn!(%error, "a deleted note's share could not be revoked by its note");
            return Ok(());
        }
        let viewer = account(&lease)?;
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
        let deleted_shares: Vec<String> = sqlx::query_scalar(
            "SELECT share_id FROM shared_session_cache WHERE viewer_user_id = ? AND session_id = ?",
        )
        .bind(viewer)
        .bind(session.0.as_ref())
        .fetch_all(&mut *tx)
        .await
        .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
        sqlx::query("DELETE FROM shared_session_cache WHERE viewer_user_id = ? AND session_id = ?")
            .bind(viewer)
            .bind(session.0.as_ref())
            .execute(&mut *tx)
            .await
            .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
        for share_id in &deleted_shares {
            super::shared_view::clear_provisional_web_edit_base_tx(&mut tx, viewer, share_id)
                .await
                .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
        }
        tx.commit()
            .await
            .map_err(|_| failure("Share deleted remotely; local cache cleanup needs retry"))?;
        Ok(())
    }
}

impl Core {
    async fn managed_share(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
    ) -> Result<Option<ManagedShare>> {
        let Some(publication) = self.share_state(services, lease, session).await? else {
            return Ok(None);
        };
        let share = json!({"p_share_id": publication.share_id});
        let management = self
            .rpc(lease, "get_session_share_management", share.clone())
            .await?;
        let management = first(&management)?;
        let general = GeneralAccess::parse(
            text(management, "general_scope")?,
            management["general_workspace_id"].as_str(),
        )
        .ok_or_else(|| failure("Invalid share access"))?;
        let access = self.rpc(lease, "list_session_share_access", share).await?;
        let access = access
            .as_array()
            .ok_or_else(|| failure("Invalid share access list"))?
            .iter()
            .map(AccessEntry::parse)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| failure("Invalid share access entry"))?;
        Ok(Some(ManagedShare {
            share_id: publication.share_id.as_str().into(),
            general,
            has_active_link: management["has_active_link"].as_bool() == Some(true),
            access: access.into(),
            conflict: publication.conflict.is_some(),
        }))
    }

    /// Of the recipients, those a recap reaches without an invitation: grants, pending
    /// invitations, the share's managers and members of the workspace the note is shared with,
    /// lowercased. `None` when the API predates that rule and emails any recipient.
    async fn recap_recipients(
        &self,
        lease: &AuthLease,
        share: &str,
        recipients: &[String],
    ) -> Result<Option<Vec<String>>> {
        fn checked(response: super::transport::Response) -> Result<Value> {
            if response.status == StatusCode::NOT_FOUND || response.body["code"] == "PGRST202" {
                return Err(ServiceError::Unsupported("recap recipients".into()));
            }
            Transport::checked(response)
        }
        let owner = lease.identity.email.as_deref().unwrap_or_default().trim();
        let mut emails: Vec<String> = Vec::new();
        for email in recipients {
            let email = email.trim().to_lowercase();
            if !email.eq_ignore_ascii_case(owner) && !emails.contains(&email) {
                emails.push(email);
            }
        }
        if emails.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let rows = match self
            .rpc_with(
                lease,
                "list_session_share_recap_recipients",
                json!({"p_share_id": share, "p_emails": emails}),
                checked,
            )
            .await
        {
            Ok(rows) => rows,
            Err(ServiceError::Unsupported(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        rows.as_array()
            .ok_or_else(|| failure("Invalid recap recipients"))?
            .iter()
            .map(|row| row["email"].as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| failure("Invalid recap recipients"))
    }

    async fn share_command<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        command: ShareCommand,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<()> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Open a meeting to share"))?;
        let run = |action: Action, target: Option<&str>, fields: &[(&str, &str)]| Mutation {
            operation: Operation {
                id: "share-popover".into(),
                label: "Share".into(),
                action,
                target_id: target.map(Into::into),
                disabled_reason: None,
                confirmation: None,
            },
            fields: fields
                .iter()
                .map(|(key, value)| (Arc::from(*key), Arc::from(*value)))
                .collect(),
        };
        if self.share_state(services, lease, session).await?.is_none() {
            self.share_action(
                services,
                lease,
                scope,
                &run(Action::CreateShare, None, &[]),
                flush,
                mutation_session,
            )
            .await?;
            crate::telemetry::track(
                "share_created",
                &[("entry_point", serde_json::json!("session_header"))],
            );
            if !mutation_session.is_locked() {
                return Err(ServiceError::Busy);
            }
        }
        let mut publication = self
            .share_state(services, lease, session)
            .await?
            .ok_or_else(|| failure("Create a share first"))?;
        // Like shipping's `publishLatest`: whoever gains access sees the note as it is now.
        // Narrowing access and opening the web copy skip it, so they still work while a web
        // edit conflict pauses publishing.
        let publishes = match &command {
            ShareCommand::Remove(_)
            | ShareCommand::Review(_, false)
            | ShareCommand::Access(GeneralAccess::Restricted | GeneralAccess::Public)
            | ShareCommand::KeepDesktop
            | ShareCommand::OpenWebCopy => false,
            ShareCommand::SetCapability(entry, capability) => {
                entry.kind != EntryKind::Grant || *capability > entry.capability
            }
            _ => true,
        };
        if publishes {
            let viewer = account(lease)?.to_owned();
            let mut share_guard = Some(
                self.share_reconciliation
                    .lock(&viewer, &publication.share_id)
                    .await,
            );
            publication = self
                .share_state(services, lease, session)
                .await?
                .ok_or_else(|| failure("Create a share first"))?;
            self.publish_locked(
                services,
                lease,
                scope,
                publication,
                &mut share_guard,
                flush,
                mutation_session,
            )
            .await?;
            drop(share_guard);
            if !mutation_session.is_locked() {
                return Err(ServiceError::Busy);
            }
            publication = self
                .share_state(services, lease, session)
                .await?
                .ok_or_else(|| failure("Create a share first"))?;
        }
        let share = publication.share_id.as_str();
        let mutation = match command {
            ShareCommand::Invite(emails) => {
                if emails.is_empty() || emails.len() > 32 {
                    return Err(failure("Invite between 1 and 32 people at a time"));
                }
                return self
                    .invite_viewers(services, lease, scope, &publication, &emails, flush)
                    .await;
            }
            ShareCommand::CopyLink => return self.copy_share_url(lease, share).await,
            ShareCommand::EmailRecap { recipients, footer } => {
                if recipients.is_empty() || recipients.len() > 20 {
                    return Err(failure("Email between 1 and 20 people at a time"));
                }
                let (title, body) = self.recap_content(services, lease, share).await?;
                // The API only emails people who can open the note, so the rest are invited
                // first and nothing is sent when an invitation fails.
                if let Some(eligible) = self.recap_recipients(lease, share, &recipients).await? {
                    let owner = lease.identity.email.as_deref().unwrap_or_default();
                    let invitees = recap_invitees(&recipients, owner, &eligible);
                    if !invitees.is_empty() {
                        self.invite_viewers(services, lease, scope, &publication, &invitees, flush)
                            .await
                            .map_err(|error| match error {
                                ServiceError::Failed(_) => failure(RECAP_INVITE_FAILED),
                                error => error,
                            })?;
                    }
                }
                let count = recipients.len();
                self.email_recap(lease, share, &recipients, footer, &title, &body)
                    .await?;
                crate::telemetry::track(
                    "share_recap_sent",
                    &[
                        ("delivery_method", serde_json::json!("email")),
                        ("recipient_count", serde_json::json!(count)),
                    ],
                );
                return Ok(());
            }
            ShareCommand::OpenWebCopy => {
                let url = self.share_url(lease, share, "anarlog").await?;
                let url = Url::parse(&url).map_err(|_| failure("Share URL is unavailable"))?;
                return self.host.open_url(url).await;
            }
            ShareCommand::KeepDesktop => {
                let revision = publication
                    .conflict
                    .as_ref()
                    .and_then(|remote| remote["contentRevision"].as_u64())
                    .ok_or(ServiceError::Conflict)?;
                return self
                    .resolve_share_conflict(
                        services,
                        lease,
                        scope,
                        revision,
                        super::ConflictDecision::PublishLocal,
                        flush,
                        mutation_session,
                    )
                    .await;
            }
            ShareCommand::Access(GeneralAccess::Link) => {
                let management = self
                    .rpc(
                        lease,
                        "get_session_share_management",
                        json!({"p_share_id": share}),
                    )
                    .await?;
                let linked = async {
                    if first(&management)?["has_active_link"].as_bool() != Some(true) {
                        self.rpc(
                            lease,
                            "enable_session_share_link",
                            json!({"p_share_id": share}),
                        )
                        .await?;
                    }
                    self.copy_share_url(lease, share).await
                }
                .await;
                if linked.is_err() {
                    let _ = self.rpc(lease, "set_session_share_scope", json!({"p_share_id": share, "p_general_scope": "restricted", "p_general_workspace_id": null})).await;
                }
                return linked;
            }
            ShareCommand::Access(GeneralAccess::Restricted) => {
                run(Action::SetShareScope, None, &[("scope", "restricted")])
            }
            ShareCommand::Access(GeneralAccess::Workspace(workspace)) => run(
                Action::SetShareScope,
                None,
                &[("scope", "workspace"), ("workspace", &workspace)],
            ),
            ShareCommand::Access(GeneralAccess::Public) => {
                return Err(failure("Public access is managed on the web"));
            }
            ShareCommand::SetCapability(entry, capability) => match entry.kind {
                EntryKind::Grant => run(
                    Action::SetShareRole,
                    Some(&entry.id),
                    &[("role", capability.as_str())],
                ),
                EntryKind::Invitation => run(
                    Action::InviteToShare,
                    None,
                    &[
                        ("email", entry.email.as_deref().unwrap_or_default()),
                        ("role", capability.as_str()),
                    ],
                ),
                EntryKind::Request => return Err(failure("Review the request first")),
            },
            ShareCommand::Remove(entry) => match entry.kind {
                EntryKind::Grant => {
                    self.rpc(
                        lease,
                        "revoke_session_access_grant",
                        json!({"p_grant_id": uuid(&entry.id)?}),
                    )
                    .await?;
                    return Ok(());
                }
                EntryKind::Invitation => run(Action::RevokeInvitation, Some(&entry.id), &[]),
                EntryKind::Request => return Err(failure("Deny the request instead")),
            },
            ShareCommand::Resend(entry) => run(Action::ResendInvitation, Some(&entry.id), &[]),
            ShareCommand::Review(entry, approve) => run(
                Action::RespondShareRequest,
                Some(&entry.id),
                &[
                    ("decision", if approve { "approved" } else { "denied" }),
                    ("role", entry.capability.as_str()),
                ],
            ),
        };
        self.share_action(services, lease, scope, &mutation, flush, mutation_session)
            .await
    }

    /// Invites each address as a viewer and emails them the invitation.
    async fn invite_viewers(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        publication: &Publication,
        emails: &[String],
        flush: &mut EditorFlush,
    ) -> Result<()> {
        let summary = publication.summary_id.as_deref();
        let title = self
            .share_source_for_summary(services, lease, scope, summary, flush)
            .await?
            .title;
        for email in emails {
            let invite = Mutation {
                operation: super::panels::operation(Action::InviteToShare, "Share"),
                fields: Arc::from([
                    (Arc::from("email"), Arc::from(email.as_str())),
                    (Arc::from("role"), Arc::from("viewer")),
                ]),
            };
            let delivery_method = self
                .invite_to_share(
                    services,
                    lease,
                    scope,
                    &publication.share_id,
                    summary,
                    Some(&title),
                    &invite,
                    flush,
                )
                .await?;
            crate::telemetry::track(
                "share_invitation_sent",
                &[
                    ("delivery_method", serde_json::json!(delivery_method)),
                    ("capability", serde_json::json!("viewer")),
                ],
            );
        }
        Ok(())
    }

    /// The published title and summary, as Markdown, that a recap carries.
    async fn recap_content(
        &self,
        services: &Services,
        lease: &AuthLease,
        share: &str,
    ) -> Result<(String, String)> {
        let (title, body): (String, String) = sqlx::query_as(
            "SELECT title, body_json FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(account(lease)?)
        .bind(share)
        .fetch_optional(services.db.pool())
        .await
        .map_err(|_| failure("Cannot read the published note"))?
        .ok_or_else(|| failure("Publish the note before emailing it"))?;
        let body = serde_json::from_str(&body)
            .ok()
            .and_then(|body| anlg_tiptap::tiptap_json_to_md(&body).ok())
            .ok_or_else(|| failure("The published note cannot be emailed"))?;
        let body = body.trim();
        if body.is_empty() || body.len() > 100 * 1024 {
            return Err(failure("The published note cannot be emailed"));
        }
        Ok((title, body.to_owned()))
    }

    /// `deliverSessionShareRecapEmail`: the recap, sent by the API from the account's address.
    /// Newer APIs build the email from the published note and ignore the content fields.
    async fn email_recap(
        &self,
        lease: &AuthLease,
        share: &str,
        recipients: &[String],
        footer: bool,
        title: &str,
        body: &str,
    ) -> Result<()> {
        let response = self
            .api_response(
                lease,
                Method::POST,
                &format!("/shared-notes/{share}/recap/email"),
                Some(&json!({"recipients": recipients, "footer": footer,
                "senderName": lease.identity.email.as_deref().unwrap_or("An Anarlog user"),
                "noteTitle": title, "noteBody": body, "deliveryId": uuid::Uuid::new_v4().to_string()})),
            )
            .await?;
        match response.body["error"]["code"].as_str() {
            Some("shared_note_recap_recipient_not_invited") => {
                Err(failure(RECAP_RECIPIENT_NOT_INVITED))
            }
            Some("email_quota_exceeded") => Err(failure(EMAIL_QUOTA_EXCEEDED)),
            _ => Transport::checked(response).map(drop),
        }
    }

    /// `copySessionShareUrl`: the account URL people with access open.
    async fn copy_share_url(&self, lease: &AuthLease, share: &str) -> Result<()> {
        let scheme = self.auth.transport.config.callback.scheme().to_owned();
        let url = self.share_url(lease, share, &scheme).await?;
        self.host.copy_text(Zeroizing::new(url)).await?;
        crate::telemetry::track(
            "share_link_copied",
            &[("entry_point", serde_json::json!("share_panel"))],
        );
        Ok(())
    }

    async fn share_url(&self, lease: &AuthLease, share: &str, scheme: &str) -> Result<String> {
        let response = self
            .rpc(
                lease,
                "get_session_share_workspace_slug",
                json!({"p_share_id": share}),
            )
            .await?;
        let slug = first(&response)?["workspace_share_slug"].as_str();
        account_share_url(&self.auth.transport.config.web, share, slug, scheme)
    }
}

/// `buildAccountSessionShareUrl`: `/share/<id>/`, on the workspace's subdomain of anarlog.so,
/// with the desktop scheme for non-production builds.
pub(super) fn account_share_url(
    web: &Url,
    share: &str,
    slug: Option<&str>,
    scheme: &str,
) -> Result<String> {
    uuid(share)?;
    let mut base = web.clone();
    if let Some(slug) = slug {
        const RESERVED: &[&str] = &[
            "admin", "api", "app", "assets", "auth", "cdn", "dev", "docs", "mail", "staging",
            "static", "status", "support", "www",
        ];
        let bytes = slug.as_bytes();
        let valid = (3..=63).contains(&bytes.len())
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
            && bytes[0] != b'-'
            && bytes[bytes.len() - 1] != b'-'
            && !RESERVED.contains(&slug);
        if !valid {
            return Err(failure("Share URL is unavailable"));
        }
        if matches!(base.host_str(), Some("anarlog.so" | "www.anarlog.so")) {
            base.set_host(Some(&format!("{slug}.anarlog.so")))
                .map_err(|_| failure("Share URL is unavailable"))?;
        }
    }
    let mut url = base
        .join(&format!("/share/{share}/"))
        .map_err(|_| failure("Share URL is unavailable"))?;
    url.set_query(None);
    url.set_fragment(None);
    if scheme != "anarlog" {
        url.query_pairs_mut().append_pair("scheme", scheme);
    }
    Ok(url.to_string())
}

fn parse_share_comment(row: &Value) -> Result<ShareComment> {
    let comment_id: Arc<str> = uuid(text(row, "comment_id")?)?.into();
    let is_author = row["is_author"].as_bool().unwrap_or(false);
    let snapshot_content_revision = row["snapshot_content_revision"]
        .as_u64()
        .filter(|rev| *rev > 0)
        .unwrap_or(1);
    let body = row["body"]
        .as_str()
        .ok_or_else(|| failure("Invalid comment body"))?
        .to_owned();
    let created_at = row["created_at"].as_str().unwrap_or_default().to_owned();

    let anchor = match (
        row["anchor_quote_exact"].as_str(),
        row["anchor_quote_prefix"].as_str(),
        row["anchor_quote_suffix"].as_str(),
    ) {
        (Some(exact), Some(prefix), Some(suffix)) if !exact.is_empty() => {
            let from_hint = row["anchor_from_hint"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok());
            let to_hint = row["anchor_to_hint"]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok());
            let (from_hint, to_hint) = match (from_hint, to_hint) {
                (Some(from), Some(to)) if from >= 1 && to > from => (Some(from), Some(to)),
                _ => (None, None),
            };
            Some(CommentAnchor {
                quote_exact: exact.to_owned(),
                quote_prefix: prefix.to_owned(),
                quote_suffix: suffix.to_owned(),
                from_hint,
                to_hint,
            })
        }
        _ => None,
    };

    Ok(ShareComment {
        comment_id,
        is_author,
        snapshot_content_revision,
        body,
        anchor,
        created_at,
    })
}

fn parse_published_snapshot(value: &Value, share: &str) -> Result<PublishedShareSnapshot> {
    validate_snapshot(value, share)?;
    Ok(PublishedShareSnapshot {
        share_id: text(value, "shareId")?.to_owned(),
        schema_version: value["schemaVersion"].as_u64().unwrap_or(1),
        content_revision: value["contentRevision"]
            .as_u64()
            .ok_or_else(|| failure("Invalid snapshot contentRevision"))?,
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        body: value["body"].clone(),
        attachments: value["attachments"].as_array().cloned().unwrap_or_default(),
        web_editable: value["webEditable"].as_bool().unwrap_or(false),
        access_version: value["accessVersion"]
            .as_u64()
            .ok_or_else(|| failure("Invalid snapshot accessVersion"))?,
        published_at: text(value, "publishedAt")?.to_owned(),
    })
}

async fn update_cached_share_snapshot(
    services: &Services,
    account: &str,
    snapshot: &PublishedShareSnapshot,
    _share_guard: &ShareReconciliationGuard,
) -> Result<()> {
    let body_json = serde_json::to_string(&snapshot.body)
        .map_err(|_| failure("Cannot serialize shared note body"))?;
    let attachments_json = serde_json::to_string(&snapshot.attachments)
        .map_err(|_| failure("Cannot serialize shared note attachments"))?;
    let content_revision = snapshot.content_revision as i64;
    let access_version = snapshot.access_version as i64;
    let unwritable = |_| failure("Cannot update local shared note cache");
    let mut tx = services
        .db
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(unwritable)?;
    let updated = sqlx::query(
        "UPDATE shared_session_cache
         SET content_revision = ?,
             title = ?,
             body_json = ?,
             attachments_json = ?,
             web_editable = ?,
             access_version = ?,
             published_at = ?,
             web_edit_base_content_revision = NULL,
             web_edit_base_title = NULL,
             web_edit_base_body_json = NULL,
             cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ? AND share_id = ? AND content_revision < ?",
    )
    .bind(content_revision)
    .bind(snapshot.title.trim())
    .bind(body_json)
    .bind(attachments_json)
    .bind(snapshot.web_editable)
    .bind(access_version)
    .bind(&snapshot.published_at)
    .bind(account)
    .bind(&snapshot.share_id)
    .bind(content_revision)
    .execute(&mut *tx)
    .await
    .map_err(unwritable)?;
    if updated.rows_affected() > 0 {
        // Save/conflict receipts omit `web_edit_base_*`; mark this revision provisional so the
        // next authoritative refresh repairs the pending-edit base for owner reconciliation.
        super::shared_view::mark_provisional_web_edit_base_tx(
            &mut tx,
            account,
            &snapshot.share_id,
            content_revision,
        )
        .await
        .map_err(unwritable)?;
    } else {
        sqlx::query(
            "UPDATE shared_session_cache
             SET web_editable = ?,
                 access_version = ?,
                 cached_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE viewer_user_id = ? AND share_id = ?
               AND content_revision = ? AND access_version <= ?",
        )
        .bind(snapshot.web_editable)
        .bind(access_version)
        .bind(account)
        .bind(&snapshot.share_id)
        .bind(content_revision)
        .bind(access_version)
        .execute(&mut *tx)
        .await
        .map_err(unwritable)?;
    }
    tx.commit().await.map_err(unwritable)?;
    Ok(())
}

struct SyncStateRow {
    acknowledged_content_revision: u64,
    baseline_source_hash: String,
    status: String,
}

impl CloudServices {
    /// Typed listing of all comments on a shared note in chronological order.
    pub fn list_comments(&self, share_id: String) -> BoxFuture<'static, Result<Vec<ShareComment>>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            uuid(&share_id)?;
            runtime
                .service(move |_| async move {
                    let lease = this.core.lease(&this.scope()).await?;
                    let rows = this.core.share_comments(&lease, &share_id).await?;
                    let rows = rows
                        .as_array()
                        .ok_or_else(|| failure("Invalid comments response"))?;
                    rows.iter().map(parse_share_comment).collect()
                })?
                .receive()
                .await
        })
    }

    /// Creates a note-level or text-anchored comment, enforcing the Postgres check constraint
    /// that either all 5 `p_anchor_*` fields are null or the anchor fields satisfy all bounds.
    pub fn create_comment(
        &self,
        share_id: String,
        body: String,
        anchor: Option<CommentAnchor>,
    ) -> BoxFuture<'static, Result<ShareComment>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            uuid(&share_id)?;
            let trimmed = body.trim().to_owned();
            if trimmed.is_empty() {
                return Err(failure("Comment cannot be empty"));
            }
            if trimmed.len() > MAX_COMMENT_BODY_BYTES {
                return Err(failure("Comment exceeds 16 KB limit"));
            }
            let payload = match anchor {
                Some(anchor) => {
                    if anchor.quote_exact.is_empty()
                        || anchor.quote_exact.len() > MAX_ANCHOR_EXACT_BYTES
                        || anchor.quote_prefix.len() > MAX_ANCHOR_CONTEXT_BYTES
                        || anchor.quote_suffix.len() > MAX_ANCHOR_CONTEXT_BYTES
                    {
                        return Err(failure("Invalid comment anchor bounds"));
                    }
                    let (from_val, to_val) = match (anchor.from_hint, anchor.to_hint) {
                        (Some(from), Some(to)) if from >= 1 && to > from => {
                            (json!(from), json!(to))
                        }
                        (None, None) => (Value::Null, Value::Null),
                        _ => return Err(failure("Invalid comment anchor hints")),
                    };
                    json!({
                        "p_share_id": share_id,
                        "p_body": trimmed,
                        "p_anchor_quote_exact": anchor.quote_exact,
                        "p_anchor_quote_prefix": anchor.quote_prefix,
                        "p_anchor_quote_suffix": anchor.quote_suffix,
                        "p_anchor_from_hint": from_val,
                        "p_anchor_to_hint": to_val,
                    })
                }
                None => json!({
                    "p_share_id": share_id,
                    "p_body": trimmed,
                    "p_anchor_quote_exact": null,
                    "p_anchor_quote_prefix": null,
                    "p_anchor_quote_suffix": null,
                    "p_anchor_from_hint": null,
                    "p_anchor_to_hint": null,
                }),
            };
            runtime
                .service(move |_| async move {
                    let lease = this.core.lease(&this.scope()).await?;
                    let response = this
                        .core
                        .rpc(&lease, "create_session_share_comment", payload)
                        .await?;
                    parse_share_comment(first(&response)?)
                })?
                .receive()
                .await
        })
    }

    pub fn delete_comment(&self, comment_id: String) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            uuid(&comment_id)?;
            runtime
                .service(move |_| async move {
                    let lease = this.core.lease(&this.scope()).await?;
                    this.core
                        .rpc(
                            &lease,
                            "delete_session_share_comment",
                            json!({"p_comment_id": comment_id}),
                        )
                        .await?;
                    Ok(())
                })?
                .receive()
                .await
        })
    }
}

struct CoreRegistry<T> {
    entries: StdMutex<Vec<(Weak<Core>, Arc<T>)>>,
}

impl<T: Default> CoreRegistry<T> {
    const fn new() -> Self {
        Self {
            entries: StdMutex::new(Vec::new()),
        }
    }

    fn get_or_init(&self, core: &Arc<Core>) -> Arc<T> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(weak, _)| weak.strong_count() > 0);
        for (weak, value) in entries.iter() {
            if weak.upgrade().is_some_and(|live| Arc::ptr_eq(&live, core)) {
                return value.clone();
            }
        }
        let value = Arc::new(T::default());
        entries.push((Arc::downgrade(core), value.clone()));
        value
    }
}

struct InFlightSave {
    draft: SharedNoteDraft,
    fingerprint: String,
    mutation_id: String,
}

struct QueuedDraft {
    base_revision: u64,
    draft: SharedNoteDraft,
}

#[derive(Default)]
enum ShareEditPhase {
    #[default]
    Idle,
    Saving {
        in_flight: Option<InFlightSave>,
        queued: Option<QueuedDraft>,
        retry_mutation: Option<(String, String)>,
    },
    Conflict(SharedNoteConflictRecovery),
    Error {
        message: String,
        draft: SharedNoteDraft,
        retry_mutation: Option<(String, String)>,
    },
}

#[derive(Default)]
struct ShareEditSlot {
    base_revision: u64,
    /// Cached attachment IDs paired with the exact acknowledged revision they came from, so they
    /// are only substituted when rebasing a draft onto that specific save receipt.
    latest_attachment_ids: Option<(u64, Vec<String>)>,
    latest_generation: u64,
    /// Highest draft generation already committed (or explicitly cleared on conflict reload).
    /// Prevents a stale `Drop` enqueue from rebasing an already-saved draft onto a newer revision.
    acknowledged_generation: u64,
    phase: ShareEditPhase,
    listeners: Vec<mpsc::UnboundedSender<SharedNoteSaveUpdate>>,
}

impl ShareEditSlot {
    fn snapshot(&self) -> SharedNoteSaveSnapshot {
        match &self.phase {
            ShareEditPhase::Idle => SharedNoteSaveSnapshot {
                saving: false,
                pending_draft: None,
                conflict: None,
                error: None,
                latest_revision: (self.base_revision > 0).then_some(self.base_revision),
                latest_generation: self.latest_generation,
                acknowledged_generation: self.acknowledged_generation,
            },
            ShareEditPhase::Saving {
                in_flight, queued, ..
            } => SharedNoteSaveSnapshot {
                saving: true,
                pending_draft: queued
                    .as_ref()
                    .map(|item| item.draft.clone())
                    .or_else(|| in_flight.as_ref().map(|item| item.draft.clone())),
                conflict: None,
                error: None,
                latest_revision: (self.base_revision > 0).then_some(self.base_revision),
                latest_generation: self.latest_generation,
                acknowledged_generation: self.acknowledged_generation,
            },
            ShareEditPhase::Conflict(recovery) => SharedNoteSaveSnapshot {
                saving: false,
                pending_draft: None,
                conflict: Some(recovery.clone()),
                error: None,
                latest_revision: (self.base_revision > 0).then_some(self.base_revision),
                latest_generation: self.latest_generation,
                acknowledged_generation: self.acknowledged_generation,
            },
            ShareEditPhase::Error { message, draft, .. } => SharedNoteSaveSnapshot {
                saving: false,
                pending_draft: None,
                conflict: None,
                error: Some((message.clone(), draft.clone())),
                latest_revision: (self.base_revision > 0).then_some(self.base_revision),
                latest_generation: self.latest_generation,
                acknowledged_generation: self.acknowledged_generation,
            },
        }
    }

    fn notify(&mut self, update: SharedNoteSaveUpdate) {
        self.listeners
            .retain(|tx| tx.unbounded_send(update.clone()).is_ok());
    }
}

#[derive(Default)]
struct SharedNoteEditCoordinator {
    slots: StdMutex<HashMap<(String, String), ShareEditSlot>>,
}

static SHARED_NOTE_EDIT_COORDINATORS: OnceLock<CoreRegistry<SharedNoteEditCoordinator>> =
    OnceLock::new();

fn shared_note_edit_coordinator(core: &Arc<Core>) -> Arc<SharedNoteEditCoordinator> {
    SHARED_NOTE_EDIT_COORDINATORS
        .get_or_init(CoreRegistry::new)
        .get_or_init(core)
}

const PENDING_AUTO_PUBLISH_PREFIX: &str = "gpui.share_auto_publish.pending.";

fn pending_auto_publish_key(account_id: &str, session_id: &str) -> String {
    format!("{PENDING_AUTO_PUBLISH_PREFIX}{account_id}.{session_id}")
}

#[derive(Serialize, Deserialize)]
struct PersistedAutoPublish {
    account_id: String,
    session_id: String,
}

#[derive(Default)]
struct AutoPublishState {
    pending: HashMap<(String, String), Instant>,
    /// Consecutive stale-flush reschedules per key; reset on any fresh schedule or completed run.
    stale_retries: HashMap<(String, String), u8>,
    /// Key currently being processed by the background worker, cleared once finished or moved to
    /// `interrupted` on shutdown/teardown so in-flight work is never dropped silently.
    in_flight: Option<(String, String)>,
    /// Queued or in-flight keys cancelled by `pause_pending_auto_publishes()` / shutdown, to be
    /// persisted to SQLite under `Core::mutations` before storage pauses.
    interrupted: HashSet<(String, String)>,
    running: bool,
}

struct AutoPublishCoordinator {
    state: StdMutex<AutoPublishState>,
    notify: Notify,
}

impl Default for AutoPublishCoordinator {
    fn default() -> Self {
        Self {
            state: StdMutex::new(AutoPublishState::default()),
            notify: Notify::new(),
        }
    }
}

static AUTO_PUBLISH_COORDINATORS: OnceLock<CoreRegistry<AutoPublishCoordinator>> = OnceLock::new();

fn auto_publish_coordinator(core: &Arc<Core>) -> Arc<AutoPublishCoordinator> {
    AUTO_PUBLISH_COORDINATORS
        .get_or_init(CoreRegistry::new)
        .get_or_init(core)
}

/// Stops active in-memory auto-publish timers before storage pause / shutdown without discarding
/// queued publish intent; `persist_interrupted_auto_publishes` writes the interrupted entries to
/// SQLite under `Core::mutations` so they replay safely on resume or restart.
pub(super) fn pause_pending_auto_publishes(core: &Arc<Core>) {
    let coordinator = auto_publish_coordinator(core);
    {
        let mut state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
        let drained: Vec<_> = state.pending.drain().map(|(key, _)| key).collect();
        state.interrupted.extend(drained);
        state.stale_retries.clear();
        if let Some(key) = state.in_flight.clone() {
            state.interrupted.insert(key);
        }
    }
    coordinator.notify.notify_one();
}

async fn has_managed_share_for_account(
    pool: &SqlitePool,
    account_id: &str,
    session_id: &str,
) -> std::result::Result<bool, sqlx::Error> {
    let journal_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM app_settings WHERE id = ?)")
            .bind(journal_id(account_id, &SessionId(session_id.into())))
            .fetch_one(pool)
            .await?;
    if journal_exists {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1
             FROM shared_session_cache
             WHERE viewer_user_id = ? AND session_id = ? AND manage_access = 1
         )",
    )
    .bind(account_id)
    .bind(session_id)
    .fetch_one(pool)
    .await
}

/// Persists any queued or interrupted auto-publish entries that belong to a managed share into
/// `app_settings` before storage pauses or the process exits. Failed entries are retained in
/// memory for retry and surfaced as an error so shutdown never reports success after losing a
/// pending publication.
pub(super) async fn persist_interrupted_auto_publishes(
    core: &Arc<Core>,
    pool: &SqlitePool,
) -> Result<()> {
    let coordinator = auto_publish_coordinator(core);
    let keys: Vec<(String, String)> = {
        let mut state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
        let drained: Vec<_> = state.pending.drain().map(|(key, _)| key).collect();
        state.interrupted.extend(drained);
        if let Some(key) = state.in_flight.clone() {
            state.interrupted.insert(key);
        }
        state.interrupted.drain().collect()
    };
    let mut failed = Vec::new();
    for (account_id, session_id) in keys {
        match has_managed_share_for_account(pool, &account_id, &session_id).await {
            Ok(false) => continue,
            Ok(true) => {}
            Err(_) => {
                failed.push((account_id, session_id));
                continue;
            }
        }
        let Ok(payload) = serde_json::to_string(&PersistedAutoPublish {
            account_id: account_id.clone(),
            session_id: session_id.clone(),
        }) else {
            failed.push((account_id, session_id));
            continue;
        };
        if sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)
             ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
        )
        .bind(pending_auto_publish_key(&account_id, &session_id))
        .bind(payload)
        .execute(pool)
        .await
        .is_err()
        {
            failed.push((account_id, session_id));
        }
    }
    if !failed.is_empty() {
        let mut state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
        state.interrupted.extend(failed);
        return Err(failure("Cannot persist pending share auto-publish"));
    }
    Ok(())
}

pub(super) async fn load_persisted_auto_publishes(
    pool: &SqlitePool,
    account_id: &str,
) -> Vec<SessionId> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT value_json FROM app_settings WHERE id LIKE 'gpui.share_auto_publish.pending.%'",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut sessions = Vec::new();
    for raw in rows {
        if let Ok(entry) = serde_json::from_str::<PersistedAutoPublish>(&raw)
            && entry.account_id == account_id
            && !entry.session_id.is_empty()
        {
            sessions.push(SessionId(entry.session_id.into()));
        }
    }
    sessions
}

async fn persist_pending_auto_publish_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account_id: &str,
    session_id: &SessionId,
) -> std::result::Result<(), sqlx::Error> {
    let payload = serde_json::to_string(&PersistedAutoPublish {
        account_id: account_id.to_owned(),
        session_id: session_id.0.to_string(),
    })
    .expect("PersistedAutoPublish serialization is infallible");
    sqlx::query(
        "INSERT INTO app_settings (id, value_json) VALUES (?, ?)
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
    )
    .bind(pending_auto_publish_key(account_id, session_id.0.as_ref()))
    .bind(payload)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn persist_pending_auto_publish(
    pool: &SqlitePool,
    account_id: &str,
    session_id: &SessionId,
) -> Result<()> {
    let payload = serde_json::to_string(&PersistedAutoPublish {
        account_id: account_id.to_owned(),
        session_id: session_id.0.to_string(),
    })
    .map_err(|_| failure("Cannot serialize pending share auto-publish"))?;
    sqlx::query(
        "INSERT INTO app_settings (id, value_json) VALUES (?, ?)
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
    )
    .bind(pending_auto_publish_key(account_id, session_id.0.as_ref()))
    .bind(payload)
    .execute(pool)
    .await
    .map_err(|_| failure("Cannot persist pending share auto-publish"))?;
    Ok(())
}

async fn clear_persisted_auto_publish(pool: &SqlitePool, account_id: &str, session_id: &SessionId) {
    let _ = sqlx::query("DELETE FROM app_settings WHERE id = ?")
        .bind(pending_auto_publish_key(account_id, session_id.0.as_ref()))
        .execute(pool)
        .await;
}

#[cfg(test)]
pub(super) fn has_active_auto_publish(core: &Arc<Core>) -> bool {
    let coordinator = auto_publish_coordinator(core);
    let state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
    state.running || !state.pending.is_empty() || state.in_flight.is_some()
}

fn shared_draft_fingerprint(
    base_revision: u64,
    title: &str,
    body: &Value,
    attachment_ids: &[String],
) -> String {
    format!(
        "{}:{}:{}",
        base_revision,
        hash_share_projection(title, body),
        attachment_ids.join(",")
    )
}

impl CloudServices {
    /// Saves collaborator/owner edits to a shared note through the web-edit CAS endpoint
    /// (`PUT /sync/shares/{share_id}/web-edit`).
    pub fn edit_shared_note_cas(
        &self,
        share_id: String,
        base_revision: u64,
        mutation_id: String,
        title: String,
        body: Value,
        attachment_ids: Vec<String>,
    ) -> BoxFuture<'static, Result<WebEditOutcome>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            uuid(&share_id)?;
            uuid(&mutation_id)?;
            if base_revision == 0 {
                return Err(failure("Invalid base revision"));
            }
            validate_document(&body)?;
            for id in &attachment_ids {
                uuid(id)?;
            }
            runtime
                .service(move |services| async move {
                    let scope = this.scope();
                    let account_id = scope
                        .account_id
                        .as_deref()
                        .ok_or_else(|| failure("Sign in to continue"))?
                        .to_owned();
                    this.core
                        .execute_web_edit_cas(
                            &services,
                            &account_id,
                            &share_id,
                            base_revision,
                            &mutation_id,
                            &title,
                            &body,
                            &attachment_ids,
                        )
                        .await
                })?
                .receive()
                .await
        })
    }

    /// Reads the current serialized save / conflict-recovery state for `(account_id, share_id)`
    /// and subscribes to live updates for the same account and share.
    pub fn subscribe_shared_note_saves(
        &self,
        account_id: &str,
        share_id: &str,
    ) -> (
        SharedNoteSaveSnapshot,
        mpsc::UnboundedReceiver<SharedNoteSaveUpdate>,
    ) {
        let coordinator = shared_note_edit_coordinator(&self.core);
        let (tx, rx) = mpsc::unbounded();
        let mut slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots
            .entry((account_id.to_owned(), share_id.to_owned()))
            .or_default();
        slot.listeners.retain(|sender| !sender.is_closed());
        slot.listeners.push(tx);
        (slot.snapshot(), rx)
    }

    /// Reads the current serialized save / conflict-recovery state for `(account_id, share_id)`.
    pub fn shared_note_save_snapshot(
        &self,
        account_id: &str,
        share_id: &str,
    ) -> SharedNoteSaveSnapshot {
        let coordinator = shared_note_edit_coordinator(&self.core);
        let slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .get(&(account_id.to_owned(), share_id.to_owned()))
            .map(ShareEditSlot::snapshot)
            .unwrap_or_default()
    }

    /// Clears a preserved shared-note conflict or error after the user reloads the latest copy.
    pub fn clear_shared_note_conflict(&self, account_id: &str, share_id: &str) {
        let coordinator = shared_note_edit_coordinator(&self.core);
        let mut slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(&(account_id.to_owned(), share_id.to_owned())) {
            slot.acknowledged_generation = slot.acknowledged_generation.max(slot.latest_generation);
            slot.phase = ShareEditPhase::Idle;
            slot.latest_attachment_ids = None;
        }
    }

    /// Enqueues a shared-note CAS save onto the per-`(account_id, share_id)` serialized runner.
    /// At most one `PUT /web-edit` request runs in flight per share; newer edits coalesce behind
    /// it and automatically rebase onto the acknowledged revision even after `SharedNoteView`
    /// drops. Genuine `409 snapshot_conflict` responses preserve the unsaved draft for recovery.
    pub fn enqueue_shared_note_save(
        &self,
        account_id: String,
        share_id: String,
        base_revision: u64,
        draft: SharedNoteDraft,
    ) {
        if account_id.is_empty() || uuid(&share_id).is_err() {
            return;
        }
        let coordinator = shared_note_edit_coordinator(&self.core);
        let key = (account_id, share_id);
        let validation_err = if base_revision == 0 {
            Some(failure("Invalid base revision"))
        } else if let Err(err) = validate_document(&draft.body) {
            Some(err)
        } else {
            draft
                .attachment_ids
                .iter()
                .try_for_each(|id| uuid(id).map(|_| ()))
                .err()
        };
        if let Some(err) = validation_err {
            let mut slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = slots.entry(key).or_default();
            if matches!(slot.phase, ShareEditPhase::Conflict(_)) {
                return;
            }
            slot.latest_generation = slot.latest_generation.max(draft.generation);
            let message = err.to_string();
            if !matches!(slot.phase, ShareEditPhase::Saving { .. }) {
                slot.phase = ShareEditPhase::Error {
                    message: message.clone(),
                    draft: draft.clone(),
                    retry_mutation: None,
                };
            }
            slot.notify(SharedNoteSaveUpdate::Error { message, draft });
            return;
        }
        let should_spawn = {
            let mut slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = slots.entry(key.clone()).or_default();
            if matches!(slot.phase, ShareEditPhase::Conflict(_)) {
                return;
            }
            // Never re-enqueue a draft generation that was already committed (for example when
            // `SharedNoteView::drop` fires before the UI task polls a completed `Saved` event).
            if draft.generation > 0 && draft.generation <= slot.acknowledged_generation {
                return;
            }
            slot.latest_generation = slot.latest_generation.max(draft.generation);
            let advanced_base = base_revision > slot.base_revision;
            if advanced_base {
                slot.base_revision = base_revision;
                slot.latest_attachment_ids = None;
            }
            match &mut slot.phase {
                ShareEditPhase::Conflict(_) => return,
                ShareEditPhase::Saving {
                    in_flight,
                    queued,
                    retry_mutation,
                } => {
                    if advanced_base {
                        *retry_mutation = None;
                    } else {
                        if let Some(existing_queued) = queued
                            && draft.generation > 0
                            && draft.generation <= existing_queued.draft.generation
                        {
                            return;
                        }
                        if queued.is_none()
                            && let Some(active) = in_flight
                        {
                            if draft.generation > 0 && draft.generation <= active.draft.generation {
                                return;
                            }
                            if active.draft.title.trim() == draft.title.trim()
                                && active.draft.body == draft.body
                                && active.draft.attachment_ids == draft.attachment_ids
                            {
                                if draft.generation >= active.draft.generation {
                                    active.draft.generation = draft.generation;
                                    active.draft.editor_revision = draft.editor_revision;
                                }
                                return;
                            }
                        }
                    }
                    *queued = Some(QueuedDraft {
                        base_revision,
                        draft,
                    });
                    false
                }
                ShareEditPhase::Idle => {
                    let generation = draft.generation;
                    slot.phase = ShareEditPhase::Saving {
                        in_flight: None,
                        queued: Some(QueuedDraft {
                            base_revision,
                            draft,
                        }),
                        retry_mutation: None,
                    };
                    slot.notify(SharedNoteSaveUpdate::Saving { generation });
                    true
                }
                ShareEditPhase::Error { retry_mutation, .. } => {
                    let generation = draft.generation;
                    let carried_mutation = if advanced_base {
                        None
                    } else {
                        retry_mutation.take()
                    };
                    slot.phase = ShareEditPhase::Saving {
                        in_flight: None,
                        queued: Some(QueuedDraft {
                            base_revision,
                            draft,
                        }),
                        retry_mutation: carried_mutation,
                    };
                    slot.notify(SharedNoteSaveUpdate::Saving { generation });
                    true
                }
            }
        };
        if !should_spawn {
            return;
        }
        let this = self.clone();
        let spawn_coordinator = coordinator.clone();
        let spawn_key = key.clone();
        let admitted = self.runtime.service(move |services| async move {
            loop {
                let (draft, base_rev, mutation_id, attachment_ids) = {
                    let mut slots = spawn_coordinator
                        .slots
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let Some(slot) = slots.get_mut(&spawn_key) else {
                        return Ok(());
                    };
                    let ShareEditPhase::Saving {
                        in_flight,
                        queued,
                        retry_mutation,
                    } = &mut slot.phase
                    else {
                        return Ok(());
                    };
                    let Some(QueuedDraft {
                        base_revision: draft_base_rev,
                        draft: mut next,
                    }) = queued.take()
                    else {
                        slot.phase = ShareEditPhase::Idle;
                        return Ok(());
                    };
                    if next.generation > 0 && next.generation <= slot.acknowledged_generation {
                        slot.phase = ShareEditPhase::Idle;
                        return Ok(());
                    }
                    let base_rev = slot.base_revision.max(1);
                    if draft_base_rev < base_rev
                        && let Some((acked_rev, latest_atts)) = &slot.latest_attachment_ids
                        && *acked_rev == base_rev
                    {
                        next.attachment_ids = latest_atts.clone();
                    }
                    let fp = shared_draft_fingerprint(
                        base_rev,
                        &next.title,
                        &next.body,
                        &next.attachment_ids,
                    );
                    let mutation_id = match retry_mutation.take() {
                        Some((existing_fp, existing_id)) if existing_fp == fp => existing_id,
                        _ => uuid::Uuid::new_v4().to_string(),
                    };
                    let atts = next.attachment_ids.clone();
                    let generation = next.generation;
                    *in_flight = Some(InFlightSave {
                        draft: next.clone(),
                        fingerprint: fp,
                        mutation_id: mutation_id.clone(),
                    });
                    slot.notify(SharedNoteSaveUpdate::Saving { generation });
                    (next, base_rev, mutation_id, atts)
                };

                let result = this
                    .core
                    .execute_web_edit_cas(
                        &services,
                        &spawn_key.0,
                        &spawn_key.1,
                        base_rev,
                        &mutation_id,
                        &draft.title,
                        &draft.body,
                        &attachment_ids,
                    )
                    .await;

                let keep_draining = {
                    let mut slots = spawn_coordinator
                        .slots
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let Some(slot) = slots.get_mut(&spawn_key) else {
                        return Ok(());
                    };
                    let ShareEditPhase::Saving {
                        in_flight,
                        queued,
                        retry_mutation,
                    } = &mut slot.phase
                    else {
                        return Ok(());
                    };
                    let completed_in_flight = in_flight.take();
                    let completed = completed_in_flight
                        .as_ref()
                        .map(|active| active.draft.clone())
                        .unwrap_or(draft);
                    match result {
                        Ok(WebEditOutcome::Saved(snapshot)) => {
                            slot.base_revision = snapshot.content_revision;
                            slot.acknowledged_generation =
                                slot.acknowledged_generation.max(completed.generation);
                            let receipt_atts: Vec<String> = snapshot
                                .attachments
                                .iter()
                                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                                .collect();
                            slot.latest_attachment_ids =
                                Some((snapshot.content_revision, receipt_atts));
                            *retry_mutation = None;
                            if queued.as_ref().is_some_and(|pending| {
                                pending.draft.generation > 0
                                    && pending.draft.generation <= slot.acknowledged_generation
                            }) {
                                *queued = None;
                            }
                            let has_more_pending = queued.is_some();
                            if !has_more_pending {
                                slot.phase = ShareEditPhase::Idle;
                            }
                            slot.notify(SharedNoteSaveUpdate::Saved {
                                snapshot,
                                editor_revision: completed.editor_revision,
                                generation: completed.generation,
                                has_more_pending,
                            });
                            has_more_pending
                        }
                        Ok(WebEditOutcome::Conflict(remote)) => {
                            let unsaved = queued
                                .take()
                                .map(|pending| pending.draft)
                                .unwrap_or(completed);
                            let recovery = SharedNoteConflictRecovery {
                                draft: unsaved,
                                remote: remote.clone(),
                            };
                            slot.base_revision = remote.content_revision;
                            slot.latest_attachment_ids = None;
                            slot.phase = ShareEditPhase::Conflict(recovery.clone());
                            slot.notify(SharedNoteSaveUpdate::Conflict(recovery));
                            false
                        }
                        Err(error) => {
                            let (unsaved, next_retry) = match queued.take() {
                                Some(pending) => (pending.draft, None),
                                None => (
                                    completed,
                                    completed_in_flight
                                        .map(|active| (active.fingerprint, active.mutation_id)),
                                ),
                            };
                            let message = error.to_string();
                            slot.phase = ShareEditPhase::Error {
                                message: message.clone(),
                                draft: unsaved.clone(),
                                retry_mutation: next_retry,
                            };
                            slot.notify(SharedNoteSaveUpdate::Error {
                                message,
                                draft: unsaved,
                            });
                            false
                        }
                    }
                };
                if !keep_draining {
                    return Ok(());
                }
            }
        });
        if let Err(err) = admitted {
            let mut slots = coordinator.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = slots.get_mut(&key) {
                let message = err.to_string();
                let unsaved = if let ShareEditPhase::Saving { queued, .. } = &mut slot.phase {
                    queued.take().map(|pending| pending.draft)
                } else {
                    None
                };
                if let Some(unsaved) = unsaved {
                    slot.phase = ShareEditPhase::Error {
                        message: message.clone(),
                        draft: unsaved.clone(),
                        retry_mutation: None,
                    };
                    slot.notify(SharedNoteSaveUpdate::Error {
                        message,
                        draft: unsaved,
                    });
                } else {
                    slot.phase = ShareEditPhase::Idle;
                }
            }
        }
    }

    /// Calls `acknowledge_session_share_web_edits` after the owner imports or resolves web edits.
    pub fn acknowledge_web_edits(
        &self,
        share_id: String,
        content_revision: u64,
    ) -> BoxFuture<'static, Result<bool>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            uuid(&share_id)?;
            if content_revision == 0 {
                return Err(failure("Invalid content revision"));
            }
            runtime
                .service(move |services| async move {
                    let lease = this.core.lease(&this.scope()).await?;
                    let viewer = account(&lease)?.to_owned();
                    let _share_guard = this
                        .core
                        .share_reconciliation
                        .lock(&viewer, &share_id)
                        .await;
                    let response = this
                        .core
                        .rpc(
                            &lease,
                            "acknowledge_session_share_web_edits",
                            json!({
                                "p_share_id": share_id,
                                "p_expected_content_revision": content_revision,
                            }),
                        )
                        .await?;
                    let was_pending = first(&response)?["was_pending"].as_bool().unwrap_or(false);
                    let mut tx = services
                        .db
                        .pool()
                        .begin_with("BEGIN IMMEDIATE")
                        .await
                        .map_err(|_| failure("Cannot clear local web-edit base"))?;
                    sqlx::query(
                        "UPDATE shared_session_cache
                         SET web_edit_base_content_revision = NULL,
                             web_edit_base_title = NULL,
                             web_edit_base_body_json = NULL
                         WHERE viewer_user_id = ? AND share_id = ? AND content_revision <= ?",
                    )
                    .bind(&viewer)
                    .bind(&share_id)
                    .bind(content_revision as i64)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| failure("Cannot clear local web-edit base"))?;
                    super::shared_view::clear_provisional_web_edit_base_up_to_tx(
                        &mut tx,
                        &viewer,
                        &share_id,
                        content_revision as i64,
                    )
                    .await
                    .map_err(|_| failure("Cannot clear local web-edit base"))?;
                    tx.commit()
                        .await
                        .map_err(|_| failure("Cannot clear local web-edit base"))?;
                    Ok(was_pending)
                })?
                .receive()
                .await
        })
    }

    /// Ports shipping's `reconcileManagedShareSnapshot`: cleanly imports unacknowledged web edits
    /// into local `sessions` / `session_documents` when the local copy matches `web_edit_base`
    /// (or the recorded clean baseline), and records `status = 'conflict'` in
    /// `session_share_sync_state` without clobbering local edits on divergence.
    pub fn reconcile_managed_share_snapshot(
        &self,
        snapshot: ManagedShareSnapshotInput,
    ) -> BoxFuture<'static, Result<ReconciliationOutcome>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            if snapshot.account_id.is_empty() {
                return Err(failure("Invalid share account id"));
            }
            uuid(&snapshot.share_id)?;
            if snapshot.content_revision == 0 {
                return Err(failure("Invalid share content revision"));
            }
            validate_document(&snapshot.body)?;
            if let Some(base) = &snapshot.web_edit_base {
                validate_document(&base.body)?;
            }
            runtime
                .service(move |services| async move {
                    // Bind reconciliation to the exact account that supplied the managed-share
                    // snapshot so an account switch before execution never imports across accounts.
                    if this.scope().account_id.as_deref() != Some(snapshot.account_id.as_str()) {
                        return Ok(ReconciliationOutcome::Skipped);
                    }
                    let target_scope = Scope {
                        account_id: Some(snapshot.account_id.as_str().into()),
                        ..Scope::default()
                    };
                    let lease = this.core.lease(&target_scope).await?;
                    let session = SessionId(snapshot.session_id.as_str().into());
                    let mut flush = EditorFlush::run(this.core.host.as_ref(), &session).await;
                    let share_guard = this
                        .core
                        .share_reconciliation
                        .lock(&snapshot.account_id, &snapshot.share_id)
                        .await;
                    this.core
                        .reconcile_managed_share_snapshot_locked(
                            &services,
                            &lease,
                            &snapshot,
                            &share_guard,
                            &mut flush,
                        )
                        .await
                })?
                .receive()
                .await
        })
    }

    /// Schedules debounced owner auto-publish outside any `NoteView`, keyed by
    /// `(account_id, session_id)` so switching notes within the debounce window does not cancel
    /// the pending publish while repeated saves to the same note coalesce.
    pub fn schedule_managed_share_auto_publish(&self, session_id: SessionId, delay: Duration) {
        let Some(account_id) = self.scope().account_id else {
            return;
        };
        self.schedule_managed_share_auto_publish_for_account(
            account_id.to_string(),
            session_id,
            delay,
            None,
        );
    }

    /// Replays a persisted auto-publish strictly bound to the account that persisted it,
    /// skipping enqueue if the account or teardown ticket is no longer current.
    pub(super) fn schedule_replayed_managed_share_auto_publish(
        &self,
        account_id: &str,
        session_id: SessionId,
        ticket: &SyncTicket,
    ) {
        if ticket.check(&self.core.sync).is_err()
            || self.core.auth.identity().account_id.as_deref() != Some(account_id)
        {
            return;
        }
        self.schedule_managed_share_auto_publish_for_account(
            account_id.to_owned(),
            session_id,
            Duration::ZERO,
            Some(ticket),
        );
    }

    /// Schedules a follow-up auto-publish continuation after a reflush could not complete
    /// synchronously (for example due to lock contention or sustained editing), skipping enqueue
    /// if shutdown, teardown, or an account switch has already invalidated this run.
    pub(super) fn schedule_auto_publish_follow_up(
        &self,
        services: &Services,
        follow_up: AutoPublishFollowUp,
        ticket: Option<&SyncTicket>,
    ) {
        if services.shutdown_requested.is_cancelled() {
            return;
        }
        if ticket.is_some_and(|t| t.check(&self.core.sync).is_err())
            || self.core.auth.identity().account_id.as_deref()
                != Some(follow_up.account_id.as_str())
        {
            return;
        }
        self.schedule_managed_share_auto_publish_for_account(
            follow_up.account_id,
            follow_up.session_id,
            follow_up.delay,
            ticket,
        );
    }

    fn schedule_managed_share_auto_publish_for_account(
        &self,
        account_id: String,
        session_id: SessionId,
        delay: Duration,
        ticket: Option<&SyncTicket>,
    ) {
        let coordinator = auto_publish_coordinator(&self.core);
        let deadline = Instant::now() + delay;
        let key = (account_id.clone(), session_id.0.to_string());
        let should_spawn = {
            let mut state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ticket) = ticket
                && (ticket.check(&self.core.sync).is_err()
                    || self.core.auth.identity().account_id.as_deref() != Some(account_id.as_str()))
            {
                return;
            }
            state.interrupted.remove(&key);
            state.stale_retries.remove(&key);
            state.pending.insert(key, deadline);
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        coordinator.notify.notify_one();
        if !should_spawn {
            return;
        }
        let this = self.clone();
        let worker_coordinator = coordinator.clone();
        let admitted = self.runtime.service(move |services| async move {
            loop {
                if services.shutdown_requested.is_cancelled() {
                    let mut state = worker_coordinator
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let drained: Vec<_> = state.pending.drain().map(|(key, _)| key).collect();
                    state.interrupted.extend(drained);
                    state.stale_retries.clear();
                    state.running = false;
                    return Ok(());
                }
                let next_action = {
                    let mut state = worker_coordinator
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let next_due = state
                        .pending
                        .iter()
                        .filter(|&(_, at)| *at <= now)
                        .min_by_key(|(_, at)| **at)
                        .map(|(key, _)| key.clone());
                    if let Some(key) = next_due {
                        state.pending.remove(&key);
                        state.in_flight = Some(key.clone());
                        Ok(key)
                    } else if let Some(&earliest) = state.pending.values().min() {
                        Err(earliest)
                    } else {
                        state.running = false;
                        return Ok(());
                    }
                };
                match next_action {
                    Ok((account_id, session_raw)) => {
                        let key = (account_id.clone(), session_raw.clone());
                        let finish_in_flight =
                            |preserve_interrupted: bool, clear_interrupted: bool| {
                                let mut state = worker_coordinator
                                    .state
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if state.in_flight.as_ref() == Some(&key) {
                                    state.in_flight = None;
                                }
                                state.stale_retries.remove(&key);
                                if preserve_interrupted {
                                    state.interrupted.insert(key.clone());
                                } else if clear_interrupted {
                                    state.interrupted.remove(&key);
                                }
                            };

                        if services.shutdown_requested.is_cancelled() {
                            finish_in_flight(true, false);
                            continue;
                        }
                        if this.core.auth.identity().account_id.as_deref()
                            != Some(account_id.as_str())
                        {
                            finish_in_flight(false, false);
                            continue;
                        }
                        let session_id = SessionId(session_raw.into());
                        let ticket = this.core.sync.begin_ticket();
                        let reschedule_stale_flush = || {
                            let mut state = worker_coordinator
                                .state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if state.in_flight.as_ref() == Some(&key) {
                                state.in_flight = None;
                            }
                            if services.shutdown_requested.is_cancelled() {
                                state.interrupted.insert(key.clone());
                                state.stale_retries.remove(&key);
                                return;
                            }
                            if ticket.check(&this.core.sync).is_err()
                                || this.core.auth.identity().account_id.as_deref()
                                    != Some(account_id.as_str())
                            {
                                state.stale_retries.remove(&key);
                                return;
                            }
                            // Coalesce with any newer queued save rather than overwriting its deadline.
                            if state.pending.contains_key(&key) {
                                state.stale_retries.remove(&key);
                                return;
                            }
                            let attempts = state.stale_retries.entry(key.clone()).or_insert(0);
                            if *attempts < MAX_AUTO_PUBLISH_STALE_RETRIES {
                                *attempts += 1;
                                state.pending.insert(
                                    key.clone(),
                                    Instant::now() + AUTO_PUBLISH_STALE_RETRY_DELAY,
                                );
                            } else {
                                state.stale_retries.remove(&key);
                            }
                        };
                        match this
                            .core
                            .auto_publish_precheck(&services, &account_id, &session_id)
                            .await
                        {
                            Ok(AutoPublishPrecheck::Ready) => {}
                            Ok(AutoPublishPrecheck::Skipped | AutoPublishPrecheck::Conflict) => {
                                if !services.shutdown_requested.is_cancelled()
                                    && ticket.check(&this.core.sync).is_ok()
                                {
                                    clear_persisted_auto_publish(
                                        services.db.pool(),
                                        &account_id,
                                        &session_id,
                                    )
                                    .await;
                                    finish_in_flight(false, true);
                                } else {
                                    finish_in_flight(true, false);
                                }
                                continue;
                            }
                            Err(_) => {
                                finish_in_flight(false, false);
                                continue;
                            }
                        }
                        let mut flush = tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                finish_in_flight(true, false);
                                continue;
                            }
                            _ = ticket.cancelled() => {
                                finish_in_flight(false, false);
                                continue;
                            }
                            flush = EditorFlush::run(this.core.host.as_ref(), &session_id) => {
                                flush
                            }
                        };
                        if !flush.is_ok() {
                            finish_in_flight(false, false);
                            continue;
                        }
                        let guard = tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                finish_in_flight(true, false);
                                continue;
                            }
                            _ = ticket.cancelled() => {
                                finish_in_flight(false, false);
                                continue;
                            }
                            guard = this.core.mutations.lock() => guard,
                        };
                        if services.shutdown_requested.is_cancelled() {
                            finish_in_flight(true, false);
                            continue;
                        }
                        if ticket.check(&this.core.sync).is_err()
                            || this.core.auth.identity().account_id.as_deref()
                                != Some(account_id.as_str())
                        {
                            finish_in_flight(false, false);
                            continue;
                        }
                        if !flush.is_current(this.core.host.as_ref(), &session_id) {
                            drop(guard);
                            reschedule_stale_flush();
                            continue;
                        }
                        let scope = Scope {
                            account_id: Some(account_id.as_str().into()),
                            session_id: Some(session_id.clone()),
                            ..Scope::default()
                        };
                        let lease = tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                finish_in_flight(true, false);
                                continue;
                            }
                            _ = ticket.cancelled() => {
                                finish_in_flight(false, false);
                                continue;
                            }
                            result = this.core.lease(&scope) => result,
                        };
                        if services.shutdown_requested.is_cancelled() {
                            finish_in_flight(true, false);
                            continue;
                        }
                        if ticket.check(&this.core.sync).is_err()
                            || this.core.auth.identity().account_id.as_deref()
                                != Some(account_id.as_str())
                        {
                            finish_in_flight(false, false);
                            continue;
                        }
                        let mut mutation_session = MutationSession::blocking(
                            guard,
                            Some(&ticket),
                            Some(account_id.as_str().into()),
                        );
                        if let Ok(lease) = lease {
                            let publish_result = this
                                .core
                                .publish_managed_share_if_changed(
                                    &services,
                                    &lease,
                                    &scope,
                                    &session_id,
                                    &mut flush,
                                    &mut mutation_session,
                                )
                                .await;
                            let follow_up = mutation_session.take_auto_publish_follow_up();
                            match publish_result {
                                Ok(InternalAutoPublishOutcome::Completed(
                                    AutoPublishOutcome::Published
                                    | AutoPublishOutcome::Unchanged
                                    | AutoPublishOutcome::Conflict,
                                )) => {
                                    clear_persisted_auto_publish(
                                        services.db.pool(),
                                        &account_id,
                                        &session_id,
                                    )
                                    .await;
                                    finish_in_flight(false, true);
                                }
                                Ok(InternalAutoPublishOutcome::PublishedNeedsFollowUp) => {
                                    drop(mutation_session);
                                    let delay = follow_up
                                        .map(|entry| entry.delay)
                                        .unwrap_or(Duration::ZERO);
                                    let mut state = worker_coordinator
                                        .state
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if state.in_flight.as_ref() == Some(&key) {
                                        state.in_flight = None;
                                    }
                                    state.stale_retries.remove(&key);
                                    if services.shutdown_requested.is_cancelled() {
                                        state.interrupted.insert(key.clone());
                                    } else if ticket.check(&this.core.sync).is_ok()
                                        && this.core.auth.identity().account_id.as_deref()
                                            == Some(account_id.as_str())
                                    {
                                        state
                                            .pending
                                            .entry(key.clone())
                                            .or_insert_with(|| Instant::now() + delay);
                                    }
                                }
                                Ok(InternalAutoPublishOutcome::Completed(
                                    AutoPublishOutcome::Skipped,
                                )) => {
                                    if !flush.is_current(this.core.host.as_ref(), &session_id) {
                                        drop(mutation_session);
                                        reschedule_stale_flush();
                                    } else if matches!(
                                        has_managed_share_for_account(
                                            services.db.pool(),
                                            &account_id,
                                            session_id.0.as_ref(),
                                        )
                                        .await,
                                        Ok(false)
                                    ) {
                                        clear_persisted_auto_publish(
                                            services.db.pool(),
                                            &account_id,
                                            &session_id,
                                        )
                                        .await;
                                        finish_in_flight(false, true);
                                    } else {
                                        finish_in_flight(false, false);
                                    }
                                }
                                Err(ServiceError::Busy)
                                    if !flush.is_current(this.core.host.as_ref(), &session_id) =>
                                {
                                    drop(mutation_session);
                                    reschedule_stale_flush();
                                }
                                Err(ServiceError::Cancelled) => {
                                    finish_in_flight(
                                        services.shutdown_requested.is_cancelled(),
                                        false,
                                    );
                                }
                                Err(_) => {
                                    finish_in_flight(false, false);
                                }
                            }
                        } else {
                            finish_in_flight(false, false);
                        }
                    }
                    Err(earliest) => {
                        tokio::select! {
                            biased;
                            _ = services.shutdown_requested.cancelled() => {
                                let mut state = worker_coordinator
                                    .state
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let drained: Vec<_> =
                                    state.pending.drain().map(|(key, _)| key).collect();
                                state.interrupted.extend(drained);
                                state.stale_retries.clear();
                                state.running = false;
                                return Ok(());
                            }
                            _ = worker_coordinator.notify.notified() => {}
                            _ = tokio::time::sleep_until(earliest.into()) => {}
                        }
                    }
                }
            }
        });
        if admitted.is_err() {
            let mut state = coordinator.state.lock().unwrap_or_else(|e| e.into_inner());
            state.running = false;
        }
    }

    /// Owner auto-publish helper (`OwnedSharedNotePublisher` equivalent): publishes local note
    /// changes when the note has a managed share, no pending web-edit base or conflict exists, and
    /// the canonical title/body hash has changed since `session_share_sync_state`.
    pub fn publish_managed_share_if_changed(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'static, Result<AutoPublishOutcome>> {
        let this = self.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .service(move |services| async move {
                    if services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    let Some(account_id) = this.scope().account_id else {
                        return Ok(AutoPublishOutcome::Skipped);
                    };
                    if this.core.mutations.try_lock().is_err() {
                        return Ok(AutoPublishOutcome::Skipped);
                    }
                    let ticket = this.core.sync.begin_ticket();
                    match this
                        .core
                        .auto_publish_precheck(&services, &account_id, &session_id)
                        .await?
                    {
                        AutoPublishPrecheck::Skipped => return Ok(AutoPublishOutcome::Skipped),
                        AutoPublishPrecheck::Conflict => return Ok(AutoPublishOutcome::Conflict),
                        AutoPublishPrecheck::Ready => {}
                    }
                    let mut flush = tokio::select! {
                        biased;
                        _ = services.shutdown_requested.cancelled() => {
                            return Err(ServiceError::Cancelled);
                        }
                        _ = ticket.cancelled() => return Ok(AutoPublishOutcome::Skipped),
                        flush = EditorFlush::run(this.core.host.as_ref(), &session_id) => flush,
                    };
                    let Ok(guard) = this.core.mutations.try_lock() else {
                        return Ok(AutoPublishOutcome::Skipped);
                    };
                    if services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if ticket.check(&this.core.sync).is_err()
                        || this.core.auth.identity().account_id.as_deref()
                            != Some(account_id.as_ref())
                    {
                        return Ok(AutoPublishOutcome::Skipped);
                    }
                    let scope = Scope {
                        account_id: Some(account_id.clone()),
                        session_id: Some(session_id.clone()),
                        ..Scope::default()
                    };
                    let lease = this.core.lease(&scope).await?;
                    let mut mutation_session = MutationSession::interactive(
                        guard,
                        None,
                        Some(&ticket),
                        Some(account_id.clone()),
                    );
                    let publish_result = this
                        .core
                        .publish_managed_share_if_changed(
                            &services,
                            &lease,
                            &scope,
                            &session_id,
                            &mut flush,
                            &mut mutation_session,
                        )
                        .await;
                    let follow_up = mutation_session.take_auto_publish_follow_up();
                    drop(mutation_session);
                    if let Some(follow_up) = follow_up {
                        this.schedule_auto_publish_follow_up(&services, follow_up, Some(&ticket));
                    }
                    match publish_result? {
                        InternalAutoPublishOutcome::Completed(outcome) => {
                            if matches!(
                                outcome,
                                AutoPublishOutcome::Published
                                    | AutoPublishOutcome::Unchanged
                                    | AutoPublishOutcome::Conflict
                            ) {
                                clear_persisted_auto_publish(
                                    services.db.pool(),
                                    &account_id,
                                    &session_id,
                                )
                                .await;
                            }
                            Ok(outcome)
                        }
                        InternalAutoPublishOutcome::PublishedNeedsFollowUp => {
                            // Keep the durable auto-publish row committed with the retried
                            // receipt until the follow-up worker confirms the saved summary.
                            Ok(AutoPublishOutcome::Published)
                        }
                    }
                })?
                .receive()
                .await
        })
    }
}

enum AutoPublishPrecheck {
    Skipped,
    Conflict,
    Ready,
}

struct CachedManagedShare {
    share_id: String,
    workspace_id: String,
    content_revision: u64,
    title: String,
    body: Option<Value>,
    attachments: Vec<Value>,
    web_editable: bool,
    has_web_edit_base: bool,
    web_edit_base: Option<WebEditBase>,
}

impl Core {
    #[allow(clippy::too_many_arguments)]
    async fn execute_web_edit_cas(
        &self,
        services: &Services,
        account_id: &str,
        share_id: &str,
        base_revision: u64,
        mutation_id: &str,
        title: &str,
        body: &Value,
        attachment_ids: &[String],
    ) -> Result<WebEditOutcome> {
        let scope = Scope {
            account_id: Some(account_id.into()),
            ..Scope::default()
        };
        let lease = self.lease(&scope).await?;
        let viewer = account(&lease)?.to_owned();
        let share_guard = self.share_reconciliation.lock(&viewer, share_id).await;
        let url = self
            .auth
            .transport
            .config
            .api
            .join(&format!("/sync/shares/{share_id}/web-edit"))
            .map_err(|_| failure("Invalid web-edit route"))?;
        let payload = json!({
            "baseRevision": base_revision,
            "mutationId": mutation_id,
            "title": title.trim(),
            "body": body,
            "attachmentIds": attachment_ids,
        });
        let response = self
            .auth
            .transport
            .send(
                Method::PUT,
                url,
                Some(lease.access_token()?),
                Some(&payload),
                &[],
            )
            .await?;
        lease.check()?;
        if response.status == StatusCode::CONFLICT {
            if response.body["code"] != "snapshot_conflict" {
                return Err(failure("Web edit conflict response is malformed"));
            }
            let snapshot = parse_published_snapshot(&response.body["snapshot"], share_id)?;
            update_cached_share_snapshot(services, &viewer, &snapshot, &share_guard).await?;
            return Ok(WebEditOutcome::Conflict(snapshot));
        }
        let body = Transport::checked(response)?;
        let snapshot = parse_published_snapshot(&body, share_id)?;
        update_cached_share_snapshot(services, &viewer, &snapshot, &share_guard).await?;
        Ok(WebEditOutcome::Saved(snapshot))
    }

    pub(super) async fn project_local_body(
        &self,
        services: &Services,
        session: &SessionId,
        body: &Value,
        attachments: &[Value],
    ) -> Result<Value> {
        super::shared_attachments::rewrite_body_for_published_attachments(
            services.db.pool(),
            session.0.as_ref(),
            body,
            attachments,
        )
        .await
    }

    pub(super) async fn projected_local_hash(
        &self,
        services: &Services,
        session: &SessionId,
        title: &str,
        body: &Value,
        attachments: &[Value],
    ) -> Result<String> {
        let projected = self
            .project_local_body(services, session, body, attachments)
            .await?;
        Ok(hash_share_projection(title, &projected))
    }

    async fn read_cached_managed_share(
        &self,
        services: &Services,
        viewer: &str,
        share_id: Option<&str>,
        session: &SessionId,
    ) -> Result<Option<CachedManagedShare>> {
        let row = match share_id {
            Some(share_id) => {
                sqlx::query(
                    "SELECT share_id, workspace_id, content_revision, title, body_json,
                            attachments_json, web_editable,
                            web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json
                     FROM shared_session_cache
                     WHERE viewer_user_id = ? AND share_id = ?
                     LIMIT 1",
                )
                .bind(viewer)
                .bind(share_id)
                .fetch_optional(services.db.pool())
                .await
            }
            None => {
                sqlx::query(
                    "SELECT share_id, workspace_id, content_revision, title, body_json,
                            attachments_json, web_editable,
                            web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json
                     FROM shared_session_cache
                     WHERE viewer_user_id = ? AND session_id = ? AND manage_access = 1
                     LIMIT 1",
                )
                .bind(viewer)
                .bind(session.0.as_ref())
                .fetch_optional(services.db.pool())
                .await
            }
        }
        .map_err(|_| failure("Cannot read shared note cache"))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let attachments: Vec<Value> = row
            .try_get::<String, _>("attachments_json")
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let body = row
            .try_get::<String, _>("body_json")
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let web_editable = row
            .try_get::<bool, _>("web_editable")
            .or_else(|_| row.try_get::<i64, _>("web_editable").map(|v| v != 0))
            .unwrap_or(false);
        let base_rev = row
            .try_get::<Option<i64>, _>("web_edit_base_content_revision")
            .ok()
            .flatten();
        let has_web_edit_base = base_rev.is_some();
        let web_edit_base = base_rev.and_then(|rev| {
            let content_revision = u64::try_from(rev).ok().filter(|v| *v > 0)?;
            let base_title = row
                .try_get::<Option<String>, _>("web_edit_base_title")
                .ok()
                .flatten()?;
            let base_body = row
                .try_get::<Option<String>, _>("web_edit_base_body_json")
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())?;
            Some(WebEditBase {
                content_revision,
                title: base_title,
                body: base_body,
            })
        });
        Ok(Some(CachedManagedShare {
            share_id: row
                .try_get("share_id")
                .map_err(|_| failure("Invalid share id"))?,
            workspace_id: row
                .try_get("workspace_id")
                .map_err(|_| failure("Invalid workspace id"))?,
            content_revision: row
                .try_get::<i64, _>("content_revision")
                .unwrap_or(0)
                .max(0) as u64,
            title: row.try_get::<String, _>("title").unwrap_or_default(),
            body,
            attachments,
            web_editable,
            has_web_edit_base,
            web_edit_base,
        }))
    }

    async fn read_sync_state(
        &self,
        services: &Services,
        viewer: &str,
        share_id: &str,
    ) -> Result<Option<SyncStateRow>> {
        let row = sqlx::query(
            "SELECT acknowledged_content_revision, baseline_source_hash, status
             FROM session_share_sync_state
             WHERE viewer_user_id = ? AND share_id = ?",
        )
        .bind(viewer)
        .bind(share_id)
        .fetch_optional(services.db.pool())
        .await
        .map_err(|_| failure("Cannot read share sync state"))?;
        Ok(row.map(|row| SyncStateRow {
            acknowledged_content_revision: row
                .try_get::<i64, _>("acknowledged_content_revision")
                .unwrap_or(1)
                .max(1) as u64,
            baseline_source_hash: row
                .try_get::<String, _>("baseline_source_hash")
                .unwrap_or_default(),
            status: row
                .try_get::<String, _>("status")
                .unwrap_or_else(|_| "clean".into()),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_sync_state(
        &self,
        services: &Services,
        viewer: &str,
        share_id: &str,
        session_id: &str,
        acknowledged_content_revision: u64,
        baseline_source_hash: &str,
        status: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query(
            "INSERT INTO session_share_sync_state
               (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
               session_id = excluded.session_id,
               acknowledged_content_revision = excluded.acknowledged_content_revision,
               baseline_source_hash = excluded.baseline_source_hash,
               status = excluded.status,
               updated_at = excluded.updated_at",
        )
        .bind(viewer)
        .bind(share_id)
        .bind(session_id)
        .bind(acknowledged_content_revision as i64)
        .bind(baseline_source_hash)
        .bind(status)
        .bind(now)
        .execute(services.db.pool())
        .await
        .map_err(|_| failure("Cannot write share sync state"))?;
        Ok(())
    }

    /// Atomically advances `session_share_sync_state` and the matching publication journal
    /// (including its attachment manifest) when local text already matches a newer remote revision.
    async fn accept_matching_revision(
        &self,
        services: &Services,
        viewer: &str,
        session: &SessionId,
        snapshot: &ManagedShareSnapshotInput,
        doc_id: &str,
        remote_hash: &str,
    ) -> Result<(ReconciliationOutcome, bool)> {
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| failure("Cannot start share reconciliation transaction"))?;
        if let Some(current) = read_sync_state_tx(&mut tx, viewer, &snapshot.share_id).await? {
            if snapshot.content_revision < current.acknowledged_content_revision {
                let _ = tx.rollback().await;
                return Ok((ReconciliationOutcome::UpToDate, false));
            }
            if snapshot.content_revision == current.acknowledged_content_revision {
                let _ = tx.rollback().await;
                return Ok(if current.status == "conflict" {
                    (ReconciliationOutcome::Conflict, false)
                } else {
                    (ReconciliationOutcome::UpToDate, true)
                });
            }
        }
        upsert_sync_state_tx(
            &mut tx,
            viewer,
            &snapshot.share_id,
            &snapshot.session_id,
            snapshot.content_revision,
            remote_hash,
            "clean",
        )
        .await?;
        match read_share_state_tx(&mut tx, viewer, session).await? {
            Some(pub_state)
                if pub_state.share_id == snapshot.share_id
                    && pub_state
                        .summary_id
                        .as_deref()
                        .is_some_and(|summary_id| summary_id != doc_id) =>
            {
                let _ = tx.rollback().await;
                return Ok((ReconciliationOutcome::Deferred, false));
            }
            Some(mut pub_state)
                if pub_state.share_id == snapshot.share_id
                    && pub_state.revision <= snapshot.content_revision
                    && (pub_state.revision < snapshot.content_revision
                        || pub_state.conflict.is_some()
                        || pub_state.attachments != snapshot.attachments
                        || pub_state.summary_id.is_none()) =>
            {
                if pub_state.revision < snapshot.content_revision
                    || pub_state.attachments != snapshot.attachments
                    || pub_state.conflict.is_some()
                {
                    pub_state.source = None;
                }
                pub_state.revision = snapshot.content_revision;
                pub_state.conflict = None;
                pub_state.kept_web_snapshot = None;
                pub_state.attachments = snapshot.attachments.clone();
                pub_state.summary_id = Some(doc_id.to_owned());
                save_share_state_tx(&mut tx, viewer, session, &mut pub_state).await?;
            }
            None => {
                let mut pub_state = Publication {
                    share_id: snapshot.share_id.clone(),
                    workspace_id: snapshot.workspace_id.clone(),
                    revision: snapshot.content_revision,
                    pending: None,
                    pending_local_baseline: None,
                    conflict: None,
                    attachments: snapshot.attachments.clone(),
                    source: None,
                    summary_id: Some(doc_id.to_owned()),
                    pending_summary_id: None,
                    kept_web_snapshot: None,
                    journal_version: 0,
                };
                save_share_state_tx(&mut tx, viewer, session, &mut pub_state).await?;
            }
            Some(_) => {}
        }
        tx.commit()
            .await
            .map_err(|_| failure("Cannot commit share reconciliation"))?;
        Ok((ReconciliationOutcome::UpToDate, true))
    }

    /// Records a reconciliation conflict only if no newer reconciliation has advanced
    /// `acknowledged_content_revision` since `observed_sync_state` was read.
    #[allow(clippy::too_many_arguments)]
    async fn record_reconciliation_conflict_if_current(
        &self,
        services: &Services,
        viewer: &str,
        session: &SessionId,
        snapshot: &ManagedShareSnapshotInput,
        observed_sync_state: Option<&SyncStateRow>,
        base: &WebEditBase,
        base_hash: &str,
        matched_summary_id: Option<&str>,
    ) -> Result<ReconciliationOutcome> {
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| failure("Cannot start share conflict transaction"))?;
        let current_sync = read_sync_state_tx(&mut tx, viewer, &snapshot.share_id).await?;
        let observed_ack = observed_sync_state.map(|s| s.acknowledged_content_revision);
        let current_ack = current_sync
            .as_ref()
            .map(|s| s.acknowledged_content_revision);

        if let Some(current) = &current_sync {
            if snapshot.content_revision < current.acknowledged_content_revision {
                let _ = tx.rollback().await;
                return Ok(ReconciliationOutcome::UpToDate);
            }
            if snapshot.content_revision == current.acknowledged_content_revision {
                let _ = tx.rollback().await;
                return Ok(if current.status == "conflict" {
                    ReconciliationOutcome::Conflict
                } else {
                    ReconciliationOutcome::UpToDate
                });
            }
        }
        if current_ack != observed_ack {
            let _ = tx.rollback().await;
            return Ok(ReconciliationOutcome::Deferred);
        }

        let ack_rev = current_sync
            .as_ref()
            .map(|s| s.acknowledged_content_revision)
            .unwrap_or(base.content_revision);
        let baseline = current_sync
            .as_ref()
            .map(|s| s.baseline_source_hash.as_str())
            .unwrap_or(base_hash);
        upsert_sync_state_tx(
            &mut tx,
            viewer,
            &snapshot.share_id,
            &snapshot.session_id,
            ack_rev,
            baseline,
            "conflict",
        )
        .await?;

        let cached_meta: Option<(i64, String, i64)> = sqlx::query_as(
            "SELECT access_version, published_at, web_editable
             FROM shared_session_cache
             WHERE viewer_user_id = ? AND share_id = ?
             LIMIT 1",
        )
        .bind(viewer)
        .bind(&snapshot.share_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| failure("Cannot read shared note cache"))?;
        let access_version = cached_meta
            .as_ref()
            .map(|(v, _, _)| (*v).max(1) as u64)
            .unwrap_or(1);
        let published_at = cached_meta
            .as_ref()
            .map(|(_, ts, _)| ts.clone())
            .filter(|ts| !ts.trim().is_empty())
            .unwrap_or_else(|| {
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            });
        let web_editable = cached_meta
            .as_ref()
            .map(|(_, _, editable)| *editable != 0)
            .unwrap_or(true);

        let conflict_snapshot = json!({
            "shareId": snapshot.share_id,
            "schemaVersion": 1,
            "contentRevision": snapshot.content_revision,
            "title": snapshot.title,
            "body": snapshot.body,
            "attachments": snapshot.attachments,
            "webEditable": web_editable,
            "accessVersion": access_version,
            "publishedAt": published_at,
        });

        match read_share_state_tx(&mut tx, viewer, session).await? {
            Some(mut pub_state) if pub_state.share_id == snapshot.share_id => {
                let existing_conflict_rev = pub_state
                    .conflict
                    .as_ref()
                    .and_then(|c| c["contentRevision"].as_u64())
                    .unwrap_or(0);
                if existing_conflict_rev < snapshot.content_revision
                    && pub_state.revision < snapshot.content_revision
                {
                    pub_state.conflict = Some(conflict_snapshot);
                    save_share_state_tx(&mut tx, viewer, session, &mut pub_state).await?;
                }
            }
            None => {
                // Second device reconciling from synced cache without an existing journal:
                // persist a reviewable conflict journal entry atomically while keeping the
                // acknowledged revision distinct from the conflicting revision.
                let mut pub_state = Publication {
                    share_id: snapshot.share_id.clone(),
                    workspace_id: snapshot.workspace_id.clone(),
                    revision: ack_rev,
                    pending: None,
                    pending_local_baseline: None,
                    conflict: Some(conflict_snapshot),
                    attachments: snapshot.attachments.clone(),
                    source: None,
                    summary_id: matched_summary_id.map(str::to_owned),
                    pending_summary_id: None,
                    kept_web_snapshot: None,
                    journal_version: 0,
                };
                save_share_state_tx(&mut tx, viewer, session, &mut pub_state).await?;
            }
            Some(_) => {}
        }

        tx.commit()
            .await
            .map_err(|_| failure("Cannot commit share conflict"))?;
        Ok(ReconciliationOutcome::Conflict)
    }

    async fn reconcile_managed_share_snapshot_locked(
        &self,
        services: &Services,
        lease: &AuthLease,
        snapshot: &ManagedShareSnapshotInput,
        _share_guard: &ShareReconciliationGuard,
        flush: &mut EditorFlush,
    ) -> Result<ReconciliationOutcome> {
        lease.check()?;
        let viewer = account(lease)?;
        if viewer != snapshot.account_id.as_str() {
            return Ok(ReconciliationOutcome::Skipped);
        }
        let session = SessionId(snapshot.session_id.as_str().into());
        if !flush.is_current(self.host.as_ref(), &session) {
            return Ok(ReconciliationOutcome::Deferred);
        }
        lease.check()?;
        if account(lease)? != snapshot.account_id.as_str() {
            return Ok(ReconciliationOutcome::Skipped);
        }

        let local_title: Option<String> =
            sqlx::query_scalar("SELECT title FROM sessions WHERE id = ? AND deleted_at IS NULL")
                .bind(&snapshot.session_id)
                .fetch_optional(services.db.pool())
                .await
                .map_err(|_| failure("Cannot read local session for share reconciliation"))?;
        let Some(local_title) = local_title else {
            return Ok(ReconciliationOutcome::Skipped);
        };

        // Read the matching publication journal BEFORE selecting the summary target so a deleted
        // recorded summary never silently falls back to overwriting a different summary row.
        let existing_journal = self
            .share_state(services, lease, &session)
            .await?
            .filter(|pub_state| pub_state.share_id == snapshot.share_id);
        let recorded_summary_id = existing_journal
            .as_ref()
            .and_then(|pub_state| pub_state.summary_id.as_deref());

        let doc_row = match recorded_summary_id {
            Some(target_summary_id) => sqlx::query(
                "SELECT id AS doc_id, body, body_format
                 FROM session_documents
                 WHERE id = ? AND session_id = ? AND deleted_at IS NULL
                   AND kind IN ('summary', 'template_output')",
            )
            .bind(target_summary_id)
            .bind(&snapshot.session_id)
            .fetch_optional(services.db.pool())
            .await
            .map_err(|_| failure("Cannot read local summary for share reconciliation"))?,
            None => sqlx::query(
                "SELECT id AS doc_id, body, body_format
                 FROM session_documents
                 WHERE session_id = ? AND deleted_at IS NULL
                   AND kind IN ('summary', 'template_output')
                 ORDER BY sort_order, id LIMIT 1",
            )
            .bind(&snapshot.session_id)
            .fetch_optional(services.db.pool())
            .await
            .map_err(|_| failure("Cannot read local summary for share reconciliation"))?,
        };

        if doc_row.is_none() && recorded_summary_id.is_none() {
            return Ok(ReconciliationOutcome::Skipped);
        }

        let sync_state = self
            .read_sync_state(services, viewer, &snapshot.share_id)
            .await?;

        // Never regress sync state or fabricate a conflict for an out-of-order snapshot whose
        // revision is older than (or already cleanly acknowledged at) `acknowledged_content_revision`.
        if let Some(state) = &sync_state {
            if snapshot.content_revision < state.acknowledged_content_revision {
                return Ok(ReconciliationOutcome::UpToDate);
            }
            if snapshot.content_revision == state.acknowledged_content_revision {
                if state.status == "conflict" {
                    return Ok(ReconciliationOutcome::Conflict);
                }
                if snapshot.web_edit_base.is_some() {
                    self.best_effort_acknowledge_web_edits(
                        services,
                        lease,
                        &snapshot.share_id,
                        snapshot.content_revision,
                    )
                    .await;
                }
                return Ok(ReconciliationOutcome::UpToDate);
            }
        }

        let Some(doc_row) = doc_row else {
            // The journal's recorded summary row is gone/tombstoned: do not fall back to another
            // summary; retain any pending web edit for conflict review instead.
            let Some(base) = &snapshot.web_edit_base else {
                return Ok(ReconciliationOutcome::UpToDate);
            };
            let base_hash = hash_share_projection(&base.title, &base.body);
            return self
                .record_reconciliation_conflict_if_current(
                    services,
                    viewer,
                    &session,
                    snapshot,
                    sync_state.as_ref(),
                    base,
                    &base_hash,
                    None,
                )
                .await;
        };

        let doc_id: String = doc_row
            .try_get("doc_id")
            .map_err(|_| failure("Invalid local summary id"))?;
        let local_body_raw: String = doc_row
            .try_get("body")
            .map_err(|_| failure("Invalid local summary body"))?;
        let local_body_format: String = doc_row
            .try_get("body_format")
            .map_err(|_| failure("Invalid local summary format"))?;

        let local_doc: Value = match local_body_format.as_str() {
            "prosemirror_json" => serde_json::from_str(&local_body_raw)
                .map_err(|_| failure("Local summary JSON is malformed"))?,
            "markdown" => anlg_tiptap::md_to_tiptap_json(&local_body_raw)
                .map_err(|_| failure("Local summary markdown is malformed"))?,
            _ => return Ok(ReconciliationOutcome::Skipped),
        };

        let local_for_compare = self
            .project_local_body(services, &session, &local_doc, &snapshot.attachments)
            .await?;
        let local_hash = hash_share_projection(&local_title, &local_for_compare);
        let remote_hash = hash_share_projection(&snapshot.title, &snapshot.body);

        let Some(base) = &snapshot.web_edit_base else {
            if local_hash == remote_hash {
                if !flush.is_current(self.host.as_ref(), &session) {
                    return Ok(ReconciliationOutcome::Deferred);
                }
                let (outcome, _) = self
                    .accept_matching_revision(
                        services,
                        viewer,
                        &session,
                        snapshot,
                        &doc_id,
                        &remote_hash,
                    )
                    .await?;
                return Ok(outcome);
            }
            return Ok(ReconciliationOutcome::UpToDate);
        };

        if local_hash == remote_hash {
            if !flush.is_current(self.host.as_ref(), &session) {
                return Ok(ReconciliationOutcome::Deferred);
            }
            let (outcome, should_ack) = self
                .accept_matching_revision(
                    services,
                    viewer,
                    &session,
                    snapshot,
                    &doc_id,
                    &remote_hash,
                )
                .await?;
            if should_ack {
                self.best_effort_acknowledge_web_edits(
                    services,
                    lease,
                    &snapshot.share_id,
                    snapshot.content_revision,
                )
                .await;
            }
            return Ok(outcome);
        }

        let base_hash = hash_share_projection(&base.title, &base.body);
        let local_matches_base = local_hash == base_hash;
        let sync_matches_base = sync_state.as_ref().is_some_and(|state| {
            state.status == "clean"
                && state.baseline_source_hash == local_hash
                && state.acknowledged_content_revision == base.content_revision
        });

        if local_matches_base || sync_matches_base {
            let imported_doc = match super::shared_attachments::restore_body_for_local_attachments(
                services.db.pool(),
                &snapshot.session_id,
                &snapshot.body,
                &local_doc,
                &snapshot.attachments,
            )
            .await?
            {
                Ok(doc) => doc,
                Err(_) => {
                    return self
                        .record_reconciliation_conflict_if_current(
                            services,
                            viewer,
                            &session,
                            snapshot,
                            sync_state.as_ref(),
                            base,
                            &base_hash,
                            Some(&doc_id),
                        )
                        .await;
                }
            };
            let imported_body = serde_json::to_string(&imported_doc)
                .map_err(|_| failure("Cannot serialize imported shared body"))?;
            let imported_title = snapshot.title.trim().to_owned();
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

            let mut tx = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|_| failure("Cannot start reconciliation transaction"))?;

            if let Some(current) = read_sync_state_tx(&mut tx, viewer, &snapshot.share_id).await? {
                if snapshot.content_revision < current.acknowledged_content_revision {
                    let _ = tx.rollback().await;
                    return Ok(ReconciliationOutcome::UpToDate);
                }
                if snapshot.content_revision == current.acknowledged_content_revision {
                    let _ = tx.rollback().await;
                    if current.status == "conflict" {
                        return Ok(ReconciliationOutcome::Conflict);
                    }
                    self.best_effort_acknowledge_web_edits(
                        services,
                        lease,
                        &snapshot.share_id,
                        snapshot.content_revision,
                    )
                    .await;
                    return Ok(ReconciliationOutcome::UpToDate);
                }
                if sync_state.as_ref().map(|s| s.acknowledged_content_revision)
                    != Some(current.acknowledged_content_revision)
                {
                    let _ = tx.rollback().await;
                    return Ok(ReconciliationOutcome::Deferred);
                }
            }

            let existing_journal_row = read_share_state_tx(&mut tx, viewer, &session).await?;
            if existing_journal_row
                .as_ref()
                .filter(|pub_state| pub_state.share_id == snapshot.share_id)
                .and_then(|pub_state| pub_state.summary_id.as_deref())
                .is_some_and(|summary_id| summary_id != doc_id)
            {
                let _ = tx.rollback().await;
                return self
                    .record_reconciliation_conflict_if_current(
                        services,
                        viewer,
                        &session,
                        snapshot,
                        sync_state.as_ref(),
                        base,
                        &base_hash,
                        None,
                    )
                    .await;
            }

            if !flush.is_current(self.host.as_ref(), &session) {
                let _ = tx.rollback().await;
                return Ok(ReconciliationOutcome::Deferred);
            }

            let session_updated = sqlx::query(
                "UPDATE sessions
                 SET title = ?, updated_at = ?
                 WHERE id = ? AND title = ? AND deleted_at IS NULL",
            )
            .bind(&imported_title)
            .bind(&now)
            .bind(&snapshot.session_id)
            .bind(&local_title)
            .execute(&mut *tx)
            .await
            .map_err(|_| failure("Cannot import shared note title"))?;

            let doc_updated = sqlx::query(
                "UPDATE session_documents
                 SET body = ?, body_format = 'prosemirror_json', updated_at = ?
                 WHERE id = ? AND session_id = ? AND kind IN ('summary', 'template_output')
                   AND body = ? AND body_format = ? AND deleted_at IS NULL",
            )
            .bind(&imported_body)
            .bind(&now)
            .bind(&doc_id)
            .bind(&snapshot.session_id)
            .bind(&local_body_raw)
            .bind(&local_body_format)
            .execute(&mut *tx)
            .await
            .map_err(|_| failure("Cannot import shared note summary"))?;

            if session_updated.rows_affected() == 0 || doc_updated.rows_affected() == 0 {
                let _ = tx.rollback().await;
                return self
                    .record_reconciliation_conflict_if_current(
                        services,
                        viewer,
                        &session,
                        snapshot,
                        sync_state.as_ref(),
                        base,
                        &base_hash,
                        Some(&doc_id),
                    )
                    .await;
            }

            upsert_sync_state_tx(
                &mut tx,
                viewer,
                &snapshot.share_id,
                &snapshot.session_id,
                snapshot.content_revision,
                &remote_hash,
                "clean",
            )
            .await?;

            match existing_journal_row {
                Some(mut pub_state) if pub_state.share_id == snapshot.share_id => {
                    pub_state.revision = snapshot.content_revision;
                    pub_state.conflict = None;
                    pub_state.kept_web_snapshot = None;
                    pub_state.attachments = snapshot.attachments.clone();
                    pub_state.source = None;
                    pub_state.summary_id = Some(doc_id.clone());
                    save_share_state_tx(&mut tx, viewer, &session, &mut pub_state).await?;
                }
                None => {
                    let mut pub_state = Publication {
                        share_id: snapshot.share_id.clone(),
                        workspace_id: snapshot.workspace_id.clone(),
                        revision: snapshot.content_revision,
                        pending: None,
                        pending_local_baseline: None,
                        conflict: None,
                        attachments: snapshot.attachments.clone(),
                        source: None,
                        summary_id: Some(doc_id.clone()),
                        pending_summary_id: None,
                        kept_web_snapshot: None,
                        journal_version: 0,
                    };
                    save_share_state_tx(&mut tx, viewer, &session, &mut pub_state).await?;
                }
                Some(_) => {}
            }

            tx.commit()
                .await
                .map_err(|_| failure("Cannot commit share reconciliation"))?;

            self.best_effort_acknowledge_web_edits(
                services,
                lease,
                &snapshot.share_id,
                snapshot.content_revision,
            )
            .await;

            return Ok(ReconciliationOutcome::Imported);
        }

        self.record_reconciliation_conflict_if_current(
            services,
            viewer,
            &session,
            snapshot,
            sync_state.as_ref(),
            base,
            &base_hash,
            Some(&doc_id),
        )
        .await
    }

    async fn best_effort_acknowledge_web_edits(
        &self,
        services: &Services,
        lease: &AuthLease,
        share_id: &str,
        content_revision: u64,
    ) {
        if let Ok(viewer) = account(lease)
            && self
                .rpc(
                    lease,
                    "acknowledge_session_share_web_edits",
                    json!({
                        "p_share_id": share_id,
                        "p_expected_content_revision": content_revision,
                    }),
                )
                .await
                .is_ok()
            && let Ok(mut tx) = services.db.pool().begin_with("BEGIN IMMEDIATE").await
        {
            let updated = sqlx::query(
                "UPDATE shared_session_cache
                 SET web_edit_base_content_revision = NULL,
                     web_edit_base_title = NULL,
                     web_edit_base_body_json = NULL
                 WHERE viewer_user_id = ? AND share_id = ? AND content_revision <= ?",
            )
            .bind(viewer)
            .bind(share_id)
            .bind(content_revision as i64)
            .execute(&mut *tx)
            .await;
            if updated.is_ok()
                && super::shared_view::clear_provisional_web_edit_base_up_to_tx(
                    &mut tx,
                    viewer,
                    share_id,
                    content_revision as i64,
                )
                .await
                .is_ok()
            {
                let _ = tx.commit().await;
            }
        }
    }

    async fn auto_publish_precheck(
        &self,
        services: &Services,
        viewer: &str,
        session: &SessionId,
    ) -> Result<AutoPublishPrecheck> {
        let journal = self
            .share_state_for_account(services, viewer, session)
            .await?;
        let cached = self
            .read_cached_managed_share(
                services,
                viewer,
                journal.as_ref().map(|existing| existing.share_id.as_str()),
                session,
            )
            .await?;
        let Some(share_id) = journal
            .as_ref()
            .map(|existing| existing.share_id.clone())
            .or_else(|| cached.as_ref().map(|row| row.share_id.clone()))
        else {
            return Ok(AutoPublishPrecheck::Skipped);
        };
        if journal
            .as_ref()
            .is_some_and(|existing| existing.conflict.is_some())
        {
            return Ok(AutoPublishPrecheck::Conflict);
        }
        let sync_state = self.read_sync_state(services, viewer, &share_id).await?;
        if sync_state
            .as_ref()
            .is_some_and(|state| state.status == "conflict")
        {
            return Ok(AutoPublishPrecheck::Conflict);
        }
        Ok(AutoPublishPrecheck::Ready)
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_managed_share_if_changed<'a>(
        &'a self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        session: &SessionId,
        flush: &mut EditorFlush,
        mutation_session: &mut MutationSession<'a>,
    ) -> Result<InternalAutoPublishOutcome> {
        let viewer = account(lease)?;
        let initial_journal = self.share_state(services, lease, session).await?;
        let initial_cached = self
            .read_cached_managed_share(
                services,
                viewer,
                initial_journal
                    .as_ref()
                    .map(|existing| existing.share_id.as_str()),
                session,
            )
            .await?;

        let Some(share_id) = initial_journal
            .as_ref()
            .map(|existing| existing.share_id.clone())
            .or_else(|| initial_cached.as_ref().map(|row| row.share_id.clone()))
        else {
            return Ok(InternalAutoPublishOutcome::Completed(
                AutoPublishOutcome::Skipped,
            ));
        };

        // Serialize owner auto-publish + reconciliation against concurrent shared-note cache
        // sync and foreground owner reconciliation for the same `(viewer, share_id)`.
        let mut share_guard = Some(self.share_reconciliation.lock(viewer, &share_id).await);
        let mut journal = self.share_state(services, lease, session).await?;
        let mut cached = self
            .read_cached_managed_share(
                services,
                viewer,
                journal.as_ref().map(|existing| existing.share_id.as_str()),
                session,
            )
            .await?;

        if journal
            .as_ref()
            .is_some_and(|existing| existing.conflict.is_some())
        {
            return Ok(InternalAutoPublishOutcome::Completed(
                AutoPublishOutcome::Conflict,
            ));
        }

        let mut sync_state = self.read_sync_state(services, viewer, &share_id).await?;
        if sync_state
            .as_ref()
            .is_some_and(|state| state.status == "conflict")
        {
            return Ok(InternalAutoPublishOutcome::Completed(
                AutoPublishOutcome::Conflict,
            ));
        }

        // If a pending web edit is waiting in the cache (for example because an earlier
        // reconciliation was deferred during IME composition or its acknowledgement RPC failed),
        // retry reconciliation BEFORE blocking or publishing.
        if let Some(row) = &cached
            && row.has_web_edit_base
        {
            let (Some(body), Some(web_edit_base)) = (row.body.clone(), row.web_edit_base.clone())
            else {
                return Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Conflict,
                ));
            };
            let input = ManagedShareSnapshotInput {
                account_id: viewer.to_owned(),
                share_id: row.share_id.clone(),
                session_id: session.0.to_string(),
                workspace_id: row.workspace_id.clone(),
                content_revision: row.content_revision.max(1),
                title: row.title.clone(),
                body,
                attachments: row.attachments.clone(),
                web_edit_base: Some(web_edit_base),
            };
            match self
                .reconcile_managed_share_snapshot_locked(
                    services,
                    lease,
                    &input,
                    share_guard.as_ref().expect("share_guard held"),
                    flush,
                )
                .await?
            {
                ReconciliationOutcome::Imported => {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Unchanged,
                    ));
                }
                ReconciliationOutcome::UpToDate => {
                    journal = self.share_state(services, lease, session).await?;
                    cached = self
                        .read_cached_managed_share(
                            services,
                            viewer,
                            journal.as_ref().map(|existing| existing.share_id.as_str()),
                            session,
                        )
                        .await?;
                    sync_state = self.read_sync_state(services, viewer, &share_id).await?;
                    if journal
                        .as_ref()
                        .is_some_and(|existing| existing.conflict.is_some())
                        || sync_state
                            .as_ref()
                            .is_some_and(|state| state.status == "conflict")
                    {
                        return Ok(InternalAutoPublishOutcome::Completed(
                            AutoPublishOutcome::Conflict,
                        ));
                    }
                    if cached.as_ref().is_some_and(|row| row.has_web_edit_base) {
                        // Acknowledgement retry did not clear the pending web-edit base; stay
                        // blocked instead of publishing over an unacknowledged web revision.
                        return Ok(InternalAutoPublishOutcome::Completed(
                            AutoPublishOutcome::Skipped,
                        ));
                    }
                }
                ReconciliationOutcome::Conflict => {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Conflict,
                    ));
                }
                ReconciliationOutcome::Deferred | ReconciliationOutcome::Skipped => {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Skipped,
                    ));
                }
            }
        }

        // Guard against overwriting unacknowledged remote/web revisions (including on a second
        // device that has no local publication journal). Matches shipping's OwnedSharedNotePublisher.
        if let Some(row) = &cached {
            if let Some(state) = &sync_state {
                if state.acknowledged_content_revision != row.content_revision {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Skipped,
                    ));
                }
            } else if let Some(existing) = &journal {
                if row.content_revision > existing.revision {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Skipped,
                    ));
                }
            } else if row.web_editable {
                return Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Skipped,
                ));
            }
        }

        let has_journal = journal.is_some();
        let publication = match journal {
            Some(existing) => existing,
            None => {
                let Some(row) = cached.as_ref() else {
                    return Ok(InternalAutoPublishOutcome::Completed(
                        AutoPublishOutcome::Skipped,
                    ));
                };
                Publication {
                    share_id: row.share_id.clone(),
                    workspace_id: row.workspace_id.clone(),
                    revision: row.content_revision,
                    pending: None,
                    pending_local_baseline: None,
                    conflict: None,
                    attachments: row.attachments.clone(),
                    source: None,
                    summary_id: None,
                    pending_summary_id: None,
                    kept_web_snapshot: None,
                    journal_version: 0,
                }
            }
        };

        let source = self
            .share_source_for_summary(
                services,
                lease,
                scope,
                publication.summary_id.as_deref(),
                flush,
            )
            .await?;
        let projected_body = self
            .project_local_body(services, session, &source.body, &publication.attachments)
            .await?;
        let local_hash = hash_share_projection(&source.title, &projected_body);

        if !has_journal
            && sync_state.is_none()
            && let Some(row) = &cached
        {
            let cached_hash = row
                .body
                .as_ref()
                .map(|body| hash_share_projection(&row.title, body));
            if cached_hash.as_deref() != Some(local_hash.as_str()) {
                return Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Skipped,
                ));
            }
        }

        if publication.pending.is_none()
            && sync_state.as_ref().is_some_and(|state| {
                state.status == "clean" && state.baseline_source_hash == local_hash
            })
        {
            return Ok(InternalAutoPublishOutcome::Completed(
                AutoPublishOutcome::Unchanged,
            ));
        }

        let previous_rev = publication.revision;
        match self
            .publish_tracking_send_locked(
                services,
                lease,
                scope,
                publication,
                Some((source, projected_body)),
                &mut share_guard,
                flush,
                mutation_session,
            )
            .await
        {
            Ok(PublishTrackOutcome::Published) => {
                // `send_pending` already committed cache, journal, and sync_state atomically.
                Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Published,
                ))
            }
            Ok(PublishTrackOutcome::PublishedNeedsFollowUp) => {
                Ok(InternalAutoPublishOutcome::PublishedNeedsFollowUp)
            }
            Ok(PublishTrackOutcome::Unchanged { matched_hash }) => {
                if sync_state.is_none() {
                    let updated_rev = self
                        .share_state(services, lease, session)
                        .await?
                        .map(|p| p.revision)
                        .unwrap_or(previous_rev)
                        .max(1);
                    self.upsert_sync_state(
                        services,
                        viewer,
                        &share_id,
                        session.0.as_ref(),
                        updated_rev,
                        &matched_hash,
                        "clean",
                    )
                    .await?;
                }
                Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Unchanged,
                ))
            }
            Err(ServiceError::Conflict) => {
                let ack_rev = sync_state
                    .as_ref()
                    .map(|s| s.acknowledged_content_revision)
                    .unwrap_or(previous_rev.max(1))
                    .max(1);
                let baseline = sync_state
                    .as_ref()
                    .map(|s| s.baseline_source_hash.as_str())
                    .unwrap_or(&local_hash);
                self.upsert_sync_state(
                    services,
                    viewer,
                    &share_id,
                    session.0.as_ref(),
                    ack_rev,
                    baseline,
                    "conflict",
                )
                .await?;
                Ok(InternalAutoPublishOutcome::Completed(
                    AutoPublishOutcome::Conflict,
                ))
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
#[path = "sharing_edits_tests.rs"]
mod sharing_edits_tests;
