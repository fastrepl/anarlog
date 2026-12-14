//! Shipping's delete with undo (`session/hooks/useDeleteSession.ts`,
//! `store/zustand/undo-delete.ts`, `sidebar/toast/undo-delete-toast.tsx`): a note is
//! tombstoned at once, an Undo toast restores it for five seconds, then its folder is removed.

use std::{sync::Arc, time::Duration};

use anlg_db_app::IgnoredCalendarItemKind;
use desktop_runtime::{Reply, Result, RuntimeHandle, SessionId};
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
    meeting::capture::Phase,
    note_window::NoteWindow,
    product::sharing::SharingCloud,
};

/// `UNDO_TIMEOUT_MS`.
pub const UNDO_TIMEOUT: Duration = Duration::from_secs(5);

const CHILD_TABLES: &[&str] = &[
    "session_documents",
    "transcripts",
    "session_participants",
    "session_tags",
    "action_items",
    "session_attachments",
];

/// Tombstones the note and its records with one timestamp so undo restores exactly them, and
/// hides its calendar event like shipping. `None` when the note was already deleted.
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

/// Clears only the rows this deletion tombstoned.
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

/// `finalizeSessionDeletion`: once undo has expired, removes the deleted note's folder and any
/// orphaned interrupted-capture marker.
fn finalize(
    runtime: &RuntimeHandle,
    id: SessionId,
    clear_recovery_marker: bool,
) -> Result<Reply<()>> {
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
            return Ok(());
        }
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
    })
}

/// Notes deleted together, restored together by one Undo.
pub(super) struct Pending {
    key: Arc<str>,
    notes: Vec<(SessionId, Arc<str>)>,
    recovery_holds: Vec<(SessionId, crate::meeting::recovery::PendingDeletionHold)>,
    title: Arc<str>,
    batch: bool,
    _timeout: Task<()>,
}

impl Pending {
    fn toast_id(key: &str) -> String {
        format!("undo-delete:{key}")
    }

    fn label(&self, cx: &App) -> String {
        if self.batch {
            let count = self.notes.len();
            let count_str = count.to_string();
            let note_label = if count == 1 {
                crate::i18n::t("note", cx)
            } else {
                crate::i18n::t("notes", cx)
            };
            crate::i18n::tf(
                "{0} {noteLabel} deleted",
                &[("0", count_str.as_str()), ("noteLabel", note_label)],
                cx,
            )
        } else if self.title.trim().is_empty() {
            crate::i18n::tf(
                "{title} deleted",
                &[("title", crate::i18n::t("Untitled", cx))],
                cx,
            )
        } else {
            crate::i18n::tf("{title} deleted", &[("title", self.title.as_ref())], cx)
        }
    }
}

impl WorkspaceView {
    /// Shipping's single delete: no confirmation, an Undo toast instead. Edits still waiting
    /// on the save debounce are saved first, with every note in the deletion read-only
    /// meanwhile: the tombstone rejects later saves, and Undo would restore the older body.
    pub(super) fn delete_notes(&mut self, ids: &[SessionId], batch: bool, cx: &mut Context<Self>) {
        let ids = self.not_deleting(ids);
        if ids.is_empty() {
            return;
        }
        let flushes = self.flush_drafts(&ids, cx);
        if flushes.is_empty() {
            self.tombstone(&ids, batch, cx);
            return;
        }
        let hold = NoteHolds::hold(ids.clone(), cx);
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
                if saved {
                    this.tombstone(&ids, batch, cx);
                } else {
                    toasts::error(
                        "Could not save this note's latest edits, so it was not deleted.",
                        cx,
                    );
                }
            });
            // After the tombstone, so an edit typed from here on cannot land before it.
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
                    .any(|pending| pending.notes.iter().any(|(pending, _)| pending == *id))
            })
            .cloned()
            .collect()
    }

    /// Starts saving the notes' drafts in this window and in their note windows.
    fn flush_drafts(&mut self, ids: &[SessionId], cx: &mut Context<Self>) -> Vec<Flush> {
        let notes = self.notes(cx);
        let dirty_memos: Vec<_> = notes
            .iter()
            .filter_map(|note| note.read(cx).dirty_memo(cx))
            .collect();
        let mut flushes = Vec::new();
        for note in notes {
            flushes.extend(note.update(cx, |note, cx| note.flush_drafts(ids, &dirty_memos, cx)));
        }
        flushes
    }

    fn flush_summary_renames(&mut self, ids: &[SessionId], cx: &mut Context<Self>) -> Vec<Flush> {
        let mut flushes = Vec::new();
        for note in self.notes(cx) {
            flushes.extend(note.update(cx, |note, cx| note.flush_summary_renames(ids, cx)));
        }
        flushes
    }

    /// The note in this window and those in note windows.
    fn notes(&self, cx: &App) -> Vec<Entity<NoteView>> {
        let windows = cx.windows().into_iter().filter_map(|window| {
            window
                .downcast::<NoteWindow>()
                .and_then(|window| window.read(cx).ok().map(|view| view.note()))
        });
        std::iter::once(self.note.clone()).chain(windows).collect()
    }

    fn tombstone(&mut self, ids: &[SessionId], batch: bool, cx: &mut Context<Self>) {
        // A repeat delete may have started while the drafts saved.
        let ids = self.not_deleting(ids);
        if ids.is_empty() {
            return;
        }
        // Not the polled marker: it can be stale, and a deleted note's start can still be queued.
        let capturing = cx
            .try_global::<crate::meeting::MeetingServices>()
            .is_some_and(|services| {
                let phase = services.capture.take_update(u64::MAX).phase;
                !matches!(phase, Phase::Idle | Phase::Failed)
            });
        if capturing {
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
        let title = ids
            .first()
            .and_then(|id| self.note_title(id))
            .unwrap_or_default();
        let tombstone: Arc<str> = chrono::Utc::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
        let recovery_holds = ids
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    crate::meeting::recovery::PendingDeletionHold::acquire(id),
                )
            })
            .collect();
        let replies = ids
            .iter()
            .map(|id| soft_delete(&self.runtime, id.clone(), tombstone.clone()))
            .collect::<Vec<_>>();
        let notes = ids
            .iter()
            .map(|id| (id.clone(), tombstone.clone()))
            .collect();
        let key: Arc<str> = if batch {
            uuid::Uuid::new_v4().to_string().into()
        } else {
            ids[0].0.clone()
        };
        self.forget_sessions(&ids.clone().into(), cx);
        self.add_deletion(key.clone(), notes, recovery_holds, title, batch, cx);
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
                    // Already deleted elsewhere: nothing to undo.
                    Ok(None) => skipped.push(id),
                    Err(_) => failed.push(id),
                }
            }
            if failed.is_empty() && skipped.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.drop_from_deletion(&key, failed.iter().chain(&skipped), cx);
                if !failed.is_empty() {
                    toasts::error(
                        crate::i18n::t("Could not delete this note. Please try again.", cx),
                        cx,
                    );
                    if let Some(id) = failed.iter().find(|id| open.contains(id)) {
                        this.open_session(id.clone(), cx);
                    }
                    this.reload(cx);
                }
            });
        })
        .detach();
    }

    fn note_title(&self, id: &SessionId) -> Option<Arc<str>> {
        self.page
            .as_ref()
            .and_then(|page| page.items.iter().find(|item| &item.id == id))
            .map(|item| item.title.clone())
            .or_else(|| self.titles.get(id).cloned())
    }

    /// Drops deleted notes from tabs, history and caches, like `invalidateResource`.
    pub(super) fn forget_sessions(&mut self, ids: &Arc<[SessionId]>, cx: &mut Context<Self>) {
        let previous = self.current_route();
        self.navigation.remove_sessions(ids);
        self.note
            .update(cx, |note, cx| note.remove_sessions(ids, cx));
        for id in ids.iter() {
            self.titles.remove(id);
            self.title_order.retain(|cached| cached != id);
            self.dirty.remove(id);
        }
        cx.emit(WorkspaceEvent::SessionsDeleted(ids.clone()));
        if self.current_route() != previous
            && let Route::Session(id) = self.current_route()
        {
            self.note.update(cx, |note, cx| note.open(id, cx));
        }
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
        self.sync_route(cx);
        cx.notify();
    }

    fn add_deletion(
        &mut self,
        key: Arc<str>,
        notes: Vec<(SessionId, Arc<str>)>,
        recovery_holds: Vec<(SessionId, crate::meeting::recovery::PendingDeletionHold)>,
        title: Arc<str>,
        batch: bool,
        cx: &mut Context<Self>,
    ) {
        let toast_id = Pending::toast_id(&key);
        // The toast's timer holds while the pointer rests on it, and so does the deletion.
        let timeout = {
            let key = key.clone();
            let toast_id = toast_id.clone();
            cx.spawn(async move |this, cx| {
                let mut wait = UNDO_TIMEOUT;
                while !wait.is_zero() {
                    cx.background_executor().timer(wait).await;
                    // A held toast's time left stays put, so the check backs off.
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
            notes,
            recovery_holds,
            title,
            batch,
            _timeout: timeout,
        };
        let view = cx.entity().downgrade();
        toasts::show(
            toasts::Toast::info(pending.label(cx))
                .id(toast_id)
                .duration(UNDO_TIMEOUT)
                .dismissible(false)
                .action(crate::i18n::t("Undo", cx), move |_, cx| {
                    let _ = view.update(cx, |this, cx| this.undo_deletion(&key, cx));
                }),
            cx,
        );
        self.deletions.push(pending);
    }

    fn take_deletion(&mut self, key: &str, cx: &mut Context<Self>) -> Option<Pending> {
        let index = self
            .deletions
            .iter()
            .position(|pending| pending.key.as_ref() == key)?;
        let pending = self.deletions.remove(index);
        toasts::dismiss(&Pending::toast_id(&pending.key), cx);
        Some(pending)
    }

    fn drop_from_deletion<'a>(
        &mut self,
        key: &str,
        ids: impl Iterator<Item = &'a SessionId>,
        cx: &mut Context<Self>,
    ) {
        let ids = ids.collect::<Vec<_>>();
        if let Some(pending) = self
            .deletions
            .iter_mut()
            .find(|pending| pending.key.as_ref() == key)
        {
            pending.notes.retain(|(id, _)| !ids.contains(&id));
            pending.recovery_holds.retain(|(id, _)| !ids.contains(&id));
            if pending.notes.is_empty() {
                self.take_deletion(key, cx);
            }
        }
    }

    /// The Undo action: restores the group and reopens its first note.
    fn undo_deletion(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(pending) = self.take_deletion(key, cx) else {
            return;
        };
        let restores = pending
            .notes
            .iter()
            .map(|(id, tombstone)| restore(&self.runtime, id.clone(), tombstone.clone()))
            .collect::<Vec<_>>();
        cx.spawn(async move |this, cx| {
            let mut remaining = pending.notes.clone();
            let mut restored = Vec::new();
            let mut recovery_holds = pending.recovery_holds;
            for reply in restores {
                if async { reply?.receive().await }.await.is_err() {
                    break;
                }
                let (id, _) = remaining.remove(0);
                restored.push(id);
            }
            let _ = this.update(cx, |this, cx| {
                if !restored.is_empty() {
                    this.open_session(pending.notes[0].0.clone(), cx);
                }
                if !remaining.is_empty() {
                    let remaining_ids: Vec<_> =
                        remaining.iter().map(|(id, _)| id.clone()).collect();
                    recovery_holds.retain(|(id, _)| remaining_ids.contains(id));
                    toasts::error(crate::i18n::t("Could not restore deleted note", cx), cx);
                    this.add_deletion(
                        pending.key.clone(),
                        remaining,
                        recovery_holds,
                        pending.title.clone(),
                        pending.batch,
                        cx,
                    );
                } else {
                    drop(recovery_holds);
                }
                for id in restored {
                    crate::application::lock::resume_deferred_recovery(id, cx);
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    fn confirm_deletion(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(pending) = self.take_deletion(key, cx) else {
            return;
        };
        let ids = pending
            .notes
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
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
                finalize(&self.runtime, id.clone(), !capture_active)
            })
            .collect::<Vec<_>>();
        // After the folders, like shipping; a failure never undoes the local deletion.
        let revoked = cx
            .try_global::<SharingCloud>()
            .map(|cloud| cloud.0.revoke_deleted_shares(ids));
        cx.spawn(async move |_, cx| {
            for reply in finalized {
                // Like shipping, a leftover folder is only logged.
                if let Err(error) = async { reply?.receive().await }.await {
                    tracing::warn!(%error, "deleted note folder was not removed");
                }
            }
            if let Some(revoked) = revoked
                && let Err(error) = async { revoked?.receive().await }.await
            {
                tracing::warn!(%error, "deleted note's shared link was not removed");
                // The link outlives its note, and nothing else in the app shows it, so it stays.
                cx.update(|cx| {
                    toasts::show(
                        toasts::Toast::warning(
                            "Note deleted, but its shared link could not be removed.",
                        )
                        .id("shared-link-removal-failed")
                        .sticky(),
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    /// Quitting ends every undo window so no deleted note keeps its folder.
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

    pub(super) fn request_delete_selected(
        &mut self,
        ids: Arc<[SessionId]>,
        cx: &mut Context<Self>,
    ) {
        if !ids.is_empty() {
            self.confirm_delete = Some(ids);
            cx.notify();
        }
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
    use gpui::{AppContext as _, VisualTestContext};
    use serde_json::json;

    use super::*;
    use crate::{
        contracts::{EditorInit, LaneContext},
        editor::EditorPane,
    };

    // Saves and the tombstone run on the runtime's threads; allow for a loaded CI machine.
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

    /// Shuts the runtime down while GPUI's foreground tasks keep running. Blocking this thread on
    /// the drain can deadlock when it waits on work those tasks finish, so a hang fails instead.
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

    /// A ready runtime and the main window's workspace.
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

    /// The note's memo editor, once its document has loaded.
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

    /// Types into the editor and reports whether it took the edit.
    fn type_into(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) -> bool {
        editor.update_in(cx, |editor, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(editor, None, " and more", window, cx)
        });
        editor.read_with(cx, |editor, _| editor.is_dirty())
    }

    /// Opens the note in the main window with an unsaved edit.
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

    /// Deleting a note within the save debounce of an edit lost the edit: its save ran after
    /// the tombstone and was rejected, so Undo restored the older body.
    #[gpui::test]
    fn deleting_a_note_saves_its_pending_edit_first(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let editor = edit_open_note(&runtime, &workspace, &open, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&session), false, cx)
        });
        // Typing while that edit saves once slipped in and then missed the tombstone.
        type_into(&editor, cx);
        settle(cx, |_| deleted(&runtime, &session));
        assert!(
            !editor.read_with(cx, |editor, _| editor.is_dirty()),
            "no edit may be left behind the tombstone"
        );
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

    /// A deletion finished on its own clock while the Undo toast's timer was held, so the
    /// note could be gone by the time a resting pointer clicked Undo.
    #[gpui::test]
    fn undo_still_restores_a_note_after_its_toast_was_held(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let toasts = cx.update(|_, cx| crate::application::toasts::install(cx));
        let open = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        // Hiding the stack holds its timers the way a resting pointer does.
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

    /// A batch deletion held only its notes with unsaved edits: a clean one took an edit while
    /// another's saved, and the tombstone then rejected that edit's save.
    #[gpui::test]
    fn a_batch_deletion_holds_its_clean_notes_too(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace(cx);
        let edited = block_on(runtime.create_note("Draft".into()).unwrap().receive()).unwrap();
        let clean = block_on(runtime.create_note("Clean".into()).unwrap().receive()).unwrap();
        let editor = edit_open_note(&runtime, &workspace, &edited, cx);
        // The clean note is open elsewhere, as in a note window.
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

    /// An editor created during a deletion's save, such as a summary shown meanwhile, was not
    /// held, so its edits missed the deletion's flushes.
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

    /// When deletions overlapped, the first to finish thawed the other's notes while that one
    /// still saved their drafts.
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
        // Start an in-flight rename, then change the title again right before deleting.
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

        // Releasing a deletion hold replays summary headings whose save completed while held.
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

        // Move focus off the summary editor so external sync updates rebase instead of deferring.
        workspace.update_in(cx, |_, window, cx| {
            cx.focus_handle().focus(window, cx);
        });
        cx.run_until_parked();

        // An external rebase updates the displayed summary body without replacing the pending save base.
        // `EditorPane::remote_revision` deduplicates by millisecond-precision `updated_at`;
        // advance past the saved millisecond so the external save always rebases the display.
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

        // Switch away so the brief streams in the background, then delete the original note.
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

        // Switch the main workspace away while the brief job stays alive in the background.
        workspace.update(cx, |workspace, cx| {
            workspace.open_session(other_id.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.note.read(cx).session_id() == Some(&other_id)
            })
        });

        // Open the same note in a standalone window with a newer unsaved draft.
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

        // Concurrent startup recovery must defer cleanup while the Undo window is open.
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

        // Hold the per-session audio lock so startup recovery observes DeletedSession and pauses
        // right before discard_orphaned runs, then Undo restores the note and drops its hold.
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

        // Confirmed deletions with no active Undo hold still clean up silently on restart.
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

        // Delete all three unlocked notes while startup recovery is running and before
        // MeetingServices installs.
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

        // Undo two unlocked notes and confirm deletion of the third BEFORE MeetingServices installs.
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

        // Now install MeetingServices + ProviderServices and run the post-startup deferred pass.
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

        // The recoverable unlocked note completes recovery and unblocks recording.
        wait_until(&|| !has_marker(&restored_ok));
        block_on(capture.start(restored_ok.clone()).unwrap())
            .unwrap()
            .expect("recording must succeed after queued Undo recovery completes");
        stop_capture();

        // The unrecoverable unlocked note gets a non-dismissible Discard toast; discarding clears
        // its marker and unblocks recording.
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
