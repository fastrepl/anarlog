use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use desktop_runtime::{
    CancellationToken, DocumentId, RenameSession, Reply, Result, RuntimeHandle, ServiceError,
    SessionId,
};
use futures::{
    FutureExt,
    future::{Either, select},
};
use gpui::{
    AnyElement, AnyView, BoxShadow, ClickEvent, Context, Entity, FocusHandle, Focusable, Hsla,
    KeyDownEvent, KeyboardButton, Keystroke, MouseButton, MouseDownEvent, ScrollHandle,
    SharedString, Subscription, Window, anchored, deferred, div, point, prelude::*, px, rgb,
};
use serde_json::{Value, json};

use super::{NoteEvent, NoteTab, NoteView, SessionMode, current_tab, icon, is_dark};
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant};
use crate::{
    chat::{note_width, state::distance_to_now},
    contracts::LaneContext,
    editor::EditorPane,
    ui::theme::{MEDIUM, Theme, radius},
};

const CONFLICTS_SQL: &str = "SELECT c.id, c.field_name, c.edited_at_ms, c.value_json,
    c.created_at, c.resolved_at,
    c.writer_id = (SELECT writer_id FROM e2ee_local_device WHERE id = 'local') AS from_here
  FROM e2ee_field_conflicts c
  WHERE c.resolved_at IS NULL
    AND ((c.table_name = 'session_documents' AND c.field_name = 'body'
        AND (c.row_id = ?1
          OR c.row_id IN (SELECT id FROM session_documents WHERE session_id = ?1 AND kind = 'note')))
      OR (c.table_name = 'sessions' AND c.field_name = 'title' AND c.row_id = ?1))
  ORDER BY c.created_at DESC, c.id DESC";

const DISMISSED_SQL: &str = "SELECT c.id, c.field_name, c.edited_at_ms, c.value_json,
    c.created_at, c.resolved_at,
    c.writer_id = (SELECT writer_id FROM e2ee_local_device WHERE id = 'local') AS from_here
  FROM e2ee_field_conflicts c
  WHERE c.resolved_at IS NOT NULL
    AND c.table_name = 'session_documents' AND c.field_name = 'body'
    AND (c.row_id = ?1
      OR c.row_id IN (SELECT id FROM session_documents WHERE session_id = ?1 AND kind = 'note'))
  ORDER BY c.created_at DESC, c.id DESC
  LIMIT 50";

const CURRENT_SQL: &str = "SELECT title,
    (SELECT body FROM session_documents
      WHERE session_id = ?1 AND kind = 'note' AND deleted_at IS NULL
      ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, created_at, id LIMIT 1) AS body
  FROM sessions WHERE id = ?1";

const VERSIONS_SQL: &str = "SELECT id, body, body_format, source, created_at
  FROM session_document_versions
  WHERE document_id = ?1
    OR document_id IN (SELECT id FROM session_documents WHERE session_id = ?1 AND kind = 'note')
  ORDER BY created_at DESC, id DESC LIMIT 50";

const PREVIEW_LENGTH: usize = 160;
const REPEATED_PRESS: Duration = Duration::from_millis(400);
const HELD_KEY_GAP: Duration = Duration::from_millis(100);

const VERSION_CHANGED: &str =
    "Something was changed or deleted in the meantime. Check it, then try again.";

#[derive(Clone, Debug, PartialEq)]
struct Conflict {
    id: Arc<str>,
    title: bool,
    at_ms: i64,
    arrived_ms: i64,
    value: Arc<str>,
    body_format: Arc<str>,
    from_here: bool,
    resolved: bool,
    redundant: bool,
}

#[derive(Default)]
struct Resolved {
    handled: Vec<Conflict>,
    note: Option<Result<Value>>,
}

impl Conflict {
    fn is_version(&self, id: &str, title: bool, value: &str) -> bool {
        self.id.as_ref() == id && self.title == title && self.value.as_ref() == value
    }

    fn is_in(&self, note: &Value) -> bool {
        note[if self.title { "title" } else { "body" }]
            .as_str()
            .is_some_and(|current| {
                already_in_note(&self.value, current, self.title, &self.body_format)
            })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    id: Arc<str>,
    label: &'static str,
    at_ms: i64,
    body: Arc<str>,
    body_format: Arc<str>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum VersionOperation {
    #[default]
    Idle,
    ResolvingConflicts {
        generation: u64,
        session: SessionId,
    },
    RestoringTitleConflict {
        generation: u64,
        session: SessionId,
    },
    RestoringBodyConflict {
        generation: u64,
        session: SessionId,
    },
    RestoringHistory {
        generation: u64,
        session: SessionId,
    },
}

impl VersionOperation {
    pub(super) fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn matches(&self, generation: u64, session: &SessionId) -> bool {
        match self {
            Self::Idle => false,
            Self::ResolvingConflicts {
                generation: current,
                session: target,
            }
            | Self::RestoringTitleConflict {
                generation: current,
                session: target,
            }
            | Self::RestoringBodyConflict {
                generation: current,
                session: target,
            }
            | Self::RestoringHistory {
                generation: current,
                session: target,
            } => *current == generation && target == session,
        }
    }
}

#[derive(Default)]
pub(super) struct Versions {
    conflicts: Vec<Conflict>,
    current: Value,
    viewing: Option<Viewing>,
    cancel: CancellationToken,
    memo_conflict: bool,
    memo_observer: Option<Subscription>,
    operation: VersionOperation,
    next_generation: u64,
    history: Option<History>,
    banner: Option<ConflictBanner>,
    pressed: Option<ConflictPress>,
    listed_at_key_press: Vec<Conflict>,
    listed_at_mouse_press: Vec<Conflict>,
    replaced: Option<Instant>,
}

struct ConflictPress {
    key: Option<&'static str>,
    settled: Option<Instant>,
    released: Option<Instant>,
    away: bool,
    awaits_release: bool,
}

fn conflict_key(key: &str) -> Option<&'static str> {
    match key {
        "enter" => Some("enter"),
        "space" | "nobreakspace" => Some("space"),
        _ => None,
    }
}

struct ConflictBanner {
    conflicts: Vec<(u64, u64)>,
    stops: [FocusHandle; 3],
    return_focus: Option<FocusHandle>,
}

impl Versions {
    pub(super) fn is_busy(&self) -> bool {
        self.operation.is_busy()
    }

    pub(super) fn is_restoring_title(&self) -> bool {
        matches!(
            self.operation,
            VersionOperation::RestoringTitleConflict { .. }
        )
    }

    fn begin(&mut self, build: impl FnOnce(u64) -> VersionOperation) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.operation = build(generation);
        generation
    }

    fn finish(&mut self, generation: u64, session: &SessionId) -> bool {
        if !self.operation.matches(generation, session) {
            return false;
        }
        self.operation = VersionOperation::Idle;
        true
    }

    fn mark_redundant(&mut self) {
        for conflict in &mut self.conflicts {
            conflict.redundant = conflict.is_in(&self.current);
        }
    }

    fn kept(&self) -> impl Iterator<Item = &Conflict> {
        self.conflicts
            .iter()
            .filter(|conflict| !conflict.resolved && !conflict.redundant)
    }

    fn forget(&mut self, handled: &[Conflict]) {
        self.conflicts.retain(|listed| {
            !handled
                .iter()
                .any(|version| version.is_version(&listed.id, listed.title, &listed.value))
        });
    }

    fn settle_viewing(&mut self, id: &str) {
        if let Some(viewing) = &mut self.viewing {
            viewing.title.take_if(|conflict| conflict.id.as_ref() == id);
            viewing
                .body
                .take_if(|(conflict, _)| conflict.id.as_ref() == id);
            if viewing.title.is_none() && viewing.body.is_none() {
                self.viewing = None;
            }
        }
    }

    fn take_listed_at_press(&mut self, event: &ClickEvent) -> Vec<Conflict> {
        std::mem::take(match event {
            ClickEvent::Keyboard(_) => &mut self.listed_at_key_press,
            _ => &mut self.listed_at_mouse_press,
        })
    }

    pub(super) fn reset(&mut self) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        if let Some(history) = self.history.take() {
            history.cancel.cancel();
        }
        self.viewing = None;
        self.conflicts.clear();
        self.current = Value::Null;
        self.memo_conflict = false;
        self.memo_observer = None;
        self.operation = VersionOperation::Idle;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.banner = None;
        self.pressed = None;
        self.listed_at_key_press.clear();
        self.listed_at_mouse_press.clear();
        self.replaced = None;
    }
}

struct Viewing {
    title: Option<Conflict>,
    body: Option<(Conflict, Entity<EditorPane>)>,
    copied: Option<Arc<str>>,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
}

struct History {
    rows: Vec<Value>,
    dismissed: Vec<Conflict>,
    entries: Vec<(Entry, SharedString)>,
    error: Option<String>,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    scroll: ScrollHandle,
    cancel: CancellationToken,
}

impl Drop for Versions {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(history) = &self.history {
            history.cancel.cancel();
        }
    }
}

impl NoteView {
    pub(super) fn watch_conflicts(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.versions.reset();
        let cancel = self.versions.cancel.clone();
        watch_rows(
            &self.runtime,
            CONFLICTS_SQL,
            vec![json!(id)],
            cancel.clone(),
            cx,
            |this, rows, cx| {
                if let Ok(rows) = rows {
                    let mut conflicts: Vec<_> = rows.iter().filter_map(conflict).collect();
                    conflicts.sort_by_key(|conflict| std::cmp::Reverse(conflict.at_ms));
                    this.versions.conflicts = conflicts;
                    this.versions.mark_redundant();
                    this.refresh_history(cx);
                    cx.notify();
                }
            },
        );
        watch_rows(
            &self.runtime,
            CURRENT_SQL,
            vec![json!(id)],
            cancel,
            cx,
            |this, rows, cx| {
                if let Ok(rows) = rows {
                    this.versions.current = rows.into_iter().next().unwrap_or_default();
                    this.versions.mark_redundant();
                    cx.notify();
                }
            },
        );
    }

    pub(super) fn observe_memo(&mut self, content: &AnyView, cx: &mut Context<Self>) {
        let Ok(editor) = content.clone().downcast::<EditorPane>() else {
            return;
        };
        self.versions.memo_conflict = editor.read(cx).save_conflict();
        self.versions.memo_observer = Some(cx.observe(&editor, |this, editor, cx| {
            this.sync_opened_meeting(cx);
            let conflict = editor.read(cx).save_conflict();
            if conflict != this.versions.memo_conflict || editor.read(cx).load_failed() {
                this.versions.memo_conflict = conflict;
                cx.notify();
            }
            if this.is_conflict_banner_outdated(cx) {
                cx.notify();
            }
        }));
    }

    pub(super) fn memo(&self) -> Option<Entity<EditorPane>> {
        self.content.clone()?.downcast::<EditorPane>().ok()
    }

    pub(super) fn conflicted_editors(&self, cx: &gpui::App) -> Vec<Entity<EditorPane>> {
        self.memo()
            .into_iter()
            .chain(
                self.summary_editors
                    .values()
                    .map(|summary| summary.editor.clone()),
            )
            .filter(|editor| editor.read(cx).save_conflict())
            .collect()
    }

    pub(super) fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.current else {
            return;
        };
        let cancel = CancellationToken::new();
        let focus = cx.focus_handle();
        self.versions.history = Some(History {
            rows: Vec::new(),
            dismissed: Vec::new(),
            entries: Vec::new(),
            error: None,
            focus: focus.clone(),
            return_focus: window.focused(cx),
            scroll: ScrollHandle::new(),
            cancel: cancel.clone(),
        });
        focus.focus(window, cx);
        watch_rows(
            &self.runtime,
            DISMISSED_SQL,
            vec![json!(session.summary.id)],
            cancel.clone(),
            cx,
            |this, rows, cx| {
                if let (Some(history), Ok(rows)) = (&mut this.versions.history, rows) {
                    history.dismissed = rows.iter().filter_map(conflict).collect();
                    this.refresh_history(cx);
                }
            },
        );
        watch_rows(
            &self.runtime,
            VERSIONS_SQL,
            vec![json!(session.summary.id)],
            cancel,
            cx,
            |this, rows, cx| {
                if let (Some(history), Ok(rows)) = (&mut this.versions.history, rows) {
                    history.rows = rows;
                    this.refresh_history(cx);
                }
            },
        );
        cx.notify();
    }

    fn refresh_history(&mut self, cx: &mut Context<Self>) {
        let open = &self.versions.conflicts;
        if let Some(history) = &mut self.versions.history {
            let conflicts: Vec<_> = open.iter().chain(&history.dismissed).cloned().collect();
            history.entries = entries(&conflicts, &history.rows)
                .into_iter()
                .map(|entry| {
                    let preview = preview(&entry.body, &entry.body_format);
                    (entry, preview.into())
                })
                .collect();
            cx.notify();
        }
    }

    fn close_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = self.versions.history.take() {
            history.cancel.cancel();
            if let Some(focus) = history.return_focus {
                focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn version_conflicts_len(&self) -> usize {
        self.versions
            .conflicts
            .iter()
            .filter(|conflict| !conflict.resolved)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn keep_this_version_for_test(&mut self, cx: &mut Context<Self>) {
        self.keep_this_version(self.versions.conflicts.clone(), cx);
    }

    fn keep_this_version(&mut self, listed: Vec<Conflict>, cx: &mut Context<Self>) {
        if self.versions.is_busy() || self.is_writers_paused_or_closing() {
            return;
        }
        for editor in self.conflicted_editors(cx) {
            editor.update(cx, |editor, cx| editor.keep_draft(cx));
        }
        self.dismiss_versions(listed, cx);
    }

    fn dismiss_versions(&mut self, listed: Vec<Conflict>, cx: &mut Context<Self>) {
        if listed.is_empty() || self.versions.is_busy() || self.is_writers_paused_or_closing() {
            return;
        }
        let Some(session) = &self.current else {
            return;
        };
        let session_id = session.summary.id.clone();
        let seen = self.versions.current.clone();
        let reply = resolve_listed(&self.runtime, session_id.clone(), listed);
        self.run_conflict_action(
            move |generation| VersionOperation::ResolvingConflicts {
                generation,
                session: session_id,
            },
            async move { reply?.receive().await },
            move |versions, resolved| {
                versions.viewing = None;
                versions.forget(&resolved.handled);
                let (note, result) = match resolved.note {
                    None => return Ok(()),
                    Some(Ok(note)) => (note, Ok(())),
                    Some(Err(error)) => (Value::Null, Err(error)),
                };
                if versions.current == seen {
                    versions.current = note;
                    versions.mark_redundant();
                }
                result
            },
            cx,
        );
    }

    fn use_other_version(&mut self, cx: &mut Context<Self>) {
        if self.versions.is_busy() || self.is_writers_paused_or_closing() {
            return;
        }
        if let Some(editor) = self.conflicted_editors(cx).into_iter().next() {
            editor.update(cx, |editor, cx| editor.use_external(cx));
            return;
        }
        let newest = self.versions.kept().next().cloned();
        if let Some(conflict) = newest {
            self.restore_version(conflict, cx);
        }
    }

    pub(super) fn view_kept_version(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_tab(super::NoteTab::Memos, cx);
        let memo = self.memo();
        let title = self
            .versions
            .kept()
            .find(|conflict| conflict.title)
            .cloned();
        let body = self
            .versions
            .kept()
            .find(|conflict| !conflict.title)
            .cloned();
        let body = body.and_then(|conflict| {
            match EditorPane::stored_document(conflict.value.clone(), &conflict.body_format) {
                Ok(document) => {
                    let context = LaneContext {
                        runtime: self.runtime.clone(),
                    };
                    let return_focus = cx.focus_handle();
                    let preview = cx.new(|cx| match &memo {
                        Some(memo) => EditorPane::preview_of(memo, document, window, cx),
                        None => {
                            EditorPane::external(context, document, true, return_focus, window, cx)
                        }
                    });
                    Some((conflict, preview))
                }
                Err(_) => {
                    self.report(crate::i18n::tf_resolved(
                        "Could not show the other version: {error}",
                        &[(
                            "error",
                            crate::i18n::t(
                                "This version of Anarlog can't read it. Updating Anarlog may help.",
                                cx,
                            ),
                        )],
                        cx,
                    ));
                    None
                }
            }
        });
        if title.is_some() || body.is_some() {
            let focus = cx.focus_handle();
            self.versions.viewing = Some(Viewing {
                title,
                body,
                copied: None,
                focus: focus.clone(),
                return_focus: window.focused(cx),
            });
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn dismiss_kept_version(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewing) = self.versions.viewing.take() {
            if let Some(focus) = viewing.return_focus {
                focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn close_kept_version(&mut self, cx: &mut Context<Self>) {
        if self.versions.viewing.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn is_viewing_kept_version(&self) -> bool {
        self.versions.viewing.is_some()
    }

    fn copy_kept_version(&mut self, title: bool, cx: &mut Context<Self>) {
        let Some(viewing) = &mut self.versions.viewing else {
            return;
        };
        if title {
            let Some(conflict) = &viewing.title else {
                return;
            };
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(conflict.value.to_string()));
            viewing.copied = Some(conflict.id.clone());
        } else {
            let Some((conflict, preview)) = &viewing.body else {
                return;
            };
            preview.update(cx, |preview, cx| preview.copy_all(cx));
            viewing.copied = Some(conflict.id.clone());
        }
        cx.notify();
    }

    fn restore_version(&mut self, conflict: Conflict, cx: &mut Context<Self>) {
        if self.versions.is_busy() || self.is_writers_paused_or_closing() {
            return;
        }
        let Some(session) = &self.current else {
            return;
        };
        let runtime = self.runtime.clone();
        let restored = conflict.id.clone();
        let offered = still_offered(&runtime, session.summary.id.clone(), conflict.clone());
        if conflict.title {
            if self.has_unsaved_title(cx) || self.rename_state.is_reloading() {
                self.report((
                    "Save or restore your title before using the other version.".into(),
                    crate::i18n::SOURCE_LOCALE,
                ));
                cx.notify();
                return;
            }
            let rename = RenameSession {
                base: session.summary.clone(),
                title: conflict.value.clone(),
            };
            let shown = session.summary.id.clone();
            let session_id = shown.clone();
            let generation =
                self.versions
                    .begin(|generation| VersionOperation::RestoringTitleConflict {
                        generation,
                        session: shown.clone(),
                    });
            self.hold_title(cx);
            self.clear_message();
            cx.notify();
            cx.spawn(async move |this, cx| {
                let renamed = async {
                    offered.await?;
                    runtime.rename_session(rename)?.receive().await
                }
                .await;
                let resolved = match &renamed {
                    Ok(_) => {
                        async {
                            resolve_listed(&runtime, session_id, vec![conflict])?
                                .receive()
                                .await
                        }
                        .await
                    }
                    Err(_) => Ok(Resolved::default()),
                };
                let _ = this.update(cx, |this, cx| {
                    if this.session_id() != Some(&shown)
                        || !this.versions.finish(generation, &shown)
                    {
                        return;
                    }
                    this.hold_title(cx);
                    let error = match renamed {
                        Ok(session) => {
                            let session = Arc::new(session);
                            this.title.update(cx, |title, cx| {
                                title.set_text(session.summary.title.to_string(), cx)
                            });
                            this.current = Some(session.clone());
                            this.newer_session = None;
                            this.set_rename_state(super::RenameState::Idle);
                            cx.emit(NoteEvent::TitleUpdated(session));
                            this.versions.settle_viewing(&restored);
                            resolved
                                .map(|resolved| this.versions.forget(&resolved.handled))
                                .err()
                        }
                        Err(error) => Some(error),
                    };
                    if let Some(error) = error {
                        this.report(conflict_not_resolved(&error, cx));
                    }
                    this.settle_named_refresh(cx);
                    cx.notify();
                });
            })
            .detach();
        } else {
            let Some(memo) = self.memo() else {
                return;
            };
            let session_id = session.summary.id.clone();
            let restore = memo.update(cx, |memo, cx| {
                memo.restore_if(
                    async {
                        offered.await.map_err(|error| match error {
                            ServiceError::Conflict => VERSION_CHANGED.into(),
                            error => error.to_string(),
                        })
                    },
                    conflict.value.clone(),
                    conflict.body_format.clone(),
                    cx,
                )
            });
            let resolved_in = session_id.clone();
            self.run_conflict_action(
                move |generation| VersionOperation::RestoringBodyConflict {
                    generation,
                    session: session_id,
                },
                async move {
                    restore
                        .await
                        .map_err(|error| ServiceError::Failed(error.into()))?;
                    resolve_listed(&runtime, resolved_in, vec![conflict])?
                        .receive()
                        .await
                },
                move |versions, resolved| {
                    versions.settle_viewing(&restored);
                    versions.forget(&resolved.handled);
                    Ok(())
                },
                cx,
            );
        }
    }

    fn run_conflict_action<T: 'static>(
        &mut self,
        build_op: impl FnOnce(u64) -> VersionOperation,
        action: impl Future<Output = Result<T>> + 'static,
        done: impl FnOnce(&mut Versions, T) -> Result<()> + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(shown) = self.session_id().cloned() else {
            return;
        };
        let generation = self.versions.begin(build_op);
        self.clear_message();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = action.await;
            let _ = this.update(cx, |this, cx| {
                if this.session_id() != Some(&shown) || !this.versions.finish(generation, &shown) {
                    return;
                }
                if let Err(error) = result.and_then(|value| done(&mut this.versions, value)) {
                    this.report(conflict_not_resolved(&error, cx));
                }
                this.settle_named_refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn restore_entry(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.versions.is_busy() || self.is_writers_paused_or_closing() {
            return;
        }
        let Some(shown) = self.session_id().cloned() else {
            return;
        };
        let (Some(memo), Some(history)) = (self.memo(), &mut self.versions.history) else {
            return;
        };
        let Some((entry, _)) = history.entries.get(index).cloned() else {
            return;
        };
        history.error = None;
        let generation = self
            .versions
            .begin(|generation| VersionOperation::RestoringHistory {
                generation,
                session: shown.clone(),
            });
        let restore = memo.update(cx, |memo, cx| {
            memo.restore(entry.body, entry.body_format, cx)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = restore.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.session_id() != Some(&shown) || !this.versions.finish(generation, &shown) {
                    return;
                }
                match result {
                    Ok(()) => this.close_history(window, cx),
                    Err(error) => {
                        if let Some(history) = &mut this.versions.history {
                            history.error = Some(error);
                        }
                    }
                }
                this.settle_named_refresh(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_conflicts(&self, cx: &gpui::App) -> Vec<(u64, u64)> {
        let mut conflicts: Vec<_> = self
            .conflicted_editors(cx)
            .iter()
            .filter_map(|editor| editor.read(cx).conflicting_version())
            .collect();
        conflicts.sort_unstable();
        conflicts
    }

    pub(super) fn is_conflict_banner_outdated(&self, cx: &gpui::App) -> bool {
        self.versions
            .banner
            .as_ref()
            .is_some_and(|banner| banner.conflicts != self.save_conflicts(cx))
    }

    pub(super) fn sync_conflict_banner(
        &mut self,
        ready: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conflicts = if ready {
            self.save_conflicts(cx)
        } else {
            Vec::new()
        };
        for editor in self.editors() {
            editor.update(cx, |editor, _| {
                editor.set_shift_tab_leaves(!conflicts.is_empty())
            });
        }
        let ids =
            |conflicts: &[(u64, u64)]| conflicts.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        if let Some(banner) = &mut self.versions.banner {
            if ids(&banner.conflicts) == ids(&conflicts) {
                banner.conflicts = conflicts;
                return;
            }
        } else if conflicts.is_empty() {
            return;
        }
        let banner = (!conflicts.is_empty()).then(|| ConflictBanner {
            conflicts,
            stops: std::array::from_fn(|_| cx.focus_handle()),
            return_focus: None,
        });
        let now = cx.background_executor().now();
        if self.versions.banner.is_some()
            || self.versions.viewing.is_none() && self.versions.kept().next().is_some()
        {
            self.versions.replaced = Some(now);
        }
        let Some(settled) = std::mem::replace(&mut self.versions.banner, banner) else {
            return;
        };
        let text = self.focus_behind_banner(settled.return_focus, window, cx);
        if let Some(history) = &mut self.versions.history
            && let Some(focus) = &mut history.return_focus
            && settled.stops.contains(focus)
        {
            *focus = text.clone();
        }
        if settled.stops.iter().any(|stop| stop.is_focused(window)) {
            let press = self.versions.pressed.as_ref();
            let down = press.is_some_and(|press| press.released.is_none());
            if window.last_input_was_keyboard() && press.is_none_or(|press| press.settled.is_none())
            {
                self.versions.pressed = Some(ConflictPress {
                    key: None,
                    settled: Some(now),
                    released: (!down).then_some(now),
                    away: false,
                    awaits_release: false,
                });
            }
            text.focus(window, cx);
        }
    }

    fn focus_behind_banner(
        &self,
        origin: Option<FocusHandle>,
        window: &Window,
        cx: &gpui::App,
    ) -> FocusHandle {
        let active = self.mode == SessionMode::Active;
        let shown = match current_tab(self.view.as_ref(), active, &self.tabs()) {
            NoteTab::Summary(id) => self
                .summary_editors
                .get(&DocumentId(id))
                .map(|summary| summary.editor.focus_handle(cx)),
            NoteTab::Memos => match &self.versions.viewing {
                Some(viewing) => Some(viewing.focus.clone()),
                None => self.memo().map(|memo| memo.focus_handle(cx)),
            },
            NoteTab::Transcript => self
                .transcript
                .as_ref()
                .map(|transcript| transcript.focus_handle(cx)),
        };
        origin
            .into_iter()
            .chain(shown)
            .find(|focus| focus.is_rendered(window))
            .unwrap_or_else(|| self.title.focus_handle(cx))
    }

    pub(super) fn enter_conflict_banner(
        &mut self,
        stroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if stroke.key != "tab" || stroke.modifiers != gpui::Modifiers::shift() {
            return false;
        }
        let title = self.title.read(cx);
        let behind = self
            .editors()
            .iter()
            .filter(|editor| !editor.read(cx).is_composing())
            .map(|editor| editor.focus_handle(cx))
            .chain(
                self.transcript
                    .as_ref()
                    .map(|transcript| transcript.focus_handle(cx)),
            )
            .chain(
                title
                    .buffer
                    .marked
                    .is_none()
                    .then(|| title.focus_handle(cx)),
            )
            .find(|focus| focus.is_focused(window));
        let (Some(behind), Some(banner)) = (behind, &mut self.versions.banner) else {
            return false;
        };
        banner.return_focus = Some(behind);
        banner.stops[2].focus(window, cx);
        true
    }

    fn conflict_banner_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        let shift = stroke.modifiers == gpui::Modifiers::shift();
        if stroke.modifiers.modified() && !shift {
            return;
        }
        let Some(banner) = &mut self.versions.banner else {
            return;
        };
        let Some(index) = banner.stops.iter().position(|stop| stop.is_focused(window)) else {
            return;
        };
        let next = match stroke.key.as_str() {
            "tab" if shift => Some(index.saturating_sub(1)),
            "tab" => Some(index + 1),
            "escape" => None,
            _ => return,
        };
        cx.stop_propagation();
        if let Some(stop) = next.and_then(|index| banner.stops.get(index)) {
            stop.focus(window, cx);
            return;
        }
        let origin = banner.return_focus.take();
        self.focus_behind_banner(origin, window, cx)
            .focus(window, cx);
    }

    fn begin_conflict_press(&mut self, event: &KeyDownEvent, listed: &[Conflict]) {
        let key = match event.keystroke.key.as_str() {
            "enter" => "enter",
            "space" => "space",
            _ => return,
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        self.versions.listed_at_key_press = listed.to_vec();
        self.versions.pressed = Some(ConflictPress {
            key: Some(key),
            settled: None,
            released: None,
            away: false,
            awaits_release: false,
        });
    }

    pub(super) fn repeats_conflict_press(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = cx.background_executor().now();
        let on_banner = self
            .versions
            .banner
            .as_ref()
            .is_some_and(|banner| banner.stops.iter().any(|stop| stop.is_focused(window)));
        let Some(key) = conflict_key(&event.keystroke.key) else {
            self.versions.pressed.take_if(|press| {
                !on_banner
                    && (press.awaits_release || press.settled.is_none() || press.released.is_some())
            });
            return false;
        };
        let modified = event.keystroke.modifiers.modified();
        self.versions.pressed.take_if(|press| {
            let within =
                |at: Option<Instant>, limit| at.is_some_and(|at| now.duration_since(at) < limit);
            let down =
                press.released.is_none() && (on_banner || !press.away || press.awaits_release);
            let held = event.is_held || down || within(press.released, HELD_KEY_GAP);
            let again = (on_banner || press.key.is_none())
                && !modified
                && within(press.settled, REPEATED_PRESS);
            press.key.is_some_and(|pressed| pressed != key) || !held && !again
        });
        let Some(press) = &mut self.versions.pressed else {
            return false;
        };
        press.key = Some(key);
        press.released = None;
        press.away = false;
        press.awaits_release = false;
        true
    }

    pub(super) fn leave_conflict_press(&mut self) {
        if let Some(press) = &mut self.versions.pressed {
            press.away = true;
            press.awaits_release = cfg!(target_os = "linux")
                && press.key.is_some()
                && press.settled.is_some()
                && press.released.is_none();
        }
    }

    pub(super) fn release_conflict_press(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(press) = &mut self.versions.pressed
            && press
                .key
                .is_none_or(|pressed| Some(pressed) == conflict_key(key))
        {
            press.released = Some(cx.background_executor().now());
        }
    }

    fn settle_shown_conflicts(
        &mut self,
        shown: &[(u64, u64)],
        event: &ClickEvent,
        settle: impl FnOnce(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) {
        if self.save_conflicts(cx) != shown {
            return;
        }
        self.versions.pressed = match event {
            ClickEvent::Keyboard(press) => {
                let now = cx.background_executor().now();
                Some(ConflictPress {
                    key: match press.button {
                        KeyboardButton::Enter => Some("enter"),
                        KeyboardButton::Space => Some("space"),
                    },
                    settled: Some(now),
                    released: Some(now),
                    away: false,
                    awaits_release: false,
                })
            }
            _ => self.versions.pressed.take().map(|press| ConflictPress {
                settled: Some(cx.background_executor().now()),
                ..press
            }),
        };
        settle(self, cx);
    }

    pub(super) fn conflict_banner(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let banner = if let Some(banner) = &self.versions.banner {
            self.save_conflict_banner(banner, colors, window, cx)
        } else if self.versions.viewing.is_some() {
            return None;
        } else {
            let first = self
                .versions
                .kept()
                .min_by_key(|conflict| (conflict.arrived_ms, &conflict.id))?;
            self.kept_version_notice(first.id.clone(), colors, cx)
        };
        let listed = self.versions.conflicts.clone();
        let listed_for_keys = listed.clone();
        Some(
            div()
                .flex_shrink_0()
                .capture_key_down(cx.listener(move |this, event, _, _| {
                    this.begin_conflict_press(event, &listed_for_keys)
                }))
                .capture_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let now = cx.background_executor().now();
                    if this
                        .versions
                        .replaced
                        .is_some_and(|replaced| now.duration_since(replaced) < REPEATED_PRESS)
                    {
                        cx.stop_propagation();
                    } else if event.button == MouseButton::Left {
                        this.versions.listed_at_mouse_press = listed.clone();
                    }
                }))
                .child(banner)
                .into_any_element(),
        )
    }

    fn save_conflict_banner(
        &self,
        banner: &ConflictBanner,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let newest = banner.conflicts.last().map_or(0, |(conflict, _)| *conflict);
        let versions = banner
            .conflicts
            .iter()
            .map(|(_, version)| version)
            .sum::<u64>();
        let id = |stop: &FocusHandle| -> gpui::ElementId {
            (gpui::ElementId::from(stop), versions.to_string()).into()
        };
        let [keep, use_other, history] = &banner.stops;
        let stop = |button: Button, focus: &FocusHandle| {
            button.track_focus(focus).when(
                focus.is_focused(window) && window.last_input_was_keyboard(),
                |button| {
                    button.shadow(vec![
                        BoxShadow::new(px(0.), px(0.), colors.ring).spread_radius(px(2.)),
                    ])
                },
            )
        };
        let settle = |button: Button,
                      action: fn(&mut Self, Vec<Conflict>, &mut Context<Self>),
                      cx: &mut Context<Self>| {
            let shown = banner.conflicts.clone();
            button.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.settle_shown_conflicts(
                    &shown,
                    event,
                    |this, cx| {
                        let listed = this.versions.take_listed_at_press(event);
                        action(this, listed, cx)
                    },
                    cx,
                )
            }))
        };
        let dark = is_dark(colors);
        let amber: Hsla = rgb(0xf59e0b).into();
        let busy = self.versions.is_busy();
        let text = "This note was changed somewhere else while you were editing. Your edits are not saved yet.";
        let keep_label = crate::i18n::t("Keep this version", cx);
        let use_other_label = crate::i18n::t("Use the other version", cx);
        let history_label = crate::i18n::t("History", cx);
        div()
            .flex_shrink_0()
            .px(px(12.))
            .pt_1()
            .pb_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(amber.opacity(0.35))
                    .bg(amber.opacity(0.1))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_start()
                            .gap(px(10.))
                            .child(
                                icon(
                                    "sharing/TriangleAlertIcon.svg",
                                    16.,
                                    rgb(if dark { 0xfbbf24 } else { 0xd97706 }).into(),
                                )
                                .mt(px(2.)),
                            )
                            .child(
                                div()
                                    .id(("conflict-message", newest))
                                    .a11y_status(text, false)
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .font_weight(MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .on_key_down(cx.listener(Self::conflict_banner_key))
                            .child(settle(
                                stop(button(id(keep), keep_label, true, busy, colors), keep)
                                    .debug_selector(|| "save-conflict-keep".into()),
                                Self::keep_this_version,
                                cx,
                            ))
                            .child(settle(
                                stop(
                                    button(id(use_other), use_other_label, true, busy, colors),
                                    use_other,
                                )
                                .debug_selector(|| "save-conflict-use-other".into()),
                                |this, _, cx| this.use_other_version(cx),
                                cx,
                            ))
                            .child(
                                stop(
                                    button(id(history), history_label, false, false, colors),
                                    history,
                                )
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.open_history(window, cx)
                                    }),
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn kept_version_notice(
        &self,
        first: Arc<str>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = crate::i18n::t("Also edited on another device", cx);
        let view_label = crate::i18n::t("View", cx);
        let dismiss_label = crate::i18n::t("Dismiss", cx);
        let busy = self.versions.is_busy();
        div()
            .flex_shrink_0()
            .flex()
            .px(px(12.))
            .pt_1()
            .pb_2()
            .child(
                div()
                    .id("kept-version-notice")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .pl(px(10.))
                    .pr_1()
                    .rounded(radius::FULL)
                    .bg(colors.muted.opacity(0.6))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(icon("editor/HistoryIcon.svg", 13., colors.muted_foreground))
                    .child(
                        div()
                            .id((gpui::ElementId::from("kept-version-message"), first))
                            .a11y_status(text, false)
                            .child(text),
                    )
                    .child("·")
                    .child(
                        div()
                            .id("kept-version-view")
                            .a11y_button(view_label)
                            .font_weight(MEDIUM)
                            .text_color(colors.foreground)
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.7))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.view_kept_version(window, cx)
                                }),
                            )
                            .child(view_label),
                    )
                    .child(
                        div()
                            .id("kept-version-dismiss")
                            .debug_selector(|| "kept-version-dismiss".into())
                            .a11y_button(dismiss_label)
                            .a11y_disabled(busy)
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .when_else(
                                busy,
                                |button| button.opacity(0.5).cursor_not_allowed(),
                                |button| {
                                    button
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.accent))
                                        .on_click(cx.listener(|this, event, _, cx| {
                                            let listed = this.versions.take_listed_at_press(event);
                                            this.dismiss_versions(listed, cx)
                                        }))
                                },
                            )
                            .child(icon("editor/XIcon.svg", 12., colors.muted_foreground)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn kept_version_preview(&self) -> Option<Entity<EditorPane>> {
        let (_, preview) = self.versions.viewing.as_ref()?.body.as_ref()?;
        Some(preview.clone())
    }

    pub(super) fn kept_version_view(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let viewing = self.versions.viewing.as_ref()?;
        let shown = viewing
            .body
            .as_ref()
            .map(|(conflict, _)| conflict)
            .or(viewing.title.as_ref())?;
        let label = crate::i18n::t(
            if shown.from_here {
                "Your version from this device"
            } else {
                "Version from another device"
            },
            cx,
        );
        let at = chrono::DateTime::from_timestamp_millis(shown.at_ms)
            .filter(|_| shown.at_ms > 0)
            .map(|at| distance_to_now(at, chrono::Utc::now()));
        let busy = self.versions.is_busy();
        let copy_label = |id: &Arc<str>| {
            crate::i18n::t(
                if viewing.copied.as_ref() == Some(id) {
                    "Copied"
                } else {
                    "Copy"
                },
                cx,
            )
        };
        let close_label = crate::i18n::t("Close", cx);
        let border = colors.border.opacity(0.6);
        let band = |row: gpui::Div| {
            div()
                .flex_shrink_0()
                .border_b_1()
                .border_color(border)
                .child(note_width(row, self.full_width))
        };
        let header = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_3()
            .px(px(12.))
            .py_2()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .child(icon("editor/HistoryIcon.svg", 14., colors.muted_foreground))
                    .child(div().font_weight(MEDIUM).child(label))
                    .children(at.map(|at| {
                        div()
                            .flex()
                            .gap(px(6.))
                            .text_color(colors.muted_foreground)
                            .child("·")
                            .child(at)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .when_some(viewing.body.as_ref(), |row, (conflict, _)| {
                        row.child(
                            button(
                                "kept-version-copy",
                                copy_label(&conflict.id),
                                true,
                                false,
                                colors,
                            )
                            .on_click(
                                cx.listener(|this, _, _, cx| this.copy_kept_version(false, cx)),
                            ),
                        )
                        .child({
                            let conflict = conflict.clone();
                            button(
                                "kept-version-restore",
                                crate::i18n::t("Restore", cx),
                                true,
                                busy,
                                colors,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.restore_version(conflict.clone(), cx),
                            ))
                        })
                    })
                    .child(
                        div()
                            .id("kept-version-close")
                            .a11y_button(close_label)
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_kept_version(window, cx)
                            }))
                            .child(icon("editor/XIcon.svg", 14., colors.foreground)),
                    ),
            );
        let title = viewing.title.as_ref().map(|conflict| {
            let restore = conflict.clone();
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap_3()
                .px(px(12.))
                .py_2()
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t("Title", cx)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(15.))
                                .line_height(px(22.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(conflict.value.to_string()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .gap_2()
                        .child(
                            button(
                                "kept-version-copy-title",
                                copy_label(&conflict.id),
                                true,
                                false,
                                colors,
                            )
                            .on_click(
                                cx.listener(|this, _, _, cx| this.copy_kept_version(true, cx)),
                            ),
                        )
                        .child(
                            button(
                                "kept-version-use-title",
                                crate::i18n::t("Use this title", cx),
                                true,
                                busy,
                                colors,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.restore_version(restore.clone(), cx),
                            )),
                        ),
                )
        });
        Some(
            div()
                .id("kept-version")
                .a11y_group(gpui::Role::Group, label)
                .track_focus(&viewing.focus)
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.dismiss_kept_version(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(band(header).bg(colors.muted.opacity(0.4)))
                .children(title.map(band))
                .children(
                    viewing
                        .body
                        .as_ref()
                        .map(|(_, preview)| div().flex_1().min_h_0().pt_2().child(preview.clone())),
                )
                .into_any_element(),
        )
    }

    pub(super) fn history_dialog(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let history = self.versions.history.as_ref()?;
        let size = window.viewport_size();
        let now = chrono::Utc::now();
        let no_earlier = crate::i18n::t_resolved("No earlier versions yet.", cx);
        let empty_note = crate::i18n::t_shared("Empty note", cx);
        let restore_label = crate::i18n::t("Restore", cx);
        let version_history = crate::i18n::t_resolved("Version history", cx);
        let version_history_desc =
            crate::i18n::t("Earlier versions of this note, newest first.", cx);
        let close_label = crate::i18n::t_resolved("Close", cx);
        let list =
            if history.entries.is_empty() {
                div()
                    .id("version-history-empty")
                    .a11y_text(no_earlier.text)
                    .a11y_language(no_earlier.locale)
                    .py_6()
                    .text_center()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(no_earlier.text)
                    .into_any_element()
            } else {
                div()
                    .id("version-history-list")
                    .a11y_group(gpui::Role::List, "Versions")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&history.scroll)
                    .children(history.entries.iter().enumerate().map(
                        |(index, (entry, preview))| {
                            let entry_label = crate::i18n::t(entry.label, cx);
                            let at = chrono::DateTime::from_timestamp_millis(entry.at_ms)
                                .filter(|_| entry.at_ms > 0)
                                .map(|at| distance_to_now(at, now));
                            let preview = if preview.is_empty() {
                                empty_note.clone()
                            } else {
                                preview.clone()
                            };
                            div()
                                .id(("version", index))
                                .role(gpui::Role::ListItem)
                                .aria_label(
                                    [Some(entry_label), at.as_deref(), Some(&preview)]
                                        .into_iter()
                                        .flatten()
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                )
                                .flex()
                                .flex_shrink_0()
                                .items_start()
                                .justify_between()
                                .gap_3()
                                .py_3()
                                .when(index > 0, |row| {
                                    row.border_t_1().border_color(colors.border.opacity(0.6))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .line_height(px(16.))
                                                .font_weight(MEDIUM)
                                                .child(entry_label),
                                        )
                                        .child(
                                            div()
                                                .mt(px(2.))
                                                .text_size(px(11.))
                                                .line_height(px(16.5))
                                                .text_color(colors.muted_foreground)
                                                .children(at),
                                        )
                                        .child(
                                            div()
                                                .mt_1()
                                                .text_xs()
                                                .line_height(px(20.))
                                                .text_color(colors.muted_foreground)
                                                .line_clamp(3)
                                                .child(preview),
                                        ),
                                )
                                .child(
                                    button(
                                        ("version-restore", index),
                                        restore_label,
                                        true,
                                        self.versions.is_busy(),
                                        colors,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.restore_entry(index, window, cx)
                                        },
                                    )),
                                )
                        },
                    ))
                    .into_any_element()
            };
        let dialog = crate::i18n::locale_scope(
            "version-history-locale",
            version_history.locale,
            div()
                .id("version-history")
                .a11y_dialog(version_history.text)
                .aria_description(version_history_desc)
                .track_focus(&history.focus)
                .relative()
                .w_full()
                .max_w(px(512.))
                .max_h(px(560.).min(size.height - px(80.)))
                .flex()
                .flex_col()
                .gap_4()
                .rounded(radius::XL)
                .overflow_hidden()
                .p_6()
                .border_1()
                .border_color(colors.border)
                .bg(colors.background)
                .shadow_lg()
                .text_color(colors.foreground)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_history(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .text_center()
                        .child(
                            div()
                                .text_base()
                                .line_height(px(24.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(version_history.text),
                        )
                        .child(
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .text_color(colors.muted_foreground)
                                .child(version_history_desc),
                        ),
                )
                .child(list)
                .children(history.error.clone().map(|error| {
                    div()
                        .id("version-history-error")
                        .a11y_status(error.clone(), true)
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.alert_foreground)
                        .child(error)
                }))
                .child(
                    div()
                        .id("version-history-close")
                        .a11y_button(close_label.text)
                        .a11y_language(close_label.locale)
                        .absolute()
                        .top(px(10.))
                        .right(px(10.))
                        .size(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .opacity(0.7)
                        .hover(move |style| style.bg(colors.accent).opacity(1.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| this.close_history(window, cx)))
                        .child(icon("editor/XIcon.svg", 16., colors.foreground)),
                ),
        );
        Some(
            deferred(
                anchored().position(point(px(0.), px(0.))).child(
                    div()
                        .id("version-history-backdrop")
                        .w(size.width)
                        .h(size.height)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui::black().opacity(0.8))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_history(window, cx)),
                        )
                        .child(dialog),
                ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

fn button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    outline: bool,
    disabled: bool,
    colors: Theme,
) -> Button {
    let variant = if outline {
        ButtonVariant::Outline
    } else {
        ButtonVariant::Ghost
    };
    Button::new(id, variant, &colors)
        .label(label)
        .a11y_disabled(disabled)
        .disabled(disabled)
}

fn stored_value(raw: &str) -> Arc<str> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::String(value)) => value.into(),
        _ => raw.into(),
    }
}

fn conflict(row: &Value) -> Option<Conflict> {
    let value = stored_value(row["value_json"].as_str().unwrap_or("null"));
    let title = row["field_name"] == "title";
    let body_format: Arc<str> =
        if serde_json::from_str::<Value>(&value).is_ok_and(|body| body["type"] == "doc") {
            "prosemirror_json".into()
        } else {
            "markdown".into()
        };
    let arrived_ms = timestamp(row["created_at"].as_str().unwrap_or_default());
    Some(Conflict {
        id: row["id"].as_str()?.into(),
        title,
        at_ms: row["edited_at_ms"].as_i64().unwrap_or(arrived_ms),
        arrived_ms,
        value,
        body_format,
        from_here: row["from_here"].as_i64() == Some(1),
        resolved: !row["resolved_at"].is_null(),
        redundant: false,
    })
}

fn already_in_note(version: &str, current: &str, title: bool, body_format: &str) -> bool {
    if version == current {
        return true;
    }
    if title {
        return false;
    }
    if version.trim().is_empty() {
        return true;
    }
    if body_format != "prosemirror_json" {
        return false;
    }
    let blocks = |body: &str| {
        let doc = serde_json::from_str::<Value>(body).ok()?;
        (doc["type"] == "doc").then(|| doc["content"].as_array().cloned().unwrap_or_default())
    };
    let (Some(version), Some(current)) = (blocks(version), blocks(current)) else {
        return false;
    };
    let mut current = current.iter();
    version
        .iter()
        .filter(|block| {
            block["type"] != "paragraph"
                || block["content"].as_array().is_some_and(|c| !c.is_empty())
        })
        .all(|block| current.any(|candidate| candidate == block))
}

fn entries(conflicts: &[Conflict], versions: &[Value]) -> Vec<Entry> {
    let text = |row: &Value, key: &str| Arc::<str>::from(row[key].as_str().unwrap_or_default());
    let mut entries: Vec<Entry> = conflicts
        .iter()
        .filter(|conflict| !conflict.title)
        .map(|conflict| Entry {
            id: conflict.id.clone(),
            label: if conflict.from_here {
                "This device"
            } else {
                "Other device's version"
            },
            at_ms: conflict.at_ms,
            body: conflict.value.clone(),
            body_format: conflict.body_format.clone(),
        })
        .chain(versions.iter().map(|row| Entry {
            id: text(row, "id"),
            label: if row["source"] == "sync" {
                "Synced"
            } else {
                "This device"
            },
            at_ms: timestamp(row["created_at"].as_str().unwrap_or_default()),
            body: text(row, "body"),
            body_format: text(row, "body_format"),
        }))
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.at_ms));
    entries
}

fn timestamp(value: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value).map_or(0, |at| at.timestamp_millis())
}

fn preview(body: &str, format: &str) -> String {
    fn visit(node: &Value, parts: &mut String) {
        if let Some(text) = node["text"].as_str() {
            parts.push_str(text);
        }
        if let Some(children) = node["content"].as_array() {
            for child in children {
                visit(child, parts);
            }
            parts.push(' ');
        }
    }
    let text = match serde_json::from_str::<Value>(body) {
        Ok(doc) if format == "prosemirror_json" => {
            let mut parts = String::new();
            visit(&doc, &mut parts);
            parts
        }
        _ => body.to_owned(),
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= PREVIEW_LENGTH {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(PREVIEW_LENGTH).collect();
    format!("{}...", cut.trim_end())
}

async fn retain_open(
    connection: &mut sqlx::SqliteConnection,
    session: &SessionId,
    listed: &mut Vec<Conflict>,
) -> Result<()> {
    let ids: Vec<_> = listed.iter().map(|conflict| &conflict.id).collect();
    let rows: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, field_name, value_json FROM ({CONFLICTS_SQL})
         WHERE id IN (SELECT value FROM json_each(?2))"
    )))
    .bind(session.0.as_ref())
    .bind(json!(ids).to_string())
    .fetch_all(connection)
    .await
    .map_err(failure)?;
    listed.retain(|conflict| {
        rows.iter().any(|(id, field, value)| {
            conflict.id.as_ref() == id
                && conflict.is_version(id, field == "title", &stored_value(value))
        })
    });
    Ok(())
}

fn still_offered(
    runtime: &RuntimeHandle,
    session: SessionId,
    conflict: Conflict,
) -> impl Future<Output = Result<()>> + use<> {
    let runtime = runtime.clone();
    async move {
        runtime
            .submit(move |services| async move {
                let mut connection = services.db.pool().acquire().await.map_err(failure)?;
                let mut listed = vec![conflict];
                retain_open(&mut connection, &session, &mut listed).await?;
                if listed.is_empty() {
                    return Err(ServiceError::Conflict);
                }
                Ok(())
            })?
            .receive()
            .await
    }
}

fn resolve_listed(
    runtime: &RuntimeHandle,
    session: SessionId,
    mut listed: Vec<Conflict>,
) -> Result<Reply<Resolved>> {
    runtime.submit(move |services| async move {
        let mut transaction = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(failure)?;
        let mut open = listed.clone();
        retain_open(&mut transaction, &session, &mut open).await?;
        let mut note = None;
        if open.iter().any(|conflict| conflict.redundant) {
            let current: Result<Option<(String, Option<String>)>> = sqlx::query_as(CURRENT_SQL)
                .bind(session.0.as_ref())
                .fetch_optional(&mut *transaction)
                .await
                .map_err(failure);
            let current = current.map(|row| {
                row.map_or(
                    Value::Null,
                    |(title, body)| json!({"title": title, "body": body}),
                )
            });
            let stored = current.as_ref().unwrap_or(&Value::Null);
            let offered = open.len();
            open.retain(|conflict| {
                let handled = !conflict.redundant || conflict.is_in(stored);
                if !handled {
                    listed.retain(|listed| listed.id != conflict.id);
                }
                handled
            });
            if open.len() < offered {
                note = Some(current);
            }
        }
        for conflict in &open {
            anlg_db_app::resolve_session_conflict(&mut transaction, &conflict.id)
                .await
                .map_err(failure)?;
        }
        transaction.commit().await.map_err(failure)?;
        Ok(Resolved {
            handled: listed,
            note,
        })
    })
}

fn conflict_not_resolved(error: &ServiceError, cx: &gpui::App) -> (String, &'static str) {
    let (reason, _) = crate::i18n::action_error(error, cx);
    crate::i18n::tf_resolved(
        "Could not resolve the conflict: {error}",
        &[("error", &reason)],
        cx,
    )
}

fn failure(error: sqlx::Error) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

fn watch_rows(
    runtime: &RuntimeHandle,
    sql: &'static str,
    params: Vec<Value>,
    cancel: CancellationToken,
    cx: &mut Context<NoteView>,
    apply: impl Fn(&mut NoteView, std::result::Result<Vec<Value>, ServiceError>, &mut Context<NoteView>)
    + 'static,
) {
    let reply = runtime.follow_query(sql.into(), params);
    cx.spawn(async move |this, cx| {
        let mut watch = match async { reply?.receive().await }.await {
            Ok(watch) => watch,
            Err(error) => {
                let _ = this.update(cx, |this, cx| apply(this, Err(error), cx));
                return;
            }
        };
        while !cancel.is_cancelled() {
            let rows = watch.snapshots.borrow_and_update().rows.clone();
            let error = watch
                .terminal_error()
                .or_else(|| watch.errors.try_recv().ok());
            let terminal = error.is_some();
            let result = error.map_or_else(|| Ok(rows.to_vec()), Err);
            if this.update(cx, |this, cx| apply(this, result, cx)).is_err() || terminal {
                break;
            }
            match select(
                watch.snapshots.changed().boxed(),
                cancel.cancelled().boxed(),
            )
            .await
            {
                Either::Left((Ok(()), _)) => {}
                _ => break,
            }
        }
        let _ = watch.unsubscribe().await;
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;
    use futures::executor::block_on;

    use super::*;
    use crate::{editor::EditorReadOnlyReason, test_support::wait_until};

    #[test]
    fn history_lists_kept_body_versions_with_stored_versions_newest_first() {
        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("versions.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let read = |sql: &'static str, params: Vec<Value>| {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive()
            };
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO sessions (id, title) VALUES ('s', 'Note'), ('t', 'Other');
                         INSERT INTO session_documents (id, session_id, kind, body_format, body)
                           VALUES ('s', 's', 'note', 'prosemirror_json', '{\"type\":\"doc\"}');
                         INSERT INTO e2ee_field_conflicts
                           (id, table_name, row_id, field_name, edited_at_ms, value_json, created_at, resolved_at)
                         VALUES
                           ('body', 'session_documents', 's', 'body', 1700000300000,
                             '\"{\\\"type\\\":\\\"doc\\\",\\\"content\\\":[{\\\"type\\\":\\\"paragraph\\\",\\\"content\\\":[{\\\"type\\\":\\\"text\\\",\\\"text\\\":\\\"Theirs\\\"}]}]}\"',
                             '2023-11-14T22:15:00.000Z', NULL),
                           ('title', 'sessions', 's', 'title', NULL, '\"Their title\"',
                             '2023-11-14T22:20:00.000Z', NULL),
                           ('done', 'session_documents', 's', 'body', NULL, '\"old\"',
                             '2023-11-14T22:25:00.000Z', '2023-11-14T22:26:00.000Z'),
                           ('done-title', 'sessions', 's', 'title', NULL, '\"Old title\"',
                             '2023-11-14T22:27:00.000Z', '2023-11-14T22:28:00.000Z'),
                           ('elsewhere', 'session_documents', 't', 'body', NULL, '\"other\"',
                             '2023-11-14T22:25:00.000Z', NULL);
                         INSERT INTO session_document_versions
                           (id, document_id, session_id, body_format, body, source, created_at)
                         VALUES
                           ('older', 's', 's', 'markdown', 'First   draft', 'local', '2023-11-14T22:10:00.000Z'),
                           ('newer', 's', 's', 'prosemirror_json', '{}', 'sync', '2023-11-14T22:30:00.000Z');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let conflicts = async |sql| {
                read(sql, vec![json!("s")])
                    .await
                    .unwrap()
                    .iter()
                    .filter_map(conflict)
                    .collect::<Vec<_>>()
            };
            let open = conflicts(CONFLICTS_SQL).await;
            let dismissed = conflicts(DISMISSED_SQL).await;
            assert_eq!(
                open.iter()
                    .chain(&dismissed)
                    .map(|c| (c.id.as_ref(), c.title, c.resolved))
                    .collect::<Vec<_>>(),
                [
                    ("title", true, false),
                    ("body", false, false),
                    ("done", false, true)
                ]
            );
            let all: Vec<_> = open.into_iter().chain(dismissed).collect();
            let entries = entries(&all, &read(VERSIONS_SQL, vec![json!("s")]).await.unwrap());
            assert_eq!(
                entries
                    .iter()
                    .map(|entry| (entry.id.as_ref(), entry.label))
                    .collect::<Vec<_>>(),
                [
                    ("newer", "Synced"),
                    ("done", "Other device's version"),
                    ("body", "Other device's version"),
                    ("older", "This device"),
                ]
            );
            assert_eq!(preview(&entries[2].body, &entries[2].body_format), "Theirs");
            assert_eq!(
                preview(&entries[3].body, &entries[3].body_format),
                "First draft"
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_kept_markdown_body_is_read_as_markdown_after_the_memo_converted() {
        let row = json!({
            "id": "kept",
            "field_name": "body",
            "value_json": json!("# Agenda").to_string(),
            "body_format": "prosemirror_json",
            "created_at": "2023-11-14T22:10:00.000Z",
        });
        assert_eq!(conflict(&row).unwrap().body_format.as_ref(), "markdown");
        let row = json!({
            "id": "kept",
            "field_name": "body",
            "value_json": json!("{\"budget\":42}").to_string(),
            "body_format": "prosemirror_json",
            "created_at": "2023-11-14T22:10:00.000Z",
        });
        assert_eq!(conflict(&row).unwrap().body_format.as_ref(), "markdown");
    }

    #[test]
    fn a_large_memo_and_kept_version_stay_within_the_watch_limit() {
        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("large.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            runtime
                .submit(|services| async move {
                    let pool = services.db.pool();
                    sqlx::query("INSERT INTO sessions (id, title) VALUES ('s', 'Note')")
                        .execute(pool)
                        .await
                        .map_err(failure)?;
                    sqlx::query(
                        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                         VALUES ('s', 's', 'note', 'markdown', ?)",
                    )
                    .bind("x".repeat(9_000_000))
                    .execute(pool)
                    .await
                    .map_err(failure)?;
                    sqlx::query(
                        "INSERT INTO e2ee_field_conflicts
                           (id, table_name, row_id, field_name, value_json, created_at)
                         VALUES ('kept', 'session_documents', 's', 'body', json_quote(?),
                           '2023-11-14T22:10:00.000Z')",
                    )
                    .bind("y".repeat(9_000_000))
                    .execute(pool)
                    .await
                    .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            for sql in [CONFLICTS_SQL, CURRENT_SQL] {
                let watch = runtime
                    .watch_query(sql.into(), vec![json!("s")])
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                assert_eq!(watch.snapshots.borrow().rows.len(), 1);
                let _ = watch.unsubscribe().await;
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn history_lists_versions_kept_under_a_legacy_memo_id() {
        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("legacy.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let rows = runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO sessions (id, title) VALUES ('s', 'Note');
                         INSERT INTO session_documents (id, session_id, kind, body_format, body)
                           VALUES ('memo', 's', 'note', 'markdown', 'Now');
                         INSERT INTO session_document_versions
                           (id, document_id, session_id, body_format, body, source, created_at)
                         VALUES ('kept', 'memo', 's', 'markdown', 'Before restore', 'local',
                           '2023-11-14T22:10:00.000Z');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)?;
                    services
                        .executor
                        .execute(VERSIONS_SQL.into(), vec![json!("s")])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(
                entries(&[], &rows)
                    .iter()
                    .map(|entry| entry.id.as_ref())
                    .collect::<Vec<_>>(),
                ["kept"]
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn the_notice_offers_only_versions_the_note_lacks() {
        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("kept.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let doc = |texts: &[&str]| {
                json!({"type": "doc", "content": texts.iter().map(|text| if text.is_empty() {
                    json!({"type": "paragraph"})
                } else {
                    json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
                }).collect::<Vec<_>>()})
                .to_string()
            };
            let bodies = [
                doc(&["Agenda", "Budget"]),
                doc(&["Agenda", ""]),
                doc(&["Old draft"]),
                doc(&["Agenda", "Travel"]),
                doc(&["Imported"]),
            ];
            runtime
                .submit(move |services| async move {
                    let pool = services.db.pool();
                    sqlx::query("INSERT INTO sessions (id, title) VALUES ('s', 'First')")
                        .execute(pool)
                        .await
                        .map_err(failure)?;
                    sqlx::query(
                        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                         VALUES ('memo', 's', 'note', 'prosemirror_json', ?)",
                    )
                    .bind(&bodies[0])
                    .execute(pool)
                    .await
                    .map_err(failure)?;
                    sqlx::query(
                        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                         VALUES ('other', 's', 'note', 'prosemirror_json', ?)",
                    )
                    .bind(&bodies[3])
                    .execute(pool)
                    .await
                    .map_err(failure)?;
                    sqlx::query(
                        "INSERT INTO e2ee_field_conflicts
                           (id, table_name, row_id, field_name, value_json, created_at)
                         VALUES
                           ('same-title', 'sessions', 's', 'title', '\"First\"',
                             '2023-11-14T22:10:00.000Z'),
                           ('contained', 'session_documents', 'memo', 'body', json_quote(?1),
                             '2023-11-14T22:11:00.000Z'),
                           ('older', 'session_documents', 'memo', 'body', json_quote(?2),
                             '2023-11-14T22:12:00.000Z'),
                           ('theirs', 'session_documents', 'memo', 'body', json_quote(?3),
                             '2023-11-14T22:13:00.000Z'),
                           ('on-other', 'session_documents', 'other', 'body', json_quote(?4),
                             '2023-11-14T22:14:00.000Z')",
                    )
                    .bind(&bodies[1])
                    .bind(&bodies[2])
                    .bind(&bodies[3])
                    .bind(&bodies[4])
                    .execute(pool)
                    .await
                    .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let read = async |sql: &'static str| {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![json!("s")])
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            };
            let kept = async || {
                let mut versions = Versions::default();
                versions.conflicts = read(CONFLICTS_SQL)
                    .await
                    .iter()
                    .filter_map(conflict)
                    .collect();
                versions.current = read(CURRENT_SQL)
                    .await
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                versions.mark_redundant();
                versions
                    .kept()
                    .map(|conflict| conflict.id.to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(kept().await, ["on-other", "theirs", "older"]);
            let listed = read(CONFLICTS_SQL)
                .await
                .iter()
                .filter_map(conflict)
                .collect();
            resolve_listed(&runtime, SessionId("s".into()), listed)
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert!(kept().await.is_empty());
            runtime.shutdown().await.unwrap();
        });
    }

    fn library(cx: &mut gpui::TestAppContext) -> (tempfile::TempDir, RuntimeHandle) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        (directory, runtime)
    }

    struct Shared {
        _directory: tempfile::TempDir,
        runtime: RuntimeHandle,
        session: SessionId,
    }

    impl Shared {
        fn new(cx: &mut gpui::TestAppContext) -> Self {
            let (directory, runtime) = library(cx);
            let open = block_on(runtime.create_note("Plan".into()).unwrap().receive()).unwrap();
            let shared = Self {
                _directory: directory,
                runtime,
                session: open.summary.id,
            };
            shared.write_memo("Current text");
            shared
        }

        fn sql(&self, sql: impl Into<String>, params: Vec<Value>) -> Vec<Value> {
            let sql = sql.into();
            let reply = self
                .runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql, params)
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        }

        fn write_memo(&self, text: &str) {
            self.sql(
                "UPDATE session_documents SET body = ?, body_format = 'prosemirror_json',
                   updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
                 WHERE session_id = ? AND kind = 'note'",
                vec![json!(doc(text)), json!(self.session)],
            );
        }

        fn keep(&self, id: &str, title: bool, text: &str) {
            let (table, field, value) = if title {
                ("sessions", "title", text.to_owned())
            } else {
                ("session_documents", "body", doc(text))
            };
            self.sql(
                "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                 VALUES (?, ?, ?, ?, json_quote(?))",
                vec![
                    json!(id),
                    json!(table),
                    json!(self.session),
                    json!(field),
                    json!(value),
                ],
            );
        }

        fn open_versions(&self) -> Vec<String> {
            self.sql(
                "SELECT id FROM e2ee_field_conflicts WHERE resolved_at IS NULL ORDER BY id",
                vec![],
            )
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
        }

        fn stored(&self) -> (String, String) {
            let rows = self.sql(CURRENT_SQL, vec![json!(self.session)]);
            (
                rows[0]["title"].as_str().unwrap().to_owned(),
                preview(rows[0]["body"].as_str().unwrap(), "prosemirror_json"),
            )
        }

        fn window(&self, cx: &mut gpui::TestAppContext) -> (Entity<NoteView>, Entity<EditorPane>) {
            let open = block_on(
                self.runtime
                    .open_session(self.session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            let init = crate::contracts::EditorInit {
                session_id: self.session.clone(),
                document: open.note.clone().unwrap(),
                return_focus: cx.update(|cx| cx.focus_handle()),
            };
            let window =
                cx.add_window(|window, cx| NoteView::new(self.runtime.clone(), window, cx));
            let note = window.root(cx).unwrap();
            let memo = window
                .update(cx, |note, window, cx| {
                    note.show(open, cx);
                    let context = LaneContext {
                        runtime: self.runtime.clone(),
                    };
                    let memo = cx.new(|cx| EditorPane::new(context, init, window, cx));
                    note.set_content(&self.session, memo.clone().into(), cx);
                    memo
                })
                .unwrap();
            wait_until(cx.executor(), "the memo load", || {
                memo.read_with(cx, |memo, _| memo.is_loaded())
            });
            window.update(cx, |_, window, cx| window.blur(cx)).unwrap();
            (note, memo)
        }
    }

    fn doc(text: &str) -> String {
        json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}
        ]})
        .to_string()
    }

    fn listed(note: &Entity<NoteView>, ids: &[&str], cx: &mut gpui::TestAppContext) {
        wait_until(cx.executor(), &format!("{ids:?} listed"), || {
            note.read_with(cx, |note, _| {
                let mut listed: Vec<_> = note
                    .versions
                    .conflicts
                    .iter()
                    .map(|conflict| conflict.id.as_ref())
                    .collect();
                listed.sort_unstable();
                listed == ids && note.versions.current["title"].is_string()
            })
        });
    }

    fn finished(note: &Entity<NoteView>, cx: &mut gpui::TestAppContext) {
        assert!(note.read_with(cx, |note, _| note.is_versions_busy()));
        wait_until(cx.executor(), "the version operation finish", || {
            note.read_with(cx, |note, _| !note.is_versions_busy())
        });
    }

    #[gpui::test]
    fn dismiss_leaves_versions_it_never_listed_open(cx: &mut gpui::TestAppContext) {
        for (stopped, title) in [(false, true), (false, false), (true, true), (true, false)] {
            let shared = Shared::new(cx);
            let (note, _) = shared.window(cx);
            shared.keep("a", false, "First version");
            listed(&note, &["a"], cx);
            if stopped {
                note.update(cx, |note, _| note.versions.cancel.cancel());
                cx.run_until_parked();
            }
            shared.keep("b", title, "Later version");
            if stopped {
                cx.run_until_parked();
            }
            note.update(cx, |note, cx| {
                assert_eq!(note.versions.kept().count(), 1);
                note.keep_this_version_for_test(cx)
            });
            finished(&note, cx);
            assert_eq!(shared.open_versions(), ["b"], "{stopped} {title}");
            if stopped {
                assert!(note.read_with(cx, |note, _| note.versions.conflicts.is_empty()));
                listed(&shared.window(cx).0, &["b"], cx);
            } else {
                listed(&note, &["b"], cx);
            }
            assert_eq!(shared.stored(), ("Plan".into(), "Current text".into()));
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_version_dismissed_in_one_window_cannot_replace_newer_text_from_another(
        cx: &mut gpui::TestAppContext,
    ) {
        for (stopped, title) in [(false, true), (false, false), (true, true), (true, false)] {
            let shared = Shared::new(cx);
            let ((first, _), (second, memo)) = (shared.window(cx), shared.window(cx));
            shared.keep("a", title, "First version");
            listed(&first, &["a"], cx);
            listed(&second, &["a"], cx);
            let shown = second.read_with(cx, |note, _| note.versions.conflicts[0].clone());
            if stopped {
                second.update(cx, |note, _| note.versions.cancel.cancel());
                cx.run_until_parked();
            }
            first.update(cx, |note, cx| note.keep_this_version_for_test(cx));
            finished(&first, cx);
            shared.write_memo("Newer text");
            wait_until(cx.executor(), "the newer text in the second window", || {
                memo.read_with(cx, |memo, _| {
                    memo.document_body()
                        .is_some_and(|body| body.contains("Newer text"))
                })
            });
            second.update(cx, |note, cx| note.restore_version(shown, cx));
            finished(&second, cx);
            assert_eq!(
                shared.stored(),
                ("Plan".into(), "Newer text".into()),
                "{stopped} {title}"
            );
            second.read_with(cx, |note, _| {
                assert_eq!(
                    note.message,
                    "Could not resolve the conflict: Something was changed or deleted in the meantime. Check it, then try again."
                )
            });
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn an_offered_version_still_restores_and_stays_settled(cx: &mut gpui::TestAppContext) {
        for title in [true, false] {
            let shared = Shared::new(cx);
            let (note, _) = shared.window(cx);
            shared.keep("a", title, "First version");
            listed(&note, &["a"], cx);
            note.update(cx, |note, _| note.versions.cancel.cancel());
            cx.run_until_parked();
            shared.keep("b", title, "Later version");
            note.update(cx, |note, cx| note.use_other_version(cx));
            finished(&note, cx);
            assert_eq!(
                shared.stored(),
                if title {
                    ("First version".into(), "Current text".into())
                } else {
                    ("Plan".into(), "First version".into())
                }
            );
            assert_eq!(shared.open_versions(), ["b"]);
            assert!(note.read_with(cx, |note, _| note.versions.conflicts.is_empty()));
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_version_rewritten_since_it_was_shown_stays_open(cx: &mut gpui::TestAppContext) {
        for rewrite in [
            "value_json = '\"Rewritten\"'",
            "table_name = 'sessions', field_name = 'title'",
        ] {
            for restore in [true, false] {
                let shared = Shared::new(cx);
                let (note, _) = shared.window(cx);
                shared.keep("a", false, "First version");
                listed(&note, &["a"], cx);
                let shown = note.read_with(cx, |note, _| note.versions.conflicts.clone());
                shared.sql(format!("UPDATE e2ee_field_conflicts SET {rewrite}"), vec![]);
                note.update(cx, |note, cx| {
                    if restore {
                        note.restore_version(shown[0].clone(), cx)
                    } else {
                        note.dismiss_versions(shown, cx)
                    }
                });
                finished(&note, cx);
                assert_eq!(shared.stored(), ("Plan".into(), "Current text".into()));
                assert_eq!(shared.open_versions(), ["a"], "{rewrite} {restore}");
                block_on(shared.runtime.shutdown()).unwrap();
            }
        }
    }

    #[gpui::test]
    fn a_version_rewritten_while_it_is_restored_is_offered_again(cx: &mut gpui::TestAppContext) {
        for title in [true, false] {
            let shared = Shared::new(cx);
            let (note, _) = shared.window(cx);
            shared.keep("a", title, "First version");
            listed(&note, &["a"], cx);
            let table = if title {
                "title ON sessions"
            } else {
                "body ON session_documents"
            };
            shared.sql(
                format!(
                    "CREATE TRIGGER rewrite AFTER UPDATE OF {table}
                     BEGIN UPDATE e2ee_field_conflicts SET value_json = '\"Rewritten\"'; END"
                ),
                vec![],
            );
            note.update(cx, |note, cx| note.use_other_version(cx));
            finished(&note, cx);
            let (stored_title, stored_body) = shared.stored();
            assert_eq!(
                if title { stored_title } else { stored_body },
                "First version"
            );
            assert_eq!(shared.open_versions(), ["a"]);
            wait_until(cx.executor(), "the rewritten version", || {
                note.read_with(cx, |note, _| {
                    note.versions
                        .kept()
                        .any(|conflict| conflict.value.as_ref() == "Rewritten")
                })
            });
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn an_edit_made_while_a_restore_waits_is_kept(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        for title in [true, false] {
            let shared = Shared::new(cx);
            let (note, memo) = shared.window(cx);
            shared.keep("a", title, "First version");
            listed(&note, &["a"], cx);
            let (release, gate) = futures::channel::oneshot::channel::<()>();
            let held = shared
                .runtime
                .submit(move |_| async move {
                    let _ = gate.await;
                    Ok(())
                })
                .unwrap();
            note.update(cx, |note, cx| note.use_other_version(cx));
            cx.run_until_parked();
            let elsewhere = title.then(|| {
                let session = shared.session.clone();
                shared
                    .runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "UPDATE sessions SET title = 'Fresh title' WHERE id = ?".into(),
                                vec![json!(session)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
            });
            if title {
                let window = cx.windows()[0];
                cx.update_window(window, |_, window, cx| {
                    note.update(cx, |note, cx| {
                        note.title.update(cx, |title, cx| {
                            title.replace_text_in_range(None, "typed", window, cx)
                        });
                        assert_eq!(note.title.read(cx).buffer.text, "Plan");
                    })
                })
                .unwrap();
            } else {
                memo.update(cx, |memo, cx| memo.replace_content(&doc("Fresh text"), cx));
            }
            release.send(()).unwrap();
            block_on(held.receive()).unwrap();
            if let Some(elsewhere) = elsewhere {
                block_on(elsewhere.receive()).unwrap();
            }
            finished(&note, cx);
            wait_until(cx.executor(), "the memo save", || {
                memo.read_with(cx, |memo, _| !memo.is_dirty())
            });
            assert_eq!(
                shared.stored(),
                if title {
                    ("Fresh title".into(), "Current text".into())
                } else {
                    ("Plan".into(), "Fresh text".into())
                }
            );
            assert_eq!(shared.open_versions(), ["a"]);
            assert!(note.read_with(cx, |note, _| !note.message.is_empty()));
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    fn offered(note: &Entity<NoteView>, cx: &mut gpui::TestAppContext) -> Vec<String> {
        let window = cx.windows()[0];
        cx.update_window(window, |_, window, cx| {
            let colors = crate::ui::theme::theme(window);
            note.update(cx, |note, cx| {
                let kept: Vec<_> = note
                    .versions
                    .kept()
                    .map(|kept| kept.id.to_string())
                    .collect();
                assert_eq!(
                    note.conflict_banner(colors, window, cx).is_some(),
                    !kept.is_empty()
                );
                kept
            })
        })
        .unwrap()
    }

    #[gpui::test]
    fn dismiss_offers_a_hidden_version_once_the_note_no_longer_has_it(
        cx: &mut gpui::TestAppContext,
    ) {
        for (change, left, message) in [
            ("", &[] as &[&str], ""),
            ("UPDATE sessions SET title = 'Renamed'", &["b"], ""),
            (
                "UPDATE session_documents SET body = CAST(x'ff' AS TEXT)",
                &["b"],
                "Could not resolve the conflict: Something went wrong. Try again.",
            ),
        ] {
            let shared = Shared::new(cx);
            let (note, _) = shared.window(cx);
            shared.keep("a", false, "First version");
            shared.keep("b", true, "Plan");
            listed(&note, &["a", "b"], cx);
            note.update(cx, |note, _| note.versions.cancel.cancel());
            cx.run_until_parked();
            assert_eq!(offered(&note, cx), ["a"]);
            if !change.is_empty() {
                shared.sql(change, vec![]);
            }
            note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
            finished(&note, cx);
            assert_eq!(shared.open_versions(), left, "{change}");
            assert_eq!(offered(&note, cx), left, "{change}");
            assert_eq!(note.read_with(cx, |note, _| note.message.clone()), message);
            if !left.is_empty() {
                note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
                finished(&note, cx);
                assert!(shared.open_versions().is_empty(), "{change}");
                assert!(offered(&note, cx).is_empty(), "{change}");
            }
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn pressing_dismiss_handles_only_the_versions_it_was_drawn_with(cx: &mut gpui::TestAppContext) {
        let shared = Shared::new(cx);
        let ((note, memo), (other, _)) = (shared.window(cx), shared.window(cx));
        shared.keep("a", false, "First version");
        listed(&note, &["a"], cx);
        note.update(cx, |note, _| note.versions.cancel.cancel());
        cx.run_until_parked();
        shared.keep("b", true, "Later title");
        listed(&other, &["a", "b"], cx);
        let delivered = other.read_with(cx, |note, _| note.versions.conflicts.clone());
        let window = cx.windows()[0];
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        let position = visual
            .debug_bounds("kept-version-dismiss")
            .unwrap()
            .center();
        visual.update(|window, cx| {
            memo.update(cx, |memo, cx| memo.replace_content(&doc("My draft"), cx));
            note.update(cx, |note, _| note.versions.conflicts = delivered);
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    position,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            assert!(note.read(cx).is_versions_busy());
        });
        finished(&note, cx);
        assert_eq!(shared.open_versions(), ["b"]);
        assert_eq!(offered(&note, cx), ["b"]);
        wait_until(cx.executor(), "the draft save", || {
            memo.read_with(cx, |memo, _| !memo.is_dirty())
        });
        assert_eq!(shared.stored(), ("Plan".into(), "My draft".into()));
        block_on(shared.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_save_conflict_choice_handles_only_what_its_banner_was_drawn_with(
        cx: &mut gpui::TestAppContext,
    ) {
        for keep in [true, false] {
            let shared = Shared::new(cx);
            let ((note, memo), (other, _)) = (shared.window(cx), shared.window(cx));
            shared.keep("a", true, "First title");
            listed(&note, &["a"], cx);
            memo.update(cx, |memo, cx| memo.replace_content(&doc("My draft"), cx));
            shared.write_memo("Their text");
            wait_until(cx.executor(), "the save conflict", || {
                memo.read_with(cx, |memo, _| memo.save_conflict())
            });
            note.update(cx, |note, _| note.versions.cancel.cancel());
            cx.executor().advance_clock(REPEATED_PRESS);
            cx.run_until_parked();
            shared.keep("b", true, "Later title");
            listed(&other, &["a", "b"], cx);
            let delivered = other.read_with(cx, |note, _| note.versions.conflicts.clone());
            let window = cx
                .windows()
                .into_iter()
                .find(|window| window.downcast::<NoteView>().unwrap().root(cx).unwrap() == note)
                .unwrap();
            let mut visual = gpui::VisualTestContext::from_window(window, cx);
            let choice = if keep {
                "save-conflict-keep"
            } else {
                "save-conflict-use-other"
            };
            let position = visual.debug_bounds(choice).unwrap().center();
            visual.update(|window, cx| {
                note.update(cx, |note, _| note.versions.conflicts = delivered);
                if !keep {
                    memo.update(cx, |memo, cx| memo.keep_draft(cx));
                }
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        position,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
                window.dispatch_event(
                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
                assert_eq!(note.read(cx).is_versions_busy(), keep);
            });
            if keep {
                finished(&note, cx);
            }
            wait_until(cx.executor(), "the kept draft", || {
                memo.read_with(cx, |memo, _| !memo.is_dirty() && !memo.save_conflict())
            });
            let open: &[&str] = if keep { &["b"] } else { &["a", "b"] };
            assert_eq!(shared.open_versions(), open);
            assert_eq!(shared.stored(), ("Plan".into(), "My draft".into()));
            block_on(shared.runtime.shutdown()).unwrap();
        }
    }

    fn press(
        visual: &mut gpui::VisualTestContext,
        memo: &Entity<EditorPane>,
        key: &'static str,
        held: bool,
    ) {
        visual.update(|window, cx| {
            let keystroke = Keystroke::parse(key).unwrap().with_simulated_ime();
            let typed = keystroke.key_char.clone();
            let event = gpui::PlatformInput::KeyDown(KeyDownEvent {
                keystroke,
                is_held: held,
                prefer_character_input: false,
            });
            if window.dispatch_event(event, cx).propagate
                && memo.focus_handle(cx).is_focused(window)
                && let Some(typed) = typed
            {
                memo.update(cx, |memo, cx| {
                    gpui::EntityInputHandler::replace_text_in_range(memo, None, &typed, window, cx)
                });
            }
        });
        visual.run_until_parked();
    }

    fn release(visual: &mut gpui::VisualTestContext, key: &'static str) {
        visual.simulate_event(gpui::KeyUpEvent {
            keystroke: Keystroke::parse(key).unwrap(),
        });
    }

    fn tap(visual: &mut gpui::VisualTestContext, memo: &Entity<EditorPane>, key: &'static str) {
        press(visual, memo, key, false);
        release(visual, key);
    }

    fn in_window(
        note: &Entity<NoteView>,
        cx: &mut gpui::TestAppContext,
    ) -> gpui::VisualTestContext {
        let window = cx
            .windows()
            .into_iter()
            .find(|window| window.downcast::<NoteView>().unwrap().root(cx).unwrap() == *note)
            .unwrap();
        gpui::VisualTestContext::from_window(window, cx)
    }

    fn conflicted(
        kept: &[&str],
        cx: &mut gpui::TestAppContext,
    ) -> (Shared, Entity<NoteView>, Entity<EditorPane>) {
        let shared = Shared::new(cx);
        let (note, memo) = shared.window(cx);
        for id in kept {
            shared.keep(id, true, "First title");
        }
        listed(&note, kept, cx);
        let draft = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "My draft"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Second line"}]},
        ]});
        memo.update(cx, |memo, cx| memo.replace_content(&draft.to_string(), cx));
        shared.write_memo("Their text");
        wait_until(cx.executor(), "the save conflict", || {
            memo.read_with(cx, |memo, _| memo.save_conflict())
        });
        cx.executor().advance_clock(REPEATED_PRESS);
        let mut visual = in_window(&note, cx);
        visual.update(|window, cx| memo.focus_handle(cx).focus(window, cx));
        visual.simulate_keystrokes("ctrl-end");
        (shared, note, memo)
    }

    fn focused_stop(
        note: &Entity<NoteView>,
        visual: &mut gpui::VisualTestContext,
    ) -> Option<usize> {
        visual.update(|window, cx| {
            let banner = note.read(cx).versions.banner.as_ref()?;
            banner.stops.iter().position(|stop| stop.is_focused(window))
        })
    }

    #[gpui::test]
    fn shift_tab_reaches_the_banner_only_after_composing(cx: &mut gpui::TestAppContext) {
        let (shared, note, memo) = conflicted(&[], cx);
        let mut visual = in_window(&note, cx);
        let marked = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                memo.update(cx, |memo, cx| {
                    gpui::EntityInputHandler::marked_text_range(memo, window, cx)
                })
            })
        };
        visual.update(|window, cx| {
            memo.update(cx, |memo, cx| {
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    memo, None, "한", None, window, cx,
                )
            })
        });
        let composing = marked(&mut visual);
        assert!(composing.is_some());
        visual.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("shift-tab").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        assert_eq!(focused_stop(&note, &mut visual), None);
        assert_eq!(marked(&mut visual), composing);
        visual.update(|window, cx| {
            assert!(memo.focus_handle(cx).is_focused(window));
            memo.update(cx, |memo, cx| {
                gpui::EntityInputHandler::unmark_text(memo, window, cx)
            })
        });
        visual.simulate_keystrokes("shift-tab");
        assert_eq!(focused_stop(&note, &mut visual), Some(2));
        let _ = block_on(shared.runtime.shutdown());
    }

    #[gpui::test]
    fn shift_tab_reaches_the_banner_from_a_list_item_that_cannot_be_outdented(
        cx: &mut gpui::TestAppContext,
    ) {
        let (shared, note, memo) = conflicted(&[], cx);
        let mut visual = in_window(&note, cx);
        let paragraph =
            |text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
        let draft = json!({"type": "doc", "content": [{"type": "bulletList", "content": [
            {"type": "listItem", "content": [
                paragraph("Bullet"),
                {"type": "taskList", "content": [
                    {"type": "taskItem", "attrs": {"status": "todo"}, "content": [paragraph("Task")]},
                ]},
            ]},
        ]}]});
        memo.update(cx, |memo, cx| memo.replace_content(&draft.to_string(), cx));
        visual.simulate_keystrokes("ctrl-end");
        let text = memo.read_with(cx, |memo, _| memo.document_body().unwrap());
        visual.simulate_keystrokes("shift-tab");
        assert_eq!(focused_stop(&note, &mut visual), Some(2));
        assert_eq!(
            memo.read_with(cx, |memo, _| memo.document_body().unwrap()),
            text
        );
        let _ = block_on(shared.runtime.shutdown());
    }

    #[gpui::test]
    fn a_version_arriving_during_a_press_stays_open(cx: &mut gpui::TestAppContext) {
        for (way, repeats) in [
            ("mouse", None),
            ("enter", None),
            ("space", None),
            ("enter", Some(false)),
            ("enter", Some(true)),
            ("notice", None),
            ("mouse with space", None),
        ] {
            let (shared, note, memo) = if way == "notice" {
                let shared = Shared::new(cx);
                let (note, memo) = shared.window(cx);
                shared.keep("a", true, "First title");
                listed(&note, &["a"], cx);
                (shared, note, memo)
            } else {
                conflicted(&["a"], cx)
            };
            let mut visual = in_window(&note, cx);
            let choice = if way == "notice" {
                "kept-version-dismiss"
            } else {
                "save-conflict-keep"
            };
            let position = visual.debug_bounds(choice).unwrap().center();
            let with_mouse = matches!(way, "mouse" | "notice" | "mouse with space");
            if way == "mouse with space" {
                visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
            }
            if with_mouse {
                visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
            } else {
                visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
                press(&mut visual, &memo, way, false);
            }
            shared.keep("b", true, "Later title");
            listed(&note, &["a", "b"], cx);
            if let Some(held) = repeats {
                press(&mut visual, &memo, way, held);
            }
            if way == "mouse with space" {
                press(&mut visual, &memo, "space", false);
                visual.simulate_mouse_move(position, Some(MouseButton::Left), Default::default());
            }
            if with_mouse {
                visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
            } else {
                release(&mut visual, way);
            }
            wait_until(
                cx.executor(),
                &format!("only the later version after {way} {repeats:?}"),
                || shared.open_versions() == ["b"],
            );
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_key_held_while_a_newer_text_arrives_does_not_choose_it(cx: &mut gpui::TestAppContext) {
        for (key, held, split, other) in [
            ("enter", false, false, false),
            ("enter", true, false, false),
            ("space", false, true, false),
            ("enter", false, false, true),
            ("space", false, false, true),
        ] {
            let (shared, note, memo) = conflicted(&[], cx);
            let mut visual = in_window(&note, cx);
            visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
            press(&mut visual, &memo, key, false);
            let before = note.read_with(cx, |note, cx| note.save_conflicts(cx));
            shared.write_memo("Newest text");
            wait_until(cx.executor(), "the newer text", || {
                note.read_with(cx, |note, cx| note.save_conflicts(cx) != before)
            });
            if other {
                tap(&mut visual, &memo, "f5");
            }
            for _ in 0..3 {
                cx.executor().advance_clock(REPEATED_PRESS);
                if split {
                    release(&mut visual, key);
                }
                press(&mut visual, &memo, key, held);
            }
            release(&mut visual, key);
            assert!(
                memo.read_with(cx, |memo, _| memo.save_conflict()),
                "{key} {held} {split} {other}"
            );
            assert_eq!(focused_stop(&note, &mut visual), Some(0));
            cx.executor().advance_clock(HELD_KEY_GAP);
            tap(&mut visual, &memo, key);
            assert!(memo.read_with(cx, |memo, _| !memo.save_conflict()));
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_double_press_on_a_refused_choice_acts_once(cx: &mut gpui::TestAppContext) {
        for key in ["enter", "space"] {
            let (shared, note, memo) = conflicted(&[], cx);
            let mut visual = in_window(&note, cx);
            visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
            memo.update(cx, |memo, cx| {
                memo.set_read_only_reason(EditorReadOnlyReason::WritersPaused, true, cx)
            });
            tap(&mut visual, &memo, key);
            memo.update(cx, |memo, cx| {
                memo.set_read_only_reason(EditorReadOnlyReason::WritersPaused, false, cx)
            });
            cx.executor().advance_clock(REPEATED_PRESS / 2);
            tap(&mut visual, &memo, key);
            assert!(memo.read_with(cx, |memo, _| memo.save_conflict()), "{key}");
            cx.executor().advance_clock(REPEATED_PRESS);
            tap(&mut visual, &memo, key);
            assert!(memo.read_with(cx, |memo, _| !memo.save_conflict()), "{key}");
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn keys_aimed_at_a_banner_that_ended_are_not_typed(cx: &mut gpui::TestAppContext) {
        for key in ["enter", "space"] {
            for down in [false, true] {
                let (shared, note, memo) = conflicted(&[], cx);
                let mut visual = in_window(&note, cx);
                let text = |cx: &mut gpui::TestAppContext| {
                    memo.read_with(cx, |memo, _| memo.document_body().unwrap())
                };
                let draft = text(cx);
                visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
                if down {
                    press(&mut visual, &memo, key, false);
                }
                memo.update(cx, |memo, cx| memo.keep_draft(cx));
                visual.run_until_parked();
                assert!(
                    visual.update(|window, cx| memo.focus_handle(cx).is_focused(window)),
                    "the text takes over"
                );
                if down {
                    for held in [false, true] {
                        cx.executor().advance_clock(REPEATED_PRESS);
                        press(&mut visual, &memo, key, held);
                    }
                    tap(&mut visual, &memo, "f5");
                    for held in [false, true] {
                        cx.executor().advance_clock(HELD_KEY_GAP / 2);
                        press(&mut visual, &memo, key, held);
                    }
                    release(&mut visual, key);
                    assert_eq!(text(cx), draft, "{key} still held");
                    cx.executor().advance_clock(HELD_KEY_GAP);
                } else {
                    cx.executor().advance_clock(REPEATED_PRESS / 2);
                    tap(&mut visual, &memo, key);
                    assert_eq!(text(cx), draft, "{key} meant for the button");
                    cx.executor().advance_clock(REPEATED_PRESS);
                }
                tap(&mut visual, &memo, key);
                assert_ne!(text(cx), draft, "{key} is typed again");
                let _ = block_on(shared.runtime.shutdown());
            }
        }
    }

    #[gpui::test]
    fn a_missed_key_release_does_not_silence_later_typing(cx: &mut gpui::TestAppContext) {
        for key in ["enter", "space"] {
            for waited in [Duration::ZERO, HELD_KEY_GAP] {
                let (shared, note, memo) = conflicted(&[], cx);
                let mut visual = in_window(&note, cx);
                visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
                press(&mut visual, &memo, key, false);
                cx.executor().advance_clock(waited);
                tap(&mut visual, &memo, "escape");
                tap(&mut visual, &memo, "x");
                let typed = memo.read_with(cx, |memo, _| memo.document_body().unwrap());
                tap(&mut visual, &memo, key);
                assert_ne!(
                    memo.read_with(cx, |memo, _| memo.document_body().unwrap()),
                    typed,
                    "{key} {waited:?}"
                );
                let _ = block_on(shared.runtime.shutdown());
            }
        }
    }

    #[gpui::test]
    fn a_key_held_while_the_mouse_chooses_is_not_typed(cx: &mut gpui::TestAppContext) {
        for (key, split, left, held) in [
            ("enter", false, "never", true),
            ("enter", true, "never", true),
            ("space", false, "never", true),
            ("space", true, "never", true),
            ("space", false, "before", true),
            ("space", false, "before", false),
            ("space", false, "after", false),
        ] {
            let (shared, note, memo) = conflicted(&[], cx);
            let mut visual = in_window(&note, cx);
            let text = |cx: &mut gpui::TestAppContext| {
                memo.read_with(cx, |memo, _| memo.document_body().unwrap())
            };
            let leave = |visual: &mut gpui::VisualTestContext| {
                visual.update(|window, _| window.activate_window());
                visual.run_until_parked();
                visual.deactivate_window();
                visual.run_until_parked();
            };
            let draft = text(cx);
            visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
            let position = visual.debug_bounds("save-conflict-keep").unwrap().center();
            press(&mut visual, &memo, key, false);
            if left == "before" {
                leave(&mut visual);
                if held {
                    press(&mut visual, &memo, key, false);
                }
            }
            visual.simulate_mouse_move(position, None, Default::default());
            visual.simulate_click(position, Default::default());
            assert!(memo.read_with(cx, |memo, _| !memo.save_conflict()));
            if left == "after" {
                leave(&mut visual);
                if cfg!(target_os = "linux") {
                    tap(&mut visual, &memo, key);
                    assert_eq!(text(cx), draft, "{key} {split} {left} {held}");
                    cx.executor().advance_clock(HELD_KEY_GAP);
                }
            }
            if held {
                tap(&mut visual, &memo, "f5");
                for _ in 0..3 {
                    cx.executor().advance_clock(REPEATED_PRESS);
                    if split {
                        release(&mut visual, key);
                    }
                    press(&mut visual, &memo, key, false);
                }
                release(&mut visual, key);
                assert_eq!(text(cx), draft, "{key} {split} {left}");
                cx.executor().advance_clock(HELD_KEY_GAP);
            }
            tap(&mut visual, &memo, key);
            assert_ne!(text(cx), draft, "{key} {split} {left} {held}");
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn a_key_held_while_the_window_is_left_after_a_choice_is_not_typed(
        cx: &mut gpui::TestAppContext,
    ) {
        for key in ["enter", "space"] {
            for after in ["held", "split", "released", "typed"] {
                let (shared, note, memo) = conflicted(&[], cx);
                let mut visual = in_window(&note, cx);
                let text = |cx: &mut gpui::TestAppContext| {
                    memo.read_with(cx, |memo, _| memo.document_body().unwrap())
                };
                let mut before = text(cx);
                visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
                let position = visual.debug_bounds("save-conflict-keep").unwrap().center();
                press(&mut visual, &memo, key, false);
                visual.simulate_click(position, Default::default());
                assert!(memo.read_with(cx, |memo, _| !memo.save_conflict()));
                visual.update(|window, _| window.activate_window());
                visual.run_until_parked();
                visual.deactivate_window();
                visual.run_until_parked();
                visual.update(|window, _| window.activate_window());
                visual.run_until_parked();
                cx.executor().advance_clock(REPEATED_PRESS);
                if after == "typed" {
                    tap(&mut visual, &memo, "x");
                    before = text(cx);
                } else {
                    press(&mut visual, &memo, key, false);
                    for _ in 0..if after == "released" { 0 } else { 3 } {
                        cx.executor().advance_clock(REPEATED_PRESS);
                        if after == "split" {
                            release(&mut visual, key);
                        }
                        press(&mut visual, &memo, key, false);
                    }
                    release(&mut visual, key);
                    assert_eq!(text(cx), before, "{key} {after}");
                    cx.executor().advance_clock(HELD_KEY_GAP);
                }
                tap(&mut visual, &memo, key);
                assert_ne!(text(cx), before, "{key} {after}");
                let _ = block_on(shared.runtime.shutdown());
            }
        }
    }

    #[gpui::test]
    fn typing_right_after_a_choice_keeps_every_key(cx: &mut gpui::TestAppContext) {
        for (up, waited) in [
            ("space", Duration::from_millis(40)),
            ("nobreakspace", HELD_KEY_GAP),
        ] {
            let (shared, note, memo) = conflicted(&[], cx);
            let mut visual = in_window(&note, cx);
            visual.simulate_keystrokes("shift-tab shift-tab shift-tab");
            tap(&mut visual, &memo, "space");
            assert!(memo.read_with(cx, |memo, _| !memo.save_conflict()));
            press(&mut visual, &memo, "space", false);
            release(&mut visual, up);
            cx.executor().advance_clock(waited);
            if up == "space" {
                tap(&mut visual, &memo, "x");
                cx.executor().advance_clock(waited);
            }
            let before = memo.read_with(cx, |memo, _| memo.document_body().unwrap());
            tap(&mut visual, &memo, "space");
            assert_ne!(
                memo.read_with(cx, |memo, _| memo.document_body().unwrap()),
                before,
                "{up}"
            );
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_key_held_past_a_replaced_banner_settles_nothing_more(cx: &mut gpui::TestAppContext) {
        for (key, held, split) in [
            ("enter", false, true),
            ("space", false, true),
            ("space", true, false),
        ] {
            let (shared, note, memo) = conflicted(&[], cx);
            shared.sql(
                "INSERT INTO session_documents (id, session_id, kind, title, body_format, body)
                 VALUES ('summary', ?, 'summary', '', 'prosemirror_json', ?)",
                vec![json!(shared.session), json!(doc("Summary"))],
            );
            wait_until(cx.executor(), "the summary", || {
                note.read_with(cx, |note, _| !note.details.summaries.is_empty())
            });
            let mut visual = in_window(&note, cx);
            let summary = visual
                .update(|window, cx| {
                    note.update(cx, |note, cx| {
                        note.view = Some(NoteTab::Memos);
                        note.open_summary_editor_for_test("summary", window, cx)
                    })
                })
                .unwrap();
            wait_until(cx.executor(), "the summary load", || {
                summary.read_with(cx, |summary, _| summary.is_loaded())
            });
            summary.update(cx, |summary, cx| {
                summary.replace_content(&doc("Summary draft"), cx)
            });
            shared.sql(
                "UPDATE session_documents SET body = ?,
                   updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
                 WHERE id = 'summary'",
                vec![json!(doc("Their summary"))],
            );
            wait_until(cx.executor(), "both conflicts", || {
                note.read_with(cx, |note, cx| note.save_conflicts(cx).len() == 2)
            });
            visual.update(|window, cx| memo.focus_handle(cx).focus(window, cx));
            visual.simulate_keystrokes("shift-tab shift-tab");
            assert_eq!(focused_stop(&note, &mut visual), Some(1));
            tap(&mut visual, &memo, key);
            wait_until(cx.executor(), "the memo settle", || {
                memo.read_with(cx, |memo, _| !memo.save_conflict())
            });
            visual.run_until_parked();
            let text = memo.read_with(cx, |memo, _| memo.document_body().unwrap());
            for _ in 0..3 {
                press(&mut visual, &memo, key, held);
                if split {
                    release(&mut visual, key);
                }
            }
            memo.read_with(cx, |memo, _| {
                assert_eq!(memo.document_body().unwrap(), text)
            });
            assert!(summary.read_with(cx, |summary, _| summary.save_conflict()));
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn another_notes_banner_state_does_not_carry_over(cx: &mut gpui::TestAppContext) {
        let (shared, note, _memo) = conflicted(&[], cx);
        let second = block_on(
            shared
                .runtime
                .create_note("Second".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let next = Shared {
            _directory: tempfile::tempdir().unwrap(),
            runtime: shared.runtime.clone(),
            session: second.summary.id.clone(),
        };
        next.keep("b", true, "Other title");
        note.update(cx, |note, cx| note.show(second, cx));
        listed(&note, &["b"], cx);
        let mut visual = in_window(&note, cx);
        let dismiss = visual.debug_bounds("kept-version-dismiss").unwrap();
        visual.simulate_click(dismiss.center(), Default::default());
        wait_until(cx.executor(), "the dismissed version", || {
            shared.open_versions().is_empty()
        });
        let _ = block_on(shared.runtime.shutdown());
    }

    #[gpui::test]
    fn leaving_the_banner_reaches_something_shown_without_an_editor(cx: &mut gpui::TestAppContext) {
        for (way, viewing) in [
            ("escape", false),
            ("tab", false),
            ("ends", false),
            ("escape", true),
            ("ends", true),
        ] {
            let (shared, note, memo) = conflicted(&["a"], cx);
            let mut visual = in_window(&note, cx);
            visual.update(|window, cx| {
                note.update(cx, |note, cx| {
                    if viewing {
                        note.view_kept_version(window, cx);
                    } else {
                        note.stopped = true;
                        note.view = Some(NoteTab::Summary(
                            format!("summary:{}", shared.session.0).into(),
                        ));
                    }
                    let banner = note.versions.banner.as_mut().unwrap();
                    banner.return_focus = Some(memo.focus_handle(cx));
                    banner.stops[2].focus(window, cx);
                    cx.notify();
                })
            });
            visual.run_until_parked();
            assert_eq!(focused_stop(&note, &mut visual), Some(2));
            if way == "ends" {
                memo.update(cx, |memo, cx| memo.keep_draft(cx));
                visual.run_until_parked();
            } else {
                visual.simulate_keystrokes(way);
            }
            visual.update(|window, cx| {
                let note = note.read(cx);
                let shown = match &note.versions.viewing {
                    Some(viewing) => viewing.focus.clone(),
                    None => note.title.focus_handle(cx),
                };
                assert!(
                    shown.is_focused(window) && shown.is_rendered(window),
                    "{way} {viewing}"
                );
            });
            let _ = block_on(shared.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn dismissing_the_notice_leaves_an_unsaved_draft_undecided(cx: &mut gpui::TestAppContext) {
        let shared = Shared::new(cx);
        let (note, memo) = shared.window(cx);
        shared.keep("a", false, "First version");
        listed(&note, &["a"], cx);
        let painted = note.read_with(cx, |note, _| note.versions.conflicts.clone());
        memo.update(cx, |memo, cx| memo.replace_content(&doc("My draft"), cx));
        shared.write_memo("Their text");
        wait_until(cx.executor(), "the save conflict", || {
            memo.read_with(cx, |memo, _| memo.save_conflict())
        });
        shared.keep("b", true, "Later title");
        listed(&note, &["a", "b"], cx);
        note.update(cx, |note, cx| note.dismiss_versions(painted, cx));
        finished(&note, cx);
        assert_eq!(shared.open_versions(), ["b"]);
        assert_eq!(shared.stored().1, "Their text");
        memo.read_with(cx, |memo, _| {
            assert!(memo.save_conflict());
            assert!(memo.document_body().unwrap().contains("My draft"));
        });
        note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
        wait_until(cx.executor(), "the kept draft", || {
            memo.read_with(cx, |memo, _| !memo.is_dirty() && !memo.save_conflict())
        });
        assert_eq!(shared.stored().1, "My draft");
        block_on(shared.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_late_title_resolution_leaves_the_next_note_alone(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime) = library(cx);
        let first = block_on(runtime.create_note("First".into()).unwrap().receive()).unwrap();
        let second = block_on(runtime.create_note("Second".into()).unwrap().receive()).unwrap();
        let execute = |sql: &'static str, id: &SessionId| {
            let id = id.clone();
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![json!(id)])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        execute(
            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
             VALUES ('title', 'sessions', ?, 'title', '\"Their title\"')",
            &first.summary.id,
        );
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let first_id = first.summary.id.clone();
        note.update(cx, |note, cx| note.show(first, cx));
        wait_until(cx.executor(), "the version conflict load", || {
            note.read_with(cx, |note, _| note.versions.conflicts.len() == 1)
        });
        note.update(cx, |note, cx| {
            note.use_other_version(cx);
            note.show(second.clone(), cx);
        });
        wait_until(cx.executor(), "the conflict marked resolved", || {
            execute(
                "SELECT resolved_at FROM e2ee_field_conflicts WHERE row_id = ?",
                &first_id,
            )[0]["resolved_at"]
                .is_string()
        });
        cx.run_until_parked();
        note.read_with(cx, |note, cx| {
            assert_eq!(note.session_id(), Some(&second.summary.id));
            assert_eq!(note.title.read(cx).buffer.text, "Second");
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn in_flight_version_operation_blocks_note_close_navigation_and_delete(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_directory, runtime) = library(cx);
        let first = block_on(runtime.create_note("First".into()).unwrap().receive()).unwrap();
        let second = block_on(runtime.create_note("Second".into()).unwrap().receive()).unwrap();
        let execute = |sql: &'static str, id: &SessionId| {
            let id = id.clone();
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![json!(id)])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        execute(
            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
             VALUES ('c1', 'sessions', ?, 'title', '\"Remote title\"')",
            &first.summary.id,
        );
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let first_id = first.summary.id.clone();
        note.update(cx, |note, cx| note.show(first, cx));
        wait_until(cx.executor(), "the version conflict load", || {
            note.read_with(cx, |note, _| note.versions.conflicts.len() == 1)
        });

        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let gate = runtime
            .submit(move |_| async move {
                let _ = gate_rx.await;
                Ok(())
            })
            .unwrap();

        note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
        note.read_with(cx, |note, cx| {
            assert!(note.is_versions_busy());
            assert!(note.is_busy());
            assert!(!note.can_close(cx));
        });

        note.update(cx, |note, cx| {
            note.open(second.summary.id.clone(), cx);
            assert!(
                !note.load_phase.is_opening(),
                "open must be refused while a version operation is in flight"
            );
            let flushes = note.flush_drafts(std::slice::from_ref(&first_id), &[], cx);
            assert_eq!(flushes.len(), 1);
            assert!(matches!(
                block_on(flushes.into_iter().next().unwrap()),
                Ok(Err(ServiceError::Busy))
            ));
        });

        gate_tx.send(()).unwrap();
        block_on(gate.receive()).unwrap();
        wait_until(cx.executor(), "the version operation finish", || {
            note.read_with(cx, |note, _| !note.is_versions_busy())
        });
        note.read_with(cx, |note, cx| {
            assert!(!note.is_busy());
            assert!(note.can_close(cx));
            assert_eq!(note.session_id(), Some(&first_id));
        });
        drop(note);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_choice_for_an_ended_save_conflict_restores_no_older_version() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("versions.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(runtime.create_note("Plan".into()).unwrap().receive()).unwrap();
        let id = open.summary.id.clone();
        let kept = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                         VALUES ('title', 'sessions', ?, 'title', '\"Older title\"')"
                            .into(),
                        vec![json!(id)],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        block_on(kept.receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(800.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| NoteView::new(view_runtime, window, cx),
        );
        window.update_view(|note, _, cx| note.show(open, cx));
        crate::test_support::block_until("the kept version", || {
            window.update_view(|note, _, _| note.versions.kept().count() == 1)
        });
        for choice in [
            NoteView::use_other_version,
            NoteView::keep_this_version_for_test,
        ] {
            window.update_view(|note, _, cx| {
                note.settle_shown_conflicts(&[(1, 1)], &ClickEvent::default(), choice, cx);
                assert!(!note.versions.is_busy());
            });
        }
        block_on(runtime.shutdown()).unwrap();
    }
}
