use std::{collections::HashSet, ops::Range, sync::Arc};

use desktop_runtime::CancellationToken;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, MouseButton, Render,
    SharedString, Subscription, WeakEntity, Window, anchored, deferred, div, prelude::*, px,
};
use serde_json::Value;

use super::{SharingCloud, popover::icon};
use crate::ui::components::{Button, ButtonVariant};
use crate::{
    editor::{
        EditorPane,
        comment_anchors::{
            CommentAnchor, EditorCommentEvent, ResolvedCommentAnchor, resolve_comment_anchors,
            restore_comment_anchors,
        },
    },
    ui::{
        a11y::Accessible,
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
    },
};

pub const MAX_COMMENT_BODY_BYTES: usize = 16 * 1024;

pub fn hash_share_projection(title: &str, body: &Value) -> String {
    use sha2::{Digest, Sha256};

    fn write_canonical(value: &Value, out: &mut String) {
        match value {
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_canonical(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (index, key) in keys.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_default());
                    out.push(':');
                    write_canonical(&map[key], out);
                }
                out.push('}');
            }
            other => {
                out.push_str(&serde_json::to_string(other).unwrap_or_default());
            }
        }
    }

    let payload = serde_json::json!({
        "body": body,
        "title": title.trim(),
    });
    let mut canonical = String::new();
    write_canonical(&payload, &mut canonical);
    Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareComment {
    pub comment_id: Arc<str>,
    pub is_author: bool,
    pub snapshot_content_revision: u64,
    pub body: String,
    pub anchor: Option<CommentAnchor>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PublishedShareSnapshot {
    pub share_id: String,
    pub schema_version: u64,
    pub content_revision: u64,
    pub title: String,
    pub body: Value,
    pub attachments: Vec<Value>,
    pub web_editable: bool,
    pub access_version: u64,
    pub published_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WebEditOutcome {
    Saved(PublishedShareSnapshot),
    Conflict(PublishedShareSnapshot),
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebEditBase {
    pub content_revision: u64,
    pub title: String,
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManagedShareSnapshotInput {
    pub account_id: String,
    pub share_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub content_revision: u64,
    pub title: String,
    pub body: Value,
    pub attachments: Vec<Value>,
    pub web_edit_base: Option<WebEditBase>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SharedNoteDraft {
    pub title: String,
    pub body: Value,
    pub attachment_ids: Vec<String>,
    pub editor_revision: Option<u64>,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SharedNoteConflictRecovery {
    pub draft: SharedNoteDraft,
    pub remote: PublishedShareSnapshot,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SharedNoteSaveSnapshot {
    pub saving: bool,
    pub pending_draft: Option<SharedNoteDraft>,
    pub conflict: Option<SharedNoteConflictRecovery>,
    pub error: Option<(String, SharedNoteDraft)>,
    pub latest_revision: Option<u64>,
    pub latest_generation: u64,
    pub acknowledged_generation: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SharedNoteSaveUpdate {
    Saving {
        generation: u64,
    },
    Saved {
        snapshot: PublishedShareSnapshot,
        editor_revision: Option<u64>,
        generation: u64,
        has_more_pending: bool,
    },
    Conflict(SharedNoteConflictRecovery),
    Error {
        message: String,
        draft: SharedNoteDraft,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconciliationOutcome {
    Imported,
    Conflict,
    UpToDate,
    Deferred,
    Skipped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoPublishOutcome {
    Published,
    Unchanged,
    Conflict,
    Skipped,
}

#[derive(Clone, Debug)]
pub enum CommentsEvent {
    OpenRequested,
    Updated,
    Submitted { draft: String },
}

pub struct CommentsController {
    share_id: String,
    can_comment: bool,
    manage_access: bool,
    content_revision: Option<u64>,
    comments: Vec<ShareComment>,
    resolved_ids: HashSet<Arc<str>>,
    active_comment_id: Option<Arc<str>>,
    draft_anchor: Option<CommentAnchor>,
    loading: bool,
    submitting: bool,
    deleting_id: Option<Arc<str>>,
    error: Option<SharedString>,
    editor: Option<WeakEntity<EditorPane>>,
    editor_sub: Option<Subscription>,
    cancel: CancellationToken,
}

impl EventEmitter<CommentsEvent> for CommentsController {}

impl CommentsController {
    pub fn new(
        share_id: String,
        can_comment: bool,
        manage_access: bool,
        content_revision: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            share_id,
            can_comment,
            manage_access,
            content_revision,
            comments: Vec::new(),
            resolved_ids: HashSet::new(),
            active_comment_id: None,
            draft_anchor: None,
            loading: false,
            submitting: false,
            deleting_id: None,
            error: None,
            editor: None,
            editor_sub: None,
            cancel: CancellationToken::new(),
        };
        this.refresh(cx);
        this
    }

    pub fn can_comment(&self) -> bool {
        self.can_comment
    }

    pub fn manage_access(&self) -> bool {
        self.manage_access
    }

    pub fn count(&self) -> usize {
        self.comments.len()
    }

    pub fn update_access(
        &mut self,
        can_comment: bool,
        manage_access: bool,
        content_revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.can_comment != can_comment
            || self.manage_access != manage_access
            || self.content_revision != content_revision;
        self.can_comment = can_comment;
        self.manage_access = manage_access;
        self.content_revision = content_revision;
        if changed {
            self.sync_editor_anchors(cx);
            cx.notify();
        }
    }

    pub fn attach_editor(&mut self, editor: &Entity<EditorPane>, cx: &mut Context<Self>) {
        if self
            .editor
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|existing| existing == *editor)
        {
            self.sync_editor_anchors(cx);
            return;
        }
        self.detach_editor(cx);
        let sub = cx.subscribe(
            editor,
            |this, _, event: &EditorCommentEvent, cx| match event {
                EditorCommentEvent::CommentSelectionRequested(anchor) => {
                    if this.can_comment {
                        this.draft_anchor = Some(anchor.clone());
                        this.error = None;
                        cx.emit(CommentsEvent::OpenRequested);
                        cx.notify();
                    }
                }
                EditorCommentEvent::AnchorClicked { comment_ids, .. } => {
                    this.active_comment_id = comment_ids.first().cloned();
                    cx.emit(CommentsEvent::OpenRequested);
                    cx.notify();
                }
                EditorCommentEvent::TextInserted(range) => {
                    this.restore_editor_anchors(range.clone(), false, cx)
                }
                EditorCommentEvent::AnchorsRecalled(range) => {
                    this.restore_editor_anchors(range.clone(), true, cx)
                }
            },
        );
        self.editor = Some(editor.downgrade());
        self.editor_sub = Some(sub);
        self.sync_editor_anchors(cx);
    }

    pub fn detach_editor(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = self.editor.take().and_then(|weak| weak.upgrade()) {
            editor.update(cx, |editor, cx| {
                editor.set_can_comment(false, cx);
                editor.set_comments(std::iter::empty());
                editor.set_comment_anchors(Vec::new(), cx);
                editor.set_active_comment_id(None, cx);
            });
        }
        self.editor_sub = None;
        self.resolved_ids.clear();
    }

    pub fn sync_editor_anchors(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let can_comment = self.can_comment;
        let active = self.active_comment_id.clone();
        let pane = editor.read(cx);
        let split = pane.split_comments();
        let resolved: Vec<ResolvedCommentAnchor> = pane.document().map_or_else(Vec::new, |doc| {
            resolve_comment_anchors(
                doc,
                self.content_revision,
                self.anchored_comments()
                    .filter(|(id, ..)| !split.contains(id)),
                pane.tracked_comment_anchors(),
            )
        });
        self.resolved_ids = resolved
            .iter()
            .map(|anchor| anchor.comment_id.clone())
            .collect();
        editor.update(cx, |editor, cx| {
            editor.set_can_comment(can_comment, cx);
            editor.set_comments(self.anchored_comments().map(|(id, ..)| id));
            editor.set_comment_anchors(resolved, cx);
            editor.set_active_comment_id(active, cx);
        });
    }

    fn anchored_comments(&self) -> impl Iterator<Item = (Arc<str>, &CommentAnchor, Option<u64>)> {
        self.comments.iter().filter_map(|comment| {
            Some((
                comment.comment_id.clone(),
                comment.anchor.as_ref()?,
                Some(comment.snapshot_content_revision),
            ))
        })
    }

    fn restore_editor_anchors(
        &mut self,
        inserted: Range<usize>,
        recalled: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let pane = editor.read(cx);
        let Some(document) = pane.document() else {
            return;
        };
        if recalled && inserted.is_empty() {
            self.resolved_ids = pane
                .comment_anchors()
                .iter()
                .map(|anchor| anchor.comment_id.clone())
                .collect();
            return;
        }
        let split = pane.split_comments();
        let restored = restore_comment_anchors(
            document,
            self.content_revision,
            self.anchored_comments()
                .filter(|(id, ..)| !split.contains(id)),
            pane.comment_anchors(),
            inserted,
            recalled,
        );
        self.resolved_ids = restored
            .iter()
            .map(|anchor| anchor.comment_id.clone())
            .collect();
        editor.update(cx, |editor, cx| editor.set_comment_anchors(restored, cx));
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let share_id = self.share_id.clone();
        self.loading = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cloud.list_comments(share_id).await;
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(comments) => {
                        this.comments = comments;
                        if this.active_comment_id.as_ref().is_some_and(|active| {
                            !this.comments.iter().any(|c| c.comment_id == *active)
                        }) {
                            this.active_comment_id = None;
                        }
                        this.error = None;
                        this.sync_editor_anchors(cx);
                        cx.emit(CommentsEvent::Updated);
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_draft_anchor(&mut self, anchor: Option<CommentAnchor>, cx: &mut Context<Self>) {
        self.draft_anchor = anchor;
        self.error = None;
        cx.notify();
    }

    pub fn select_comment(&mut self, comment_id: Option<Arc<str>>, cx: &mut Context<Self>) {
        self.active_comment_id = comment_id.clone();
        if let Some(editor) = self.editor.as_ref().and_then(WeakEntity::upgrade) {
            editor.update(cx, |editor, cx| {
                if let Some(id) = &comment_id {
                    if !editor.scroll_to_comment(id, cx) {
                        editor.set_active_comment_id(Some(id.clone()), cx);
                    }
                } else {
                    editor.set_active_comment_id(None, cx);
                }
            });
        }
        cx.notify();
    }

    pub fn submit_comment(
        &mut self,
        body: String,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        if !self.can_comment || self.submitting {
            return Err("Commenting is not available.".into());
        }
        let trimmed = body.trim().to_owned();
        if trimmed.is_empty() {
            let err: SharedString = "Write a comment before posting.".into();
            self.error = Some(err.clone());
            cx.notify();
            return Err(err);
        }
        if trimmed.len() > MAX_COMMENT_BODY_BYTES {
            let err: SharedString = "Comments must be 16 KB or shorter.".into();
            self.error = Some(err.clone());
            cx.notify();
            return Err(err);
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            let err: SharedString = "Sign in to post comments.".into();
            self.error = Some(err.clone());
            cx.notify();
            return Err(err);
        };
        self.submitting = true;
        self.error = None;
        let share_id = self.share_id.clone();
        let anchor = self.draft_anchor.clone();
        let submitted_draft = body;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cloud.create_comment(share_id, trimmed, anchor).await;
            let _ = this.update(cx, |this, cx| {
                this.submitting = false;
                match result {
                    Ok(comment) => {
                        let id = comment.comment_id.clone();
                        this.comments.push(comment);
                        this.draft_anchor = None;
                        this.active_comment_id = Some(id);
                        this.error = None;
                        this.sync_editor_anchors(cx);
                        cx.emit(CommentsEvent::Submitted {
                            draft: submitted_draft,
                        });
                        cx.emit(CommentsEvent::Updated);
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    pub fn delete_comment(&mut self, comment_id: Arc<str>, cx: &mut Context<Self>) {
        if self.deleting_id.is_some() {
            return;
        }
        let allowed = self
            .comments
            .iter()
            .find(|c| c.comment_id == comment_id)
            .is_some_and(|c| c.is_author || self.manage_access);
        if !allowed {
            return;
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        self.deleting_id = Some(comment_id.clone());
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cloud.delete_comment(comment_id.to_string()).await;
            let _ = this.update(cx, |this, cx| {
                this.deleting_id = None;
                match result {
                    Ok(()) => {
                        this.comments.retain(|c| c.comment_id != comment_id);
                        if this.active_comment_id.as_ref() == Some(&comment_id) {
                            this.active_comment_id = None;
                        }
                        this.sync_editor_anchors(cx);
                        cx.emit(CommentsEvent::Updated);
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Drop for CommentsController {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone, Debug)]
pub enum CommentsPopoverEvent {
    Dismiss,
}

pub struct CommentsPopover {
    controller: Entity<CommentsController>,
    composer: Entity<TextInput>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CommentsPopoverEvent> for CommentsPopover {}

impl Focusable for CommentsPopover {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CommentsPopover {
    pub fn new(
        controller: Entity<CommentsController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = cx.new(|cx| TextInput::new("Add a comment…", cx).multiline());
        let focus = cx.focus_handle();
        let sub_ctrl = cx.observe(&controller, |_, _, cx| cx.notify());
        let sub_input = cx.subscribe(&composer, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Submitted) {
                this.submit(cx);
            }
        });
        let sub_ctrl_events = cx.subscribe(&controller, |this, _, event: &CommentsEvent, cx| {
            if let CommentsEvent::Submitted { draft } = event
                && this.composer.read(cx).buffer.text == *draft
            {
                this.composer
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
            }
        });
        focus.focus(window, cx);
        Self {
            controller,
            composer,
            focus,
            _subscriptions: vec![sub_ctrl, sub_input, sub_ctrl_events],
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let body = self.composer.read(cx).buffer.text.clone();
        let _ = self
            .controller
            .update(cx, |ctrl, cx| ctrl.submit_comment(body, cx));
        cx.notify();
    }

    fn render_comment(
        &self,
        comment: &ShareComment,
        active: bool,
        resolved: bool,
        can_delete: bool,
        deleting: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = comment.comment_id.clone();
        let click_id = id.clone();
        let delete_id = id.clone();
        let quote = comment.anchor.as_ref().map(|a| a.quote_exact.clone());
        let orphaned = comment.anchor.is_some() && !resolved;
        let amber_bg = gpui::hsla(43. / 360., 0.96, 0.56, 0.16);
        let amber_border = gpui::hsla(38. / 360., 0.92, 0.50, 0.55);

        div()
            .id(SharedString::from(format!("share-comment-{id}")))
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .rounded(radius::LG)
            .border_1()
            .border_color(if active {
                amber_border
            } else {
                colors.border.opacity(0.6)
            })
            .bg(if active {
                colors.accent.opacity(0.45)
            } else {
                colors.card
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.controller.update(cx, |ctrl, cx| {
                    ctrl.select_comment(Some(click_id.clone()), cx)
                });
            }))
            .when_some(quote, |card, quote| {
                card.child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded(radius::SM)
                        .border_l_2()
                        .border_color(amber_border)
                        .bg(amber_bg)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.foreground)
                                .child(truncate_quote(&quote, 120)),
                        )
                        .when(orphaned, |pill| {
                            pill.child(
                                div()
                                    .text_size(px(10.))
                                    .line_height(px(14.))
                                    .text_color(colors.muted_foreground)
                                    .child("Orphaned quote · passage edited"),
                            )
                        }),
                )
            })
            .child(
                div()
                    .text_sm()
                    .line_height(px(19.))
                    .text_color(colors.foreground)
                    .child(comment.body.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(format!(
                                "{}{}",
                                if comment.is_author { "You · " } else { "" },
                                short_timestamp(&comment.created_at)
                            )),
                    )
                    .when(can_delete, |row| {
                        let delete_comment = crate::i18n::t_resolved("Delete comment", cx);
                        row.child(
                            div()
                                .id(SharedString::from(format!("delete-comment-{delete_id}")))
                                .a11y_button(delete_comment.text)
                                .a11y_language(delete_comment.locale)
                                .size(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::FULL)
                                .cursor_pointer()
                                .hover(|style| style.bg(colors.accent))
                                .when(!deleting, |btn| {
                                    btn.on_click(cx.listener(move |this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.delete_comment(delete_id.clone(), cx)
                                        });
                                        cx.stop_propagation();
                                    }))
                                })
                                .child(icon("sharing/TrashIcon.svg", 13., colors.muted_foreground)),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for CommentsPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let ctrl = self.controller.read(cx);
        let comments = ctrl.comments.clone();
        let active_id = ctrl.active_comment_id.clone();
        let resolved_ids = ctrl.resolved_ids.clone();
        let draft_anchor = ctrl.draft_anchor.clone();
        let can_comment = ctrl.can_comment;
        let manage_access = ctrl.manage_access;
        let loading = ctrl.loading;
        let submitting = ctrl.submitting;
        let deleting_id = ctrl.deleting_id.clone();
        let error = ctrl.error.clone();
        let count = comments.len();
        let amber_bg = gpui::hsla(43. / 360., 0.96, 0.56, 0.16);
        let amber_border = gpui::hsla(38. / 360., 0.92, 0.50, 0.55);

        div()
            .id("comments-popover")
            .a11y_group(gpui::Role::Dialog, "Comments")
            .w(px(340.))
            .max_h(px(480.))
            .flex()
            .flex_col()
            .occlude()
            .overflow_hidden()
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.app_floating_border)
            .bg(colors.app_floating_panel)
            .text_color(colors.popover_foreground)
            .shadow_lg()
            .track_focus(&self.focus)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(CommentsPopoverEvent::Dismiss);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .h(px(40.))
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(colors.border.opacity(0.6))
                    .child(
                        div()
                            .text_sm()
                            .font(crate::ui::theme::heading_font())
                            .child(if count == 0 {
                                SharedString::from("Comments")
                            } else {
                                SharedString::from(format!("Comments ({count})"))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("comments-refresh")
                                    .a11y_button("Refresh comments")
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| ctrl.refresh(cx));
                                    }))
                                    .child(icon(
                                        "sharing/RefreshIcon.svg",
                                        14.,
                                        colors.muted_foreground,
                                    )),
                            )
                            .child(
                                div()
                                    .id("comments-close")
                                    .a11y_button("Close comments")
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(CommentsPopoverEvent::Dismiss);
                                    }))
                                    .child(icon("sharing/XIcon.svg", 14., colors.muted_foreground)),
                            ),
                    ),
            )
            .when_some(error, |panel, error| {
                panel.child(
                    div()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(colors.destructive.opacity(0.3))
                        .bg(colors.destructive.opacity(0.1))
                        .text_xs()
                        .text_color(colors.alert_foreground)
                        .child(error),
                )
            })
            .child(
                div()
                    .id("comments-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(loading && comments.is_empty(), |list| {
                        list.child(
                            div()
                                .py_4()
                                .text_center()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child("Loading comments…"),
                        )
                    })
                    .when(!loading && comments.is_empty(), |list| {
                        list.child(
                            div()
                                .py_6()
                                .text_center()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(if can_comment {
                                    "No comments yet. Select text in the note or add one below."
                                } else {
                                    "No comments yet."
                                }),
                        )
                    })
                    .children(comments.iter().map(|comment| {
                        let active = active_id.as_ref() == Some(&comment.comment_id);
                        let resolved = resolved_ids.contains(&comment.comment_id);
                        let can_delete = comment.is_author || manage_access;
                        let deleting = deleting_id.as_ref() == Some(&comment.comment_id);
                        self.render_comment(
                            comment, active, resolved, can_delete, deleting, colors, cx,
                        )
                    })),
            )
            .when(can_comment, |panel| {
                panel.child(
                    div()
                        .p_3()
                        .border_t_1()
                        .border_color(colors.border.opacity(0.6))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when_some(draft_anchor, |composer_box, anchor| {
                            composer_box.child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded(radius::SM)
                                    .border_l_2()
                                    .border_color(amber_border)
                                    .bg(amber_bg)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.foreground)
                                            .child(truncate_quote(&anchor.quote_exact, 90)),
                                    )
                                    .child(
                                        div()
                                            .id("clear-draft-anchor")
                                            .a11y_button("Remove quote anchor")
                                            .size(px(18.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(radius::FULL)
                                            .cursor_pointer()
                                            .hover(|style| style.bg(colors.accent))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.set_draft_anchor(None, cx)
                                                });
                                            }))
                                            .child(icon(
                                                "sharing/XIcon.svg",
                                                12.,
                                                colors.muted_foreground,
                                            )),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .min_h(px(56.))
                                .max_h(px(120.))
                                .px_2()
                                .py(px(6.))
                                .rounded(radius::MD)
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.background)
                                .child(self.composer.clone()),
                        )
                        .child(
                            div().flex().items_center().justify_end().gap_2().child(
                                Button::new("comment-submit", ButtonVariant::Primary, &colors)
                                    .disabled(submitting)
                                    .when(!submitting, |btn| {
                                        btn.on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
                                    })
                                    .child(if submitting {
                                        crate::i18n::t("Posting…", cx)
                                    } else {
                                        crate::i18n::t("Comment", cx)
                                    }),
                            ),
                        ),
                )
            })
    }
}

pub fn anchor_comments(popover: Entity<CommentsPopover>) -> impl IntoElement {
    div().absolute().top_full().right_0().child(
        deferred(
            anchored()
                .anchor(gpui::Anchor::TopRight)
                .snap_to_window_with_margin(px(8.))
                .child(div().pt(px(8.)).child(popover)),
        )
        .with_priority(2),
    )
}

fn truncate_quote(quote: &str, max_chars: usize) -> String {
    let single_line = quote.replace(['\r', '\n'], " ");
    let mut chars = single_line.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("“{collected}…”")
    } else {
        format!("“{collected}”")
    }
}

fn short_timestamp(ts: &str) -> String {
    ts.get(..16)
        .map(|prefix| prefix.replace('T', " "))
        .unwrap_or_else(|| ts.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use desktop_runtime::{Profile, RuntimeHandle, SessionId};
    use futures::{executor::block_on, future::BoxFuture};
    use serde_json::{Value, json};
    use tokio::sync::Mutex;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    use zeroize::Zeroizing;

    use super::*;
    use crate::{
        contracts::LaneContext,
        editor::{comment_anchors::capture_comment_anchor, document::Document},
        product::cloud::{CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore},
    };

    const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
    const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";
    const COMMENT_1: &str = "11111111-1111-4111-8111-111111111111";
    const COMMENT_2: &str = "22222222-2222-4222-8222-222222222222";
    const COMMENT_3: &str = "33333333-3333-4333-8333-333333333333";

    #[derive(Clone, Default)]
    struct MemoryStore(Arc<Mutex<HashMap<String, Zeroizing<String>>>>);

    impl SecureStore for MemoryStore {
        fn read(
            &self,
            key: String,
        ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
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
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..400 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("comments popover did not settle");
    }

    fn comment_row(id: &str, body: &str) -> Value {
        json!({
            "comment_id": id,
            "is_author": true,
            "snapshot_content_revision": 1,
            "body": body,
            "anchor_quote_exact": null,
            "anchor_quote_prefix": null,
            "anchor_quote_suffix": null,
            "anchor_from_hint": null,
            "anchor_to_hint": null,
            "created_at": "2026-07-21T10:00:00Z"
        })
    }

    #[gpui::test]
    fn comment_highlights_stay_on_repeated_words_after_undo_paste_and_formatting(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_highlight.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let document = Document::parse(
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "beta and beta"}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let comments =
            [(COMMENT_1, 1, 5), (COMMENT_2, 10, 14)].map(|(id, from, to)| ShareComment {
                comment_id: id.into(),
                is_author: true,
                snapshot_content_revision: 1,
                body: "Why beta?".into(),
                anchor: capture_comment_anchor(&document, from, to),
                created_at: "2026-07-21T10:00:00Z".into(),
            });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("beta ".into()));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.comment_id.to_string(), anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let both = |first: usize| {
            vec![
                (COMMENT_1.to_owned(), first, first + 4),
                (COMMENT_2.to_owned(), first + 9, first + 13),
            ]
        };
        assert_eq!(highlighted(cx), both(1));
        for (keys, expected) in [
            ("secondary-a secondary-backspace", vec![]),
            ("secondary-z", both(1)),
            ("home secondary-v", both(6)),
            ("secondary-shift-8", both(8)),
            ("secondary-z", both(6)),
            ("shift-home secondary-b", both(6)),
            ("secondary-z secondary-z", both(1)),
            ("secondary-shift-z", both(6)),
            ("secondary-z", both(1)),
            (
                "home right right backspace",
                vec![(COMMENT_1.to_owned(), 1, 4), (COMMENT_2.to_owned(), 9, 13)],
            ),
            ("secondary-z", both(1)),
        ] {
            cx.simulate_keystrokes(keys);
            assert_eq!(highlighted(cx), expected, "after {keys}");
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn replace_all_keeps_highlights_on_repeated_words_between_replacements(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_replace.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let document = Document::parse(
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "x beta x beta x"}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let comments =
            [(COMMENT_1, 3, 7), (COMMENT_2, 10, 14)].map(|(id, from, to)| ShareComment {
                comment_id: id.into(),
                is_author: true,
                snapshot_content_revision: 1,
                body: "Why beta?".into(),
                anchor: capture_comment_anchor(&document, from, to),
                created_at: "2026-07-21T10:00:00Z".into(),
            });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(highlighted(cx), [(3, 7), (10, 14)]);
        for (replacement, replaced) in [("y", [(3, 7), (10, 14)]), ("long", [(6, 10), (16, 20)])] {
            editor.update(cx, |editor, cx| {
                editor.find("x", Default::default(), cx);
                editor.replace_found(replacement, true, cx);
            });
            cx.run_until_parked();
            assert_eq!(highlighted(cx), replaced, "replaced with {replacement}");
            cx.simulate_keystrokes("secondary-z");
            assert_eq!(highlighted(cx), [(3, 7), (10, 14)], "undo {replacement}");
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn replace_all_at_the_edge_of_a_highlight_keeps_its_words(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_replace_edge.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let document = Document::parse(
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "a budget then a tent"}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let comments =
            [(COMMENT_1, 3, 9), (COMMENT_2, 17, 21)].map(|(id, from, to)| ShareComment {
                comment_id: id.into(),
                is_author: true,
                snapshot_content_revision: 1,
                body: "Why?".into(),
                anchor: capture_comment_anchor(&document, from, to),
                created_at: "2026-07-21T10:00:00Z".into(),
            });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let original = [(3, 9), (17, 21)];
        assert_eq!(highlighted(cx), original);
        for (found, replacement, replaced) in [
            ("t", "tt", [(3, 9), (20, 24)]),
            ("b", "bb", [(4, 10), (18, 22)]),
            ("budget", "budgets", [(3, 9), (18, 22)]),
        ] {
            editor.update(cx, |editor, cx| {
                editor.find(found, Default::default(), cx);
                editor.replace_found(replacement, true, cx);
            });
            cx.run_until_parked();
            assert_eq!(highlighted(cx), replaced, "{found} by {replacement}");
            for (keys, expected) in [
                ("secondary-z", original),
                ("secondary-shift-z", replaced),
                ("secondary-z", original),
            ] {
                cx.simulate_keystrokes(keys);
                assert_eq!(highlighted(cx), expected, "{keys} of {found}");
            }
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn undo_and_redo_return_highlights_to_where_they_were(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_undo.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let document = Document::parse(
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "x beta x"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "x beta x"}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let comments =
            [(COMMENT_1, 3, 7), (COMMENT_2, 13, 17)].map(|(id, from, to)| ShareComment {
                comment_id: id.into(),
                is_author: true,
                snapshot_content_revision: 1,
                body: "Why beta?".into(),
                anchor: capture_comment_anchor(&document, from, to),
                created_at: "2026-07-21T10:00:00Z".into(),
            });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let original = [(3, 7), (13, 17)];
        for (replacement, replaced) in [("y", original), ("long", [(6, 10), (22, 26)])] {
            editor.update(cx, |editor, cx| {
                editor.find("x", Default::default(), cx);
                editor.replace_found(replacement, true, cx);
            });
            cx.run_until_parked();
            assert_eq!(highlighted(cx), replaced, "replaced with {replacement}");
            for (keys, expected) in [
                ("secondary-z", original),
                ("secondary-shift-z", replaced),
                ("secondary-z", original),
            ] {
                cx.simulate_keystrokes(keys);
                assert_eq!(highlighted(cx), expected, "{keys} of {replacement}");
            }
        }

        cx.write_to_clipboard(gpui::ClipboardItem::new_string("x beta x\n".into()));
        cx.simulate_keystrokes("secondary-home secondary-v");
        assert_eq!(highlighted(cx), [(13, 17), (23, 27)]);
        cx.simulate_keystrokes("right right right backspace");
        assert_eq!(highlighted(cx), [(13, 16), (22, 26)]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(highlighted(cx), [(13, 17), (23, 27)]);

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn undo_and_redo_recall_every_comment_that_is_still_there(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_recall.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let paragraph =
            |text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
        let document = Document::parse(
            json!({"type": "doc", "content": [
                paragraph("a hemmo b"), paragraph("a ollo b"), paragraph("a olo b mm")
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let comment = |id: &str, from, to| ShareComment {
            comment_id: id.into(),
            is_author: true,
            snapshot_content_revision: 1,
            body: "Why?".into(),
            anchor: capture_comment_anchor(&document, from, to),
            created_at: "2026-07-21T10:00:00Z".into(),
        };
        let first = vec![comment("word", 3, 8), comment("letters", 14, 18)];
        let later = vec![
            comment("start", 1, 4),
            comment("again", 14, 18),
            comment("letters", 14, 18),
        ];
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let opened = document.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, opened, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = first;
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.comment_id.to_string(), anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let at = |id: &str, from, to| (id.to_owned(), from, to);
        let original = [at("word", 3, 8), at("letters", 14, 18)];
        let replace_all = |from, to, cx: &mut gpui::VisualTestContext| {
            editor.update(cx, |editor, cx| {
                editor.find(from, Default::default(), cx);
                editor.replace_found(to, true, cx);
            });
            cx.run_until_parked();
        };

        replace_all("mm", "MM", cx);
        controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
        assert_eq!(highlighted(cx), original[1..]);
        for keys in ["secondary-z", "secondary-shift-z", "secondary-z"] {
            cx.simulate_keystrokes(keys);
            assert_eq!(highlighted(cx), original, "{keys} after a save");
        }

        replace_all("l", "ll", cx);
        let doubled = [at("word", 3, 8), at("letters", 14, 20)];
        assert_eq!(highlighted(cx), doubled);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(highlighted(cx), original);
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(highlighted(cx), doubled);
        cx.simulate_keystrokes("secondary-z");

        cx.simulate_keystrokes("secondary-home right right right right right X");
        cx.simulate_keystrokes("secondary-home shift-end backspace");
        assert_eq!(highlighted(cx), [at("letters", 5, 9)]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(highlighted(cx), [at("word", 3, 9), at("letters", 15, 19)]);
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(highlighted(cx), [at("letters", 5, 9)]);

        controller.update(cx, |controller, cx| {
            controller.comments = later;
            controller.sync_editor_anchors(cx);
        });
        assert_eq!(highlighted(cx), [at("again", 5, 9), at("letters", 5, 9)]);
        cx.simulate_keystrokes("secondary-z");
        cx.run_until_parked();
        assert_eq!(
            highlighted(cx),
            [
                at("start", 1, 4),
                at("again", 15, 19),
                at("letters", 15, 19)
            ]
        );
        assert_eq!(
            controller.read_with(cx, |controller, _| controller.resolved_ids.len()),
            3
        );

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_copy_pasted_beside_edited_words_does_not_take_their_highlight(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory
                .path()
                .join("a_copy_pasted_beside_edited_words_does_not_take_their_highlight.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let note = |text| {
            let content =
                json!([{"type": "paragraph", "content": [{"type": "text", "text": text}]}]);
            Document::parse(
                json!({"type": "doc", "content": content})
                    .to_string()
                    .into(),
            )
            .unwrap()
        };
        let comment = ShareComment {
            comment_id: COMMENT_1.into(),
            is_author: true,
            snapshot_content_revision: 1,
            body: "Why beta?".into(),
            anchor: capture_comment_anchor(&note("beta"), 1, 5),
            created_at: "2026-07-21T10:00:00Z".into(),
        };
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let opened = note("beta");
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, opened, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = vec![comment];
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();
        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let anchors = editor.comment_anchors().iter();
                anchors
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };

        for (keys, pasted, expected) in [
            ("right right X right right", " beta", (1, 6)),
            ("secondary-home", "beta ", (6, 11)),
        ] {
            cx.simulate_keystrokes(keys);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(pasted.into()));
            cx.simulate_keystrokes("secondary-v");
            cx.run_until_parked();
            assert_eq!(highlighted(cx), [expected], "{pasted:?}");
            cx.simulate_keystrokes("secondary-z");
            assert_eq!(highlighted(cx), [(1, 6)]);
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn undo_restores_an_unmatched_comment_only_on_its_own_words(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_unmatched.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let note = |lines: &[&str]| {
            let line =
                |text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
            let content = lines.iter().map(line).collect::<Vec<_>>();
            Document::parse(
                json!({"type": "doc", "content": content})
                    .to_string()
                    .into(),
            )
            .unwrap()
        };
        let cases = [
            (
                vec!["be"],
                vec!["beta"],
                (1, 5),
                "right right",
                Some("ta"),
                vec![(1, 5)],
                vec![],
            ),
            (
                vec!["bXXa"],
                vec!["beta"],
                (1, 5),
                "right shift-right shift-right",
                Some("et"),
                vec![(1, 5)],
                vec![],
            ),
            (
                vec!["aa", "bb", "end", "aa", "bb"],
                vec!["aa", "bb"],
                (1, 7),
                "down down down shift-down shift-end backspace secondary-home shift-down shift-end secondary-shift-8",
                None,
                vec![(1, 9)],
                vec![(1, 7)],
            ),
        ];
        for (opened, commented, (from, to), keys, pasted, shown, after_undo) in cases {
            let context = LaneContext {
                runtime: runtime.clone(),
            };
            let document = note(&opened);
            let (editor, cx) = cx.add_window_view(|window, cx| {
                let return_focus = cx.focus_handle();
                EditorPane::external(context, document, false, return_focus, window, cx)
            });
            let controller =
                cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(2), cx));
            controller.update(cx, |controller, cx| {
                controller.comments = vec![ShareComment {
                    comment_id: COMMENT_1.into(),
                    is_author: true,
                    snapshot_content_revision: 1,
                    body: "Why?".into(),
                    anchor: capture_comment_anchor(&note(&commented), from, to),
                    created_at: "2026-07-21T10:00:00Z".into(),
                }];
                controller.attach_editor(&editor, cx);
            });
            editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
            cx.run_until_parked();
            let highlighted = |cx: &mut gpui::VisualTestContext| {
                editor.read_with(cx, |editor, _| {
                    let anchors = editor.comment_anchors().iter();
                    anchors
                        .map(|anchor| (anchor.from, anchor.to))
                        .collect::<Vec<_>>()
                })
            };

            cx.simulate_keystrokes(keys);
            if let Some(pasted) = pasted {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(pasted.into()));
                cx.simulate_keystrokes("secondary-v");
            }
            cx.run_until_parked();
            controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
            assert_eq!(highlighted(cx), shown, "{opened:?}");
            for (keys, expected) in [
                ("secondary-z", &after_undo),
                ("secondary-shift-z", &shown),
                ("secondary-z", &after_undo),
            ] {
                cx.simulate_keystrokes(keys);
                assert_eq!(&highlighted(cx), expected, "{keys} in {opened:?}");
            }
        }

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_save_keeps_highlights_on_repeated_words_until_the_text_is_replaced(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_highlight_save.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let document = |text: &str| {
            Document::parse(
                json!({"type": "doc", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": text}]}
                ]})
                .to_string()
                .into(),
            )
            .unwrap()
        };
        let published = document("beta and beta");
        let comments =
            [(COMMENT_1, 1, 5), (COMMENT_2, 10, 14)].map(|(id, from, to)| ShareComment {
                comment_id: id.into(),
                is_author: true,
                snapshot_content_revision: 1,
                body: "Why beta?".into(),
                anchor: capture_comment_anchor(&published, from, to),
                created_at: "2026-07-21T10:00:00Z".into(),
            });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, published, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor
                    .comment_anchors()
                    .iter()
                    .map(|anchor| (anchor.comment_id.to_string(), anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let at = |first: (usize, usize), second: (usize, usize)| {
            vec![
                (COMMENT_1.to_owned(), first.0, first.1),
                (COMMENT_2.to_owned(), second.0, second.1),
            ]
        };
        cx.simulate_keystrokes("end backspace");
        cx.simulate_input("a");
        controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
        assert_eq!(
            highlighted(cx),
            at((1, 5), (10, 14)),
            "after retyping a letter"
        );
        cx.simulate_keystrokes("home");
        for (typed, expected) in [
            ("beta ", at((6, 10), (15, 19))),
            ("x", at((6, 10), (15, 20))),
        ] {
            if typed == "x" {
                cx.simulate_keystrokes("end left left");
            }
            cx.simulate_input(typed);
            assert_eq!(highlighted(cx), expected, "after typing {typed}");
            controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
            assert_eq!(highlighted(cx), expected, "after saving {typed}");
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("aa".into()));
        cx.simulate_keystrokes("home");
        for _ in 0..8 {
            cx.simulate_keystrokes("right");
        }
        cx.simulate_keystrokes("shift-right secondary-v");
        controller.update(cx, |controller, cx| {
            controller.update_access(true, true, Some(2), cx)
        });
        assert_eq!(highlighted(cx), at((6, 10), (16, 21)), "after publishing");

        editor.update(cx, |editor, cx| {
            editor.replace_external_document(document("new beta and beta"), false, cx)
        });
        controller.update(cx, |controller, cx| {
            controller.update_access(true, true, Some(3), cx)
        });
        assert_eq!(
            highlighted(cx),
            at((5, 9), (14, 18)),
            "after a new revision"
        );

        for (revision, text) in [(4, "beta and beta"), (5, "beta beta and")] {
            editor.update(cx, |editor, cx| {
                editor.replace_external_document(document(text), false, cx)
            });
            if revision == 5 {
                cx.simulate_keystrokes("end");
                cx.simulate_input("x");
            }
            controller.update(cx, |controller, cx| {
                controller.update_access(true, true, Some(revision), cx)
            });
        }
        assert!(
            highlighted(cx).contains(&(COMMENT_2.to_owned(), 6, 10)),
            "after typing in a new revision: {:?}",
            highlighted(cx)
        );

        editor.update(cx, |editor, cx| {
            editor.replace_external_document(document("beta and beta"), false, cx)
        });
        controller.update(cx, |controller, cx| {
            controller.update_access(true, true, Some(6), cx)
        });
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            "one beta and beta two beta".into(),
        ));
        cx.simulate_keystrokes("secondary-a secondary-v");
        controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
        assert_eq!(
            highlighted(cx),
            at((5, 9), (14, 18)),
            "after replacing all text"
        );

        editor.update(cx, |editor, cx| {
            editor.replace_external_document(document("beta and beta"), false, cx)
        });
        controller.update(cx, |controller, cx| {
            controller.update_access(true, true, Some(7), cx)
        });
        cx.simulate_keystrokes("end left left enter");
        for (step, expected) in [
            ("enter", at((1, 5), (10, 16))),
            ("secondary-z", at((1, 5), (10, 14))),
            ("secondary-shift-z", at((1, 5), (10, 16))),
        ] {
            if step != "enter" {
                cx.simulate_keystrokes(step);
            }
            controller.update(cx, |controller, cx| controller.sync_editor_anchors(cx));
            assert_eq!(highlighted(cx), expected, "after saving {step}");
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_save_after_a_move_keeps_a_comment_on_its_own_words(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_move_save.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let rows = ["beta one", "alpha", "beta one"]
            .map(|text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]}));
        let document =
            Document::parse(json!({"type": "doc", "content": rows}).to_string().into()).unwrap();
        let comment = ShareComment {
            comment_id: COMMENT_1.into(),
            is_author: true,
            snapshot_content_revision: 1,
            body: "Why beta?".into(),
            anchor: capture_comment_anchor(&document, 18, 22),
            created_at: "2026-07-21T10:00:00Z".into(),
        };
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = vec![comment];
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let anchors = editor.comment_anchors().iter();
                anchors
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        for (revision, keys, expected) in [
            (2, "down down alt-up alt-up", (1, 5)),
            (3, "secondary-z secondary-z", (18, 22)),
            (4, "secondary-shift-z secondary-shift-z", (1, 5)),
        ] {
            cx.simulate_keystrokes(keys);
            assert_eq!(highlighted(cx), [expected], "after {keys}");
            controller.update(cx, |controller, cx| {
                controller.update_access(true, true, Some(revision), cx)
            });
            assert_eq!(highlighted(cx), [expected], "after saving {keys}");
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_comment_split_by_a_move_stays_hidden_until_its_text_is_whole_again(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_move_split.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let rows = ["one", "two", "x", "one", "two"]
            .map(|text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]}));
        let source: Arc<str> = json!({"type": "doc", "content": rows}).to_string().into();
        let document = Document::parse(source.clone()).unwrap();
        let comment = ShareComment {
            comment_id: COMMENT_1.into(),
            is_author: true,
            snapshot_content_revision: 1,
            body: "Why two?".into(),
            anchor: capture_comment_anchor(&document, 14, 22),
            created_at: "2026-07-21T10:00:00Z".into(),
        };
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = vec![comment];
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("one\ntwo\n".into()));

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let anchors = editor.comment_anchors().iter();
                anchors
                    .map(|anchor| (anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let whole = vec![(14, 22)];
        for (revision, (keys, expected)) in (2..).zip([
            ("down down down down alt-up", vec![]),
            ("home secondary-v", vec![]),
            ("secondary-z", vec![]),
            ("alt-down", whole.clone()),
            ("secondary-z", vec![]),
            ("secondary-z", whole.clone()),
            ("secondary-shift-z", vec![]),
            ("alt-down", whole.clone()),
            ("alt-up", vec![]),
        ]) {
            cx.simulate_keystrokes(keys);
            assert_eq!(highlighted(cx), expected, "after {keys}");
            assert_eq!(
                controller.read_with(cx, |controller, _| controller.resolved_ids.len()),
                expected.len(),
                "comment card after {keys}"
            );
            controller.update(cx, |controller, cx| {
                controller.update_access(true, true, Some(revision), cx)
            });
            assert_eq!(highlighted(cx), expected, "after saving {keys}");
        }

        editor.update(cx, |editor, cx| {
            editor.replace_external_document(Document::parse(source).unwrap(), false, cx)
        });
        controller.update(cx, |controller, cx| {
            controller.update_access(true, true, Some(20), cx)
        });
        assert_eq!(highlighted(cx), whole, "after another version was loaded");

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_comment_is_hidden_while_lines_inside_it_are_out_of_order(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comment_move_order.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let rows = ["one", "two", "three", "four", "end"]
            .map(|text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]}));
        let document =
            Document::parse(json!({"type": "doc", "content": rows}).to_string().into()).unwrap();
        let comments = [(COMMENT_1, 1, 22), (COMMENT_2, 6, 9)].map(|(id, from, to)| ShareComment {
            comment_id: id.into(),
            is_author: true,
            snapshot_content_revision: 1,
            body: "Why two?".into(),
            anchor: capture_comment_anchor(&document, from, to),
            created_at: "2026-07-21T10:00:00Z".into(),
        });
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let return_focus = cx.focus_handle();
            EditorPane::external(context, document, false, return_focus, window, cx)
        });
        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        controller.update(cx, |controller, cx| {
            controller.comments = comments.into();
            controller.attach_editor(&editor, cx);
        });
        editor.update_in(cx, |editor, window, cx| editor.focus_at_start(window, cx));
        cx.run_until_parked();

        let highlighted = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let anchors = editor.comment_anchors().iter();
                anchors
                    .map(|anchor| (anchor.comment_id.to_string(), anchor.from, anchor.to))
                    .collect::<Vec<_>>()
            })
        };
        let ordered = vec![(COMMENT_1.to_owned(), 1, 22), (COMMENT_2.to_owned(), 6, 9)];
        let swapped = vec![(COMMENT_2.to_owned(), 13, 16)];
        for (revision, (keys, expected)) in (2..).zip([
            ("down alt-down", &swapped),
            ("secondary-z", &ordered),
            ("secondary-shift-z", &swapped),
            ("alt-up", &ordered),
        ]) {
            cx.simulate_keystrokes(keys);
            assert_eq!(&highlighted(cx), expected, "after {keys}");
            controller.update(cx, |controller, cx| {
                controller.update_access(true, true, Some(revision), cx)
            });
            assert_eq!(&highlighted(cx), expected, "after saving {keys}");
        }

        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn comments_popover_preserves_draft_across_refresh_delete_error_and_concurrent_typing(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("comments_popover.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        let store = Arc::new(MemoryStore::default());
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let session = json!({
            "access_token": "fixture-token",
            "refresh_token": "fixture-refresh",
            "token_type": "bearer",
            "expires_at": expiry,
            "expires_in": 3600,
            "user": {
                "id": ACCOUNT,
                "email": "fixture@example.invalid",
                "is_anonymous": false,
                "aud": "authenticated",
                "role": "authenticated",
                "app_metadata": {},
                "user_metadata": {},
                "created_at": "2026-01-01T00:00:00Z"
            }
        });
        block_on(store.write(
            "fixture:session".into(),
            Zeroizing::new(session.to_string()),
        ))
        .unwrap();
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
        cx.update(|cx| cx.set_global(SharingCloud(cloud)));

        let list_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/list_session_share_comments"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!([comment_row(COMMENT_1, "Existing")])),
                )
                .mount_as_scoped(&server),
        );

        let controller =
            cx.new(|cx| CommentsController::new(SHARE.into(), true, true, Some(1), cx));
        let (popover, cx) =
            cx.add_window_view(|window, cx| CommentsPopover::new(controller.clone(), window, cx));
        settle(cx, |cx| controller.read_with(cx, |c, _| !c.loading));

        let composer_text = |cx: &mut gpui::VisualTestContext| {
            popover.read_with(cx, |p, cx| p.composer.read(cx).buffer.text.clone())
        };

        popover.update(cx, |p, cx| {
            p.composer.update(cx, |input, cx| {
                input.set_text("Half-written draft".into(), cx)
            });
        });
        controller.update(cx, |c, cx| c.refresh(cx));
        settle(cx, |cx| controller.read_with(cx, |c, _| !c.loading));
        assert_eq!(composer_text(cx), "Half-written draft");

        let delete_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/delete_session_share_comment"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                    "comment_id": COMMENT_1,
                    "deleted_at": "2026-07-21T10:10:00Z"
                }])))
                .expect(1)
                .mount_as_scoped(&server),
        );
        controller.update(cx, |c, cx| c.delete_comment(COMMENT_1.into(), cx));
        settle(cx, |cx| {
            controller.read_with(cx, |c, _| c.deleting_id.is_none())
        });
        assert_eq!(composer_text(cx), "Half-written draft");
        drop(delete_mock);

        let fail_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/create_session_share_comment"))
                .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                    "message": "server error"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );
        popover.update(cx, |p, cx| p.submit(cx));
        assert_eq!(
            composer_text(cx),
            "Half-written draft",
            "draft must remain while submission is in flight"
        );
        settle(cx, |cx| controller.read_with(cx, |c, _| !c.submitting));
        assert!(controller.read_with(cx, |c, _| c.error.is_some()));
        assert_eq!(composer_text(cx), "Half-written draft");
        drop(fail_mock);

        let delayed_ok = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/create_session_share_comment"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(80))
                        .set_body_json(json!([comment_row(COMMENT_2, "Half-written draft")])),
                )
                .expect(1)
                .mount_as_scoped(&server),
        );
        popover.update(cx, |p, cx| p.submit(cx));
        popover.update(cx, |p, cx| {
            p.composer.update(cx, |input, cx| {
                input.set_text("Next follow-up comment".into(), cx)
            });
        });
        settle(cx, |cx| controller.read_with(cx, |c, _| !c.submitting));
        assert_eq!(composer_text(cx), "Next follow-up comment");
        drop(delayed_ok);

        let ok_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/create_session_share_comment"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!([comment_row(COMMENT_3, "Next follow-up comment")])),
                )
                .expect(1)
                .mount_as_scoped(&server),
        );
        popover.update(cx, |p, cx| p.submit(cx));
        settle(cx, |cx| controller.read_with(cx, |c, _| !c.submitting));
        assert_eq!(composer_text(cx), "");
        drop(ok_mock);
        drop(list_mock);

        drop(popover);
        drop(controller);
        block_on(runtime.shutdown()).unwrap();
    }
}
