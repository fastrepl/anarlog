//! Shipping's shared-note tabs (`shared-notes/index.tsx`): a note shared with the account,
//! read from the durable local cache, and the view-only preview behind a handoff link. Uses the
//! real `EditorPane` (external backend), editable title & debounced CAS web-edit saving when
//! `capability == "editor" && web_editable`, inline/footer audio & local file attachments, and
//! anchored comments.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use gpui::{
    Context, Div, Entity, Focusable, Render, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use serde_json::{Value, json};

use super::{
    SharingCloud,
    comments::{
        CommentsController, CommentsEvent, CommentsPopover, CommentsPopoverEvent,
        PublishedShareSnapshot, WebEditBase, WebEditOutcome, anchor_comments,
    },
    popover::{button, icon},
};
use crate::{
    contracts::LaneContext,
    editor::{EditorPane, comment_anchors::EditorExternalEvent, document::Document},
    meeting::{MeetingServices, playback::Playback, player_view::PlayerView},
    product::{account, cloud::CloudServices},
    ui::{
        a11y::Accessible,
        input::{InputEvent, TextInput},
        theme::{Theme, theme},
    },
};

const NOTE_SQL: &str = "SELECT title, body_json, capability, manage_access, attachments_json,
       content_revision, web_editable, session_id, workspace_id, access_version, published_at,
       web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json
    FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?";

const ATTACHMENTS_SQL: &str =
    "SELECT attachment_id, filename, content_type, size_bytes, cache_id, availability
    FROM shared_session_attachment_cache WHERE viewer_user_id = ? AND share_id = ?";

const WEB_EDIT_DEBOUNCE_MS: u64 = 800;

/// Bumped after each shared-note cache reconcile so open notes re-read their cached copy.
#[derive(Default)]
pub struct SharedNotesSynced(pub u64);

impl gpui::Global for SharedNotesSynced {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedAttachmentItem {
    id: String,
    filename: SharedString,
    content_type: String,
    size_bytes: u64,
    availability: String,
    local_path: Option<PathBuf>,
    referenced_inline: bool,
}

impl SharedAttachmentItem {
    fn is_audio(&self) -> bool {
        if self.content_type.starts_with("audio/") {
            return true;
        }
        let lower = self.filename.to_lowercase();
        lower.ends_with(".wav")
            || lower.ends_with(".mp3")
            || lower.ends_with(".m4a")
            || lower.ends_with(".ogg")
            || lower.ends_with(".flac")
    }
}

#[derive(Clone)]
struct Note {
    title: String,
    subtitle: &'static str,
    icon: &'static str,
    body: Value,
    capability: String,
    manage_access: bool,
    web_editable: bool,
    content_revision: u64,
    attachment_ids: Vec<String>,
    attachments: Arc<[SharedAttachmentItem]>,
    #[allow(dead_code)]
    web_edit_base: Option<WebEditBase>,
}

impl Note {
    fn is_editable(&self, preview: bool) -> bool {
        !preview && self.capability == "editor" && self.web_editable
    }

    fn can_comment(&self, preview: bool) -> bool {
        !preview
            && (self.manage_access || matches!(self.capability.as_str(), "commenter" | "editor"))
    }
}

#[derive(Clone)]
enum State {
    Loading,
    SignedOut,
    Unavailable {
        icon: &'static str,
        title: &'static str,
        description: &'static str,
    },
    Ready(Box<Note>),
}

struct PendingCloseFlush {
    cloud: CloudServices,
    share_id: String,
    base_revision: u64,
    mutation_id: String,
    title: String,
    body: Value,
    attachment_ids: Vec<String>,
}

struct WebEditState {
    base_revision: u64,
    attachment_ids: Vec<String>,
    /// Stable `(payload_fingerprint, mutation_id)` reused across retries of the same payload.
    pending_mutation: Option<(String, String)>,
    dirty: bool,
    saving: bool,
    save_error: Option<SharedString>,
    conflict: Option<PublishedShareSnapshot>,
    debounce: Option<Task<()>>,
    save_generation: u64,
    flush_on_close: Option<PendingCloseFlush>,
}

impl Default for WebEditState {
    fn default() -> Self {
        Self {
            base_revision: 1,
            attachment_ids: Vec::new(),
            pending_mutation: None,
            dirty: false,
            saving: false,
            save_error: None,
            conflict: None,
            debounce: None,
            save_generation: 0,
            flush_on_close: None,
        }
    }
}

pub struct SharedNoteView {
    runtime: RuntimeHandle,
    id: String,
    preview: bool,
    state: State,
    signing_in: bool,
    viewer: Option<Arc<str>>,
    opened_for: Option<Arc<str>>,
    title_input: Entity<TextInput>,
    suppress_title_event: bool,
    editor: Option<Entity<EditorPane>>,
    editor_sub: Option<Subscription>,
    editor_revision_loaded: Option<u64>,
    editor_editable_loaded: Option<bool>,
    web_edit: WebEditState,
    comments: Option<Entity<CommentsController>>,
    comments_sub: Option<Subscription>,
    comments_open: bool,
    comments_popover: Option<(Entity<CommentsPopover>, Subscription)>,
    audio_players: HashMap<String, Entity<PlayerView>>,
    attachment_error: Option<SharedString>,
    cancel: CancellationToken,
    _subscriptions: Vec<Subscription>,
}

impl SharedNoteView {
    /// `preview` is a handoff link's request id; otherwise `id` is a share in the account's
    /// cache.
    pub fn new(runtime: RuntimeHandle, id: String, preview: bool, cx: &mut Context<Self>) -> Self {
        let title_input = cx.new(|cx| TextInput::new("Untitled", cx));
        let title_sub = cx.subscribe(&title_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Changed) && !this.suppress_title_event {
                this.mark_local_edit(cx);
            }
        });
        let account_sub = cx.observe_global::<account::Account>(|this, cx| {
            if !this.preview && account_id(cx) != this.viewer {
                this.load(cx);
            }
        });
        let sync_sub = cx.observe_global::<SharedNotesSynced>(|this, cx| {
            if let Some(viewer) = this.viewer.clone().filter(|_| !this.preview) {
                this.read_cache(viewer, cx);
            }
        });
        let mut this = Self {
            runtime,
            id,
            preview,
            state: State::Loading,
            signing_in: false,
            viewer: None,
            opened_for: None,
            title_input,
            suppress_title_event: false,
            editor: None,
            editor_sub: None,
            editor_revision_loaded: None,
            editor_editable_loaded: None,
            web_edit: WebEditState::default(),
            comments: None,
            comments_sub: None,
            comments_open: false,
            comments_popover: None,
            audio_players: HashMap::new(),
            attachment_error: None,
            cancel: CancellationToken::new(),
            _subscriptions: vec![title_sub, account_sub, sync_sub],
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        if self.preview {
            self.cancel = CancellationToken::new();
            let cancel = self.cancel.clone();
            let id = self.id.clone();
            self.state = State::Loading;
            let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
                self.state = preview_unavailable();
                return;
            };
            cx.spawn(async move |this, cx| {
                let result = cloud.claim_preview(id, cancel.clone()).await;
                if cancel.is_cancelled() {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(snapshot) => {
                            crate::telemetry::track(
                                "shared_note_opened",
                                &[("access_mode", json!("public_preview"))],
                            );
                            let note = Note {
                                title: snapshot.title,
                                subtitle: "Shared link · View only",
                                icon: "sharing/LinkIcon.svg",
                                body: snapshot.body,
                                capability: "viewer".into(),
                                manage_access: false,
                                web_editable: false,
                                content_revision: snapshot.content_revision.max(1),
                                attachment_ids: Vec::new(),
                                attachments: Arc::from([]),
                                web_edit_base: None,
                            };
                            this.apply_loaded_note(note, cx);
                        }
                        Err(_) => {
                            this.state = preview_unavailable();
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let next_viewer = account_id(cx);
        if next_viewer != self.viewer {
            self.opened_for = None;
            self.comments = None;
            self.comments_sub = None;
            self.comments_popover = None;
            self.comments_open = false;
        }
        self.viewer = next_viewer;
        let Some(viewer) = self.viewer.clone() else {
            self.opened_for = None;
            self.state = State::SignedOut;
            cx.notify();
            return;
        };
        self.state = State::Loading;
        self.read_cache(viewer, cx);
        cx.notify();
    }

    /// Shows `viewer`'s cached copy, keeping the current content until the read finishes.
    fn read_cache(&mut self, viewer: Arc<str>, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let id = self.id.clone();
        let viewer_for_track = viewer.clone();
        let viewer_for_paths = viewer.clone();
        let reply = self
            .runtime
            .read(cancel.clone(), move |services| async move {
                let rows = services
                    .executor
                    .execute(NOTE_SQL.into(), vec![json!(viewer), json!(id)])
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                let attachment_rows = services
                    .executor
                    .execute(ATTACHMENTS_SQL.into(), vec![json!(viewer), json!(id)])
                    .await
                    .unwrap_or_default();
                Ok((rows, attachment_rows))
            });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((rows, attachment_rows)) => match rows.into_iter().next() {
                        Some(row) => {
                            let cache_rows = parse_attachment_cache_rows(
                                &attachment_rows,
                                viewer_for_paths.as_ref(),
                            );
                            match cached_note(&row, &cache_rows) {
                                Some(note) => {
                                    if this.opened_for.as_deref()
                                        != Some(viewer_for_track.as_ref())
                                    {
                                        this.opened_for = Some(viewer_for_track);
                                        let access_mode = if note.manage_access {
                                            "owner"
                                        } else if matches!(
                                            note.capability.as_str(),
                                            "editor" | "commenter"
                                        ) {
                                            "collaborator"
                                        } else {
                                            "viewer"
                                        };
                                        crate::telemetry::track(
                                            "shared_note_opened",
                                            &[("access_mode", json!(access_mode))],
                                        );
                                    }
                                    this.apply_loaded_note(note, cx);
                                }
                                None => this.state = cache_unreadable(),
                            }
                        }
                        None => {
                            this.state = State::Unavailable {
                                icon: "sharing/UsersIcon.svg",
                                title: "Access no longer available",
                                description: "The note may have been unshared or moved out of a workspace you can access.",
                            };
                        }
                    },
                    Err(_) => this.state = cache_unreadable(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_loaded_note(&mut self, note: Note, cx: &mut Context<Self>) {
        let editable = note.is_editable(self.preview);
        let can_comment = note.can_comment(self.preview);
        let manage_access = !self.preview && note.manage_access;
        let rev = note.content_revision;

        if !self.web_edit.dirty && !self.web_edit.saving && self.web_edit.conflict.is_none() {
            self.web_edit.base_revision = rev;
            self.web_edit.attachment_ids = note.attachment_ids.clone();
            self.set_title_input_silently(note.title.clone(), cx);
            if let Some(editor) = &self.editor
                && (self.editor_revision_loaded != Some(rev)
                    || self.editor_editable_loaded != Some(editable))
                && let Ok(doc) = parse_shared_document(&note.body)
            {
                editor.update(cx, |editor, cx| {
                    editor.replace_external_document(doc, !editable, cx);
                });
                self.editor_revision_loaded = Some(rev);
                self.editor_editable_loaded = Some(editable);
            }
        }

        if !self.preview {
            if let Some(controller) = &self.comments {
                controller.update(cx, |ctrl, cx| {
                    ctrl.update_access(can_comment, manage_access, Some(rev), cx);
                });
            } else {
                let share_id = self.id.clone();
                let controller = cx.new(|cx| {
                    CommentsController::new(share_id, can_comment, manage_access, Some(rev), cx)
                });
                let sub = cx.subscribe(&controller, |this, _, event: &CommentsEvent, cx| {
                    if matches!(event, CommentsEvent::OpenRequested) {
                        this.comments_open = true;
                        cx.notify();
                    }
                });
                self.comments = Some(controller);
                self.comments_sub = Some(sub);
            }
        }

        self.state = State::Ready(Box::new(note));
    }

    fn set_title_input_silently(&mut self, title: String, cx: &mut Context<Self>) {
        if self.title_input.read(cx).buffer.text == title {
            return;
        }
        self.suppress_title_event = true;
        self.title_input
            .update(cx, |input, cx| input.set_text(title, cx));
        self.suppress_title_event = false;
    }

    fn ensure_editor(&mut self, note: &Note, window: &mut Window, cx: &mut Context<Self>) {
        let editable = note.is_editable(self.preview);
        if self.editor.is_none() {
            let doc = parse_shared_document(&note.body).unwrap_or_else(|_| {
                Document::parse(r#"{"type":"doc","content":[{"type":"paragraph"}]}"#.into())
                    .expect("empty doc")
            });
            let runtime = self.runtime.clone();
            let return_focus = self.title_input.focus_handle(cx);
            let editor = cx.new(|cx| {
                EditorPane::external(
                    LaneContext { runtime },
                    doc,
                    !editable,
                    return_focus,
                    window,
                    cx,
                )
            });
            let sub = cx.subscribe(&editor, |this, _, event: &EditorExternalEvent, cx| {
                if matches!(event, EditorExternalEvent::Changed { .. }) {
                    this.mark_local_edit(cx);
                }
            });
            self.editor = Some(editor.clone());
            self.editor_sub = Some(sub);
            self.editor_revision_loaded = Some(note.content_revision);
            self.editor_editable_loaded = Some(editable);
            if let Some(controller) = &self.comments {
                controller.update(cx, |ctrl, cx| ctrl.attach_editor(&editor, cx));
            }
        } else if let (Some(editor), Some(controller)) = (&self.editor, &self.comments) {
            let editor = editor.clone();
            controller.update(cx, |ctrl, cx| ctrl.attach_editor(&editor, cx));
        }
    }

    fn ensure_comments_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.comments_open {
            self.comments_popover = None;
            return;
        }
        if self.comments_popover.is_some() {
            return;
        }
        let Some(controller) = self.comments.clone() else {
            return;
        };
        let popover = cx.new(|cx| CommentsPopover::new(controller, window, cx));
        let sub = cx.subscribe(&popover, |this, _, event: &CommentsPopoverEvent, cx| {
            if matches!(event, CommentsPopoverEvent::Dismiss) {
                this.comments_open = false;
                this.comments_popover = None;
                cx.notify();
            }
        });
        self.comments_popover = Some((popover, sub));
    }

    fn is_currently_editable(&self) -> bool {
        matches!(&self.state, State::Ready(note) if note.is_editable(self.preview))
    }

    fn mark_local_edit(&mut self, cx: &mut Context<Self>) {
        if !self.is_currently_editable() || self.web_edit.conflict.is_some() {
            return;
        }
        self.web_edit.dirty = true;
        self.web_edit.save_error = None;
        self.update_close_flush_snapshot(cx);

        self.web_edit.save_generation = self.web_edit.save_generation.wrapping_add(1);
        let generation = self.web_edit.save_generation;
        self.web_edit.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(WEB_EDIT_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.web_edit.save_generation == generation {
                    this.flush_web_edit(cx);
                }
            });
        }));
        cx.notify();
    }

    fn current_payload(&mut self, cx: &gpui::App) -> Option<(String, Value, u64, String)> {
        let editor = self.editor.as_ref()?;
        let body = editor.read(cx).document_value()?;
        let editor_rev = editor.read(cx).model_revision().unwrap_or(0);
        let title = self.title_input.read(cx).buffer.text.trim().to_owned();
        let fingerprint = format!(
            "{}:{}",
            self.web_edit.base_revision,
            super::comments::hash_share_projection(&title, &body)
        );
        let mutation_id = match &self.web_edit.pending_mutation {
            Some((existing_fp, existing_id)) if existing_fp == &fingerprint => existing_id.clone(),
            _ => {
                let id = uuid::Uuid::new_v4().to_string();
                self.web_edit.pending_mutation = Some((fingerprint, id.clone()));
                id
            }
        };
        Some((title, body, editor_rev, mutation_id))
    }

    fn update_close_flush_snapshot(&mut self, cx: &gpui::App) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        let Some((title, body, _, mutation_id)) = self.current_payload(cx) else {
            return;
        };
        self.web_edit.flush_on_close = Some(PendingCloseFlush {
            cloud,
            share_id: self.id.clone(),
            base_revision: self.web_edit.base_revision,
            mutation_id,
            title,
            body,
            attachment_ids: self.web_edit.attachment_ids.clone(),
        });
    }

    fn flush_web_edit(&mut self, cx: &mut Context<Self>) {
        if !self.is_currently_editable()
            || self.web_edit.saving
            || !self.web_edit.dirty
            || self.web_edit.conflict.is_some()
        {
            return;
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        let Some((title, body, editor_rev, mutation_id)) = self.current_payload(cx) else {
            return;
        };
        let share_id = self.id.clone();
        let base_revision = self.web_edit.base_revision;
        let attachment_ids = self.web_edit.attachment_ids.clone();
        let save_gen = self.web_edit.save_generation;

        self.web_edit.saving = true;
        self.web_edit.save_error = None;
        self.web_edit.debounce = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = cloud
                .edit_shared_note_cas(
                    share_id,
                    base_revision,
                    mutation_id,
                    title,
                    body,
                    attachment_ids,
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                this.web_edit.saving = false;
                match outcome {
                    Ok(WebEditOutcome::Saved(snapshot)) => {
                        this.web_edit.base_revision = snapshot.content_revision;
                        this.web_edit.attachment_ids = snapshot
                            .attachments
                            .iter()
                            .filter_map(|item| item["id"].as_str().map(str::to_owned))
                            .collect();
                        this.web_edit.pending_mutation = None;
                        this.web_edit.save_error = None;
                        this.web_edit.conflict = None;
                        this.editor_revision_loaded = Some(snapshot.content_revision);
                        if let Some(editor) = &this.editor {
                            editor.update(cx, |editor, cx| {
                                editor.mark_external_clean(editor_rev, cx);
                            });
                        }
                        if let Some(controller) = &this.comments {
                            let can_comment = controller.read(cx).can_comment();
                            let manage = controller.read(cx).manage_access();
                            controller.update(cx, |ctrl, cx| {
                                ctrl.update_access(
                                    can_comment,
                                    manage,
                                    Some(snapshot.content_revision),
                                    cx,
                                );
                            });
                        }
                        if this.web_edit.save_generation == save_gen {
                            this.web_edit.dirty = false;
                            this.web_edit.flush_on_close = None;
                        } else {
                            this.flush_web_edit(cx);
                        }
                    }
                    Ok(WebEditOutcome::Conflict(snapshot)) => {
                        this.web_edit.conflict = Some(snapshot);
                        this.web_edit.pending_mutation = None;
                        this.web_edit.flush_on_close = None;
                        this.web_edit.save_error = None;
                    }
                    Err(error) => {
                        this.web_edit.save_error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reload_from_conflict(&mut self, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.web_edit.conflict.take() {
            self.web_edit.dirty = false;
            self.web_edit.saving = false;
            self.web_edit.save_error = None;
            self.web_edit.pending_mutation = None;
            self.web_edit.flush_on_close = None;
            self.web_edit.base_revision = snapshot.content_revision;
            self.web_edit.attachment_ids = snapshot
                .attachments
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect();
            self.set_title_input_silently(snapshot.title.clone(), cx);
            let editable = self.is_currently_editable();
            if let Some(editor) = &self.editor
                && let Ok(doc) = parse_shared_document(&snapshot.body)
            {
                editor.update(cx, |editor, cx| {
                    editor.replace_external_document(doc, !editable, cx);
                });
                self.editor_revision_loaded = Some(snapshot.content_revision);
                self.editor_editable_loaded = Some(editable);
            }
            if let State::Ready(note) = &mut self.state {
                note.title = snapshot.title;
                note.body = snapshot.body;
                note.content_revision = snapshot.content_revision;
                note.web_editable = snapshot.web_editable;
                note.attachment_ids = self.web_edit.attachment_ids.clone();
            }
            if let Some(controller) = &self.comments {
                let can_comment = controller.read(cx).can_comment();
                let manage = controller.read(cx).manage_access();
                controller.update(cx, |ctrl, cx| {
                    ctrl.update_access(can_comment, manage, Some(snapshot.content_revision), cx);
                    ctrl.sync_editor_anchors(cx);
                });
            }
            cx.notify();
            return;
        }
        if let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) {
            let share_id = self.id.clone();
            let cancel = CancellationToken::new();
            let viewer = self.viewer.clone();
            cx.spawn(async move |this, cx| {
                if cloud.refresh_shared(share_id, cancel).await.is_ok() {
                    let _ = this.update(cx, |this, cx| {
                        this.web_edit.dirty = false;
                        this.web_edit.conflict = None;
                        this.web_edit.flush_on_close = None;
                        if let Some(viewer) = viewer {
                            this.read_cache(viewer, cx);
                        }
                    });
                }
            })
            .detach();
        }
    }

    fn toggle_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.comments_open = !self.comments_open;
        if self.comments_open {
            self.ensure_comments_popover(window, cx);
            if let Some(controller) = &self.comments {
                controller.update(cx, |ctrl, cx| ctrl.refresh(cx));
            }
        } else {
            self.comments_popover = None;
        }
        cx.notify();
    }

    fn open_local_attachment(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.attachment_error = None;
        let job = cx.background_executor().spawn(async move {
            crate::platform::os::open(&path).map_err(|error| error.to_string())
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = job.await {
                let _ = this.update(cx, |this, cx| {
                    this.attachment_error = Some(error.into());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn audio_player_for(
        &mut self,
        attachment_id: &str,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PlayerView>> {
        if let Some(existing) = self.audio_players.get(attachment_id) {
            return Some(existing.clone());
        }
        let playback = cx
            .try_global::<MeetingServices>()
            .map(|services| services.playback.clone())
            .or_else(|| Playback::spawn().ok())?;
        let player = cx.new(|cx| {
            let mut view = PlayerView::new(playback, cx);
            view.open(path, cx);
            view
        });
        self.audio_players
            .insert(attachment_id.to_owned(), player.clone());
        Some(player)
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        self.signing_in = true;
        cx.spawn(async move |this, cx| {
            let _ = cloud.sign_in().await;
            let _ = this.update(cx, |this, cx| {
                this.signing_in = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_attachments_section(
        &mut self,
        attachments: &[SharedAttachmentItem],
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let visible: Vec<&SharedAttachmentItem> = attachments
            .iter()
            .filter(|item| !item.referenced_inline || item.local_path.is_some())
            .collect();
        let error = self.attachment_error.clone();
        let mut rows = Vec::with_capacity(visible.len());
        for item in visible {
            let id = item.id.clone();
            let filename = item.filename.clone();
            let local_path = item.local_path.clone();
            let is_audio = item.is_audio();
            let status_label = match item.availability.as_str() {
                "present" if local_path.is_some() => "Downloaded",
                "downloading" => "Downloading…",
                "pending" => "Pending download",
                _ => "Unavailable",
            };
            let audio_player = if is_audio {
                local_path
                    .clone()
                    .and_then(|path| self.audio_player_for(&id, path, cx))
            } else {
                None
            };
            rows.push(
                div()
                    .id(SharedString::from(format!("shared-attachment-{id}")))
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_1()
                    .border_color(colors.border.opacity(0.6))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(icon(
                                if is_audio {
                                    "editor/AudioWaveformIcon.svg"
                                } else {
                                    "sharing/PaperclipIcon.svg"
                                },
                                16.,
                                colors.muted_foreground,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .child(filename),
                            )
                            .when_else(
                                !is_audio && local_path.is_some(),
                                |row| {
                                    let open_path = local_path.clone().expect("local path");
                                    row.child(
                                        button(
                                            SharedString::from(format!(
                                                "open-shared-attachment-{id}"
                                            )),
                                            false,
                                            true,
                                            colors,
                                        )
                                        .h(px(26.))
                                        .px_2()
                                        .text_xs()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_local_attachment(open_path.clone(), cx);
                                        }))
                                        .child("Open"),
                                    )
                                },
                                |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.muted_foreground)
                                            .child(status_label),
                                    )
                                },
                            ),
                    )
                    .when_some(audio_player, |card, player| {
                        card.child(
                            div()
                                .border_t_1()
                                .border_color(colors.border.opacity(0.4))
                                .pt_2()
                                .child(player),
                        )
                    }),
            );
        }

        div()
            .flex_shrink_0()
            .px(px(20.))
            .py_3()
            .border_t_1()
            .border_color(colors.border.opacity(0.6))
            .child(
                div()
                    .mb_2()
                    .text_sm()
                    .line_height(px(20.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .child("Attachments"),
            )
            .when_some(error, |section, error| {
                section.child(
                    div()
                        .mb_2()
                        .text_xs()
                        .text_color(colors.destructive)
                        .child(error),
                )
            })
            .child(div().flex().flex_col().gap_2().children(rows))
    }
}

impl Drop for SharedNoteView {
    fn drop(&mut self) {
        self.cancel.cancel();
        if !self.preview
            && self.web_edit.dirty
            && self.web_edit.conflict.is_none()
            && let Some(pending) = self.web_edit.flush_on_close.take()
        {
            pending.cloud.flush_shared_note_cas_background(
                pending.share_id,
                pending.base_revision,
                pending.mutation_id,
                pending.title,
                pending.body,
                pending.attachment_ids,
            );
        }
    }
}

fn account_id(cx: &gpui::App) -> Option<Arc<str>> {
    account::current(cx).user.map(|user| user.id)
}

fn preview_unavailable() -> State {
    State::Unavailable {
        icon: "sharing/AlertCircleIcon.svg",
        title: "Shared note unavailable",
        description: "The link may have expired or its access may have changed.",
    }
}

fn cache_unreadable() -> State {
    State::Unavailable {
        icon: "sharing/AlertCircleIcon.svg",
        title: "Shared note unavailable",
        description: "Anarlog could not read the local shared-note cache.",
    }
}

fn parse_shared_document(body: &Value) -> Result<Document, String> {
    let serialized = if body["type"] == "doc" {
        serde_json::to_string(body).map_err(|error| error.to_string())?
    } else {
        r#"{"type":"doc","content":[{"type":"paragraph"}]}"#.to_owned()
    };
    Document::parse(serialized.into())
}

struct CachedAttachmentMeta {
    availability: String,
    local_path: Option<PathBuf>,
    content_type: String,
    size_bytes: u64,
}

fn resolve_shared_attachment_local_path(viewer: &str, cache_id: &str) -> Option<PathBuf> {
    if cache_id.is_empty() {
        return None;
    }
    let direct = Path::new(cache_id);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let cache_dir = dirs::cache_dir()?;
    for app_dir in [
        "com.hyprnote.dev",
        "com.hyprnote.stable",
        "com.hyprnote.nightly",
        "anarlog",
    ] {
        let paths =
            anlg_attachment_sync_core::TransferPaths::new(cache_dir.join(app_dir), PathBuf::new());
        if let Ok(scope_dir) = paths.shared_scope_path(viewer) {
            let candidate =
                anlg_attachment_sync_core::cached_shared_attachment_path(&scope_dir, cache_id);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn parse_attachment_cache_rows(
    rows: &[Value],
    viewer: &str,
) -> HashMap<String, CachedAttachmentMeta> {
    let mut map = HashMap::new();
    for row in rows {
        let Some(id) = row["attachment_id"].as_str() else {
            continue;
        };
        let availability = row["availability"]
            .as_str()
            .unwrap_or("unavailable")
            .to_owned();
        let cache_id = row["cache_id"].as_str().unwrap_or_default();
        let local_path = if availability == "present" {
            resolve_shared_attachment_local_path(viewer, cache_id)
        } else {
            None
        };
        map.insert(
            id.to_owned(),
            CachedAttachmentMeta {
                availability,
                local_path,
                content_type: row["content_type"].as_str().unwrap_or_default().to_owned(),
                size_bytes: row["size_bytes"].as_u64().unwrap_or(0),
            },
        );
    }
    map
}

fn cached_note(row: &Value, cache_rows: &HashMap<String, CachedAttachmentMeta>) -> Option<Note> {
    let title = row["title"].as_str()?.to_owned();
    let body: Value = serde_json::from_str(row["body_json"].as_str()?).ok()?;
    let capability = row["capability"].as_str()?.to_owned();
    let manage_access = row["manage_access"].as_i64() == Some(1);
    let web_editable =
        row["web_editable"].as_i64() == Some(1) || row["web_editable"].as_bool() == Some(true);
    let content_revision = row["content_revision"].as_u64().unwrap_or(1).max(1);
    let subtitle = match (manage_access, capability.as_str(), web_editable) {
        (true, _, _) => "Shared note · Owner",
        (false, "editor", true) => "Shared with me · Can edit",
        (false, "editor", false) => "Shared with me · View only",
        (false, "commenter", _) => "Shared with me · Can comment",
        _ => "Shared with me · View only",
    };
    let raw_attachments: Vec<Value> =
        serde_json::from_str(row["attachments_json"].as_str().unwrap_or("[]")).ok()?;
    let referenced = referenced_attachments(&body);
    let mut attachment_ids = Vec::new();
    let mut attachments = Vec::new();
    for item in &raw_attachments {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        attachment_ids.push(id.to_owned());
        let cached = cache_rows.get(id);
        let filename = item["filename"].as_str().unwrap_or("Attachment").to_owned();
        let content_type = item["contentType"]
            .as_str()
            .or_else(|| item["content_type"].as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| cached.map(|c| c.content_type.clone()))
            .unwrap_or_else(|| "application/octet-stream".into());
        let size_bytes = item["sizeBytes"]
            .as_u64()
            .or_else(|| item["size_bytes"].as_u64())
            .unwrap_or_else(|| cached.map_or(0, |c| c.size_bytes));
        attachments.push(SharedAttachmentItem {
            id: id.to_owned(),
            filename: filename.into(),
            content_type,
            size_bytes,
            availability: cached.map_or_else(|| "unavailable".into(), |c| c.availability.clone()),
            local_path: cached.and_then(|c| c.local_path.clone()),
            referenced_inline: referenced.iter().any(|seen| seen == id),
        });
    }

    let web_edit_base = row["web_edit_base_content_revision"]
        .as_u64()
        .and_then(|rev| {
            let base_title = row["web_edit_base_title"].as_str()?.to_owned();
            let base_body: Value =
                serde_json::from_str(row["web_edit_base_body_json"].as_str()?).ok()?;
            Some(WebEditBase {
                content_revision: rev,
                title: base_title,
                body: base_body,
            })
        });

    Some(Note {
        title,
        subtitle,
        icon: "sharing/UsersIcon.svg",
        body,
        capability,
        manage_access,
        web_editable,
        content_revision,
        attachment_ids,
        attachments: attachments.into(),
        web_edit_base,
    })
}

fn referenced_attachments(node: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if let Some(id) = node["attrs"]["sharedAttachmentId"].as_str() {
            ids.push(id.to_owned());
        }
        if let Some(children) = node["content"].as_array() {
            stack.extend(children);
        }
    }
    ids
}

impl Render for SharedNoteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let surface = div()
            .id("shared-note")
            .size_full()
            .flex()
            .flex_col()
            .text_color(colors.foreground);
        match self.state.clone() {
            State::Loading => surface.child(skeleton(colors)),
            State::SignedOut => surface.child(unavailable(
                "sharing/Login03Icon.svg",
                "Sign in to view this shared note",
                "Shared notes are tied to the account they were shared with.",
                Some(
                    button("shared-note-sign-in", true, !self.signing_in, colors)
                        .mt_4()
                        .h(px(36.))
                        .px_4()
                        .text_sm()
                        .line_height(px(20.))
                        .when(!self.signing_in, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| this.sign_in(cx)))
                        })
                        .child(if self.signing_in {
                            "Opening…"
                        } else {
                            "Sign in"
                        })
                        .into_any_element(),
                ),
                colors,
            )),
            State::Unavailable {
                icon,
                title,
                description,
            } => surface.child(unavailable(icon, title, description, None, colors)),
            State::Ready(note) => {
                self.ensure_editor(&note, window, cx);
                self.ensure_comments_popover(window, cx);
                let editable = note.is_editable(self.preview);
                let comment_count = self
                    .comments
                    .as_ref()
                    .map_or(0, |ctrl| ctrl.read(cx).count());
                let comments_popover = self
                    .comments_popover
                    .as_ref()
                    .map(|(popover, _)| popover.clone());
                let comments_open = self.comments_open;
                let has_conflict = self.web_edit.conflict.is_some();
                let save_error = self.web_edit.save_error.clone();
                let save_status = if !editable {
                    None
                } else if has_conflict {
                    Some("Conflict")
                } else if self.web_edit.saving {
                    Some("Saving…")
                } else if self.web_edit.dirty {
                    Some("Unsaved")
                } else {
                    Some("Saved")
                };
                let editor = self.editor.clone();
                let show_attachments = note
                    .attachments
                    .iter()
                    .any(|item| !item.referenced_inline || item.local_path.is_some());
                let attachments_section = show_attachments
                    .then(|| self.render_attachments_section(&note.attachments, colors, cx));

                surface
                    .child(
                        div().px_1().child(
                            div()
                                .h(px(48.))
                                .min_w_0()
                                .px_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(icon(note.icon, 16., colors.muted_foreground))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .when_else(
                                            editable,
                                            |col| col.child(self.title_input.clone()),
                                            |col| {
                                                col.child(
                                                    div()
                                                        .truncate()
                                                        .text_sm()
                                                        .line_height(px(20.))
                                                        .font_weight(crate::ui::theme::MEDIUM)
                                                        .child(if note.title.is_empty() {
                                                            SharedString::from("Untitled")
                                                        } else {
                                                            SharedString::from(note.title.clone())
                                                        }),
                                                )
                                            },
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .text_xs()
                                                .line_height(px(16.))
                                                .text_color(colors.muted_foreground)
                                                .child(note.subtitle)
                                                .when_some(save_status, |row, status| {
                                                    row.child(format!("· {status}"))
                                                }),
                                        ),
                                )
                                .when(!self.preview, |header| {
                                    header.child(
                                        div()
                                            .relative()
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .id("shared-note-comments-toggle")
                                                    .a11y_button("Comments")
                                                    .aria_expanded(comments_open)
                                                    .h(px(28.))
                                                    .px_2()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .text_color(if comments_open {
                                                        colors.foreground
                                                    } else {
                                                        colors.muted_foreground
                                                    })
                                                    .when(comments_open, |btn| {
                                                        btn.bg(colors.accent)
                                                    })
                                                    .hover(|style| {
                                                        style
                                                            .bg(colors.accent)
                                                            .text_color(colors.foreground)
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.toggle_comments(window, cx)
                                                    }))
                                                    .child(icon(
                                                        "editor/QuotesIcon.svg",
                                                        14.,
                                                        if comments_open {
                                                            colors.foreground
                                                        } else {
                                                            colors.muted_foreground
                                                        },
                                                    ))
                                                    .child(if comment_count > 0 {
                                                        format!("Comments ({comment_count})")
                                                    } else {
                                                        "Comments".into()
                                                    }),
                                            )
                                            .when_some(comments_popover, |holder, popover| {
                                                holder.child(anchor_comments(popover))
                                            }),
                                    )
                                }),
                        ),
                    )
                    .when(has_conflict, |view| {
                        view.child(
                            div()
                                .id("shared-note-conflict-banner")
                                .px_4()
                                .py_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .border_y_1()
                                .border_color(colors.border)
                                .bg(gpui::hsla(43. / 360., 0.96, 0.56, 0.14))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .text_xs()
                                        .child(icon(
                                            "sharing/TriangleAlertIcon.svg",
                                            15.,
                                            colors.foreground,
                                        ))
                                        .child(
                                            "This shared note changed elsewhere. Reload the latest version before editing again.",
                                        ),
                                )
                                .child(
                                    button("shared-note-reload-conflict", true, true, colors)
                                        .h(px(26.))
                                        .px_3()
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reload_from_conflict(cx)
                                        }))
                                        .child("Reload latest"),
                                ),
                        )
                    })
                    .when_some(save_error, |view, error| {
                        view.child(
                            div()
                                .px_4()
                                .py_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .border_y_1()
                                .border_color(colors.destructive.opacity(0.3))
                                .bg(colors.destructive.opacity(0.1))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.destructive)
                                        .child(format!("Could not save edit: {error}")),
                                )
                                .child(
                                    button("shared-note-retry-save", false, true, colors)
                                        .h(px(24.))
                                        .px_2()
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.flush_web_edit(cx)
                                        }))
                                        .child("Retry"),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("shared-note-body")
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .px(px(8.))
                            .children(editor),
                    )
                    .children(attachments_section)
            }
        }
    }
}

fn skeleton(colors: Theme) -> Div {
    let bar = |width: f32, height: f32, opacity: f32| {
        div()
            .h(px(height))
            .w(gpui::relative(width))
            .bg(colors.muted.opacity(opacity))
    };
    div()
        .size_full()
        .px_4()
        .py_5()
        .flex()
        .flex_col()
        .gap_3()
        .child(bar(0.6, 20., 1.))
        .child(bar(0.8, 16., 0.8))
        .child(bar(2. / 3., 16., 0.7))
}

fn unavailable(
    glyph: &'static str,
    title: &'static str,
    description: &'static str,
    action: Option<gpui::AnyElement>,
    colors: Theme,
) -> Div {
    div()
        .size_full()
        .px_6()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .max_w(px(384.))
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .child(icon(glyph, 24., colors.muted_foreground).mb_3())
                .child(
                    div()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(title),
                )
                .child(
                    div()
                        .mt_1()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(description),
                )
                .children(action),
        )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn cached_rows_describe_access_editability_and_attachments() {
        let row = |capability: &str, manage: i64, web_editable: i64| {
            json!({
                "title": "Roadmap",
                "body_json": "{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Body\"}]}]}",
                "capability": capability,
                "manage_access": manage,
                "web_editable": web_editable,
                "content_revision": 4,
                "attachments_json": "[{\"id\":\"a1\",\"filename\":\"deck.pdf\",\"contentType\":\"application/pdf\",\"sizeBytes\":123}]"
            })
        };
        let empty_cache = HashMap::new();

        let viewer = cached_note(&row("viewer", 0, 1), &empty_cache).unwrap();
        assert_eq!(viewer.subtitle, "Shared with me · View only");
        assert!(!viewer.is_editable(false));
        assert!(!viewer.can_comment(false));
        assert_eq!(viewer.attachment_ids, vec!["a1"]);

        let commenter = cached_note(&row("commenter", 0, 1), &empty_cache).unwrap();
        assert_eq!(commenter.subtitle, "Shared with me · Can comment");
        assert!(!commenter.is_editable(false));
        assert!(commenter.can_comment(false));

        let editor_ro = cached_note(&row("editor", 0, 0), &empty_cache).unwrap();
        assert!(!editor_ro.is_editable(false));
        assert!(editor_ro.can_comment(false));

        let editor_rw = cached_note(&row("editor", 0, 1), &empty_cache).unwrap();
        assert_eq!(editor_rw.subtitle, "Shared with me · Can edit");
        assert!(editor_rw.is_editable(false));
        assert!(!editor_rw.is_editable(true));
        assert!(editor_rw.can_comment(false));
        assert!(!editor_rw.can_comment(true));

        let owner = cached_note(&row("viewer", 1, 0), &empty_cache).unwrap();
        assert_eq!(owner.subtitle, "Shared note · Owner");
        assert!(owner.can_comment(false));

        assert!(
            cached_note(
                &json!({"title":"x","body_json":"not json","capability":"viewer"}),
                &empty_cache,
            )
            .is_none()
        );
    }

    #[test]
    fn audio_attachment_detection_matches_mime_and_extensions() {
        let item = |filename: &str, content_type: &str| SharedAttachmentItem {
            id: "1".into(),
            filename: filename.to_owned().into(),
            content_type: content_type.into(),
            size_bytes: 10,
            availability: "present".into(),
            local_path: None,
            referenced_inline: false,
        };
        assert!(item("clip.bin", "audio/mpeg").is_audio());
        assert!(item("recording.wav", "application/octet-stream").is_audio());
        assert!(!item("slides.pdf", "application/pdf").is_audio());
    }
}
