use std::{sync::Arc, time::Duration};

use anlg_db_app::IgnoredCalendarItemKind;
use desktop_runtime::{Reply, Result, RuntimeHandle, Services, SessionId};
use gpui::{App, Context, Entity, Task};
use serde_json::json;

use super::{
    mutations::failure,
    navigation::Route,
    open_note::NoteView,
    shell::{WorkspaceAction, WorkspaceView},
};
use crate::{
    application::toasts,
    contracts::{MeetingIntent, WorkspaceEvent},
    editor::{holds::NoteHolds, persistence::Flush},
    meeting::{
        capture::Phase,
        live::LiveState,
        resend,
        upload::{Uploads, retry_toast_id},
    },
    note_window::NoteWindow,
    product::sharing::SharingCloud,
};

pub const UNDO_TIMEOUT: Duration = Duration::from_secs(5);

const CHILD_TABLES: &[&str] = &[
    "session_documents",
    "transcripts",
    "session_participants",
    "session_tags",
    "action_items",
    "session_attachments",
];

pub fn soft_delete(
    runtime: &RuntimeHandle,
    id: SessionId,
    tombstone: Arc<str>,
) -> Result<Reply<Option<Arc<str>>>> {
    runtime.submit(move |services| async move {
        let pool = services.db.pool();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(failure)?;
        let Some(row) = anlg_db_app::load_session_delete_row(&mut tx, &id.0)
            .await
            .map_err(failure)?
        else {
            tx.rollback().await.map_err(failure)?;
            return Ok(None);
        };
        let tracking: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN json_valid(event_json) THEN json_extract(event_json, '$.tracking_id') END FROM sessions WHERE id = ?",
        )
        .bind(id.0.as_ref())
        .fetch_one(&mut *tx)
        .await
        .map_err(failure)?;
        let deleted = tombstone_rows(&mut tx, &id.0, &tombstone, false).await?;
        tx.commit().await.map_err(failure)?;
        if deleted != 1 {
            return Ok(None);
        }
        if let Some(tracking) = tracking.filter(|tracking| !tracking.is_empty()) {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            anlg_db_app::update_ignored_calendar_item(
                pool,
                IgnoredCalendarItemKind::Events,
                &tracking,
                true,
                &now,
            )
            .await
            .map_err(failure)?;
        }
        Ok(Some(row.title.into()))
    })
}

pub fn restore(runtime: &RuntimeHandle, id: SessionId, tombstone: Arc<str>) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let mut tx = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(failure)?;
        let restored = tombstone_rows(&mut tx, &id.0, &tombstone, true).await?;
        let alive = anlg_db_app::session_is_alive(&mut tx, &id.0)
            .await
            .map_err(failure)?;
        tx.commit().await.map_err(failure)?;
        if restored == 1 || alive {
            Ok(())
        } else {
            Err(failure("The note was never deleted"))
        }
    })
}

async fn tombstone_rows(
    tx: &mut sqlx::SqliteConnection,
    id: &str,
    tombstone: &str,
    restore: bool,
) -> Result<u64> {
    for table in CHILD_TABLES {
        anlg_db_app::update_session_child_tombstone(tx, table, id, tombstone, restore)
            .await
            .map_err(failure)?;
    }
    anlg_db_app::update_entity_mentions_tombstone(tx, id, tombstone, restore)
        .await
        .map_err(failure)?;
    anlg_db_app::update_sessions_tombstone(tx, id, tombstone, restore)
        .await
        .map_err(failure)
}

fn holds_recording(runtime: &RuntimeHandle, ids: Arc<[SessionId]>) -> Result<Reply<bool>> {
    runtime.submit(move |services| async move {
        let fs = super::folders::filesystem(&services.vault);
        for id in ids.iter() {
            let stored: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM transcripts WHERE session_id = ?1 AND deleted_at IS NULL
                    AND CASE WHEN json_valid(words_json) THEN json_array_length(words_json) ELSE 0 END > 0)
                 OR EXISTS (SELECT 1 FROM session_attachments WHERE session_id = ?1
                    AND source_type = 'session_audio' AND deleted_at IS NULL)",
            )
            .bind(id.0.as_ref())
            .fetch_one(services.db.pool())
            .await
            .map_err(failure)?;
            if stored {
                return Ok(true);
            }
            let dir = fs.resolve_session_dir(&id.0).map_err(failure)?;
            if anlg_fs_sync_core::audio::path(&dir).is_some() || dir.join("audio-recovery").exists()
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

fn finalize(
    runtime: &RuntimeHandle,
    id: SessionId,
    clear_recovery_marker: bool,
) -> Result<Reply<bool>> {
    runtime.submit(move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT id FROM sessions WHERE id = ? AND deleted_at IS NOT NULL".into(),
                vec![json!(id.0)],
            )
            .await
            .map_err(failure)?;
        if rows.is_empty() {
            return Ok(false);
        }
        if let Err(error) = remove_files(&services, &id, clear_recovery_marker).await {
            tracing::warn!(%error, "deleted note folder was not removed");
        }
        Ok(true)
    })
}

async fn remove_files(
    services: &Services,
    id: &SessionId,
    clear_recovery_marker: bool,
) -> Result<()> {
    services
        .executor
        .execute(
            "DELETE FROM session_meeting_kinds WHERE session_id = ? AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = session_meeting_kinds.session_id AND deleted_at IS NULL)".into(),
            vec![json!(id.0)],
        )
        .await
        .map_err(failure)?;
    services
        .executor
        .execute(
            "DELETE FROM app_settings WHERE id = ? AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = ? AND deleted_at IS NULL)".into(),
            vec![json!(resend::setting(&id.0)), json!(id.0)],
        )
        .await
        .map_err(failure)?;
    let fs = super::folders::filesystem(&services.vault);
    let session_id = id.0.clone();
    tokio::task::spawn_blocking(move || {
        let path = fs.resolve_session_dir(&session_id).map_err(failure)?;
        anlg_fs_sync_core::session::delete_session_dir(&path).map_err(failure)
    })
    .await
    .map_err(failure)??;
    if clear_recovery_marker {
        services
                .executor
                .execute(
                    "DELETE FROM app_settings WHERE id = ? AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = ? AND deleted_at IS NULL)".into(),
                    vec![
                        json!(format!("capture_lifecycle_pending:{}", id.0)),
                        json!(id.0),
                    ],
                )
                .await
                .map_err(failure)?;
    }
    Ok(())
}

pub(super) struct Pending {
    key: Arc<str>,
    ids: Vec<SessionId>,
    phase: DeletionPhase,
}

enum DeletionPhase {
    SavingDrafts {
        confirmed: bool,
    },
    UndoWindow {
        tombstone: Arc<str>,
        recovery_holds: Vec<(SessionId, anlg_db_app::PendingDeletionHold)>,
        _timeout: Task<()>,
    },
}

pub(super) enum Abandoned {
    Deleted,
    Transcribed,
    Restored,
}

enum Event {
    Saved,
    Dropped(Vec<SessionId>),
    Undo,
    Confirm,
}

impl Pending {
    fn toast_id(key: &str) -> String {
        format!("undo-delete:{key}")
    }

    fn label(&self, cx: &App) -> (String, &'static str) {
        let count = self.ids.len();
        let msgid = if count == 1 {
            "Deleted 1 note"
        } else {
            "Deleted {0} notes"
        };
        crate::i18n::tf_resolved(msgid, &[("0", count.to_string().as_str())], cx)
    }
}

impl WorkspaceView {
    pub(super) fn delete_notes(&mut self, ids: &[SessionId], batch: bool, cx: &mut Context<Self>) {
        let ids = self.not_deleting(ids);
        if ids.is_empty() {
            return;
        }
        let key: Arc<str> = if batch {
            uuid::Uuid::new_v4().to_string().into()
        } else {
            ids[0].0.clone()
        };
        let flushes = self.flush_drafts(&ids, cx);
        let pending = Pending {
            key: key.clone(),
            ids: ids.clone(),
            phase: DeletionPhase::SavingDrafts { confirmed: false },
        };
        if flushes.is_empty() {
            self.tombstone(pending, cx);
            return;
        }
        let hold = NoteHolds::hold(ids.clone(), cx);
        self.deletions.push(pending);
        cx.spawn(async move |this, cx| {
            let mut saved = true;
            for flush in flushes {
                saved &= matches!(flush.await, Ok(Ok(())));
            }
            if saved
                && let Ok(renames) =
                    this.update(cx, |this, cx| this.flush_summary_renames(&ids, cx))
            {
                for flush in renames {
                    saved &= matches!(flush.await, Ok(Ok(())));
                }
            }
            let _ = this.update(cx, |this, cx| {
                let pending = this.advance(&key, Event::Saved, cx);
                if let Some(pending) = pending.filter(|_| saved) {
                    this.tombstone(pending, cx);
                } else {
                    toasts::localized_error(
                        crate::i18n::t_resolved(
                            "Could not save this note's latest edits, so it was not deleted.",
                            cx,
                        ),
                        cx,
                    );
                }
            });
            cx.update(|cx| hold.release(cx));
        })
        .detach();
    }

    fn not_deleting(&self, ids: &[SessionId]) -> Vec<SessionId> {
        ids.iter()
            .filter(|id| {
                !self
                    .deletions
                    .iter()
                    .any(|pending| pending.ids.contains(id))
            })
            .cloned()
            .collect()
    }

    fn flush_drafts(&mut self, ids: &[SessionId], cx: &mut Context<Self>) -> Vec<Flush> {
        let notes = self.notes(cx);
        let dirty_memos: Vec<_> = notes
            .iter()
            .filter_map(|note| note.read(cx).dirty_memo(cx))
            .collect();
        let mut flushes = ids
            .iter()
            .filter_map(|id| self.saving.get(id))
            .map(|(editor, _)| editor.update(cx, |editor, _| editor.flush()))
            .collect::<Vec<_>>();
        for note in notes {
            flushes.extend(note.update(cx, |note, cx| note.flush_drafts(ids, &dirty_memos, cx)));
        }
        flushes
    }

    pub(crate) fn save_titles(&mut self, cx: &mut Context<Self>) -> Vec<Flush> {
        self.notes(cx)
            .into_iter()
            .filter_map(|note| note.update(cx, |note, cx| note.save_heading_title(cx)))
            .collect()
    }

    fn flush_summary_renames(&mut self, ids: &[SessionId], cx: &mut Context<Self>) -> Vec<Flush> {
        let mut flushes = Vec::new();
        for note in self.notes(cx) {
            flushes.extend(note.update(cx, |note, cx| note.flush_summary_renames(ids, cx)));
        }
        flushes
    }

    fn notes(&self, cx: &App) -> Vec<Entity<NoteView>> {
        let windows = cx.windows().into_iter().filter_map(|window| {
            window
                .downcast::<NoteWindow>()
                .and_then(|window| window.read(cx).ok().map(|view| view.note()))
        });
        std::iter::once(self.note.clone()).chain(windows).collect()
    }

    fn tombstone(&mut self, pending: Pending, cx: &mut Context<Self>) {
        let Pending { key, ids, phase } = pending;
        self.cancel_start(&ids, cx);
        if self.abandon_processing(&ids, cx) {
            let sessions = ids.to_vec();
            cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Stop { sessions }));
        }
        let open = ids
            .iter()
            .filter(|id| {
                self.navigation
                    .tabs
                    .iter()
                    .any(|tab| tab.route == Route::Session((*id).clone()))
            })
            .cloned()
            .collect::<Vec<_>>();
        let tombstone: Arc<str> = chrono::Utc::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
        let recovery_holds = ids
            .iter()
            .map(|id| (id.clone(), anlg_db_app::PendingDeletionHold::acquire(&id.0)))
            .collect();
        let replies = ids
            .iter()
            .map(|id| soft_delete(&self.runtime, id.clone(), tombstone.clone()))
            .collect::<Vec<_>>();
        let admitted = replies.iter().any(Result::is_ok);
        self.forget_sessions(&ids.clone().into(), cx);
        if self.pin_persistence {
            cx.emit(WorkspaceAction::PinnedChanged(
                self.navigation
                    .tabs
                    .iter()
                    .filter(|tab| tab.pinned && tab.route.persistent_pin())
                    .map(|tab| tab.route.clone())
                    .collect(),
            ));
        }
        let left_on = self.current_route();
        self.add_deletion(key.clone(), ids.clone(), tombstone, recovery_holds, cx);
        if admitted && matches!(phase, DeletionPhase::SavingDrafts { confirmed: true }) {
            self.confirm_deletion(&key, cx);
        }
        cx.spawn(async move |this, cx| {
            let mut failed = Vec::new();
            let mut skipped = Vec::new();
            for (id, reply) in ids.into_iter().zip(replies) {
                match async { reply?.receive().await }.await {
                    Ok(Some(_)) => {
                        crate::telemetry::track(
                            "session_deleted",
                            &[("includes_recording", json!(true))],
                        );
                    }
                    Ok(None) => skipped.push(id),
                    Err(_) => failed.push(id),
                }
            }
            if failed.is_empty() && skipped.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let dropped = failed.iter().chain(&skipped).cloned().collect();
                this.advance(&key, Event::Dropped(dropped), cx);
                for id in &skipped {
                    this.forget_processing(id, cx);
                }
                if !failed.is_empty() {
                    for id in &failed {
                        this.resume_processing(id.clone(), cx);
                    }
                    toasts::localized_error(
                        crate::i18n::t_resolved(
                            "Could not delete this note. Please try again.",
                            cx,
                        ),
                        cx,
                    );
                    if this.pending.is_none()
                        && this.pending_create.is_none()
                        && this.current_route() == left_on
                        && let Some(id) = failed.iter().find(|id| open.contains(id))
                    {
                        this.open_session(id.clone(), cx);
                    }
                    this.reload(cx);
                }
            });
        })
        .detach();
    }

    fn abandon_processing(&mut self, ids: &[SessionId], cx: &mut Context<Self>) -> bool {
        Uploads::global(cx).update(cx, |uploads, cx| uploads.abandon(ids, cx));
        for id in ids {
            crate::application::lock::stop_recovery(id, cx);
        }
        let mut capturing = false;
        if let Some(services) = cx.try_global::<crate::meeting::MeetingServices>() {
            for id in services.capture.abandon_sessions(ids) {
                self.abandoned.insert(id, Abandoned::Deleted);
            }
            let update = services.capture.take_update(u64::MAX);
            capturing = matches!(update.phase, Phase::Loading | Phase::Listening)
                && update.session.is_some_and(|session| ids.contains(&session));
        }
        for id in ids {
            if let Some(abandoned) = self.abandoned.get_mut(id) {
                *abandoned = Abandoned::Deleted;
            }
            resend::retry_interrupted(id);
            resend::hold(&self.runtime, id);
            toasts::dismiss(&retry_toast_id(id), cx);
        }
        if let Some(live) = LiveState::global(cx) {
            live.update(cx, |live, cx| live.catch_up(cx));
        }
        capturing
    }

    fn resume_processing(&mut self, id: SessionId, cx: &mut Context<Self>) {
        match self.abandoned.remove(&id) {
            Some(Abandoned::Transcribed) => {
                cx.emit(WorkspaceEvent::MeetingCompleted(id.clone()));
            }
            Some(_) => {
                self.abandoned.insert(id.clone(), Abandoned::Restored);
            }
            None => {}
        }
        let runtime = self.runtime.clone();
        resend::retry_interrupted(&id);
        resend::hold(&runtime, &id);
        let saving = cx
            .try_global::<crate::meeting::MeetingServices>()
            .is_some_and(|services| services.capture.is_active(&id));
        Uploads::global(cx).update(cx, |uploads, cx| {
            uploads.resume(&runtime, &id, cx);
            if !saving {
                uploads.offer_retry(&runtime, id.clone(), cx);
            }
        });
        crate::application::lock::resume_deferred_recovery(id, cx);
    }

    pub fn abandoned_unfinished(&mut self, id: &SessionId, cx: &mut Context<Self>) {
        if matches!(self.abandoned.get(id), Some(Abandoned::Restored)) {
            let runtime = self.runtime.clone();
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.offer_retry(&runtime, id.clone(), cx)
            });
        }
    }

    fn forget_processing(&mut self, id: &SessionId, cx: &mut Context<Self>) {
        self.abandoned.remove(id);
        resend::forget(id);
        Uploads::global(cx).update(cx, |uploads, cx| uploads.forget(id, cx));
    }

    pub fn finish_abandoned(&mut self, id: &SessionId, cx: &mut Context<Self>) {
        match self.abandoned.get_mut(id) {
            Some(Abandoned::Restored) => {
                self.abandoned.remove(id);
                cx.emit(WorkspaceEvent::MeetingCompleted(id.clone()));
            }
            Some(abandoned) => *abandoned = Abandoned::Transcribed,
            None => {}
        }
    }

    pub(super) fn forget_sessions(&mut self, ids: &Arc<[SessionId]>, cx: &mut Context<Self>) {
        let previous = self.current_route();
        self.navigation.remove_sessions(ids);
        self.note
            .update(cx, |note, cx| note.remove_sessions(ids, cx));
        for id in ids.iter() {
            self.dirty.remove(id);
            self.saving.remove(id);
        }
        cx.emit(WorkspaceEvent::SessionsDeleted(ids.clone()));
        if self.current_route() != previous
            && let Route::Session(id) = self.current_route()
        {
            self.note.update(cx, |note, cx| note.open(id, cx));
        }
        self.sync_route(cx);
        cx.notify();
    }

    fn add_deletion(
        &mut self,
        key: Arc<str>,
        ids: Vec<SessionId>,
        tombstone: Arc<str>,
        recovery_holds: Vec<(SessionId, anlg_db_app::PendingDeletionHold)>,
        cx: &mut Context<Self>,
    ) {
        let toast_id = Pending::toast_id(&key);
        let timeout = {
            let key = key.clone();
            let toast_id = toast_id.clone();
            cx.spawn(async move |this, cx| {
                let mut wait = UNDO_TIMEOUT;
                while !wait.is_zero() {
                    cx.background_executor().timer(wait).await;
                    wait = cx
                        .update(|cx| toasts::time_left(&toast_id, cx))
                        .filter(|left| !left.is_zero())
                        .map_or(Duration::ZERO, |left| left.max(Duration::from_millis(100)));
                }
                let _ = this.update(cx, |this, cx| this.confirm_deletion(&key, cx));
            })
        };
        let pending = Pending {
            key: key.clone(),
            ids,
            phase: DeletionPhase::UndoWindow {
                tombstone,
                recovery_holds,
                _timeout: timeout,
            },
        };
        let view = cx.entity().downgrade();
        let (label, locale) = pending.label(cx);
        toasts::show(
            toasts::Toast::info(label)
                .locale(locale)
                .id(toast_id)
                .duration(UNDO_TIMEOUT)
                .dismissible(false)
                .localized_action(crate::i18n::t_resolved("Undo", cx), move |_, cx| {
                    let _ = view.update(cx, |this, cx| this.undo_deletion(&key, cx));
                }),
            cx,
        );
        self.deletions.push(pending);
        if let Some(page) = self.page.as_deref().cloned() {
            self.show_page(page, cx);
        }
    }

    pub(crate) fn undo_offered(&self, id: &SessionId) -> bool {
        self.deletions.iter().any(|pending| {
            matches!(pending.phase, DeletionPhase::UndoWindow { .. }) && pending.ids.contains(id)
        })
    }

    fn advance(&mut self, key: &str, event: Event, cx: &mut Context<Self>) -> Option<Pending> {
        let index = self
            .deletions
            .iter()
            .position(|pending| pending.key.as_ref() == key)?;
        let pending = &mut self.deletions[index];
        match (&mut pending.phase, event) {
            (DeletionPhase::UndoWindow { recovery_holds, .. }, Event::Dropped(ids)) => {
                pending.ids.retain(|id| !ids.contains(id));
                recovery_holds.retain(|(id, _)| !ids.contains(id));
                if !pending.ids.is_empty() {
                    toasts::relabel(&Pending::toast_id(key), pending.label(cx), cx);
                    return None;
                }
            }
            (DeletionPhase::SavingDrafts { confirmed }, Event::Confirm) => {
                *confirmed = true;
                return None;
            }
            (DeletionPhase::SavingDrafts { .. }, Event::Saved)
            | (DeletionPhase::UndoWindow { .. }, Event::Undo | Event::Confirm) => {}
            (DeletionPhase::SavingDrafts { .. }, Event::Dropped(_) | Event::Undo)
            | (DeletionPhase::UndoWindow { .. }, Event::Saved) => return None,
        }
        let pending = self.deletions.remove(index);
        toasts::dismiss(&Pending::toast_id(&pending.key), cx);
        Some(pending)
    }

    fn undo_deletion(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(Pending {
            key,
            ids,
            phase:
                DeletionPhase::UndoWindow {
                    tombstone,
                    mut recovery_holds,
                    ..
                },
        }) = self.advance(key, Event::Undo, cx)
        else {
            return;
        };
        let restores = ids
            .iter()
            .map(|id| restore(&self.runtime, id.clone(), tombstone.clone()))
            .collect::<Vec<_>>();
        cx.spawn(async move |this, cx| {
            let mut remaining = ids.clone();
            let mut restored = Vec::new();
            for reply in restores {
                if async { reply?.receive().await }.await.is_err() {
                    break;
                }
                restored.push(remaining.remove(0));
            }
            let _ = this.update(cx, |this, cx| {
                if !restored.is_empty() {
                    this.open_session(ids[0].clone(), cx);
                }
                if !remaining.is_empty() {
                    recovery_holds.retain(|(id, _)| remaining.contains(id));
                    toasts::localized_error(
                        crate::i18n::t_resolved("Could not restore deleted note", cx),
                        cx,
                    );
                    this.add_deletion(key, remaining, tombstone, recovery_holds, cx);
                } else {
                    drop(recovery_holds);
                }
                for id in restored {
                    this.resume_processing(id, cx);
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    fn confirm_deletion(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(pending) = self.advance(key, Event::Confirm, cx) else {
            return;
        };
        let ids = pending.ids;
        for id in &ids {
            toasts::dismiss(&crate::application::recovery_toast_id(id), cx);
            crate::application::lock::cancel_deferred_recovery(id, cx);
        }
        let finalized = ids
            .iter()
            .map(|id| {
                let capture_active = cx
                    .try_global::<crate::meeting::MeetingServices>()
                    .is_some_and(|services| services.capture.is_active(id));
                (
                    id.clone(),
                    finalize(&self.runtime, id.clone(), !capture_active),
                )
            })
            .collect::<Vec<_>>();
        let revoked = cx
            .try_global::<SharingCloud>()
            .map(|cloud| cloud.0.revoke_deleted_shares(ids));
        cx.spawn(async move |this, cx| {
            for (id, reply) in finalized {
                match async { reply?.receive().await }.await {
                    Ok(true) => {
                        let _ = this.update(cx, |this, cx| this.forget_processing(&id, cx));
                    }
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, "deleted note was not finalized"),
                }
            }
            if let Some(revoked) = revoked
                && let Err(error) = async { revoked?.receive().await }.await
            {
                tracing::warn!(%error, "deleted note's shared link was not removed");
                cx.update(|cx| {
                    toasts::sticky_warning(
                        "shared-link-removal-failed",
                        "Note deleted, but its shared link could not be removed.",
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    pub fn confirm_pending_deletions(&mut self, cx: &mut Context<Self>) {
        let keys = self
            .deletions
            .iter()
            .map(|pending| pending.key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            self.confirm_deletion(&key, cx);
        }
    }

    pub(super) fn request_delete(&mut self, ids: Arc<[SessionId]>, cx: &mut Context<Self>) {
        let reply = holds_recording(&self.runtime, ids.clone());
        cx.spawn(async move |this, cx| {
            let recorded = crate::log_err!(async { reply?.receive().await }.await).unwrap_or(true);
            let _ = this.update(cx, |this, cx| {
                if recorded {
                    this.confirm_delete = Some(ids);
                    this.confirm_delete_recording = true;
                    cx.notify();
                } else {
                    this.delete_notes(&ids, false, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn request_delete_selected(
        &mut self,
        ids: Arc<[SessionId]>,
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        let reply = holds_recording(&self.runtime, ids.clone());
        self.confirm_delete = Some(ids.clone());
        self.confirm_delete_recording = false;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let recorded = crate::log_err!(async { reply?.receive().await }.await).unwrap_or(true);
            let _ = this.update(cx, |this, cx| {
                if recorded && this.confirm_delete.as_ref() == Some(&ids) {
                    this.confirm_delete_recording = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn close_delete_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.confirm_delete.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn confirm_delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(ids) = self.confirm_delete.take() else {
            return;
        };
        self.delete_notes(&ids, ids.len() > 1, cx);
        self.library
            .update(cx, |library, cx| library.clear_selection(cx));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use desktop_runtime::{CancellationToken, OpenSession, Profile};
    use futures::executor::block_on;
    use gpui::{AppContext as _, ParentElement as _, Styled as _, VisualTestContext};
    use serde_json::json;

    use super::*;
    use crate::{
        contracts::{EditorInit, LaneContext},
        editor::EditorPane,
    };

    struct Host {
        workspace: Entity<WorkspaceView>,
        toasts: Entity<toasts::Toasts>,
    }

    impl gpui::Render for Host {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::div().size_full().child(self.toasts.clone())
        }
    }

    fn settle(cx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
        for _ in 0..2000 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out");
    }

    fn shut_down(runtime: &RuntimeHandle, cx: &mut VisualTestContext) {
        let (done, result) = std::sync::mpsc::channel();
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            let _ = done.send(block_on(runtime.shutdown()));
        });
        for _ in 0..2000 {
            cx.run_until_parked();
            if let Ok(result) = result.try_recv() {
                result.unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("shutdown timed out");
    }

    fn deleted(runtime: &RuntimeHandle, id: &SessionId) -> bool {
        let id = id.clone();
        let reply = runtime
            .submit(move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT deleted_at FROM sessions WHERE id = ?".into(),
                        vec![json!(id.0)],
                    )
                    .await
                    .map_err(failure)?;
                Ok(!rows[0]["deleted_at"].is_null())
            })
            .unwrap();
        block_on(reply.receive()).unwrap()
    }

    fn workspace(
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        RuntimeHandle,
        Entity<WorkspaceView>,
        &mut VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let cx = cx.add_empty_window();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let workspace =
            cx.update(|window, cx| cx.new(|cx| WorkspaceView::new(context, ready, window, cx)));
        settle(cx, |_| {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        (directory, runtime, workspace, cx)
    }

    fn memo(
        runtime: &RuntimeHandle,
        open: &OpenSession,
        cx: &mut VisualTestContext,
    ) -> Entity<EditorPane> {
        let editor = cx.update(|window, cx| {
            let init = EditorInit {
                session_id: open.summary.id.clone(),
                document: open.note.clone().unwrap(),
                return_focus: cx.focus_handle(),
            };
            let context = LaneContext {
                runtime: runtime.clone(),
            };
            cx.new(|cx| EditorPane::new(context, init, window, cx))
        });
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_pristine())
        });
        editor
    }

    fn type_into(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) -> bool {
        editor.update_in(cx, |editor, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(editor, None, " and more", window, cx)
        });
        editor.read_with(cx, |editor, _| editor.is_dirty())
    }

    fn edit_open_note(
        runtime: &RuntimeHandle,
        workspace: &Entity<WorkspaceView>,
        open: &OpenSession,
        cx: &mut VisualTestContext,
    ) -> Entity<EditorPane> {
        let session = open.summary.id.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.open_session(session.clone(), cx)
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&session)
            })
        });
        let editor = memo(runtime, open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_editor_content(&session, editor.clone().into(), cx)
        });
        let body = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Typed just now"}]}
        ]});
        editor.update(cx, |editor, cx| {
            editor.replace_content(&body.to_string(), cx)
        });
        editor
    }

    #[test]
    fn failed_delete_and_restore_toasts_announce_the_language_they_show() {
        use crate::{i18n, test_support::block_until, ui::a11y::TestA11yWindow};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = TestA11yWindow::open(
            gpui::size(gpui::px(800.), gpui::px(600.)),
            |cx| cx.set_global(i18n::LocaleState::new("en")),
            move |window, cx| Host {
                workspace: cx.new(|cx| WorkspaceView::new(context, ready, window, cx)),
                toasts: toasts::install(cx),
            },
        );
        block_until("the library", || {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        let note = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = note.summary.id;
        let delete = |id: &SessionId| {
            window.update_view(|host, _, cx| {
                host.workspace.update(cx, |workspace, cx| {
                    workspace.delete_notes(std::slice::from_ref(id), false, cx)
                })
            })
        };
        delete(&session);
        block_until("the deletion", || {
            window.draw_tree();
            deleted(&runtime, &session)
        });
        block_on(runtime.shutdown()).unwrap();

        for locale in ["ru", "ko"] {
            window.set_locale(locale);
            window.update_view(|host, _, cx| {
                host.workspace
                    .update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx))
            });
            delete(&SessionId("other".into()));
            for msgid in [
                "Could not restore deleted note",
                "Could not delete this note. Please try again.",
            ] {
                let expected = i18n::t_resolved_for(locale, msgid);
                let tree = window.draw_tree();
                let toast = tree.find(gpui::Role::Alert, expected.text);
                assert_eq!(toast.raw().language(), Some(expected.locale));
            }
        }
        assert_eq!(
            i18n::t_resolved_for("ru", "Could not restore deleted note").locale,
            "ru"
        );
    }

    #[test]
    fn the_undo_toast_counts_the_notes_its_undo_restores() {
        use gpui::Role;

        use crate::{i18n, test_support::block_until, ui::a11y::TestA11yWindow};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = TestA11yWindow::open(
            gpui::size(gpui::px(800.), gpui::px(600.)),
            |cx| cx.set_global(i18n::LocaleState::new("en")),
            move |window, cx| Host {
                workspace: cx.new(|cx| WorkspaceView::new(context, ready, window, cx)),
                toasts: toasts::install(cx),
            },
        );
        block_until("the library", || {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        let ids = [(); 3].map(|_| {
            block_on(
                runtime
                    .create_note("Private title".into())
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .summary
            .id
        });
        let delete_then_undo = |ids: &[SessionId], count, locale: &str, expected: &str| {
            window.update_view(|host, _, cx| {
                host.workspace.update(cx, |workspace, cx| {
                    workspace.delete_notes(ids, ids.len() > 1, cx)
                })
            });
            block_until("the deletion", || {
                ids.iter().filter(|id| deleted(&runtime, id)).count() == count
            });
            block_until(expected, || {
                window
                    .draw_tree()
                    .try_find(Role::Status, expected)
                    .is_some()
            });
            let tree = window.draw_tree();
            assert_eq!(
                tree.find(Role::Status, expected).raw().language(),
                Some(locale)
            );
            assert!(
                tree.all()
                    .iter()
                    .all(|node| !node.label().contains("Private title"))
            );
            if let Some(dismiss) = tree.try_find(Role::Button, i18n::t_static(locale, "Dismiss")) {
                window.press(dismiss.id);
                block_until("the toast in front to close", || {
                    window
                        .draw_tree()
                        .try_find(Role::Button, i18n::t_static(locale, "Undo"))
                        .is_some()
                });
            }
            let tree = window.draw_tree();
            window.press(tree.find(Role::Button, i18n::t_static(locale, "Undo")).id);
            block_until("the restored notes", || {
                window.platform.dispatcher.run_until_parked();
                ids.iter().all(|id| !deleted(&runtime, id))
            });
            block_until("the closed toast", || {
                window
                    .draw_tree()
                    .try_find(Role::Status, expected)
                    .is_none()
            });
        };
        for (locale, one, three) in [
            ("en", "Deleted 1 note", "Deleted 3 notes"),
            ("ru", "Удалена 1 заметка", "Удалено заметок: 3"),
            ("zh", "已删除 1 篇笔记", "已删除 3 篇笔记"),
        ] {
            window.set_locale(locale);
            delete_then_undo(&ids[..1], 1, locale, one);
            delete_then_undo(&ids, 3, locale, three);
        }

        execute(
            &runtime,
            format!(
                "CREATE TRIGGER reject_one_delete BEFORE UPDATE OF deleted_at ON sessions WHEN NEW.deleted_at IS NOT NULL AND NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'rejected'); END",
                ids[0].0
            ),
            Vec::new(),
        );
        window.set_locale("en");
        delete_then_undo(&ids, 2, "en", "Deleted 2 notes");
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn home_hides_a_note_while_its_undo_is_offered_even_when_the_database_is_behind() {
        use gpui::Role;

        use crate::{i18n, test_support::block_until, ui::a11y::TestA11yWindow};

        struct Home(Host);
        impl gpui::Render for Home {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .child(self.0.workspace.clone())
                    .child(self.0.toasts.clone())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = TestA11yWindow::open(
            gpui::size(gpui::px(800.), gpui::px(600.)),
            |cx| cx.set_global(i18n::LocaleState::new("en")),
            move |window, cx| {
                Home(Host {
                    workspace: cx.new(|cx| WorkspaceView::new(context, ready, window, cx)),
                    toasts: toasts::install(cx),
                })
            },
        );
        block_until("the library", || {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        let ids = [
            ("Untitled note", "-24 hours"),
            ("Untitled note", "-72 hours"),
            ("Sprint retro", "-72 hours"),
        ]
        .map(|(title, age)| {
            let note = block_on(runtime.create_note(title.into()).unwrap().receive()).unwrap();
            let id = note.summary.id;
            execute(
                &runtime,
                "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES (?1 || '-summary', ?1, 'summary', 'markdown', 'Summary')".into(),
                vec![json!(id.0)],
            );
            execute(
                &runtime,
                "UPDATE sessions SET created_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?) WHERE id = ?".into(),
                vec![json!(age), json!(id.0)],
            );
            id
        });
        let home = || {
            window
                .draw_tree()
                .all()
                .iter()
                .filter(|node| {
                    node.role() == Role::Heading
                        || ["Untitled note, ", "Sprint retro, "]
                            .iter()
                            .any(|title| node.label().starts_with(title))
                })
                .map(|node| node.label().to_string())
                .collect::<Vec<_>>()
        };
        let delete = |ids: &[SessionId]| {
            window.update_view(|home, _, cx| {
                home.0.workspace.update(cx, |workspace, cx| {
                    workspace.delete_notes(ids, ids.len() > 1, cx)
                })
            })
        };
        let hold_database = || {
            let (release, released) = futures::channel::oneshot::channel::<()>();
            drop(
                runtime
                    .submit(move |_| async move {
                        let _ = released.await;
                        Ok(())
                    })
                    .unwrap(),
            );
            release
        };
        block_until("the seeded notes", || home().len() == 5);
        let before = home();

        let late_refresh = window
            .update_view(|home, _, cx| home.0.workspace.read(cx).page.as_deref().cloned().unwrap());
        let release_delete = hold_database();
        delete(&ids[..1]);
        assert_eq!(home(), before[2..]);
        window.update_view(|home, _, cx| {
            home.0
                .workspace
                .update(cx, |workspace, cx| workspace.show_page(late_refresh, cx))
        });
        assert_eq!(home(), before[2..]);
        release_delete.send(()).unwrap();
        assert!(deleted(&runtime, &ids[0]));
        window.press(window.draw_tree().find(Role::Button, "Undo").id);
        block_until("the restored note", || {
            window.update_view(|home, _, cx| {
                home.0.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(Route::Home, false, cx)
                })
            });
            home() == before
        });

        execute(
            &runtime,
            format!(
                "CREATE TRIGGER reject_one_delete BEFORE UPDATE OF deleted_at ON sessions WHEN NEW.deleted_at IS NOT NULL AND NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'rejected'); END",
                ids[0].0
            ),
            Vec::new(),
        );
        let release_delete = hold_database();
        delete(&ids);
        assert!(home().is_empty());
        release_delete.send(()).unwrap();
        block_until("the note that could not be deleted", || {
            home() == before[..2]
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn deletion_phase_transition_table(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let ids = || vec![SessionId("a".into()), SessionId("b".into())];
        let saving = |confirmed| DeletionPhase::SavingDrafts { confirmed };
        let undo_window = || DeletionPhase::UndoWindow {
            tombstone: "tombstone".into(),
            recovery_holds: Vec::new(),
            _timeout: Task::ready(()),
        };
        let dropped = |names: &[&str]| {
            Event::Dropped(names.iter().map(|name| SessionId((*name).into())).collect())
        };
        let cases = [
            (saving(false), Event::Saved, true, "none"),
            (
                saving(false),
                Event::Confirm,
                false,
                "saving confirmed [a, b]",
            ),
            (
                saving(true),
                Event::Confirm,
                false,
                "saving confirmed [a, b]",
            ),
            (saving(false), Event::Undo, false, "saving [a, b]"),
            (saving(false), dropped(&["a"]), false, "saving [a, b]"),
            (saving(true), Event::Saved, true, "none"),
            (undo_window(), Event::Saved, false, "undo window [a, b]"),
            (undo_window(), Event::Undo, true, "none"),
            (undo_window(), Event::Confirm, true, "none"),
            (undo_window(), dropped(&["a"]), false, "undo window [b]"),
            (undo_window(), dropped(&["a", "b"]), true, "none"),
        ];
        for (index, (phase, event, taken, after)) in cases.into_iter().enumerate() {
            let (returned, state) = workspace.update(cx, |workspace, cx| {
                workspace.deletions.push(Pending {
                    key: "key".into(),
                    ids: ids(),
                    phase,
                });
                let returned = workspace.advance("key", event, cx).is_some();
                let state = match workspace.deletions.as_slice() {
                    [] => "none".to_string(),
                    [pending] => {
                        let phase = match pending.phase {
                            DeletionPhase::SavingDrafts { confirmed: false } => "saving",
                            DeletionPhase::SavingDrafts { confirmed: true } => "saving confirmed",
                            DeletionPhase::UndoWindow { .. } => "undo window",
                        };
                        let ids = pending
                            .ids
                            .iter()
                            .map(|id| id.0.as_ref())
                            .collect::<Vec<_>>();
                        format!("{phase} [{}]", ids.join(", "))
                    }
                    _ => "many".to_string(),
                };
                workspace.deletions.clear();
                (returned, state)
            });
            assert_eq!((returned, state.as_str()), (taken, after), "case {index}");
        }
        let missing = workspace.update(cx, |workspace, cx| {
            workspace.advance("missing", Event::Confirm, cx).is_none()
        });
        assert!(missing);
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_saves_its_pending_edit_first(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx)
        });
        type_into(&editor, cx);
        settle(cx, |_| deleted(&runtime, &session));
        let stored = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'note'".into(),
            vec![json!(session.0)],
        );
        assert!(
            stored[0]["body"]
                .as_str()
                .unwrap()
                .contains("Typed just now"),
            "the edit is stored before the note is deleted"
        );
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        let restored = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(restored.note.unwrap().body.contains("Typed just now"));
        drop(editor);
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn quitting_while_a_deletion_saves_drafts_is_explicit(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let vault = block_on(
            runtime
                .submit(|services| async move { Ok(services.vault.clone()) })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_dir = super::super::folders::filesystem(&vault)
            .resolve_session_dir(&session.0)
            .unwrap();
        std::fs::create_dir_all(&session_dir).unwrap();
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.confirm_pending_deletions(cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        settle(cx, |_| !session_dir.exists());
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        cx.run_until_parked();
        assert!(
            deleted(&runtime, &session),
            "a deletion confirmed by quitting while it saves drafts cannot be undone"
        );
        drop(editor);
        shut_down(&runtime, cx);
    }

    fn session_dir(runtime: &RuntimeHandle, session: &SessionId) -> std::path::PathBuf {
        let vault = block_on(
            runtime
                .submit(|services| async move { Ok(services.vault.clone()) })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let dir = super::super::folders::filesystem(&vault)
            .resolve_session_dir(&session.0)
            .unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn released(session: &SessionId) -> impl Fn(&mut VisualTestContext) -> bool + '_ {
        move |cx| !cx.update(|_, cx| NoteHolds::held(cx, session))
    }

    #[gpui::test]
    fn a_failed_draft_save_keeps_the_note_and_its_edits_with_or_without_quit(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        cx.update(|_, cx| crate::application::toasts::install(cx));
        for quit in [false, true] {
            let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
            let session = open.summary.id.clone();
            let editor = edit_open_note(&runtime, &workspace, &open, cx);
            editor.update_in(cx, |editor, window, cx| {
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    editor, None, " 漢", None, window, cx,
                )
            });
            workspace.update(cx, |workspace, cx| {
                workspace.delete_notes(std::slice::from_ref(&session), false, cx);
                if quit {
                    workspace.confirm_pending_deletions(cx);
                }
            });
            settle(cx, released(&session));
            assert!(!deleted(&runtime, &session), "quit: {quit}");
            assert!(
                editor.read_with(cx, |editor, _| editor.is_dirty()),
                "quit: {quit}"
            );
            assert!(cx.update(|_, cx| {
                toasts::is_showing(
                    "Could not save this note's latest edits, so it was not deleted.",
                    cx,
                ) && !toasts::is_showing(&Pending::toast_id(&session.0), cx)
            }));
            workspace.read_with(cx, |workspace, _| assert!(workspace.deletions.is_empty()));
            cx.update(|_, cx| {
                toasts::dismiss(
                    "Could not save this note's latest edits, so it was not deleted.",
                    cx,
                )
            });
            editor.update_in(cx, |editor, window, cx| {
                gpui::EntityInputHandler::unmark_text(editor, window, cx)
            });
            block_on(editor.update(cx, |editor, _| editor.flush()))
                .unwrap()
                .unwrap();
            drop(editor);
        }
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_again_while_its_drafts_save_is_ignored(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        let tombstones = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|_, cx| {
            let tombstones = tombstones.clone();
            cx.subscribe(&workspace, move |_, event: &WorkspaceEvent, _| {
                if matches!(event, WorkspaceEvent::SessionsDeleted(_)) {
                    tombstones.set(tombstones.get() + 1);
                }
            })
            .detach();
        });
        let pending = workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.deletions.len()
        });
        assert_eq!(pending, 1, "the repeat delete adds no second save");
        settle(cx, |_| deleted(&runtime, &session));
        settle(cx, released(&session));
        assert_eq!(tombstones.get(), 1);
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        assert_eq!(tombstones.get(), 1);
        drop(editor);
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn undo_keeps_the_kind_of_meeting_and_its_expiry_removes_it(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let [session, other] = ["Hiring", "Roadmap"].map(|title| {
            block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap()
                .summary
                .id
        });
        for (id, kind) in [(&session, "interview"), (&other, "planning")] {
            execute(
                &runtime,
                "INSERT INTO session_meeting_kinds (session_id, kind) VALUES (?, ?)".into(),
                vec![json!(id.0), json!(kind)],
            );
        }
        let kind = |id: &SessionId| {
            execute(
                &runtime,
                "SELECT kind FROM session_meeting_kinds WHERE session_id = ?".into(),
                vec![json!(id.0)],
            )
            .first()
            .map(|row| row["kind"].clone())
        };
        let dir = session_dir(&runtime, &session);
        let delete = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.delete_notes(std::slice::from_ref(&session), false, cx)
            });
            settle(cx, |_| deleted(&runtime, &session));
        };

        delete(cx);
        assert_eq!(kind(&session), Some(json!("interview")));
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        assert_eq!(kind(&session), Some(json!("interview")));

        delete(cx);
        cx.executor().advance_clock(UNDO_TIMEOUT * 3);
        settle(cx, |_| !dir.exists());
        assert_eq!(kind(&session), None);
        assert_eq!(kind(&other), Some(json!("planning")));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn quit_drain_finalizes_a_deletion_whose_drafts_saved_before_shutdown(
        cx: &mut gpui::TestAppContext,
    ) {
        let (directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let dir = session_dir(&runtime, &session);
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.confirm_pending_deletions(cx);
        });
        settle(cx, released(&session));
        shut_down(&runtime, cx);
        assert!(!dir.exists(), "finalize ran before the runtime closed");
        let (reopened, _) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        settle(cx, |_| {
            matches!(
                *reopened.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        assert!(deleted(&reopened, &session));
        drop(editor);
        shut_down(&reopened, cx);
    }

    #[gpui::test]
    fn a_draft_save_that_lands_after_shutdown_began_deletes_nothing(cx: &mut gpui::TestAppContext) {
        let (directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let dir = session_dir(&runtime, &session);
        cx.update(|_, cx| crate::application::toasts::install(cx));
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.confirm_pending_deletions(cx);
        });
        let (done, result) = std::sync::mpsc::channel();
        {
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                let _ = done.send(block_on(runtime.shutdown()));
            });
        }
        while !matches!(runtime.flush(), Err(desktop_runtime::ServiceError::Closed)) {
            std::thread::yield_now();
        }
        settle(cx, released(&session));
        settle(cx, |_| {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Closed(_)
            )
        });
        let drained = result.recv().unwrap();
        assert!(dir.exists());
        workspace.read_with(cx, |workspace, _| assert!(workspace.deletions.is_empty()));
        assert!(!cx.update(|_, cx| toasts::is_showing(&Pending::toast_id(&session.0), cx)));
        let (reopened, _) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        settle(cx, |_| {
            matches!(
                *reopened.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        assert!(!deleted(&reopened, &session), "no orphan tombstone");
        if drained.is_ok() {
            let saved = block_on(
                reopened
                    .open_session(session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            assert!(saved.note.unwrap().body.contains("Typed just now"));
        }
        drop(editor);
        shut_down(&reopened, cx);
    }

    #[gpui::test]
    fn quitting_while_a_deletion_saves_drafts_revokes_its_share(cx: &mut gpui::TestAppContext) {
        use std::collections::HashMap;

        use futures::future::BoxFuture;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };
        use zeroize::Zeroizing;

        use crate::product::cloud::{
            CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore,
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        #[derive(Clone, Default)]
        struct MemoryStore(Arc<tokio::sync::Mutex<HashMap<String, Zeroizing<String>>>>);

        impl SecureStore for MemoryStore {
            fn read(
                &self,
                key: String,
            ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>>
            {
                let this = self.clone();
                Box::pin(async move { Ok(this.0.lock().await.get(&key).cloned()) })
            }
            fn write(
                &self,
                key: String,
                value: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                let this = self.clone();
                Box::pin(async move {
                    this.0.lock().await.insert(key, value);
                    Ok(())
                })
            }
            fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                let this = self.clone();
                Box::pin(async move {
                    this.0.lock().await.remove(&key);
                    Ok(())
                })
            }
        }

        struct NoopHost;

        impl CloudHost for NoopHost {
            fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn copy_text(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn export_recovery(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn flush_editor(
                &self,
                _: SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Shared".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/delete_session_share_by_session"))
                .and(body_json(json!({"p_workspace_id": ACCOUNT, "p_session_id": session.0.as_ref()})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE, "access_version": 2, "deleted_at": "2026-01-01T00:00:00Z", "was_deleted": true}])))
                .expect(1)
                .mount(&server),
        );
        let store = Arc::new(MemoryStore::default());
        let expiry = chrono::Utc::now().timestamp() + 3600;
        let token = json!({
            "access_token": "fixture-token",
            "refresh_token": "fixture-refresh",
            "token_type": "bearer",
            "expires_at": expiry,
            "expires_in": 3600,
            "user": {"id": ACCOUNT, "email": "fixture@example.invalid", "is_anonymous": false,
                "aud": "authenticated", "role": "authenticated", "app_metadata": {},
                "user_metadata": {}, "created_at": "2026-01-01T00:00:00Z"}
        });
        block_on(store.write("fixture:session".into(), Zeroizing::new(token.to_string()))).unwrap();
        let cloud = block_on(CloudServices::new(
            runtime.clone(),
            CloudConfig {
                supabase: server.uri().parse().unwrap(),
                api: server.uri().parse().unwrap(),
                web: server.uri().parse().unwrap(),
                anon_key: "fixture-anon".into(),
                callback: "anarlog-dev://auth/callback".parse().unwrap(),
                secrets: SecretNames::Sandbox("fixture".into()),
                device_fingerprint: "fixture-device".into(),
                device_name: "Fixture device".into(),
            },
            store,
            Arc::new(NoopHost),
        ))
        .unwrap();
        let sql = |sql: &'static str, args: Vec<serde_json::Value>| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), args)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        sql(
            "INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)",
            vec![json!(ACCOUNT), json!(ACCOUNT)],
        );
        sql(
            "UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?",
            vec![json!(ACCOUNT), json!(ACCOUNT), json!(session.0)],
        );
        sql(
            "INSERT INTO shared_session_cache (share_id, viewer_user_id, workspace_id, session_id, content_revision, access_version, published_at) VALUES (?, ?, ?, ?, 1, 1, '2026-01-01T00:00:00Z')",
            vec![
                json!(SHARE),
                json!(ACCOUNT),
                json!(ACCOUNT),
                json!(session.0),
            ],
        );
        cx.update(|_, cx| cx.set_global(SharingCloud(cloud)));
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.confirm_pending_deletions(cx);
        });
        settle(cx, |_| {
            sql("SELECT share_id FROM shared_session_cache", Vec::new()).is_empty()
        });
        rt.block_on(server.verify());
        drop(editor);
        shut_down(&runtime, cx);
    }

    fn shared_notes(
        runtime: &RuntimeHandle,
        titles: &[&str],
        cx: &mut VisualTestContext,
    ) -> (
        Vec<OpenSession>,
        tokio::runtime::Runtime,
        wiremock::MockServer,
    ) {
        use std::collections::HashMap;

        use futures::future::BoxFuture;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroize::Zeroizing;

        use crate::product::cloud::{
            CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore,
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";

        #[derive(Clone, Default)]
        struct MemoryStore(Arc<tokio::sync::Mutex<HashMap<String, Zeroizing<String>>>>);

        impl SecureStore for MemoryStore {
            fn read(
                &self,
                key: String,
            ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>>
            {
                let this = self.clone();
                Box::pin(async move { Ok(this.0.lock().await.get(&key).cloned()) })
            }
            fn write(
                &self,
                key: String,
                value: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                let this = self.clone();
                Box::pin(async move {
                    this.0.lock().await.insert(key, value);
                    Ok(())
                })
            }
            fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                let this = self.clone();
                Box::pin(async move {
                    this.0.lock().await.remove(&key);
                    Ok(())
                })
            }
        }

        struct NoopHost;

        impl CloudHost for NoopHost {
            fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn copy_text(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn export_recovery(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn flush_editor(
                &self,
                _: SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/delete_session_share_by_session"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": uuid::Uuid::new_v4().to_string(), "access_version": 2, "deleted_at": "2026-01-01T00:00:00Z", "was_deleted": true}])))
                .mount(&server),
        );
        let store = Arc::new(MemoryStore::default());
        let token = json!({
            "access_token": "fixture-token",
            "refresh_token": "fixture-refresh",
            "token_type": "bearer",
            "expires_at": chrono::Utc::now().timestamp() + 3600,
            "expires_in": 3600,
            "user": {"id": ACCOUNT, "email": "fixture@example.invalid", "is_anonymous": false,
                "aud": "authenticated", "role": "authenticated", "app_metadata": {},
                "user_metadata": {}, "created_at": "2026-01-01T00:00:00Z"}
        });
        block_on(store.write("fixture:session".into(), Zeroizing::new(token.to_string()))).unwrap();
        let cloud = block_on(CloudServices::new(
            runtime.clone(),
            CloudConfig {
                supabase: server.uri().parse().unwrap(),
                api: server.uri().parse().unwrap(),
                web: server.uri().parse().unwrap(),
                anon_key: "fixture-anon".into(),
                callback: "anarlog-dev://auth/callback".parse().unwrap(),
                secrets: SecretNames::Sandbox("fixture".into()),
                device_fingerprint: "fixture-device".into(),
                device_name: "Fixture device".into(),
            },
            store,
            Arc::new(NoopHost),
        ))
        .unwrap();
        execute(
            runtime,
            "INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)".into(),
            vec![json!(ACCOUNT), json!(ACCOUNT)],
        );
        let notes = titles
            .iter()
            .map(|title| {
                let open =
                    block_on(runtime.create_note((*title).into()).unwrap().receive()).unwrap();
                let session = open.summary.id.0.clone();
                execute(
                    runtime,
                    "UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?".into(),
                    vec![json!(ACCOUNT), json!(ACCOUNT), json!(session)],
                );
                execute(
                    runtime,
                    "INSERT INTO shared_session_cache (share_id, viewer_user_id, workspace_id, session_id, content_revision, access_version, published_at) VALUES (?, ?, ?, ?, 1, 1, '2026-01-01T00:00:00Z')".into(),
                    vec![json!(uuid::Uuid::new_v4().to_string()), json!(ACCOUNT), json!(ACCOUNT), json!(session)],
                );
                open
            })
            .collect();
        cx.update(|_, cx| {
            cx.set_global(SharingCloud(cloud));
            crate::application::toasts::install(cx);
        });
        (notes, rt, server)
    }

    fn execute(
        runtime: &RuntimeHandle,
        sql: String,
        args: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        block_on(
            runtime
                .submit(move |services| async move {
                    services.executor.execute(sql, args).await.map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn shares(runtime: &RuntimeHandle, session: &SessionId) -> usize {
        execute(
            runtime,
            "SELECT share_id FROM shared_session_cache WHERE session_id = ?".into(),
            vec![json!(session.0)],
        )
        .len()
    }

    fn revokes(
        rt: &tokio::runtime::Runtime,
        server: &wiremock::MockServer,
        session: &SessionId,
    ) -> usize {
        rt.block_on(server.received_requests())
            .unwrap_or_default()
            .iter()
            .filter(|request| {
                request.url.path() == "/rest/v1/rpc/delete_session_share_by_session"
                    && serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()
                        ["p_session_id"]
                        == json!(session.0)
            })
            .count()
    }

    #[gpui::test]
    fn a_quit_deletion_refused_by_shutdown_shows_no_shared_link_warning(
        cx: &mut gpui::TestAppContext,
    ) {
        let (directory, runtime, workspace, cx) = workspace(cx);
        let (notes, rt, server) = shared_notes(&runtime, &["Shared"], cx);
        let session = notes[0].summary.id.clone();
        let dir = session_dir(&runtime, &session);
        let editor = edit_open_note(&runtime, &workspace, &notes[0], cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
            workspace.confirm_pending_deletions(cx);
        });
        let (done, result) = std::sync::mpsc::channel();
        {
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                let _ = done.send(block_on(runtime.shutdown()));
            });
        }
        while !matches!(runtime.flush(), Err(desktop_runtime::ServiceError::Closed)) {
            std::thread::yield_now();
        }
        settle(cx, released(&session));
        let _ = result.recv().unwrap();
        cx.run_until_parked();
        let (save_failed, delete_failed, link_warning) = cx.update(|_, cx| {
            (
                toasts::is_showing(
                    "Could not save this note's latest edits, so it was not deleted.",
                    cx,
                ),
                toasts::is_showing("Could not delete this note. Please try again.", cx),
                toasts::is_showing("shared-link-removal-failed", cx),
            )
        });
        assert!(save_failed || delete_failed);
        assert!(!link_warning);
        assert_eq!(revokes(&rt, &server, &session), 0);
        assert!(dir.exists());
        let (reopened, _) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        settle(cx, |_| {
            matches!(
                *reopened.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        assert!(!deleted(&reopened, &session));
        assert_eq!(shares(&reopened, &session), 1);
        drop(editor);
        shut_down(&reopened, cx);
    }

    #[gpui::test]
    fn a_failed_shared_link_removal_warns_in_the_current_language(cx: &mut gpui::TestAppContext) {
        use wiremock::{Mock, ResponseTemplate, matchers::path};

        const ID: &str = "shared-link-removal-failed";
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let (notes, rt, server) = shared_notes(&runtime, &["Shared"], cx);
        let session = notes[0].summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO app_settings (id, value_json) SELECT 'gpui.share.' || owner_user_id || '.' || id, json_object('share_id', ?, 'workspace_id', workspace_id, 'revision', 1) FROM sessions WHERE id = ?".into(),
            vec![json!(uuid::Uuid::new_v4().to_string()), json!(session.0)],
        );
        rt.block_on(
            Mock::given(path("/rest/v1/rpc/delete_session_share_by_session"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(1)
                .mount(&server),
        );
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx)
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.undo_offered(&session))
        });
        workspace.update(cx, |workspace, cx| workspace.confirm_pending_deletions(cx));
        settle(cx, |cx| cx.update(|_, cx| toasts::is_showing(ID, cx)));
        cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new("fr")));
        assert_eq!(
            cx.update(|_, cx| toasts::message(ID, cx)).as_deref(),
            Some(crate::i18n::t_static(
                "fr",
                "Note deleted, but its shared link could not be removed."
            ))
        );
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn a_quit_batch_revokes_only_the_note_whose_soft_delete_committed(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let (notes, rt, server) = shared_notes(&runtime, &["Committed", "Rejected"], cx);
        let (committed, rejected) = (notes[0].summary.id.clone(), notes[1].summary.id.clone());
        let (committed_dir, rejected_dir) = (
            session_dir(&runtime, &committed),
            session_dir(&runtime, &rejected),
        );
        execute(
            &runtime,
            format!(
                "CREATE TRIGGER reject_one_delete BEFORE UPDATE OF deleted_at ON sessions WHEN NEW.deleted_at IS NOT NULL AND NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'rejected'); END",
                rejected.0
            ),
            Vec::new(),
        );
        let editor = edit_open_note(&runtime, &workspace, &notes[0], cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(&[committed.clone(), rejected.clone()], true, cx);
            workspace.confirm_pending_deletions(cx);
        });
        settle(cx, |_| shares(&runtime, &committed) == 0);
        settle(cx, |cx| {
            cx.update(|_, cx| {
                toasts::is_showing("Could not delete this note. Please try again.", cx)
            })
        });
        shut_down(&runtime, cx);
        assert_eq!(revokes(&rt, &server, &committed), 1);
        assert_eq!(revokes(&rt, &server, &rejected), 0);
        assert!(!committed_dir.exists());
        assert!(rejected_dir.exists());
        assert!(!cx.update(|_, cx| toasts::is_showing("shared-link-removal-failed", cx)));
        drop(editor);
    }

    #[gpui::test]
    fn undo_still_restores_a_note_after_its_toast_was_held(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let toasts = cx.update(|_, cx| crate::application::toasts::install(cx));
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        toasts.update(cx, |toasts, cx| toasts.set_hidden(true, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx)
        });
        settle(cx, |_| deleted(&runtime, &session));
        cx.executor().advance_clock(UNDO_TIMEOUT * 3);
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn a_deletion_leaves_sync_only_after_every_note_is_restored_or_undo_ends(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let toasts = cx.update(|_, cx| crate::application::toasts::install(cx));
        let ids = ["First", "Second"].map(|title| {
            block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap()
                .summary
                .id
        });
        let held = |id: &SessionId| anlg_db_app::pending_deletion_epoch(&id.0).is_none();
        toasts.update(cx, |toasts, cx| toasts.set_hidden(true, cx));
        workspace.update(cx, |workspace, cx| workspace.delete_notes(&ids, true, cx));
        settle(cx, |_| ids.iter().all(|id| deleted(&runtime, id)));
        cx.executor().advance_clock(UNDO_TIMEOUT * 3);
        cx.run_until_parked();
        assert!(ids.iter().all(held), "locking the app keeps Undo available");

        execute(
            &runtime,
            format!(
                "CREATE TRIGGER fail_restore BEFORE UPDATE OF deleted_at ON sessions
                 WHEN OLD.id = '{}' AND NEW.deleted_at IS NULL
                 BEGIN SELECT RAISE(ABORT, 'fixture'); END",
                ids[1].0
            ),
            Vec::new(),
        );
        let undo = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let key = workspace.deletions[0].key.clone();
                workspace.undo_deletion(&key, cx);
            });
        };
        undo(cx);
        settle(cx, |_| {
            assert!(held(&ids[0]) || !deleted(&runtime, &ids[0]));
            !held(&ids[0])
        });
        assert!(deleted(&runtime, &ids[1]) && held(&ids[1]));

        execute(&runtime, "DROP TRIGGER fail_restore".into(), Vec::new());
        undo(cx);
        settle(cx, |_| {
            assert!(held(&ids[1]) || !deleted(&runtime, &ids[1]));
            !held(&ids[1])
        });
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn undo_after_a_sync_pass_keeps_an_attachment_stored_only_in_the_cloud(
        cx: &mut gpui::TestAppContext,
    ) {
        use anlg_attachment_sync_core::TransferPaths;
        use wiremock::{Mock, ResponseTemplate, matchers::path_regex};

        use crate::product::cloud::{
            attachments::AttachmentSyncRunner, auth::SecureAuthProvider as _,
        };

        let (directory, runtime, workspace, cx) = workspace(cx);
        let (notes, rt, server) = shared_notes(&runtime, &["Backed up"], cx);
        let session = notes[0].summary.id.clone();
        rt.block_on(
            Mock::given(path_regex("^/sync/attachment-backups/delete"))
                .respond_with(|request: &wiremock::Request| {
                    let mut body: serde_json::Value = request.body_json().unwrap();
                    body["deleteFenceId"] = json!("fence");
                    body["deleteGeneration"] = json!(1);
                    body["deleteNotBefore"] = json!("2099-01-01T00:00:00Z");
                    ResponseTemplate::new(200).set_body_json(body)
                })
                .mount(&server),
        );
        let cloud = cx.update(|_, cx| cx.global::<SharingCloud>().0.clone());
        let account = cloud.identity().account_id.unwrap();
        cloud
            .set_test_workspace_key(&account, &anlg_e2ee::RecoveryKey::generate().unwrap())
            .unwrap();
        execute(
            &runtime,
            "INSERT INTO session_attachments (id, workspace_id, session_id, filename, relative_path, size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled, source_type, source_id) VALUES ('plan', ?, ?, 'plan.pdf', 'attachments/plan.pdf', 9, ?, 'private_cloud', ?, 1, 'note_upload', 'plan.pdf')".into(),
            vec![
                json!(account),
                json!(session.0),
                json!("ab".repeat(32)),
                json!(format!("{account}/{}.anb1", uuid::Uuid::new_v4())),
            ],
        );
        let runner = AttachmentSyncRunner::with_paths(
            cloud,
            directory.path().join("vault"),
            TransferPaths::new(
                directory.path().join("cache"),
                directory.path().join("data"),
            ),
        );
        let sync = || block_on(runner.run_pass(&CancellationToken::new())).unwrap();
        let backed_up = || {
            !execute(
                &runtime,
                "SELECT id FROM session_attachments WHERE id = 'plan' AND cloud_object_key <> ''"
                    .into(),
                Vec::new(),
            )
            .is_empty()
        };
        let delete = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.delete_notes(std::slice::from_ref(&session), false, cx)
            });
            settle(cx, |_| deleted(&runtime, &session));
        };

        delete(cx);
        sync();
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        assert!(backed_up(), "Undo must restore the note with its backup");

        delete(cx);
        workspace.update(cx, |workspace, cx| workspace.confirm_pending_deletions(cx));
        settle(cx, |_| {
            sync();
            !backed_up()
        });
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn a_batch_deletion_holds_its_clean_notes_too(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let edited = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let clean = block_on(runtime.create_note("Clean".into()).unwrap().receive()).unwrap();
        let editor = edit_open_note(&runtime, &workspace, &edited, cx);
        let other = memo(&runtime, &clean, cx);
        let ids = [edited.summary.id.clone(), clean.summary.id.clone()];
        workspace.update(cx, |workspace, cx| workspace.delete_notes(&ids, true, cx));
        assert!(
            !type_into(&other, cx),
            "a note in the deletion takes no edit while the deletion saves"
        );
        settle(cx, |_| ids.iter().all(|id| deleted(&runtime, id)));
        drop((editor, other));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn an_editor_opened_while_its_note_is_held_takes_no_edits(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, _workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let hold = cx.update(|_, cx| NoteHolds::hold(vec![open.summary.id.clone()], cx));
        let editor = memo(&runtime, &open, cx);
        assert!(!type_into(&editor, cx));
        cx.update(|_, cx| hold.release(cx));
        assert!(type_into(&editor, cx), "the note is editable once released");
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn a_note_held_by_two_deletions_stays_held_until_both_end(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, _workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let other = block_on(runtime.create_note("Other".into()).unwrap().receive()).unwrap();
        let editor = memo(&runtime, &open, cx);
        let id = open.summary.id.clone();
        let batch = cx.update(|_, cx| NoteHolds::hold(vec![other.summary.id, id.clone()], cx));
        let single = cx.update(|_, cx| NoteHolds::hold(vec![id], cx));
        cx.update(|_, cx| batch.release(cx));
        assert!(!type_into(&editor, cx));
        cx.update(|_, cx| single.release(cx));
        assert!(type_into(&editor, cx), "the note is editable once both end");
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_saves_its_pending_title_rename_first(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.open_session(session.clone(), cx)
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&session)
            })
        });
        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| {
                note.edit_title_draft("Intermediate title".into(), cx);
                note.rename(cx);
                note.edit_title_draft("Final renamed title".into(), cx);
            });
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        let restored = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(restored.summary.title.as_ref(), "Final renamed title");
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_saves_a_pending_summary_heading_rename_first(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Planning".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let summary_doc = |heading: &str| {
            json!({"type": "doc", "content": [
                {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": heading}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Details"}]}
            ]})
            .to_string()
        };
        let initial_body = summary_doc("Planning");
        let id = session.0.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                             VALUES ('plan-summary', ?, 'summary', '', 'prosemirror_json', ?, 0)"
                                .into(),
                            vec![json!(id), json!(initial_body)],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        workspace.update(cx, |workspace, cx| {
            workspace.open_session(session.clone(), cx)
        });
        settle(cx, |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace
                    .note
                    .update(cx, |note, cx| {
                        note.open_summary_editor_for_test("plan-summary", window, cx)
                    })
                    .is_some()
            })
        });
        let editor = workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .note
                .update(cx, |note, cx| {
                    note.open_summary_editor_for_test("plan-summary", window, cx)
                })
                .unwrap()
        });
        let updated_body = summary_doc("Launch plan");
        settle(cx, |cx| {
            editor.update(cx, |editor, cx| {
                if !editor.is_dirty() {
                    editor.replace_content(&updated_body, cx);
                }
            });
            editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        let restored = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(restored.summary.title.as_ref(), "Launch plan");

        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&session)
            })
        });
        settle(cx, |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace
                    .note
                    .update(cx, |note, cx| {
                        note.open_summary_editor_for_test("plan-summary", window, cx)
                    })
                    .is_some()
            })
        });
        let replayed_editor = workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .note
                .update(cx, |note, cx| {
                    note.open_summary_editor_for_test("plan-summary", window, cx)
                })
                .unwrap()
        });
        settle(cx, |cx| {
            replayed_editor.read_with(cx, |editor, _| editor.document_body().is_some())
        });
        let second_body = summary_doc("Replayed title");
        settle(cx, |cx| {
            replayed_editor.update(cx, |editor, cx| {
                if !editor.is_dirty() {
                    editor.replace_content(&second_body, cx);
                }
            });
            replayed_editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        let hold = cx.update(|_, cx| NoteHolds::hold(vec![session.clone()], cx));
        block_on(replayed_editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        settle(cx, |cx| {
            !replayed_editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        assert_eq!(
            block_on(
                runtime
                    .open_session(session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive()
            )
            .unwrap()
            .summary
            .title
            .as_ref(),
            "Launch plan"
        );
        let base = replayed_editor.read_with(cx, |editor, _| editor.init.document.clone());
        assert!(base.body.contains("Replayed title"), "{}", base.body);

        workspace.update_in(cx, |_, window, cx| {
            cx.focus_handle().focus(window, cx);
        });
        cx.run_until_parked();

        std::thread::sleep(Duration::from_millis(5));
        let external = block_on(
            runtime
                .save_document(desktop_runtime::SaveDocument {
                    base: base.clone(),
                    body: summary_doc("External synced title").into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_ne!(external.updated_at, base.updated_at);
        settle(cx, |cx| {
            replayed_editor.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("External synced title"))
            })
        });

        cx.update(|_, cx| hold.release(cx));
        settle(cx, |_| {
            block_on(
                runtime
                    .open_session(session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .summary
            .title
            .as_ref()
                == "Replayed title"
        });
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        let restored = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(restored.summary.title.as_ref(), "Replayed title");
        drop((editor, replayed_editor));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_leaves_an_untouched_markdown_summary_unrenamed(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let id = session.0.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                             VALUES ('md-summary', ?, 'summary', '', 'markdown', '## Decisions\n\nDetails', 0)"
                                .into(),
                            vec![json!(id)],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let memo_editor = edit_open_note(&runtime, &workspace, &open, cx);
        settle(cx, |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace
                    .note
                    .update(cx, |note, cx| {
                        note.open_summary_editor_for_test("md-summary", window, cx)
                    })
                    .is_some()
            })
        });
        let summary_editor = workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .note
                .update(cx, |note, cx| {
                    note.open_summary_editor_for_test("md-summary", window, cx)
                })
                .unwrap()
        });
        settle(cx, |cx| {
            summary_editor.read_with(cx, |editor, _| editor.document_body().is_some())
        });

        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        let restored = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(restored.summary.title.as_ref(), "");
        drop((memo_editor, summary_editor));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_background_note_rolls_back_its_streaming_brief_before_tombstone(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        cx.update(|_, cx| NoteView::install_pausing_brief_provider(&runtime, cx));
        let target = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let other = block_on(runtime.create_note("Other note".into()).unwrap().receive()).unwrap();
        let target_id = target.summary.id.clone();
        let other_id = other.summary.id.clone();

        workspace.update(cx, |workspace, cx| {
            workspace.open_session(target_id.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&target_id)
            })
        });
        let target_memo = memo(&runtime, &target, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_editor_content(&target_id, target_memo.clone().into(), cx);
            workspace
                .note
                .update(cx, |note, cx| note.start_test_brief(cx));
        });
        settle(cx, |cx| {
            !target_memo.read_with(cx, |editor, _| editor.is_pristine())
        });
        block_on(target_memo.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();

        workspace.update(cx, |workspace, cx| {
            workspace.open_session(other_id.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&other_id)
            })
        });
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&target_id), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &target_id));
        workspace.update(cx, |workspace, cx| {
            workspace.undo_deletion(&target_id.0, cx)
        });
        settle(cx, |_| !deleted(&runtime, &target_id));
        let restored = block_on(
            runtime
                .open_session(target_id.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let body = restored.note.unwrap().body;
        assert!(!body.contains("Confirm pricing"), "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            json!({"type": "doc", "content": [{"type": "paragraph"}]})
        );
        drop(target_memo);
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn deleting_a_note_with_dirty_edits_in_another_window_cancels_brief_without_conflict(
        cx: &mut gpui::TestAppContext,
    ) {
        let (directory, runtime, workspace, cx) = workspace(cx);
        cx.update(|_, cx| {
            crate::ui::theme::UiFonts::init(cx);
            NoteView::install_pausing_brief_provider(&runtime, cx);
        });
        let target = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let other = block_on(runtime.create_note("Other note".into()).unwrap().receive()).unwrap();
        let target_id = target.summary.id.clone();
        let other_id = other.summary.id.clone();

        workspace.update(cx, |workspace, cx| {
            workspace.open_session(target_id.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&target_id)
            })
        });
        let target_memo = memo(&runtime, &target, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_editor_content(&target_id, target_memo.clone().into(), cx);
            workspace
                .note
                .update(cx, |note, cx| note.start_test_brief(cx));
        });
        settle(cx, |cx| {
            !target_memo.read_with(cx, |editor, _| editor.is_pristine())
        });
        block_on(target_memo.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();

        workspace.update(cx, |workspace, cx| {
            workspace.open_session(other_id.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&other_id)
            })
        });

        let reopened = block_on(
            runtime
                .open_session(target_id.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let window_runtime = runtime.clone();
        let vault = directory.path().to_path_buf();
        let weak_workspace = workspace.downgrade();
        let standalone = cx
            .update(|_, cx| {
                cx.open_window(Default::default(), move |window, cx| {
                    cx.new(|cx| {
                        NoteWindow::new(window_runtime, reopened, vault, weak_workspace, window, cx)
                    })
                })
            })
            .unwrap();
        settle(cx, |cx| {
            standalone
                .read_with(cx, |view, cx| {
                    view.note()
                        .read(cx)
                        .memo_editor_for_test()
                        .and_then(|editor| editor.read(cx).document_body())
                })
                .ok()
                .flatten()
                .is_some()
        });
        let standalone_memo = standalone
            .read_with(cx, |view, cx| {
                view.note().read(cx).memo_editor_for_test().unwrap()
            })
            .unwrap();
        let edited_body = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Send the price sheet"}]}
        ]})
        .to_string();
        settle(cx, |cx| {
            standalone_memo.update(cx, |editor, cx| {
                if !editor.is_dirty() {
                    editor.replace_content(&edited_body, cx);
                }
            });
            standalone_memo.read_with(cx, |editor, _| editor.is_dirty())
        });

        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&target_id), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &target_id));
        workspace.update(cx, |workspace, cx| {
            workspace.undo_deletion(&target_id.0, cx)
        });
        settle(cx, |_| !deleted(&runtime, &target_id));
        let restored = block_on(
            runtime
                .open_session(target_id.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(restored.note.unwrap().body.contains("Send the price sheet"));
        drop((target_memo, standalone_memo, standalone));
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn undo_preserves_recovery_marker_and_confirming_deletion_removes_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(
            runtime
                .create_note("Interrupted recording".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let marker_key = format!("capture_lifecycle_pending:{}", session.0);
        let marker_value = json!({
            "version": 1,
            "sessionId": session,
            "transcriptId": "transcript-pending",
            "retainAudio": true,
            "startedAt": 1000,
        })
        .to_string();
        let vault = block_on(
            runtime
                .submit({
                    let marker_key = marker_key.clone();
                    move |services| async move {
                        services
                            .executor
                            .execute(
                                "INSERT INTO app_settings (id, value_json) VALUES (?, ?)".into(),
                                vec![json!(marker_key), json!(marker_value)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(services.vault.clone())
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_dir = super::super::folders::filesystem(&vault)
            .resolve_session_dir(&session.0)
            .unwrap();
        std::fs::create_dir_all(session_dir.join("audio-recovery")).unwrap();
        std::fs::write(
            session_dir.join("audio-recovery").join("1000-0-1000-0.mp3"),
            b"pending-chunk",
        )
        .unwrap();

        let has_marker = |runtime: &RuntimeHandle| {
            let marker_key = marker_key.clone();
            let reply = runtime
                .submit(move |services| async move {
                    let rows = services
                        .executor
                        .execute(
                            "SELECT id FROM app_settings WHERE id = ?".into(),
                            vec![json!(marker_key)],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(!rows.is_empty())
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };

        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));

        let deferred_reports = block_on(
            runtime
                .service({
                    let runtime = runtime.clone();
                    let vault = vault.clone();
                    move |_| async move {
                        let resolver: crate::meeting::recovery::RecoveryResolver =
                            Arc::new(|_, _| Box::pin(async { Err(failure("unused")) }));
                        crate::meeting::recovery::recover_startup(
                            &runtime,
                            vault.to_path_buf(),
                            crate::meeting::retention::Activities::default(),
                            resolver,
                        )
                        .await
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(
            deferred_reports.is_empty(),
            "startup recovery must defer quietly during the Undo window"
        );
        assert!(
            has_marker(&runtime),
            "pending recovery marker must remain while deletion can still be undone"
        );
        assert!(
            session_dir
                .join("audio-recovery")
                .join("1000-0-1000-0.mp3")
                .exists(),
            "startup recovery must not delete recovery chunks while deletion can still be undone"
        );

        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| !deleted(&runtime, &session));
        assert!(
            has_marker(&runtime),
            "undoing note deletion must preserve its pending recovery marker"
        );
        assert!(
            session_dir.exists(),
            "undoing note deletion must preserve the session directory"
        );

        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));
        cx.executor().advance_clock(UNDO_TIMEOUT);
        settle(cx, |_| !has_marker(&runtime));
        assert!(
            !session_dir.exists(),
            "finalizing deletion must remove the session directory alongside the marker"
        );
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn undo_during_orphan_cleanup_preserves_recovery_artifacts(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(
            runtime
                .create_note("Race restored note".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let transcript_id = "transcript-race";
        let marker_key = format!("capture_lifecycle_pending:{}", session.0);
        let marker_value = json!({
            "version": 1,
            "sessionId": session,
            "transcriptId": transcript_id,
            "retainAudio": true,
            "startedAt": 1000,
        })
        .to_string();
        let vault = block_on(
            runtime
                .submit({
                    let session = session.clone();
                    let marker_key = marker_key.clone();
                    move |services| async move {
                        services
                            .executor
                            .execute(
                                "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, 1000)".into(),
                                vec![json!(transcript_id), json!(session)],
                            )
                            .await
                            .map_err(failure)?;
                        services
                            .executor
                            .execute(
                                "INSERT INTO app_settings (id, value_json) VALUES (?, ?)".into(),
                                vec![json!(marker_key), json!(marker_value)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(services.vault.clone())
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_dir = super::super::folders::filesystem(&vault)
            .resolve_session_dir(&session.0)
            .unwrap();
        let chunk_path = session_dir.join("audio-recovery").join("1000-0-1000-0.mp3");
        std::fs::create_dir_all(chunk_path.parent().unwrap()).unwrap();
        std::fs::write(&chunk_path, b"pending-chunk").unwrap();

        let has_marker = |runtime: &RuntimeHandle| {
            let marker_key = marker_key.clone();
            let reply = runtime
                .submit(move |services| async move {
                    let rows = services
                        .executor
                        .execute(
                            "SELECT id FROM app_settings WHERE id = ?".into(),
                            vec![json!(marker_key)],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(!rows.is_empty())
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };

        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx);
        });
        settle(cx, |_| deleted(&runtime, &session));

        let activities = crate::meeting::retention::Activities::default();
        let audio_guard = block_on(activities.lock_session_audio(&session.0));
        let recovery_reply = runtime
            .service({
                let runtime = runtime.clone();
                let vault = vault.clone();
                let activities = activities.clone();
                move |_| async move {
                    let resolver: crate::meeting::recovery::RecoveryResolver =
                        Arc::new(|_, _| Box::pin(async { Err(failure("provider offline")) }));
                    crate::meeting::recovery::recover_startup(
                        &runtime,
                        vault.to_path_buf(),
                        activities,
                        resolver,
                    )
                    .await
                }
            })
            .unwrap();

        settle(cx, |_| activities.has_session_audio_waiter(&session.0));

        workspace.update(cx, |workspace, cx| workspace.undo_deletion(&session.0, cx));
        settle(cx, |_| {
            !deleted(&runtime, &session) && !crate::meeting::recovery::is_pending_deletion(&session)
        });
        drop(audio_guard);

        let reports = block_on(recovery_reply.receive()).unwrap();
        assert!(
            chunk_path.exists(),
            "orphan cleanup must revalidate deletion state and keep chunks restored by Undo"
        );
        assert!(
            has_marker(&runtime),
            "orphan cleanup must preserve the pending marker after Undo restores the note"
        );
        assert_eq!(reports.len(), 1);
        assert!(reports[0].result.is_err());

        block_on(
            runtime
                .submit({
                    let session = session.clone();
                    move |services| async move {
                        services
                            .executor
                            .execute(
                                "UPDATE sessions SET deleted_at = '2026-11-26T01:00:00.000Z' WHERE id = ?".into(),
                                vec![json!(session)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(())
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let confirmed_reports = block_on(
            runtime
                .service({
                    let runtime = runtime.clone();
                    let vault = vault.clone();
                    move |_| async move {
                        let resolver: crate::meeting::recovery::RecoveryResolver =
                            Arc::new(|_, _| Box::pin(async { Err(failure("unused")) }));
                        crate::meeting::recovery::recover_startup(
                            &runtime,
                            vault.to_path_buf(),
                            crate::meeting::retention::Activities::default(),
                            resolver,
                        )
                        .await
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(confirmed_reports.is_empty());
        assert!(!chunk_path.exists());
        assert!(!has_marker(&runtime));
        shut_down(&runtime, cx);
    }

    #[test]
    fn undo_during_startup_queues_unlocked_note_recovery_until_services_install() {
        use std::{collections::HashSet, path::PathBuf};

        use gpui::{ParentElement as _, Role, Styled as _, Window, div, px, size};

        use crate::{
            application::toasts::{self, Toasts},
            meeting::{
                MeetingServices,
                capture::{CAPTURE_TEST_LOCK, CaptureConfig, CaptureService, Phase, StartResolver},
                config::{CloudAccess, ProviderServices},
                model::Retention,
                playback::Playback,
                retention::session_directory,
            },
            ui::a11y::TestA11yWindow,
        };

        struct TestStorage(PathBuf);
        impl anlg_storage::StorageRuntime for TestStorage {
            fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
            fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
        }

        struct UndoToastHost {
            workspace: Entity<WorkspaceView>,
            toasts: Entity<Toasts>,
        }
        impl gpui::Render for UndoToastHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                div().size_full().child(self.toasts.clone())
            }
        }

        let _capture_lock = block_on(CAPTURE_TEST_LOCK.lock());
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();

        let window = TestA11yWindow::open(
            size(px(800.), px(600.)),
            {
                let runtime = runtime.clone();
                move |cx| {
                    cx.set_global(crate::i18n::LocaleState::default());
                    crate::application::lock::install_for_test(runtime, HashSet::new(), cx);
                }
            },
            {
                let runtime = runtime.clone();
                move |window, cx| {
                    let toasts = toasts::install(cx);
                    let workspace =
                        cx.new(|cx| WorkspaceView::new(LaneContext { runtime }, ready, window, cx));
                    UndoToastHost { workspace, toasts }
                }
            },
        );

        let wait_until = |done: &dyn Fn() -> bool| {
            for _ in 0..2000 {
                window.platform.dispatcher.run_until_parked();
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for queued Undo recovery");
        };

        wait_until(&|| {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });

        let vault = block_on(
            runtime
                .submit(|services| async move { Ok(services.vault.clone()) })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let restored_ok = block_on(
            runtime
                .create_note("Unlocked Recoverable".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let restored_fail = block_on(
            runtime
                .create_note("Unlocked Unrecoverable".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let confirmed_deleted = block_on(
            runtime
                .create_note("Confirmed Deleted".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;

        let started_ms: i64 = 1_764_149_234_123;
        for session in [&restored_ok, &restored_fail, &confirmed_deleted] {
            let transcript_id = uuid::Uuid::new_v4().to_string();
            let marker_key = format!("capture_lifecycle_pending:{}", session.0);
            let marker_value = json!({
                "version": 1,
                "sessionId": session,
                "transcriptId": transcript_id,
                "retainAudio": true,
                "startedAt": started_ms,
            })
            .to_string();
            block_on(
                runtime
                    .submit({
                        let session = session.clone();
                        move |services| async move {
                            services
                                .executor
                                .execute(
                                    "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)".into(),
                                    vec![json!(transcript_id), json!(session), json!(started_ms)],
                                )
                                .await
                                .map_err(failure)?;
                            services
                                .executor
                                .execute(
                                    "INSERT INTO app_settings (id, value_json) VALUES (?, ?)".into(),
                                    vec![json!(marker_key), json!(marker_value)],
                                )
                                .await
                                .map_err(failure)?;
                            Ok(())
                        }
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }

        let fail_dir = session_directory(&vault, &restored_fail).unwrap();
        let fail_partial = fail_dir
            .join("audio-recovery")
            .join(format!("{started_ms}-0-0.part"));
        std::fs::create_dir_all(fail_partial.parent().unwrap()).unwrap();
        std::fs::write(&fail_partial, b"unreadable-audio").unwrap();

        let has_marker = |session: &SessionId| {
            let key = format!("capture_lifecycle_pending:{}", session.0);
            let reply = runtime
                .submit(move |services| async move {
                    let rows = services
                        .executor
                        .execute(
                            "SELECT id FROM app_settings WHERE id = ?".into(),
                            vec![json!(key)],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(!rows.is_empty())
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };

        for session in [&restored_ok, &restored_fail, &confirmed_deleted] {
            window.update_view(|host, _, cx| {
                host.workspace.update(cx, |workspace, cx| {
                    workspace.delete_notes(std::slice::from_ref(session), false, cx);
                });
            });
        }
        wait_until(&|| {
            deleted(&runtime, &restored_ok)
                && deleted(&runtime, &restored_fail)
                && deleted(&runtime, &confirmed_deleted)
        });

        let deferred_reports = block_on(
            runtime
                .service({
                    let runtime = runtime.clone();
                    let vault = vault.clone();
                    move |_| async move {
                        let resolver: crate::meeting::recovery::RecoveryResolver =
                            Arc::new(|_, _| Box::pin(async { Err(failure("unused")) }));
                        crate::meeting::recovery::recover_startup(
                            &runtime,
                            vault.to_path_buf(),
                            crate::meeting::retention::Activities::default(),
                            resolver,
                        )
                        .await
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(deferred_reports.is_empty());

        for session in [&restored_ok, &restored_fail] {
            window.update_view(|host, _, cx| {
                host.workspace.update(cx, |workspace, cx| {
                    workspace.undo_deletion(&session.0, cx);
                });
            });
        }
        window.update_view(|host, _, cx| {
            host.workspace.update(cx, |workspace, cx| {
                workspace.confirm_deletion(&confirmed_deleted.0, cx);
            });
        });
        wait_until(&|| {
            !deleted(&runtime, &restored_ok)
                && !deleted(&runtime, &restored_fail)
                && !has_marker(&confirmed_deleted)
        });
        assert!(has_marker(&restored_ok));
        assert!(has_marker(&restored_fail));

        let providers = ProviderServices {
            runtime: runtime.clone(),
            api_url: "http://127.0.0.1:1".into(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Ok(CloudAccess {
                        access_token: "fixture-token".into(),
                        user_id: "fixture-owner".into(),
                        is_paid: true,
                    })
                })
            }),
            local: Arc::new(|_| Box::pin(async { Ok("http://127.0.0.1:1".into()) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let start_resolver: StartResolver = {
            let recovery = providers.recovery_resolver();
            Arc::new(move |session| {
                let recovery = recovery.clone();
                Box::pin(async move {
                    Ok(CaptureConfig {
                        params: anlg_listener_core::actors::SessionParams {
                            session_id: session.0.to_string(),
                            retain_audio: Some(true),
                            languages: Vec::new(),
                            onboarding: false,
                            transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                            model: "fixture-batch".into(),
                            base_url: "http://127.0.0.1:1".into(),
                            api_key: String::new(),
                            keywords: Vec::new(),
                            mic_device: None,
                            participant_human_ids: Vec::new(),
                            self_human_id: None,
                            speaker_assignments: Vec::new(),
                            capture_started_at_ms: None,
                            preserve_existing_archive: false,
                        },
                        provider: "fixture".into(),
                        retention: Retention::Forever,
                        memo: String::new(),
                        recovery: Some(recovery),
                        setup: None,
                        substituted: None,
                    })
                })
            })
        };
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(TestStorage(vault.to_path_buf())),
            start_resolver,
        )
        .unwrap();
        let meeting_services = MeetingServices {
            capture: capture.clone(),
            playback: Playback::spawn().unwrap(),
            vault: vault.to_path_buf(),
        };
        window.app.update(|cx| {
            cx.set_global(meeting_services.clone());
            cx.set_global(providers);
            crate::application::lock::resume_deferred_recoveries(cx);
        });

        let stop_capture = || {
            let _ = block_on(capture.stop().unwrap());
            for _ in 0..200 {
                if matches!(
                    capture.take_update(u64::MAX).phase,
                    Phase::Idle | Phase::Failed
                ) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        wait_until(&|| !has_marker(&restored_ok));
        block_on(capture.start(restored_ok.clone()).unwrap())
            .unwrap()
            .expect("recording must succeed after queued Undo recovery completes");
        stop_capture();

        wait_until(&|| {
            window
                .draw_tree()
                .try_find(Role::Button, "Discard")
                .is_some()
        });
        let tree = window.draw_tree();
        assert!(tree.try_find(Role::Button, "Dismiss").is_none());
        let discard_buttons: Vec<_> = tree
            .all()
            .into_iter()
            .filter(|node| node.role() == Role::Button && node.label() == "Discard")
            .collect();
        assert_eq!(
            discard_buttons.len(),
            1,
            "only the unrecoverable restored note should show Discard"
        );
        window.press(discard_buttons[0].id);
        wait_until(&|| !has_marker(&restored_fail));
        assert!(!fail_partial.exists());
        block_on(capture.start(restored_fail.clone()).unwrap())
            .unwrap()
            .expect("recording must succeed after discarding queued Undo recovery");
        stop_capture();

        drop(window);
        drop(meeting_services);
        drop(capture);
        block_on(runtime.shutdown()).unwrap();
    }
}
