//! Shipping's shared-note tabs (`shared-notes/index.tsx`): a note shared with the account,
//! read from the durable local cache, and the view-only preview behind a handoff link. Uses the
//! real `EditorPane` (external backend), editable title & debounced CAS web-edit saving when
//! `capability == "editor" && web_editable`, inline/footer audio & local file attachments, and
//! anchored comments.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use futures::StreamExt as _;
use gpui::{
    AnyView, Context, Div, Entity, Focusable, Render, SharedString, Subscription, Task, Window,
    div, prelude::*, px,
};
use serde_json::{Map, Value, json};

use super::{
    SharingCloud,
    comments::{
        CommentsController, CommentsEvent, CommentsPopover, CommentsPopoverEvent,
        PublishedShareSnapshot, SharedNoteDraft, SharedNoteSaveSnapshot, SharedNoteSaveUpdate,
        anchor_comments,
    },
    popover::{button, icon},
};
use crate::{
    contracts::LaneContext,
    editor::{
        AttachmentPreview, EditorPane, comment_anchors::EditorExternalEvent, document::Document,
    },
    i18n,
    meeting::{playback::Playback, player_view::PlayerView},
    product::{
        account,
        cloud::{
            CloudServices,
            attachments::default_transfer_paths,
            shared_attachments::{SharedAttachmentResolver, SharedAttachmentsUpdated},
            shared_view::{SharedSnapshot, parse_attachments},
        },
    },
    ui::{
        a11y::Accessible,
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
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

static NEXT_SAVE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn advance_save_generation_floor(generation: u64) {
    NEXT_SAVE_GENERATION.fetch_max(generation.saturating_add(1), Ordering::Relaxed);
}

fn next_save_generation(current: u64) -> u64 {
    advance_save_generation_floor(current);
    NEXT_SAVE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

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

struct PendingCloseSave {
    cloud: CloudServices,
    account_id: String,
    share_id: String,
    base_revision: u64,
    draft: SharedNoteDraft,
}

struct UnsubmittedDraft {
    generation: u64,
    close_save: Option<PendingCloseSave>,
}

/// Explicit draft/save lifecycle for `SharedNoteView`, paired with `ShareEditSlot` in the cloud
/// coordinator. Only truly unsubmitted or failed edits carry a `PendingCloseSave`, so closing a
/// view while an already-enqueued save is in flight or awaiting UI polling never re-enqueues it.
#[derive(Default)]
enum DraftSaveState {
    #[default]
    Clean,
    Dirty {
        generation: u64,
        close_save: Option<PendingCloseSave>,
    },
    Saving {
        submitted_generation: u64,
        unsubmitted: Option<UnsubmittedDraft>,
    },
    Failed {
        generation: u64,
        message: SharedString,
        close_save: Option<PendingCloseSave>,
    },
    Conflict {
        generation: u64,
        remote: PublishedShareSnapshot,
    },
}

struct WebEditState {
    owner_account: Option<Arc<str>>,
    base_revision: u64,
    attachment_ids: Vec<String>,
    save_state: DraftSaveState,
    recovered_body: Option<Value>,
    debounce: Option<Task<()>>,
    save_generation: u64,
}

impl Default for WebEditState {
    fn default() -> Self {
        Self {
            owner_account: None,
            base_revision: 1,
            attachment_ids: Vec::new(),
            save_state: DraftSaveState::Clean,
            recovered_body: None,
            debounce: None,
            save_generation: 0,
        }
    }
}

impl WebEditState {
    fn is_dirty(&self) -> bool {
        !matches!(self.save_state, DraftSaveState::Clean)
    }

    #[cfg(test)]
    fn is_saving(&self) -> bool {
        matches!(self.save_state, DraftSaveState::Saving { .. })
    }

    fn has_conflict(&self) -> bool {
        matches!(self.save_state, DraftSaveState::Conflict { .. })
    }

    fn save_error(&self) -> Option<SharedString> {
        match &self.save_state {
            DraftSaveState::Failed { message, .. } => Some(message.clone()),
            _ => None,
        }
    }

    fn has_unsubmitted_draft(&self) -> bool {
        matches!(
            self.save_state,
            DraftSaveState::Dirty { .. }
                | DraftSaveState::Failed { .. }
                | DraftSaveState::Saving {
                    unsubmitted: Some(_),
                    ..
                }
        )
    }

    fn pending_close_save(&self) -> Option<&PendingCloseSave> {
        match &self.save_state {
            DraftSaveState::Dirty { close_save, .. }
            | DraftSaveState::Failed { close_save, .. } => close_save.as_ref(),
            DraftSaveState::Saving {
                unsubmitted: Some(edit),
                ..
            } => edit.close_save.as_ref(),
            DraftSaveState::Clean
            | DraftSaveState::Saving {
                unsubmitted: None, ..
            }
            | DraftSaveState::Conflict { .. } => None,
        }
    }

    fn take_pending_close_save(&mut self) -> Option<PendingCloseSave> {
        match &mut self.save_state {
            DraftSaveState::Dirty { close_save, .. }
            | DraftSaveState::Failed { close_save, .. } => close_save.take(),
            DraftSaveState::Saving {
                unsubmitted: Some(edit),
                ..
            } => edit.close_save.take(),
            DraftSaveState::Clean
            | DraftSaveState::Saving {
                unsubmitted: None, ..
            }
            | DraftSaveState::Conflict { .. } => None,
        }
    }

    fn set_close_save(&mut self, pending: PendingCloseSave) {
        match &mut self.save_state {
            DraftSaveState::Dirty { close_save, .. }
            | DraftSaveState::Failed { close_save, .. } => {
                *close_save = Some(pending);
            }
            DraftSaveState::Saving {
                unsubmitted: Some(edit),
                ..
            } => {
                edit.close_save = Some(pending);
            }
            DraftSaveState::Clean
            | DraftSaveState::Saving {
                unsubmitted: None, ..
            }
            | DraftSaveState::Conflict { .. } => {}
        }
    }

    fn clear_close_save(&mut self) {
        let _ = self.take_pending_close_save();
    }

    fn update_close_save_base_revision(&mut self, revision: u64) {
        match &mut self.save_state {
            DraftSaveState::Dirty {
                close_save: Some(pending),
                ..
            }
            | DraftSaveState::Failed {
                close_save: Some(pending),
                ..
            }
            | DraftSaveState::Saving {
                unsubmitted:
                    Some(UnsubmittedDraft {
                        close_save: Some(pending),
                        ..
                    }),
                ..
            } => {
                pending.base_revision = revision;
            }
            _ => {}
        }
    }

    fn take_conflict(&mut self) -> Option<PublishedShareSnapshot> {
        if matches!(self.save_state, DraftSaveState::Conflict { .. }) {
            let prev = std::mem::replace(&mut self.save_state, DraftSaveState::Clean);
            if let DraftSaveState::Conflict { remote, .. } = prev {
                return Some(remote);
            }
        }
        None
    }
}

#[cfg(test)]
type TestAttachmentOpener = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

#[cfg(test)]
type TestCacheReadBarrier = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

pub struct SharedNoteView {
    runtime: RuntimeHandle,
    id: String,
    preview: bool,
    /// In the main window on macOS, the header is the title bar and starts with this.
    title_bar: Option<AnyView>,
    state: State,
    signing_in: bool,
    viewer: Option<Arc<str>>,
    opened_for: Option<Arc<str>>,
    subscribed_account: Option<Arc<str>>,
    save_updates_task: Option<Task<()>>,
    title_input: Entity<TextInput>,
    suppress_title_event: bool,
    editor: Option<Entity<EditorPane>>,
    editor_sub: Option<Subscription>,
    editor_revision_loaded: Option<u64>,
    editor_editable_loaded: Option<bool>,
    acknowledged_body_revision: Option<(String, String, u64)>,
    web_edit: WebEditState,
    comments: Option<Entity<CommentsController>>,
    comments_sub: Option<Subscription>,
    comments_open: bool,
    comments_popover: Option<(Entity<CommentsPopover>, Subscription)>,
    audio_players: HashMap<String, (PathBuf, Entity<PlayerView>)>,
    attachment_error: Option<SharedString>,
    preview_snapshot: Option<SharedSnapshot>,
    preview_resolver: Option<SharedAttachmentResolver>,
    #[cfg(test)]
    open_handler: Option<TestAttachmentOpener>,
    #[cfg(test)]
    cache_read_barrier: Option<TestCacheReadBarrier>,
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
        let attachments_sub = cx.observe_global::<SharedAttachmentsUpdated>(|this, cx| {
            if let Some(viewer) = this.viewer.clone().filter(|_| !this.preview) {
                this.read_cache(viewer, cx);
            }
        });
        let mut this = Self {
            runtime,
            id,
            preview,
            title_bar: None,
            state: State::Loading,
            signing_in: false,
            viewer: None,
            opened_for: None,
            subscribed_account: None,
            save_updates_task: None,
            title_input,
            suppress_title_event: false,
            editor: None,
            editor_sub: None,
            editor_revision_loaded: None,
            editor_editable_loaded: None,
            acknowledged_body_revision: None,
            web_edit: WebEditState::default(),
            comments: None,
            comments_sub: None,
            comments_open: false,
            comments_popover: None,
            audio_players: HashMap::new(),
            attachment_error: None,
            preview_snapshot: None,
            preview_resolver: None,
            #[cfg(test)]
            open_handler: None,
            #[cfg(test)]
            cache_read_barrier: None,
            cancel: CancellationToken::new(),
            _subscriptions: vec![title_sub, account_sub, sync_sub, attachments_sub],
        };
        this.load(cx);
        this
    }

    pub fn set_title_bar(&mut self, leading: AnyView) {
        self.title_bar = Some(leading);
    }

    fn attachment_resolver(cx: &gpui::App) -> Option<SharedAttachmentResolver> {
        cx.try_global::<SharedAttachmentResolver>()
            .cloned()
            .or_else(|| {
                cx.try_global::<SharingCloud>()
                    .map(|cloud| cloud.0.shared_attachment_resolver())
            })
    }

    fn reset_account_session(&mut self, cx: &mut Context<Self>) {
        self.opened_for = None;
        self.subscribed_account = None;
        self.save_updates_task = None;
        self.web_edit = WebEditState::default();
        self.set_title_input_silently(String::new(), cx);
        self.title_input
            .update(cx, |input, cx| input.set_read_only(true, cx));
        self.editor = None;
        self.editor_sub = None;
        self.editor_revision_loaded = None;
        self.editor_editable_loaded = None;
        self.acknowledged_body_revision = None;
        self.comments = None;
        self.comments_sub = None;
        self.comments_popover = None;
        self.comments_open = false;
        self.audio_players.clear();
        self.attachment_error = None;
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        if let (Some(prev_snapshot), Some(prev_resolver)) =
            (self.preview_snapshot.take(), self.preview_resolver.take())
        {
            prev_resolver.clear_preview_detached(prev_snapshot.lease_id);
        }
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
                            let resolver = Self::attachment_resolver(cx);
                            let hydrated_body = SharedAttachmentResolver::hydrate_document_attrs(
                                &snapshot.body,
                                &snapshot.attachments,
                            );
                            let referenced = referenced_attachments(&hydrated_body);
                            let initial_availability = if resolver.is_some() {
                                "downloading"
                            } else {
                                "unavailable"
                            };
                            let attachment_ids: Vec<String> = snapshot
                                .attachments
                                .iter()
                                .map(|att| att.id.clone())
                                .collect();
                            let attachments: Vec<SharedAttachmentItem> = snapshot
                                .attachments
                                .iter()
                                .map(|att| SharedAttachmentItem {
                                    id: att.id.clone(),
                                    filename: att.filename.clone().into(),
                                    content_type: att.content_type.clone(),
                                    size_bytes: att.size_bytes,
                                    availability: initial_availability.into(),
                                    local_path: None,
                                    referenced_inline: referenced
                                        .iter()
                                        .any(|seen| seen == &att.id),
                                })
                                .collect();
                            let note = Note {
                                title: snapshot.title.clone(),
                                subtitle: "Shared link · View only",
                                icon: "sharing/LinkIcon.svg",
                                body: hydrated_body,
                                capability: "viewer".into(),
                                manage_access: false,
                                web_editable: false,
                                content_revision: snapshot.content_revision.max(1),
                                attachment_ids,
                                attachments: attachments.into(),
                            };
                            this.preview_snapshot = Some(snapshot.clone());
                            this.preview_resolver = resolver.clone();
                            this.apply_loaded_note(note, cx);
                            if let Some(resolver) = resolver
                                && !snapshot.attachments.is_empty()
                            {
                                this.hydrate_preview_attachments(snapshot, resolver, cancel, cx);
                            }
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
            self.reset_account_session(cx);
        }
        self.viewer = next_viewer;
        let Some(viewer) = self.viewer.clone() else {
            self.state = State::SignedOut;
            cx.notify();
            return;
        };
        self.state = State::Loading;
        self.read_cache(viewer, cx);
        cx.notify();
    }

    fn hydrate_preview_attachments(
        &mut self,
        snapshot: SharedSnapshot,
        resolver: SharedAttachmentResolver,
        cancel: CancellationToken,
        cx: &mut Context<Self>,
    ) {
        let worker_count = snapshot.attachments.len().min(4);
        let snapshot = Arc::new(snapshot);
        let next_index = Arc::new(AtomicUsize::new(0));
        for _ in 0..worker_count {
            let snapshot = snapshot.clone();
            let resolver = resolver.clone();
            let cancel = cancel.clone();
            let next_index = next_index.clone();
            cx.spawn(async move |this, cx| {
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let index = next_index.fetch_add(1, Ordering::AcqRel);
                    let Some(attachment) = snapshot.attachments.get(index) else {
                        break;
                    };
                    let result = resolver
                        .resolve_preview(&snapshot, &attachment.id, &cancel)
                        .await;
                    if cancel.is_cancelled() {
                        break;
                    }
                    let att_id = attachment.id.clone();
                    let lease_id = snapshot.lease_id.clone();
                    let keep_going = this
                        .update(cx, |this, cx| {
                            if this
                                .preview_snapshot
                                .as_ref()
                                .is_none_or(|cur| cur.lease_id != lease_id)
                            {
                                return false;
                            }
                            let (next_availability, next_path) = match result {
                                Ok(resolved) => ("present".to_owned(), Some(resolved.path)),
                                Err(_) => ("unavailable".to_owned(), None),
                            };
                            this.update_attachment_item(&att_id, next_availability, next_path, cx);
                            true
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn update_attachment_item(
        &mut self,
        attachment_id: &str,
        availability: String,
        local_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let updated_attachments = if let State::Ready(note) = &mut self.state {
            let mut items = note.attachments.to_vec();
            let mut changed = false;
            for item in &mut items {
                if item.id == attachment_id {
                    item.availability = availability.clone();
                    item.local_path = local_path.clone();
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            let updated: Arc<[SharedAttachmentItem]> = items.into();
            note.attachments = updated.clone();
            Some(updated)
        } else {
            None
        };
        if let Some(attachments) = updated_attachments {
            self.audio_players.retain(|id, (path, _)| {
                attachments
                    .iter()
                    .any(|item| item.id == *id && item.local_path.as_ref() == Some(path))
            });
            self.sync_external_attachment_previews(&attachments, cx);
            cx.notify();
        }
    }

    /// Shows `viewer`'s cached copy, keeping the current content until the read finishes.
    fn read_cache(&mut self, viewer: Arc<str>, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let id = self.id.clone();
        let share_id_for_resolve = id.clone();
        let viewer_for_track = viewer.clone();
        let viewer_for_paths = viewer.clone();
        let resolver = Self::attachment_resolver(cx);
        #[cfg(test)]
        let cache_read_barrier = self.cache_read_barrier.clone();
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
                Ok((rows, attachment_rows, (*services.vault).clone()))
            });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if cancel.is_cancelled() {
                return;
            }
            let resolved = match result {
                Ok((rows, attachment_rows, vault)) => match rows.into_iter().next() {
                    Some(row) => {
                        let mut cache_rows = parse_attachment_cache_rows(
                            &attachment_rows,
                            viewer_for_paths.as_ref(),
                            &vault,
                        );
                        if let Some(resolver) = resolver {
                            let mut candidate_ids: Vec<String> =
                                cache_rows.keys().cloned().collect();
                            if let Some(raw) = row["attachments_json"].as_str()
                                && let Ok(items) = serde_json::from_str::<Vec<Value>>(raw)
                            {
                                for item in items {
                                    if let Some(att_id) = item["id"].as_str()
                                        && !candidate_ids.iter().any(|seen| seen == att_id)
                                    {
                                        candidate_ids.push(att_id.to_owned());
                                    }
                                }
                            }
                            for att_id in candidate_ids {
                                if cancel.is_cancelled() {
                                    return;
                                }
                                match resolver
                                    .resolve_durable(
                                        viewer_for_paths.as_ref(),
                                        &share_id_for_resolve,
                                        &att_id,
                                    )
                                    .await
                                {
                                    Ok(Some(found)) => {
                                        cache_rows.insert(
                                            att_id,
                                            CachedAttachmentMeta {
                                                availability: "present".into(),
                                                local_path: Some(found.path),
                                                content_type: found.content_type,
                                                size_bytes: found.size_bytes,
                                            },
                                        );
                                    }
                                    Ok(None) => {
                                        if let Some(existing) = cache_rows.get_mut(&att_id)
                                            && existing.availability == "present"
                                        {
                                            existing.availability = "pending".into();
                                            existing.local_path = None;
                                        }
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        #[cfg(test)]
                        if let Some(barrier) = cache_read_barrier {
                            barrier().await;
                        }
                        if cancel.is_cancelled() {
                            return;
                        }
                        Ok(Some((row, cache_rows)))
                    }
                    None => Ok(None),
                },
                Err(error) => Err(error),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                match resolved {
                    Ok(Some((row, cache_rows))) => match cached_note(&row, &cache_rows) {
                        Some(note) => {
                            if this.opened_for.as_deref() != Some(viewer_for_track.as_ref()) {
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
                    },
                    Ok(None) => {
                        this.state = State::Unavailable {
                            icon: "sharing/UsersIcon.svg",
                            title: "Access no longer available",
                            description: "The note may have been unshared or moved out of a workspace you can access.",
                        };
                    }
                    Err(_) => this.state = cache_unreadable(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_save_subscription(&mut self, cx: &mut Context<Self>) {
        if self.preview {
            return;
        }
        let Some(viewer) = self.viewer.clone() else {
            return;
        };
        if self.subscribed_account.as_ref() == Some(&viewer) {
            return;
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        let (snapshot, mut rx) = cloud.subscribe_shared_note_saves(viewer.as_ref(), &self.id);
        self.subscribed_account = Some(viewer.clone());
        self.apply_save_snapshot(&viewer, snapshot, cx);
        self.save_updates_task = Some(cx.spawn(async move |this, cx| {
            while let Some(update) = rx.next().await {
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.viewer.as_deref() != Some(viewer.as_ref()) {
                            return false;
                        }
                        this.handle_save_update(update, cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn apply_save_snapshot(
        &mut self,
        viewer: &Arc<str>,
        snapshot: SharedNoteSaveSnapshot,
        cx: &mut Context<Self>,
    ) {
        let floor = snapshot
            .latest_generation
            .max(snapshot.acknowledged_generation);
        advance_save_generation_floor(floor);
        if let Some(recovery) = snapshot.conflict {
            let restored_generation = recovery.draft.generation.max(floor);
            advance_save_generation_floor(restored_generation);
            self.web_edit.owner_account = Some(viewer.clone());
            self.web_edit.debounce = None;
            self.web_edit.save_generation = restored_generation;
            self.web_edit.base_revision = recovery.remote.content_revision;
            self.web_edit.attachment_ids = recovery.draft.attachment_ids.clone();
            self.web_edit.save_state = DraftSaveState::Conflict {
                generation: restored_generation,
                remote: recovery.remote,
            };
            self.set_title_input_silently(recovery.draft.title, cx);
            self.apply_recovered_body(recovery.draft.body, true, cx);
            return;
        }
        if let Some((message, draft)) = snapshot.error {
            let restored_generation = draft.generation.max(floor);
            advance_save_generation_floor(restored_generation);
            self.web_edit.owner_account = Some(viewer.clone());
            self.web_edit.save_generation = restored_generation;
            if let Some(rev) = snapshot.latest_revision {
                self.web_edit.base_revision = self.web_edit.base_revision.max(rev);
            }
            self.web_edit.attachment_ids = draft.attachment_ids.clone();
            self.web_edit.save_state = DraftSaveState::Failed {
                generation: restored_generation,
                message: message.into(),
                close_save: None,
            };
            self.set_title_input_silently(draft.title, cx);
            self.apply_recovered_body(draft.body, !self.is_controls_editable(), cx);
            return;
        }
        if let Some(draft) = snapshot.pending_draft {
            let restored_generation = draft.generation.max(floor);
            advance_save_generation_floor(restored_generation);
            self.web_edit.owner_account = Some(viewer.clone());
            self.web_edit.save_generation = draft.generation;
            if let Some(rev) = snapshot.latest_revision {
                self.web_edit.base_revision = self.web_edit.base_revision.max(rev);
            }
            self.web_edit.attachment_ids = draft.attachment_ids.clone();
            self.web_edit.save_state = if snapshot.saving {
                DraftSaveState::Saving {
                    submitted_generation: draft.generation,
                    unsubmitted: None,
                }
            } else {
                DraftSaveState::Dirty {
                    generation: draft.generation,
                    close_save: None,
                }
            };
            self.set_title_input_silently(draft.title, cx);
            self.apply_recovered_body(draft.body, !self.is_controls_editable(), cx);
            return;
        }
        self.web_edit.save_generation = self.web_edit.save_generation.max(floor);
    }

    fn apply_recovered_body(&mut self, body: Value, read_only: bool, cx: &mut Context<Self>) {
        if let Some(editor) = &self.editor {
            if let Ok(doc) = parse_shared_document(&body) {
                editor.update(cx, |editor, cx| {
                    editor.replace_external_document(doc, read_only, cx);
                });
                self.editor_editable_loaded = Some(!read_only);
            }
            self.web_edit.recovered_body = None;
        } else {
            self.web_edit.recovered_body = Some(body);
        }
    }

    fn record_acknowledged_body_revision(&mut self, revision: u64) {
        let Some(viewer) = self.viewer.as_deref() else {
            return;
        };
        let next_rev = match &self.acknowledged_body_revision {
            Some((account, share, prev)) if account == viewer && share == &self.id => {
                (*prev).max(revision)
            }
            _ => revision,
        };
        self.acknowledged_body_revision = Some((viewer.to_owned(), self.id.clone(), next_rev));
    }

    fn handle_save_update(&mut self, update: SharedNoteSaveUpdate, cx: &mut Context<Self>) {
        match update {
            SharedNoteSaveUpdate::Saving { generation } => {
                let prev = std::mem::replace(&mut self.web_edit.save_state, DraftSaveState::Clean);
                self.web_edit.save_state = match prev {
                    DraftSaveState::Saving {
                        submitted_generation,
                        unsubmitted,
                    } => DraftSaveState::Saving {
                        submitted_generation: submitted_generation.max(generation),
                        unsubmitted,
                    },
                    DraftSaveState::Dirty {
                        generation: dirty_gen,
                        close_save,
                    } if dirty_gen > generation => DraftSaveState::Saving {
                        submitted_generation: generation,
                        unsubmitted: Some(UnsubmittedDraft {
                            generation: dirty_gen,
                            close_save,
                        }),
                    },
                    DraftSaveState::Failed {
                        generation: failed_gen,
                        close_save,
                        ..
                    } if failed_gen > generation => DraftSaveState::Saving {
                        submitted_generation: generation,
                        unsubmitted: Some(UnsubmittedDraft {
                            generation: failed_gen,
                            close_save,
                        }),
                    },
                    DraftSaveState::Conflict {
                        generation: conflict_gen,
                        remote,
                    } => DraftSaveState::Conflict {
                        generation: conflict_gen,
                        remote,
                    },
                    _ => DraftSaveState::Saving {
                        submitted_generation: generation,
                        unsubmitted: None,
                    },
                };
            }
            SharedNoteSaveUpdate::Saved {
                snapshot,
                editor_revision,
                generation,
                has_more_pending,
            } => {
                self.record_acknowledged_body_revision(snapshot.content_revision);
                self.web_edit.base_revision = snapshot.content_revision;
                self.web_edit.attachment_ids = snapshot
                    .attachments
                    .iter()
                    .filter_map(|item| item["id"].as_str().map(str::to_owned))
                    .collect();
                self.editor_revision_loaded = Some(snapshot.content_revision);
                let matches_current_draft =
                    !has_more_pending && self.web_edit.save_generation == generation;
                if let State::Ready(note) = &mut self.state {
                    note.content_revision = snapshot.content_revision;
                    note.web_editable = snapshot.web_editable;
                    note.attachment_ids = self.web_edit.attachment_ids.clone();
                    if matches_current_draft {
                        note.title = snapshot.title.clone();
                        note.body = snapshot.body.clone();
                    }
                }
                if matches_current_draft
                    && let (Some(editor), Some(editor_rev)) = (&self.editor, editor_revision)
                {
                    editor.update(cx, |editor, cx| {
                        editor.mark_external_clean(editor_rev, cx);
                    });
                }
                if let Some(controller) = &self.comments {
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
                let mut should_flush_remaining = false;
                if matches_current_draft {
                    self.web_edit.save_state = DraftSaveState::Clean;
                } else {
                    self.web_edit
                        .update_close_save_base_revision(snapshot.content_revision);
                    let prev =
                        std::mem::replace(&mut self.web_edit.save_state, DraftSaveState::Clean);
                    self.web_edit.save_state = match prev {
                        DraftSaveState::Saving {
                            submitted_generation,
                            unsubmitted,
                        } => {
                            if has_more_pending {
                                DraftSaveState::Saving {
                                    submitted_generation,
                                    unsubmitted,
                                }
                            } else if let Some(edit) = unsubmitted {
                                should_flush_remaining = self.web_edit.debounce.is_none();
                                DraftSaveState::Dirty {
                                    generation: edit.generation,
                                    close_save: edit.close_save,
                                }
                            } else if generation >= submitted_generation {
                                DraftSaveState::Clean
                            } else {
                                DraftSaveState::Saving {
                                    submitted_generation,
                                    unsubmitted: None,
                                }
                            }
                        }
                        DraftSaveState::Dirty {
                            generation: dirty_gen,
                            close_save,
                        } => {
                            should_flush_remaining =
                                !has_more_pending && self.web_edit.debounce.is_none();
                            DraftSaveState::Dirty {
                                generation: dirty_gen,
                                close_save,
                            }
                        }
                        DraftSaveState::Failed {
                            generation: failed_gen,
                            close_save,
                            ..
                        } => {
                            should_flush_remaining =
                                !has_more_pending && self.web_edit.debounce.is_none();
                            DraftSaveState::Dirty {
                                generation: failed_gen,
                                close_save,
                            }
                        }
                        DraftSaveState::Clean | DraftSaveState::Conflict { .. } => {
                            if has_more_pending {
                                DraftSaveState::Saving {
                                    submitted_generation: self.web_edit.save_generation,
                                    unsubmitted: None,
                                }
                            } else {
                                DraftSaveState::Clean
                            }
                        }
                    };
                }
                if should_flush_remaining {
                    self.flush_web_edit(cx);
                }
                self.sync_input_read_only(cx);
            }
            SharedNoteSaveUpdate::Conflict(recovery) => {
                self.web_edit.debounce = None;
                self.web_edit.save_state = DraftSaveState::Conflict {
                    generation: recovery.draft.generation.max(self.web_edit.save_generation),
                    remote: recovery.remote,
                };
                self.sync_input_read_only(cx);
            }
            SharedNoteSaveUpdate::Error { message, draft } => {
                let generation = draft.generation.max(self.web_edit.save_generation);
                self.web_edit.save_state = DraftSaveState::Failed {
                    generation,
                    message: message.into(),
                    close_save: None,
                };
                self.update_close_flush_snapshot(cx);
            }
        }
        cx.notify();
    }

    fn apply_loaded_note(&mut self, note: Note, cx: &mut Context<Self>) {
        // Never retain an unsaved draft that belonged to a different signed-in account.
        if !self.preview
            && self.web_edit.owner_account.is_some()
            && self.web_edit.owner_account != self.viewer
        {
            self.web_edit = WebEditState::default();
        }
        self.ensure_save_subscription(cx);

        let stale_body_cache = !self.preview
            && matches!(&self.state, State::Ready(_))
            && self.viewer.as_deref().is_some_and(|viewer| {
                self.acknowledged_body_revision.as_ref().is_some_and(
                    |(ack_account, ack_share, ack_rev)| {
                        ack_account == viewer
                            && ack_share == &self.id
                            && note.content_revision < *ack_rev
                    },
                )
            });

        let (editable, effective_rev) =
            if stale_body_cache && let State::Ready(current) = &self.state {
                (
                    !self.preview && note.capability == "editor" && current.web_editable,
                    current.content_revision,
                )
            } else {
                (note.is_editable(self.preview), note.content_revision)
            };
        let can_comment = note.can_comment(self.preview);
        let manage_access = !self.preview && note.manage_access;
        let rev = note.content_revision;
        let attachments = note.attachments.clone();

        self.audio_players.retain(|id, (path, _)| {
            attachments
                .iter()
                .any(|item| item.id == *id && item.local_path.as_ref() == Some(path))
        });

        let has_local_draft_or_conflict = self.web_edit.is_dirty();

        if !has_local_draft_or_conflict && !stale_body_cache {
            self.web_edit.owner_account = self.viewer.clone();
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
        } else if !editable {
            // Permission downgraded while a draft is dirty (or while preserving a newer
            // acknowledged body): stop queued saves without discarding the visible draft.
            self.web_edit.debounce = None;
            self.web_edit.clear_close_save();
        }

        if !self.preview {
            if let Some(controller) = &self.comments {
                controller.update(cx, |ctrl, cx| {
                    ctrl.update_access(can_comment, manage_access, Some(effective_rev), cx);
                });
            } else {
                let share_id = self.id.clone();
                let controller = cx.new(|cx| {
                    CommentsController::new(
                        share_id,
                        can_comment,
                        manage_access,
                        Some(effective_rev),
                        cx,
                    )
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

        if stale_body_cache {
            if let State::Ready(current) = &mut self.state {
                current.capability = note.capability;
                current.manage_access = note.manage_access;
                current.subtitle = note_subtitle(
                    current.manage_access,
                    &current.capability,
                    current.web_editable,
                );
                current.icon = note.icon;
                current.attachments = attachments.clone();
            }
        } else {
            self.state = State::Ready(Box::new(note));
        }
        // Always apply read-only and inline attachment previews independently of document
        // replacement so permission downgrades, conflicts, and cache downloads take effect even
        // while a local draft is open.
        self.sync_input_read_only(cx);
        self.sync_external_attachment_previews(&attachments, cx);
        // When edit access returns while an unsubmitted dirty draft is still retained (after a
        // prior viewer downgrade cancelled timers and close-save state), re-arm the close payload
        // even while an older save is still in flight (preserving the original CAS base so the
        // coordinator serializes it behind the in-flight request), and re-arm the debounce when idle.
        if self.is_controls_editable()
            && self.web_edit.has_unsubmitted_draft()
            && self.web_edit.owner_account == self.viewer
        {
            if self.web_edit.pending_close_save().is_none() {
                self.update_close_flush_snapshot(cx);
            }
            if matches!(self.web_edit.save_state, DraftSaveState::Dirty { .. })
                && self.web_edit.debounce.is_none()
            {
                self.schedule_web_edit_debounce(cx);
            }
        }
    }

    fn sync_input_read_only(&mut self, cx: &mut Context<Self>) {
        let controls_editable = self.is_controls_editable();
        self.title_input
            .update(cx, |input, cx| input.set_read_only(!controls_editable, cx));
        if let Some(editor) = &self.editor
            && self.editor_editable_loaded != Some(controls_editable)
        {
            editor.update(cx, |editor, cx| {
                editor.set_read_only_reason(
                    crate::editor::EditorReadOnlyReason::SharedReadOnly,
                    !controls_editable,
                    cx,
                );
            });
            self.editor_editable_loaded = Some(controls_editable);
        }
    }

    fn sync_external_attachment_previews(
        &self,
        attachments: &[SharedAttachmentItem],
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.editor else {
            return;
        };
        let previews = build_external_attachment_previews(attachments);
        editor.update(cx, |editor, cx| {
            editor.set_external_attachment_previews(previews, cx);
        });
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
        let controls_editable = note.is_editable(self.preview) && !self.web_edit.has_conflict();
        if self.editor.is_none() {
            let initial_body = self
                .web_edit
                .recovered_body
                .take()
                .unwrap_or_else(|| note.body.clone());
            let doc = parse_shared_document(&initial_body).unwrap_or_else(|_| {
                Document::parse(r#"{"type":"doc","content":[{"type":"paragraph"}]}"#.into())
                    .expect("empty doc")
            });
            let runtime = self.runtime.clone();
            let return_focus = self.title_input.focus_handle(cx);
            let previews = build_external_attachment_previews(&note.attachments);
            let editor = cx.new(|cx| {
                let mut pane = EditorPane::external(
                    LaneContext { runtime },
                    doc,
                    !controls_editable,
                    return_focus,
                    window,
                    cx,
                );
                pane.set_external_attachment_previews(previews, cx);
                pane
            });
            let sub = cx.subscribe(&editor, |this, _, event: &EditorExternalEvent, cx| {
                if matches!(event, EditorExternalEvent::Changed { .. }) {
                    this.mark_local_edit(cx);
                }
            });
            self.editor = Some(editor.clone());
            self.editor_sub = Some(sub);
            self.editor_revision_loaded = Some(note.content_revision);
            self.editor_editable_loaded = Some(controls_editable);
            if let Some(controller) = &self.comments {
                controller.update(cx, |ctrl, cx| ctrl.attach_editor(&editor, cx));
            }
            if self.is_controls_editable()
                && self.web_edit.has_unsubmitted_draft()
                && self.web_edit.pending_close_save().is_none()
                && self.web_edit.owner_account == self.viewer
            {
                self.update_close_flush_snapshot(cx);
            }
        } else {
            self.sync_input_read_only(cx);
            self.sync_external_attachment_previews(&note.attachments, cx);
            if let (Some(editor), Some(controller)) = (&self.editor, &self.comments) {
                let editor = editor.clone();
                controller.update(cx, |ctrl, cx| ctrl.attach_editor(&editor, cx));
            }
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

    fn is_controls_editable(&self) -> bool {
        self.is_currently_editable() && !self.web_edit.has_conflict()
    }

    fn schedule_web_edit_debounce(&mut self, cx: &mut Context<Self>) {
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
    }

    fn mark_local_edit(&mut self, cx: &mut Context<Self>) {
        if !self.is_controls_editable() {
            return;
        }
        let Some(viewer) = self.viewer.clone() else {
            return;
        };
        let generation = next_save_generation(self.web_edit.save_generation);
        self.web_edit.owner_account = Some(viewer);
        self.web_edit.save_generation = generation;
        let prev = std::mem::replace(&mut self.web_edit.save_state, DraftSaveState::Clean);
        self.web_edit.save_state = match prev {
            DraftSaveState::Saving {
                submitted_generation,
                ..
            } => DraftSaveState::Saving {
                submitted_generation,
                unsubmitted: Some(UnsubmittedDraft {
                    generation,
                    close_save: None,
                }),
            },
            _ => DraftSaveState::Dirty {
                generation,
                close_save: None,
            },
        };
        self.update_close_flush_snapshot(cx);
        self.schedule_web_edit_debounce(cx);
        cx.notify();
    }

    fn current_draft(&self, cx: &gpui::App) -> Option<SharedNoteDraft> {
        let editor = self.editor.as_ref()?;
        let raw_body = editor.read(cx).document_value()?;
        let body = canonicalize_shared_note_document(&raw_body, &self.web_edit.attachment_ids);
        let editor_revision = editor.read(cx).model_revision();
        let title = self.title_input.read(cx).buffer.text.trim().to_owned();
        Some(SharedNoteDraft {
            title,
            body,
            attachment_ids: self.web_edit.attachment_ids.clone(),
            editor_revision,
            generation: self.web_edit.save_generation,
        })
    }

    fn update_close_flush_snapshot(&mut self, cx: &gpui::App) {
        if !self.is_controls_editable() || !self.web_edit.has_unsubmitted_draft() {
            return;
        }
        let Some(viewer) = self.viewer.as_ref() else {
            return;
        };
        if self.web_edit.owner_account.as_deref() != Some(viewer.as_ref()) {
            return;
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        let Some(draft) = self.current_draft(cx) else {
            return;
        };
        self.web_edit.set_close_save(PendingCloseSave {
            cloud,
            account_id: viewer.to_string(),
            share_id: self.id.clone(),
            base_revision: self.web_edit.base_revision,
            draft,
        });
    }

    fn flush_web_edit(&mut self, cx: &mut Context<Self>) {
        if !self.is_controls_editable() || !self.web_edit.has_unsubmitted_draft() {
            return;
        }
        let Some(viewer) = self.viewer.clone() else {
            return;
        };
        if self.web_edit.owner_account.as_deref() != Some(viewer.as_ref()) {
            return;
        }
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            return;
        };
        let Some(draft) = self.current_draft(cx) else {
            return;
        };
        self.ensure_save_subscription(cx);
        self.web_edit.debounce = None;
        // Ownership of this draft generation transfers to `ShareEditSlot`; clear any close-time
        // payload for it so `Drop` never re-enqueues an already-submitted or already-saved draft.
        self.web_edit.save_state = DraftSaveState::Saving {
            submitted_generation: draft.generation,
            unsubmitted: None,
        };
        cloud.enqueue_shared_note_save(
            viewer.to_string(),
            self.id.clone(),
            self.web_edit.base_revision,
            draft,
        );
        cx.notify();
    }

    fn reload_from_conflict(&mut self, cx: &mut Context<Self>) {
        if let (Some(cloud), Some(viewer)) = (
            cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()),
            self.viewer.as_deref(),
        ) {
            cloud.clear_shared_note_conflict(viewer, &self.id);
        }
        if let Some(snapshot) = self.web_edit.take_conflict() {
            self.record_acknowledged_body_revision(snapshot.content_revision);
            self.web_edit.debounce = None;
            self.web_edit.recovered_body = None;
            self.web_edit.base_revision = snapshot.content_revision;
            self.web_edit.attachment_ids = snapshot
                .attachments
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect();
            let hydrated_body = match parse_attachments(&Value::Array(snapshot.attachments.clone()))
            {
                Ok(manifest) if !manifest.is_empty() => {
                    SharedAttachmentResolver::hydrate_document_attrs(&snapshot.body, &manifest)
                }
                _ => snapshot.body.clone(),
            };
            if let State::Ready(note) = &mut self.state {
                note.title = snapshot.title.clone();
                note.body = hydrated_body.clone();
                note.content_revision = snapshot.content_revision;
                note.web_editable = snapshot.web_editable;
                note.subtitle =
                    note_subtitle(note.manage_access, &note.capability, note.web_editable);
                note.attachment_ids = self.web_edit.attachment_ids.clone();
            }
            let controls_editable = self.is_controls_editable();
            self.set_title_input_silently(snapshot.title, cx);
            self.title_input
                .update(cx, |input, cx| input.set_read_only(!controls_editable, cx));
            if let Some(editor) = &self.editor
                && let Ok(doc) = parse_shared_document(&hydrated_body)
            {
                editor.update(cx, |editor, cx| {
                    editor.replace_external_document(doc, !controls_editable, cx);
                });
                self.editor_revision_loaded = Some(snapshot.content_revision);
                self.editor_editable_loaded = Some(controls_editable);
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
                        this.web_edit.save_state = DraftSaveState::Clean;
                        this.web_edit.recovered_body = None;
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

    fn open_shared_attachment(
        &mut self,
        attachment_id: String,
        fallback_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.attachment_error = None;
        let resolver = Self::attachment_resolver(cx);
        let preview = self.preview;
        let viewer = self.viewer.clone();
        let share_id = self.id.clone();
        let preview_snapshot = self.preview_snapshot.clone();
        let cancel = self.cancel.clone();
        #[cfg(test)]
        let open_handler = self.open_handler.clone();

        cx.spawn(async move |this, cx| {
            let resolved_path: Result<PathBuf, Option<String>> = if !preview
                && let (Some(resolver), Some(viewer)) = (resolver.clone(), viewer)
            {
                match resolver
                    .resolve_durable(viewer.as_ref(), &share_id, &attachment_id)
                    .await
                {
                    Ok(Some(resolved)) => {
                        let path = resolved.path.clone();
                        let _ = this.update(cx, |this, cx| {
                            this.update_attachment_item(
                                &attachment_id,
                                "present".into(),
                                Some(path.clone()),
                                cx,
                            );
                        });
                        Ok(path)
                    }
                    Ok(None) => {
                        let _ = this.update(cx, |this, cx| {
                            this.update_attachment_item(&attachment_id, "pending".into(), None, cx);
                        });
                        Err(Some("Attachment is downloading again.".into()))
                    }
                    Err(error) => Err(Some(error.to_string())),
                }
            } else if preview && let (Some(resolver), Some(snapshot)) = (resolver, preview_snapshot)
            {
                let lease_id = snapshot.lease_id.clone();
                match resolver
                    .resolve_preview(&snapshot, &attachment_id, &cancel)
                    .await
                {
                    Ok(resolved) => {
                        let path = resolved.path.clone();
                        let _ = this.update(cx, |this, cx| {
                            if this
                                .preview_snapshot
                                .as_ref()
                                .is_some_and(|cur| cur.lease_id == lease_id)
                            {
                                this.update_attachment_item(
                                    &attachment_id,
                                    "present".into(),
                                    Some(path.clone()),
                                    cx,
                                );
                            }
                        });
                        Ok(path)
                    }
                    Err(ServiceError::Cancelled) => Err(None),
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| {
                            if this
                                .preview_snapshot
                                .as_ref()
                                .is_some_and(|cur| cur.lease_id == lease_id)
                            {
                                this.update_attachment_item(
                                    &attachment_id,
                                    "unavailable".into(),
                                    None,
                                    cx,
                                );
                            }
                        });
                        Err(Some(error.to_string()))
                    }
                }
            } else {
                fallback_path.ok_or_else(|| Some("Attachment is not available locally.".into()))
            };

            let path = match resolved_path {
                Ok(path) => path,
                Err(Some(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.attachment_error = Some(error.into());
                        cx.notify();
                    });
                    return;
                }
                Err(None) => return,
            };

            let job = cx.background_executor().spawn(async move {
                #[cfg(test)]
                if let Some(handler) = open_handler {
                    return handler(&path);
                }
                crate::platform::os::open(&path).map_err(|error| error.to_string())
            });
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
        if let Some((loaded_path, existing)) = self.audio_players.get(attachment_id)
            && *loaded_path == path
        {
            return Some(existing.clone());
        }
        // Each downloaded audio attachment owns its own Playback worker so multiple clips in one
        // shared note decode and play independently without overwriting a shared playback slot.
        let playback = Playback::spawn().ok()?;
        let open_path = path.clone();
        let player = cx.new(|cx| {
            let mut view = PlayerView::new(playback, cx);
            view.open(open_path, cx);
            view
        });
        self.audio_players
            .insert(attachment_id.to_owned(), (path, player.clone()));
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
        let error = self.attachment_error.clone();
        let preview = self.preview;
        let mut rows = Vec::with_capacity(attachments.len());
        for item in attachments {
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
            let can_open_non_audio = !is_audio
                && (local_path.is_some() || (preview && item.availability == "unavailable"));
            let open_label = if local_path.is_some() {
                "Open"
            } else {
                "Retry"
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
                    .rounded(radius::LG)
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
                                can_open_non_audio,
                                |row| {
                                    let att_id = id.clone();
                                    let open_path = local_path.clone();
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
                                            this.open_shared_attachment(
                                                att_id.clone(),
                                                open_path.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(open_label),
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
            .flex()
            .flex_col()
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
            .child(
                div()
                    .id("shared-note-attachments-list")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(rows),
            )
    }
}

impl Drop for SharedNoteView {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let (Some(snapshot), Some(resolver)) =
            (self.preview_snapshot.take(), self.preview_resolver.take())
        {
            resolver.clear_preview_detached(snapshot.lease_id);
        }
        if !self.preview
            && let Some(pending) = self.web_edit.take_pending_close_save()
            && self.viewer.as_deref() == Some(pending.account_id.as_str())
        {
            pending.cloud.enqueue_shared_note_save(
                pending.account_id,
                pending.share_id,
                pending.base_revision,
                pending.draft,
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

fn resolve_shared_attachment_local_path(
    viewer: &str,
    cache_id: &str,
    vault: &Path,
) -> Option<PathBuf> {
    if cache_id.is_empty() {
        return None;
    }
    let direct = Path::new(cache_id);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let paths = default_transfer_paths(vault);
    if let Ok(scope_dir) = paths.shared_scope_path(viewer) {
        let candidate =
            anlg_attachment_sync_core::cached_shared_attachment_path(&scope_dir, cache_id);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn parse_attachment_cache_rows(
    rows: &[Value],
    viewer: &str,
    vault: &Path,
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
            resolve_shared_attachment_local_path(viewer, cache_id, vault)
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

fn note_subtitle(manage_access: bool, capability: &str, web_editable: bool) -> &'static str {
    match (manage_access, capability, web_editable) {
        (true, _, _) => "Shared note · Owner",
        (false, "editor", true) => "Shared with me · Can edit",
        (false, "editor", false) => "Shared with me · View only",
        (false, "commenter", _) => "Shared with me · Can comment",
        _ => "Shared with me · View only",
    }
}

fn build_external_attachment_previews(
    attachments: &[SharedAttachmentItem],
) -> HashMap<String, AttachmentPreview> {
    let mut map = HashMap::new();
    for item in attachments {
        let Some(path) = &item.local_path else {
            continue;
        };
        let mime =
            if !item.content_type.is_empty() && item.content_type != "application/octet-stream" {
                item.content_type.clone()
            } else {
                mime_guess::from_path(item.filename.as_ref())
                    .first_or_octet_stream()
                    .to_string()
            };
        map.insert(
            item.id.clone(),
            AttachmentPreview {
                id: item.id.clone(),
                name: item.filename.to_string(),
                mime,
                size: item.size_bytes,
                path: Arc::new(path.clone()),
                backup: None,
            },
        );
    }
    map
}

/// Canonicalizes a shared-note TipTap document to match `crates/api-sync/src/snapshot.rs`
/// (`sanitize_document_with_attachments`): omits empty `"content": []` arrays, strips unsupported
/// marks (including `underline`), enforces `code` mark exclusivity, normalizes safe links, and
/// restricts attachment nodes to `sharedAttachmentId`.
pub(crate) fn canonicalize_shared_note_document(
    body: &Value,
    allowed_attachments: &[String],
) -> Value {
    let allowed: HashSet<&str> = allowed_attachments.iter().map(String::as_str).collect();
    let Some(root) = body.as_object() else {
        return json!({ "type": "doc", "content": [{ "type": "paragraph" }] });
    };
    let mut content = sanitize_blocks(node_content(root), &allowed);
    if content.is_empty() {
        content.push(json!({ "type": "paragraph" }));
    }
    json!({
        "type": "doc",
        "content": content,
    })
}

fn node_content(node: &Map<String, Value>) -> &[Value] {
    node.get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn content_node(node_type: &str, attrs: Option<Value>, content: Vec<Value>) -> Value {
    let mut node = Map::new();
    node.insert("type".to_string(), Value::String(node_type.to_string()));
    if let Some(attrs) = attrs {
        node.insert("attrs".to_string(), attrs);
    }
    if !content.is_empty() {
        node.insert("content".to_string(), Value::Array(content));
    }
    Value::Object(node)
}

fn text_node(text: &str) -> Value {
    json!({
        "type": "text",
        "text": text,
    })
}

fn ensure_block_content(content: &mut Vec<Value>) {
    if content.is_empty() {
        content.push(json!({ "type": "paragraph" }));
    }
}

fn ensure_paragraph_first(content: &mut Vec<Value>) {
    if content
        .first()
        .and_then(|node| node.get("type"))
        .and_then(Value::as_str)
        != Some("paragraph")
    {
        content.insert(0, json!({ "type": "paragraph" }));
    }
}

fn positive_integer_attr(node: &Map<String, Value>, name: &str, max: u64) -> Option<u64> {
    node.get("attrs")
        .and_then(Value::as_object)
        .and_then(|attrs| attrs.get(name))
        .and_then(Value::as_u64)
        .filter(|value| (1..=max).contains(value))
}

fn string_attr<'a>(node: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    node.get(name)
        .or_else(|| node.get("attrs").and_then(Value::as_object)?.get(name))
        .and_then(Value::as_str)
}

fn bool_attr(node: &Map<String, Value>, name: &str) -> Option<bool> {
    node.get(name)
        .or_else(|| node.get("attrs").and_then(Value::as_object)?.get(name))
        .and_then(Value::as_bool)
}

fn safe_link(href: &str) -> Option<String> {
    let url = reqwest::Url::parse(href.trim()).ok()?;
    match url.scheme() {
        "http" | "https"
            if url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none() => {}
        "mailto" if !url.path().is_empty() => {}
        _ => return None,
    }
    Some(url.to_string())
}

fn sanitize_blocks(content: &[Value], allowed: &HashSet<&str>) -> Vec<Value> {
    content
        .iter()
        .filter_map(|node| sanitize_block(node, allowed))
        .collect()
}

fn sanitize_block(node: &Value, allowed: &HashSet<&str>) -> Option<Value> {
    let node = node.as_object()?;
    let node_type = node.get("type").and_then(Value::as_str)?;
    match node_type {
        "paragraph" => Some(content_node(
            "paragraph",
            None,
            sanitize_inlines(node_content(node)),
        )),
        "heading" => {
            let level = positive_integer_attr(node, "level", 6).unwrap_or(1);
            Some(content_node(
                "heading",
                Some(json!({ "level": level })),
                sanitize_inlines(node_content(node)),
            ))
        }
        "blockquote" | "session" => {
            let mut content = sanitize_blocks(node_content(node), allowed);
            ensure_block_content(&mut content);
            Some(content_node("blockquote", None, content))
        }
        "codeBlock" => Some(content_node(
            "codeBlock",
            None,
            sanitize_code(node_content(node)),
        )),
        "horizontalRule" => Some(json!({ "type": "horizontalRule" })),
        "bulletList" => sanitize_list(node, "bulletList", None, allowed),
        "orderedList" => {
            let start = positive_integer_attr(node, "start", 1_000_000).unwrap_or(1);
            sanitize_list(
                node,
                "orderedList",
                Some(json!({ "start": start })),
                allowed,
            )
        }
        "taskList" => sanitize_task_list(node, allowed),
        "table" => sanitize_table(node, allowed),
        "image" | "fileAttachment" | "clip" => {
            let attachment_id = node
                .get("attrs")
                .and_then(Value::as_object)
                .and_then(|attrs| string_attr(attrs, "sharedAttachmentId"))
                .filter(|id| allowed.contains(*id));
            match attachment_id {
                Some(id) => Some(json!({
                    "type": node_type,
                    "attrs": { "sharedAttachmentId": id },
                })),
                None => Some(content_node(
                    "paragraph",
                    None,
                    vec![text_node("Attachment omitted")],
                )),
            }
        }
        _ => None,
    }
}

fn sanitize_inlines(content: &[Value]) -> Vec<Value> {
    content.iter().filter_map(sanitize_inline).collect()
}

fn sanitize_inline(node: &Value) -> Option<Value> {
    let node = node.as_object()?;
    let node_type = node.get("type").and_then(Value::as_str)?;
    match node_type {
        "text" => sanitize_text_node(node),
        "hardBreak" => Some(json!({ "type": "hardBreak" })),
        "mention-@" => string_attr(node, "label")
            .filter(|label| !label.is_empty())
            .map(text_node),
        "appLink" => {
            let href = string_attr(node, "url").and_then(safe_link);
            let label = string_attr(node, "resourceTitle")
                .filter(|label| !label.is_empty())
                .map(ToString::to_string)
                .or_else(|| href.clone())
                .unwrap_or_else(|| "Link omitted".to_string());
            let mut out = text_node(&label);
            if let (Some(href), Some(map)) = (href, out.as_object_mut()) {
                map.insert(
                    "marks".to_string(),
                    json!([{ "type": "link", "attrs": { "href": href } }]),
                );
            }
            Some(out)
        }
        _ => None,
    }
}

fn sanitize_code(content: &[Value]) -> Vec<Value> {
    let mut sanitized = Vec::new();
    for node in content {
        let Some(node) = node.as_object() else {
            continue;
        };
        if node.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(text) = string_attr(node, "text").filter(|text| !text.is_empty()) {
            sanitized.push(text_node(text));
        }
    }
    sanitized
}

fn sanitize_text_node(node: &Map<String, Value>) -> Option<Value> {
    let text = string_attr(node, "text").filter(|text| !text.is_empty())?;
    let marks = sanitize_marks(node.get("marks"));
    let mut sanitized = Map::from_iter([
        ("type".to_string(), Value::String("text".to_string())),
        ("text".to_string(), Value::String(text.to_string())),
    ]);
    if !marks.is_empty() {
        sanitized.insert("marks".to_string(), Value::Array(marks));
    }
    Some(Value::Object(sanitized))
}

fn sanitize_marks(marks: Option<&Value>) -> Vec<Value> {
    let Some(marks) = marks.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut sanitized = Vec::new();
    let mut seen = HashSet::new();
    for mark in marks {
        let Some(mark) = mark.as_object() else {
            continue;
        };
        let Some(mark_type) = mark.get("type").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(mark_type) {
            continue;
        }
        match mark_type {
            "bold" | "italic" | "strike" | "highlight" => {
                sanitized.push(json!({ "type": mark_type }));
            }
            "code" => return vec![json!({ "type": "code" })],
            "link" => {
                if let Some(href) = mark
                    .get("attrs")
                    .and_then(Value::as_object)
                    .and_then(|attrs| string_attr(attrs, "href"))
                    .and_then(safe_link)
                {
                    sanitized.push(json!({
                        "type": "link",
                        "attrs": { "href": href },
                    }));
                }
            }
            _ => {}
        }
    }
    sanitized
}

fn sanitize_list(
    node: &Map<String, Value>,
    node_type: &str,
    attrs: Option<Value>,
    allowed: &HashSet<&str>,
) -> Option<Value> {
    let mut content = Vec::new();
    for child in node_content(node) {
        let Some(child) = child.as_object() else {
            continue;
        };
        if child.get("type").and_then(Value::as_str) != Some("listItem") {
            continue;
        }
        let mut item_content = sanitize_blocks(node_content(child), allowed);
        ensure_paragraph_first(&mut item_content);
        content.push(content_node("listItem", None, item_content));
    }
    (!content.is_empty()).then(|| content_node(node_type, attrs, content))
}

fn sanitize_task_list(node: &Map<String, Value>, allowed: &HashSet<&str>) -> Option<Value> {
    let mut content = Vec::new();
    for child in node_content(node) {
        let Some(child) = child.as_object() else {
            continue;
        };
        if child.get("type").and_then(Value::as_str) != Some("taskItem") {
            continue;
        }
        let status = match string_attr(child, "status") {
            Some("todo") => "todo",
            Some("in_progress") => "in_progress",
            Some("done") => "done",
            _ if bool_attr(child, "checked") == Some(true) => "done",
            _ => "todo",
        };
        let mut item_content = sanitize_blocks(node_content(child), allowed);
        ensure_paragraph_first(&mut item_content);
        content.push(content_node(
            "taskItem",
            Some(json!({
                "status": status,
                "checked": status == "done",
            })),
            item_content,
        ));
    }
    (!content.is_empty()).then(|| content_node("taskList", None, content))
}

fn sanitize_table(node: &Map<String, Value>, allowed: &HashSet<&str>) -> Option<Value> {
    let mut rows = Vec::new();
    for child in node_content(node) {
        let Some(row) = child.as_object() else {
            continue;
        };
        if row.get("type").and_then(Value::as_str) != Some("tableRow") {
            continue;
        }
        let mut cells = Vec::new();
        for cell_val in node_content(row) {
            let Some(cell) = cell_val.as_object() else {
                continue;
            };
            let Some(cell_type @ ("tableCell" | "tableHeader")) =
                cell.get("type").and_then(Value::as_str)
            else {
                continue;
            };
            let colspan = positive_integer_attr(cell, "colspan", 1000).unwrap_or(1);
            let rowspan = positive_integer_attr(cell, "rowspan", 1000).unwrap_or(1);
            let mut cell_content = sanitize_blocks(node_content(cell), allowed);
            ensure_block_content(&mut cell_content);
            cells.push(content_node(
                cell_type,
                Some(json!({
                    "colspan": colspan,
                    "rowspan": rowspan,
                })),
                cell_content,
            ));
        }
        if !cells.is_empty() {
            rows.push(content_node("tableRow", None, cells));
        }
    }
    (!rows.is_empty()).then(|| content_node("table", None, rows))
}

fn cached_note(row: &Value, cache_rows: &HashMap<String, CachedAttachmentMeta>) -> Option<Note> {
    let title = row["title"].as_str()?.to_owned();
    let raw_body: Value = serde_json::from_str(row["body_json"].as_str()?).ok()?;
    let capability = row["capability"].as_str()?.to_owned();
    let manage_access = row["manage_access"].as_i64() == Some(1);
    let web_editable =
        row["web_editable"].as_i64() == Some(1) || row["web_editable"].as_bool() == Some(true);
    let content_revision = row["content_revision"].as_u64().unwrap_or(1).max(1);
    let subtitle = note_subtitle(manage_access, &capability, web_editable);
    let raw_attachments: Vec<Value> =
        serde_json::from_str(row["attachments_json"].as_str().unwrap_or("[]")).ok()?;
    let body = match parse_attachments(&Value::Array(raw_attachments.clone())) {
        Ok(manifest) if !manifest.is_empty() => {
            SharedAttachmentResolver::hydrate_document_attrs(&raw_body, &manifest)
        }
        _ => raw_body,
    };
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
            .text_color(colors.foreground)
            .when_some(
                self.title_bar
                    .as_ref()
                    .filter(|_| !matches!(self.state, State::Ready(_))),
                |surface, leading| {
                    surface.child(crate::workspace::title_bar(
                        leading,
                        crate::platform::windows::title_area(),
                        cx,
                    ))
                },
            );
        match self.state.clone() {
            State::Loading => surface.child(skeleton(colors)),
            State::SignedOut => {
                let sign_in_label = i18n::t_resolved(
                    if self.signing_in {
                        "Opening…"
                    } else {
                        "Sign in"
                    },
                    cx,
                );
                surface.child(unavailable(
                    "sharing/Login03Icon.svg",
                    "Sign in to view this shared note",
                    "Shared notes are tied to the account they were shared with.",
                    Some(
                        button("shared-note-sign-in", true, !self.signing_in, colors)
                            .a11y_button(sign_in_label.text)
                            .a11y_language(sign_in_label.locale)
                            .mt_4()
                            .h(px(36.))
                            .px_4()
                            .text_sm()
                            .line_height(px(20.))
                            .when(!self.signing_in, |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.sign_in(cx)))
                            })
                            .child(sign_in_label.text)
                            .into_any_element(),
                    ),
                    colors,
                ))
            }
            State::Unavailable {
                icon,
                title,
                description,
            } => surface.child(unavailable(icon, title, description, None, colors)),
            State::Ready(note) => {
                self.ensure_editor(&note, window, cx);
                self.ensure_comments_popover(window, cx);
                let editable = note.is_editable(self.preview);
                let has_conflict = self.web_edit.has_conflict();
                let show_title_input = editable || has_conflict || self.web_edit.is_dirty();
                let comment_count = self
                    .comments
                    .as_ref()
                    .map_or(0, |ctrl| ctrl.read(cx).count());
                let comments_popover = self
                    .comments_popover
                    .as_ref()
                    .map(|(popover, _)| popover.clone());
                let comments_open = self.comments_open;
                let save_error = self.web_edit.save_error();
                let save_status = if !editable && !has_conflict {
                    None
                } else {
                    match &self.web_edit.save_state {
                        DraftSaveState::Conflict { .. } => Some("Conflict"),
                        DraftSaveState::Saving { .. } => Some("Saving…"),
                        DraftSaveState::Dirty { .. } | DraftSaveState::Failed { .. } => {
                            Some("Unsaved")
                        }
                        DraftSaveState::Clean => Some(i18n::t("Saved", cx)),
                    }
                };
                let editor = self.editor.clone();
                let show_attachments = !note.attachments.is_empty();
                let attachments_section = show_attachments
                    .then(|| self.render_attachments_section(&note.attachments, colors, cx));

                let in_title_bar = self.title_bar.is_some();
                // Its text zooms on double-click like empty title bar; the title input keeps its
                // own clicks.
                let title_column = if in_title_bar {
                    crate::platform::windows::title_area().justify_center()
                } else {
                    div().flex_1().min_w_0()
                };
                surface
                    .child({
                        let header = div().px_1().child(
                            div()
                                .when_else(in_title_bar, |row| row.h_full(), |row| row.h(px(48.)))
                                .min_w_0()
                                .px_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(icon(note.icon, 16., colors.muted_foreground))
                                .child(
                                    title_column
                                        .flex()
                                        .flex_col()
                                        .when_else(
                                            show_title_input,
                                            |col| col.child(self.title_input.clone()),
                                            |col| {
                                                col.child(
                                                    div()
                                                        .truncate()
                                                        .text_sm()
                                                        .line_height(px(20.))
                                                        .font_weight(crate::ui::theme::MEDIUM)
                                                        .child(if note.title.is_empty() {
                                                            i18n::t_shared("Untitled", cx)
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
                                                    .px(px(10.))
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .rounded(radius::FULL)
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .text_color(if comments_open {
                                                        colors.foreground
                                                    } else {
                                                        colors.muted_foreground
                                                    })
                                                    .when(comments_open, |btn| btn.bg(colors.accent))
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
                        );
                        match &self.title_bar {
                            Some(leading) => crate::workspace::title_bar(
                                leading,
                                header.flex_1().min_w_0().h_full(),
                                cx,
                            )
                            .into_any_element(),
                            None => header.into_any_element(),
                        }
                    })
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
                                .child({
                                    let retry = i18n::t_resolved("Retry", cx);
                                    button("shared-note-retry-save", false, true, colors)
                                        .a11y_button(retry.text)
                                        .a11y_language(retry.locale)
                                        .h(px(24.))
                                        .px_2()
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.flush_web_edit(cx)
                                        }))
                                        .child(retry.text)
                                }),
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
            .rounded(radius::SM)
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
        assert!(!viewer.is_editable(false));
        assert!(!viewer.can_comment(false));
        assert_eq!(viewer.attachment_ids, vec!["a1"]);

        let commenter = cached_note(&row("commenter", 0, 1), &empty_cache).unwrap();
        assert!(!commenter.is_editable(false));
        assert!(commenter.can_comment(false));

        let editor_ro = cached_note(&row("editor", 0, 0), &empty_cache).unwrap();
        assert!(!editor_ro.is_editable(false));
        assert!(editor_ro.can_comment(false));

        let editor_rw = cached_note(&row("editor", 0, 1), &empty_cache).unwrap();
        assert!(editor_rw.is_editable(false));
        assert!(!editor_rw.is_editable(true));
        assert!(editor_rw.can_comment(false));
        assert!(!editor_rw.can_comment(true));

        let owner = cached_note(&row("viewer", 1, 0), &empty_cache).unwrap();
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

    #[test]
    fn canonicalize_shared_note_document_matches_api_sync_contract() {
        let att_id = "55555555-5555-4555-8555-555555555555";
        let disallowed_att = "66666666-6666-4666-8666-666666666666";
        let input = json!({
            "type": "doc",
            "attrs": {"workspaceId": "private-ws"},
            "content": [
                {
                    "type": "paragraph",
                    "content": [
                        {
                            "type": "text",
                            "text": "Underlined bold",
                            "marks": [
                                {"type": "bold", "attrs": {"extra": true}},
                                {"type": "bold"},
                                {"type": "underline"},
                                {"type": "italic"},
                                {"type": "strike"},
                                {"type": "highlight"},
                                {"type": "unknownMark"}
                            ]
                        },
                        {
                            "type": "text",
                            "text": "inline code",
                            "marks": [{"type": "bold"}, {"type": "code"}, {"type": "italic"}]
                        },
                        {
                            "type": "text",
                            "text": "bad link",
                            "marks": [
                                {"type": "link", "attrs": {"href": "javascript:alert(1)"}},
                                {"type": "link", "attrs": {"href": "https://ignored-second.example"}}
                            ]
                        },
                        {
                            "type": "text",
                            "text": "cred link",
                            "marks": [{"type": "link", "attrs": {"href": "https://user:pass@example.com"}}]
                        },
                        {
                            "type": "text",
                            "text": "good link",
                            "marks": [{"type": "link", "attrs": {"href": "  https://anarlog.so/docs  ", "target": "_blank"}}]
                        },
                        {
                            "type": "text",
                            "text": "mail link",
                            "marks": [{"type": "link", "attrs": {"href": "mailto:team@anarlog.so"}}]
                        },
                        {"type": "text", "text": ""},
                        {"type": "hardBreak", "attrs": {"extra": 1}},
                        {"type": "mention-@", "attrs": {"id": "priv", "label": "Alice"}},
                        {"type": "appLink", "attrs": {"url": "https://anarlog.so/note", "resourceTitle": "Spec"}},
                        {"type": "appLink", "attrs": {"url": "file:///etc/passwd", "resourceTitle": "Secret"}},
                        {"type": "appLink", "attrs": {"url": "file:///etc/passwd"}},
                        {"type": "unknownInline", "text": "drop me"}
                    ]
                },
                {"type": "paragraph", "content": []},
                {"type": "heading", "attrs": {"level": 2, "extra": 1}, "content": []},
                {"type": "heading", "attrs": {"level": 99}, "content": [{"type": "text", "text": "Clamped"}]},
                {"type": "blockquote", "content": []},
                {
                    "type": "session",
                    "attrs": {"sessionId": "private-sid"},
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Quoted"}]}]
                },
                {
                    "type": "codeBlock",
                    "attrs": {"language": "rust"},
                    "content": [
                        {"type": "text", "text": "let x = 1;", "marks": [{"type": "bold"}]},
                        {"type": "hardBreak"}
                    ]
                },
                {"type": "horizontalRule", "attrs": {"extra": true}},
                {
                    "type": "bulletList",
                    "content": [
                        {"type": "listItem", "content": [{"type": "blockquote", "content": []}]}
                    ]
                },
                {
                    "type": "orderedList",
                    "attrs": {"start": 3, "extra": true},
                    "content": [
                        {"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Third"}]}]}
                    ]
                },
                {
                    "type": "orderedList",
                    "attrs": {"start": 0},
                    "content": [
                        {"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Default start"}]}]}
                    ]
                },
                {
                    "type": "taskList",
                    "content": [
                        {"type": "taskItem", "attrs": {"status": "in_progress", "checked": true, "taskId": "priv"}, "content": [{"type": "paragraph"}]},
                        {"type": "taskItem", "attrs": {"checked": true}, "content": [{"type": "paragraph"}]},
                        {"type": "taskItem", "attrs": {}, "content": [{"type": "paragraph"}]}
                    ]
                },
                {
                    "type": "table",
                    "content": [
                        {
                            "type": "tableRow",
                            "content": [
                                {"type": "tableHeader", "attrs": {"colspan": 2, "rowspan": 0, "colwidth": [100]}, "content": []},
                                {"type": "tableCell", "attrs": {"colspan": 1, "rowspan": 2}, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Cell"}]}]}
                            ]
                        },
                        {"type": "tableRow", "content": []}
                    ]
                },
                {"type": "image", "attrs": {"sharedAttachmentId": att_id, "editorWidth": 50, "src": "file:///tmp/x.png"}},
                {"type": "fileAttachment", "attrs": {"sharedAttachmentId": disallowed_att}},
                {"type": "clip", "attrs": {"attachmentId": "local-only"}},
                {"type": "unknownBlock"}
            ]
        });

        let canonical = canonicalize_shared_note_document(&input, &[att_id.into()]);
        assert_eq!(
            canonical,
            json!({
                "type": "doc",
                "content": [
                    {
                        "type": "paragraph",
                        "content": [
                            {
                                "type": "text",
                                "text": "Underlined bold",
                                "marks": [
                                    {"type": "bold"},
                                    {"type": "italic"},
                                    {"type": "strike"},
                                    {"type": "highlight"}
                                ]
                            },
                            {"type": "text", "text": "inline code", "marks": [{"type": "code"}]},
                            {"type": "text", "text": "bad link"},
                            {"type": "text", "text": "cred link"},
                            {"type": "text", "text": "good link", "marks": [{"type": "link", "attrs": {"href": "https://anarlog.so/docs"}}]},
                            {"type": "text", "text": "mail link", "marks": [{"type": "link", "attrs": {"href": "mailto:team@anarlog.so"}}]},
                            {"type": "hardBreak"},
                            {"type": "text", "text": "Alice"},
                            {"type": "text", "text": "Spec", "marks": [{"type": "link", "attrs": {"href": "https://anarlog.so/note"}}]},
                            {"type": "text", "text": "Secret"},
                            {"type": "text", "text": "Link omitted"}
                        ]
                    },
                    {"type": "paragraph"},
                    {"type": "heading", "attrs": {"level": 2}},
                    {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Clamped"}]},
                    {"type": "blockquote", "content": [{"type": "paragraph"}]},
                    {"type": "blockquote", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Quoted"}]}]},
                    {"type": "codeBlock", "content": [{"type": "text", "text": "let x = 1;"}]},
                    {"type": "horizontalRule"},
                    {
                        "type": "bulletList",
                        "content": [{
                            "type": "listItem",
                            "content": [
                                {"type": "paragraph"},
                                {"type": "blockquote", "content": [{"type": "paragraph"}]}
                            ]
                        }]
                    },
                    {
                        "type": "orderedList",
                        "attrs": {"start": 3},
                        "content": [{"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Third"}]}]}]
                    },
                    {
                        "type": "orderedList",
                        "attrs": {"start": 1},
                        "content": [{"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Default start"}]}]}]
                    },
                    {
                        "type": "taskList",
                        "content": [
                            {"type": "taskItem", "attrs": {"status": "in_progress", "checked": false}, "content": [{"type": "paragraph"}]},
                            {"type": "taskItem", "attrs": {"status": "done", "checked": true}, "content": [{"type": "paragraph"}]},
                            {"type": "taskItem", "attrs": {"status": "todo", "checked": false}, "content": [{"type": "paragraph"}]}
                        ]
                    },
                    {
                        "type": "table",
                        "content": [{
                            "type": "tableRow",
                            "content": [
                                {"type": "tableHeader", "attrs": {"colspan": 2, "rowspan": 1}, "content": [{"type": "paragraph"}]},
                                {"type": "tableCell", "attrs": {"colspan": 1, "rowspan": 2}, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Cell"}]}]}
                            ]
                        }]
                    },
                    {"type": "image", "attrs": {"sharedAttachmentId": att_id}},
                    {"type": "paragraph", "content": [{"type": "text", "text": "Attachment omitted"}]},
                    {"type": "paragraph", "content": [{"type": "text", "text": "Attachment omitted"}]}
                ]
            })
        );
        // Empty document normalizes to one empty paragraph, and canonicalization is idempotent.
        assert_eq!(
            canonicalize_shared_note_document(&json!({"type": "doc", "content": []}), &[]),
            json!({"type": "doc", "content": [{"type": "paragraph"}]})
        );
        assert_eq!(
            canonicalize_shared_note_document(&canonical, &[att_id.into()]),
            canonical
        );
    }

    #[gpui::test]
    fn native_external_editor_mutations_canonicalize_for_api_sync_web_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("native_canonical.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let account = "180dc97e-633a-4766-9184-799f89db530b";
        let share_id = "73d1e15a-9117-4260-8c78-5081a0c5012e";
        seed_cached_share(
            &runtime,
            account,
            share_id,
            1,
            "Shared",
            &test_doc("Alpha beta"),
            ("editor", true),
        );
        cx.update(|cx| set_account(cx, account));

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| SharedNoteView::new(rt, share_id.into(), false, cx));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(v.state, State::Ready(_)) && v.editor.is_some()
            })
        });

        // Drive real native editor mutations: typing, Bold (`secondary-b`), blocked Underline
        // (`secondary-u`), Link (`secondary-k` -> URL -> `enter`, which emits `"target": null` in
        // raw EditorModel JSON), and Enter (`right enter`, which emits `"content": []` in raw
        // EditorModel JSON).
        let editor = view.read_with(cx, |v, _| v.editor.clone().unwrap());
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.focus_handle(cx).focus(window, cx);
            });
        });
        cx.simulate_keystrokes("secondary-a right");
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.replace_text_in_range(None, " docs", window, cx);
            });
        });
        cx.simulate_keystrokes("secondary-a secondary-b secondary-u secondary-k");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("https://anarlog.so/docs enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("right enter");
        cx.run_until_parked();

        // Confirm raw editor JSON contains non-canonical artifacts (`target: null`, `"content": []`)
        // that `crates/api-sync/src/routes/session_shares.rs:429-434` would reject without
        // canonicalization, and zero `underline` marks.
        let raw = editor.read_with(cx, |e, _| e.document_value().unwrap());
        let raw_str = raw.to_string();
        assert!(
            !raw_str.contains("\"underline\""),
            "Secondary+U must be blocked in external shared-note editor"
        );
        assert!(
            raw_str.contains("\"target\":null"),
            "native EditorModel::set_link emits target:null before canonicalization: {raw_str}"
        );
        assert!(
            raw["content"][1].get("content").is_some(),
            "native Enter emits explicit empty content array before canonicalization: {raw_str}"
        );

        let draft = view.read_with(cx, |v, cx| v.current_draft(cx).unwrap());
        assert_eq!(
            draft.body,
            json!({
                "type": "doc",
                "content": [
                    {
                        "type": "paragraph",
                        "content": [{
                            "type": "text",
                            "text": "Alpha beta docs",
                            "marks": [
                                {"type": "bold"},
                                {"type": "link", "attrs": {"href": "https://anarlog.so/docs"}}
                            ]
                        }]
                    },
                    {"type": "paragraph"}
                ]
            })
        );
        assert_eq!(
            canonicalize_shared_note_document(&draft.body, &[]),
            draft.body,
            "draft body submitted to PUT /web-edit must already be fixed-point canonical"
        );

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn set_account(cx: &mut gpui::App, id: &str) {
        cx.set_global(account::Account {
            user: Some(account::User {
                id: id.into(),
                email: Some(format!("{id}@example.invalid").into()),
                created_at: None,
            }),
            ..account::Account::default()
        });
    }

    fn seed_cached_share(
        runtime: &RuntimeHandle,
        viewer: &str,
        share_id: &str,
        revision: i64,
        title: &str,
        body: &Value,
        (capability, web_editable): (&str, bool),
    ) {
        let viewer = viewer.to_owned();
        let share_id = share_id.to_owned();
        let title = title.to_owned();
        let body_str = body.to_string();
        let capability = capability.to_owned();
        futures::executor::block_on(
            runtime
                .service(move |services| async move {
                    sqlx::query(
                        "INSERT INTO shared_session_cache
                          (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                           title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                         VALUES (?, ?, ?, 'remote-session', 1, ?, ?, ?, '[]', ?, 0, 1, ?, '2026-07-21T10:00:00Z')
                         ON CONFLICT(viewer_user_id, share_id) DO UPDATE SET
                           content_revision = excluded.content_revision,
                           title = excluded.title,
                           body_json = excluded.body_json,
                           capability = excluded.capability,
                           web_editable = excluded.web_editable",
                    )
                    .bind(share_id)
                    .bind(viewer.clone())
                    .bind(viewer)
                    .bind(revision)
                    .bind(title)
                    .bind(body_str)
                    .bind(capability)
                    .bind(web_editable)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn settle_view(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("shared note view did not settle");
    }

    fn test_doc(text: &str) -> Value {
        json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        })
    }

    #[gpui::test]
    fn conflict_freezes_title_and_body_and_reload_respects_reloaded_permissions(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("conflict_freeze.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let account_a = "180dc97e-633a-4766-9184-799f89db530b";
        let share_id = "73d1e15a-9117-4260-8c78-5081a0c5012e";
        seed_cached_share(
            &runtime,
            account_a,
            share_id,
            4,
            "Initial",
            &test_doc("Initial body"),
            ("editor", true),
        );
        cx.update(|cx| set_account(cx, account_a));

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| SharedNoteView::new(rt, share_id.into(), false, cx));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(v.state, State::Ready(_)) && v.editor.is_some()
            })
        });

        // Simulate local edit to title and body, then deliver a 409 conflict whose remote snapshot
        // now has `web_editable: false`.
        view.update(cx, |v, cx| {
            v.title_input
                .update(cx, |input, cx| input.set_text("Unsaved Title".into(), cx));
            v.mark_local_edit(cx);
            v.handle_save_update(
                SharedNoteSaveUpdate::Conflict(
                    super::super::comments::SharedNoteConflictRecovery {
                        draft: SharedNoteDraft {
                            title: "Unsaved Title".into(),
                            body: test_doc("Initial body"),
                            attachment_ids: vec![],
                            editor_revision: Some(1),
                            generation: v.web_edit.save_generation,
                        },
                        remote: PublishedShareSnapshot {
                            share_id: share_id.into(),
                            schema_version: 1,
                            content_revision: 5,
                            title: "Remote Locked Title".into(),
                            body: test_doc("Remote locked body"),
                            attachments: vec![],
                            web_editable: false,
                            access_version: 1,
                            published_at: "2026-07-21T12:00:00Z".into(),
                        },
                    },
                ),
                cx,
            );
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // While conflict is open, unsaved draft stays visible and BOTH title and body reject typing.
        view.update_in(cx, |v, window, cx| {
            assert_eq!(v.title_input.read(cx).buffer.text, "Unsaved Title");
            assert!(v.editor.as_ref().unwrap().read(cx).is_read_only());
            v.title_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, " EXTRA", window, cx);
            });
            assert_eq!(
                v.title_input.read(cx).buffer.text,
                "Unsaved Title",
                "title input must reject typing while conflict is open"
            );
        });

        // Reload latest with remote `web_editable == false` keeps BOTH title and body read-only.
        view.update(cx, |v, cx| v.reload_from_conflict(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update_in(cx, |v, window, cx| {
            assert_eq!(v.title_input.read(cx).buffer.text, "Remote Locked Title");
            assert!(
                v.editor.as_ref().unwrap().read(cx).is_read_only(),
                "body must stay read-only when reloaded snapshot has web_editable=false"
            );
            v.title_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, " NOPE", window, cx);
            });
            assert_eq!(v.title_input.read(cx).buffer.text, "Remote Locked Title");
        });

        // Reload latest when remote `web_editable == true` restores editability.
        view.update(cx, |v, cx| {
            v.web_edit.save_state = DraftSaveState::Conflict {
                generation: v.web_edit.save_generation,
                remote: PublishedShareSnapshot {
                    share_id: share_id.into(),
                    schema_version: 1,
                    content_revision: 6,
                    title: "Remote Editable Title".into(),
                    body: test_doc("Remote editable body"),
                    attachments: vec![],
                    web_editable: true,
                    access_version: 1,
                    published_at: "2026-07-21T12:05:00Z".into(),
                },
            };
            v.reload_from_conflict(cx);
        });
        view.read_with(cx, |v, cx| {
            assert!(!v.editor.as_ref().unwrap().read(cx).is_read_only());
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn permission_downgrade_while_dirty_locks_controls_and_preserves_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("perm_downgrade.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let account_a = "180dc97e-633a-4766-9184-799f89db530b";
        let share_id = "73d1e15a-9117-4260-8c78-5081a0c5012e";
        seed_cached_share(
            &runtime,
            account_a,
            share_id,
            2,
            "Original",
            &test_doc("Original body"),
            ("editor", true),
        );
        cx.update(|cx| set_account(cx, account_a));

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| SharedNoteView::new(rt, share_id.into(), false, cx));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(v.state, State::Ready(_)) && v.editor.is_some()
            })
        });

        // Edit title so the draft is dirty.
        view.update(cx, |v, cx| {
            v.title_input.update(cx, |input, cx| {
                input.set_text("Dirty Draft Title".into(), cx)
            });
            v.mark_local_edit(cx);
        });
        assert!(view.read_with(cx, |v, _| v.web_edit.is_dirty()));

        // Cache sync downgrades role from editor to viewer while the draft is still dirty.
        seed_cached_share(
            &runtime,
            account_a,
            share_id,
            3,
            "Remote Viewer Title",
            &test_doc("Remote Viewer Body"),
            ("viewer", true),
        );
        cx.update(|_, cx| {
            cx.set_global(SharedNotesSynced(1));
        });
        settle_view(cx, |cx| {
            view.read_with(
                cx,
                |v, _| matches!(&v.state, State::Ready(note) if note.capability == "viewer"),
            )
        });

        // Unsaved draft stays visible, but BOTH title and body are now read-only.
        view.update_in(cx, |v, window, cx| {
            assert_eq!(v.title_input.read(cx).buffer.text, "Dirty Draft Title");
            assert!(
                v.editor.as_ref().unwrap().read(cx).is_read_only(),
                "body editor must become read-only on downgrade even while dirty"
            );
            v.title_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, " MORE", window, cx);
            });
            assert_eq!(
                v.title_input.read(cx).buffer.text,
                "Dirty Draft Title",
                "title input must become read-only on downgrade even while dirty"
            );
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn account_switch_clears_previous_accounts_unsaved_draft(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("account_switch.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let account_a = "180dc97e-633a-4766-9184-799f89db530b";
        let account_b = "99999999-9999-4999-8999-999999999999";
        let share_id = "73d1e15a-9117-4260-8c78-5081a0c5012e";
        seed_cached_share(
            &runtime,
            account_a,
            share_id,
            2,
            "Account A Note",
            &test_doc("Account A body"),
            ("editor", true),
        );
        seed_cached_share(
            &runtime,
            account_b,
            share_id,
            2,
            "Account B Note",
            &test_doc("Account B body"),
            ("editor", true),
        );
        cx.update(|cx| set_account(cx, account_a));

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| SharedNoteView::new(rt, share_id.into(), false, cx));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(v.state, State::Ready(_)) && v.editor.is_some()
            })
        });

        // Account A types an unsaved secret draft.
        view.update(cx, |v, cx| {
            v.title_input
                .update(cx, |input, cx| input.set_text("Secret A Draft".into(), cx));
            v.mark_local_edit(cx);
        });
        assert!(view.read_with(cx, |v, _| v.web_edit.is_dirty()));

        // Switch active account to Account B while SharedNoteView remains mounted.
        cx.update(|_, cx| set_account(cx, account_b));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                v.viewer.as_deref() == Some(account_b)
                    && matches!(&v.state, State::Ready(note) if note.title == "Account B Note")
                    && v.editor.is_some()
            })
        });

        view.read_with(cx, |v, cx| {
            assert!(!v.web_edit.is_dirty());
            assert_eq!(v.title_input.read(cx).buffer.text, "Account B Note");
            let body_json = v
                .editor
                .as_ref()
                .unwrap()
                .read(cx)
                .document_value()
                .unwrap()
                .to_string();
            assert!(body_json.contains("Account B body"));
            assert!(!body_json.contains("Account A"));
            assert!(!body_json.contains("Secret A"));
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn audio_players_for_multiple_clips_keep_independent_paths(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("audio_clips.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let write_wav = |name: &str| {
            let path = directory.path().join(name);
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 8000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&path, spec).unwrap();
            for _ in 0..800 {
                writer.write_sample(0_i16).unwrap();
            }
            writer.finalize().unwrap();
            path
        };
        let clip_a = write_wav("clip-a.wav");
        let clip_b = write_wav("clip-b.wav");

        let (view, cx) = cx.add_window_view(|_, cx| {
            SharedNoteView::new(runtime.clone(), "share-audio".into(), true, cx)
        });
        let (player_a, player_b) = view.update(cx, |v, cx| {
            (
                v.audio_player_for("att-a", clip_a.clone(), cx).unwrap(),
                v.audio_player_for("att-b", clip_b.clone(), cx).unwrap(),
            )
        });

        settle_view(cx, |cx| {
            player_a.read_with(cx, |p, _| p.loaded_playback_path().is_some())
                && player_b.read_with(cx, |p, _| p.loaded_playback_path().is_some())
        });

        assert_eq!(
            player_a.read_with(cx, |p, _| p.loaded_playback_path()),
            Some(clip_a),
            "first clip player must keep its own audio path"
        );
        assert_eq!(
            player_b.read_with(cx, |p, _| p.loaded_playback_path()),
            Some(clip_b),
            "second clip player must keep its own audio path"
        );

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct CloseableSharedNoteHost {
        child: Option<Entity<SharedNoteView>>,
    }

    impl Render for CloseableSharedNoteHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children(self.child.clone())
        }
    }

    fn setup_cloud_fixture(
        runtime: &RuntimeHandle,
        server: &wiremock::MockServer,
        account: &str,
    ) -> CloudServices {
        use std::time::{SystemTime, UNIX_EPOCH};

        use futures::future::BoxFuture;
        use tokio::sync::Mutex;
        use zeroize::Zeroizing;

        use crate::product::cloud::{
            CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore,
        };

        #[derive(Clone, Default)]
        struct MemoryStore(Arc<Mutex<HashMap<String, Zeroizing<String>>>>);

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
                _: desktop_runtime::SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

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
                "id": account,
                "email": "fixture@example.invalid",
                "is_anonymous": false,
                "aud": "authenticated",
                "role": "authenticated",
                "app_metadata": {},
                "user_metadata": {},
                "created_at": "2026-01-01T00:00:00Z"
            }
        });
        futures::executor::block_on(store.write(
            "fixture:session".into(),
            Zeroizing::new(session.to_string()),
        ))
        .unwrap();
        futures::executor::block_on(CloudServices::new(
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
        .unwrap()
    }

    #[gpui::test]
    fn close_time_conflict_restores_unsaved_draft_on_reopen(cx: &mut gpui::TestAppContext) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("close_reopen_conflict.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            4,
            "Initial",
            &test_doc("Initial body"),
            ("editor", true),
        );
        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let conflict_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 4,
                    "title": "Lost? No!"
                })))
                .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                    "code": "snapshot_conflict",
                    "snapshot": {
                        "shareId": SHARE,
                        "schemaVersion": 1,
                        "contentRevision": 5,
                        "title": "Remote Rev 5",
                        "body": test_doc("Remote rev 5 body"),
                        "attachments": [],
                        "webEditable": true,
                        "accessVersion": 1,
                        "publishedAt": "2026-07-21T12:00:00Z"
                    }
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );

        let rt_handle = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| CloseableSharedNoteHost {
            child: Some(cx.new(|cx| SharedNoteView::new(rt_handle, SHARE.into(), false, cx))),
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });

        // Edit title and unmount the view immediately so the real `Drop` tab-close path flushes
        // `pending_close_save` before the 800 ms debounce can fire.
        host.update(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().clone();
            v.update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Lost? No!".into(), cx));
                v.mark_local_edit(cx);
                assert!(v.web_edit.pending_close_save().is_some());
                assert!(!v.web_edit.is_saving());
            });
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while cloud
            .shared_note_save_snapshot(ACCOUNT, SHARE)
            .conflict
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "close-time conflict did not land via SharedNoteView::drop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(conflict_mock);

        // Reopen the shared note and verify the unsaved draft + conflict banner are restored.
        let rt_handle2 = runtime.clone();
        host.update(cx, |h, cx| {
            h.child = Some(cx.new(|cx| SharedNoteView::new(rt_handle2, SHARE.into(), false, cx)));
            cx.notify();
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(v.web_edit.has_conflict());
            assert_eq!(v.title_input.read(cx).buffer.text, "Lost? No!");
            assert!(v.editor.as_ref().unwrap().read(cx).is_read_only());
        });

        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn reopened_note_edit_during_inflight_save_is_not_marked_saved(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        struct DelayedSaveResponder {
            started: Arc<AtomicBool>,
            gate: Arc<AtomicBool>,
            template: ResponseTemplate,
        }

        impl wiremock::Respond for DelayedSaveResponder {
            fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
                self.started.store(true, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !self.gate.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.template.clone()
            }
        }

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("reopen_inflight.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            4,
            "Initial",
            &test_doc("Initial body"),
            ("editor", true),
        );
        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let save1_started = Arc::new(AtomicBool::new(false));
        let save1_release = Arc::new(AtomicBool::new(false));
        let save1_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 4,
                    "title": "Draft"
                })))
                .respond_with(DelayedSaveResponder {
                    started: save1_started.clone(),
                    gate: save1_release.clone(),
                    template: ResponseTemplate::new(200).set_body_json(json!({
                        "shareId": SHARE,
                        "schemaVersion": 1,
                        "contentRevision": 5,
                        "title": "Draft",
                        "body": test_doc("Initial body"),
                        "attachments": [],
                        "webEditable": true,
                        "accessVersion": 1,
                        "publishedAt": "2026-07-21T12:00:00Z"
                    })),
                })
                .expect(1)
                .mount_as_scoped(&server),
        );

        let save2_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 5,
                    "title": "Final"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 6,
                    "title": "Final",
                    "body": test_doc("Initial body"),
                    "attachments": [],
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T12:01:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );

        let rt1 = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| CloseableSharedNoteHost {
            child: Some(cx.new(|cx| SharedNoteView::new(rt1, SHARE.into(), false, cx))),
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });

        // Type "Draft" and close the tab so Save 1 enters flight via real `Drop`.
        host.update(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().clone();
            v.update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Draft".into(), cx));
                v.mark_local_edit(cx);
            });
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let started_deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !save1_started.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < started_deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Reopen while Save 1 is still in flight, then type "Final" before Save 1 returns.
        let rt2 = runtime.clone();
        host.update(cx, |h, cx| {
            h.child = Some(cx.new(|cx| SharedNoteView::new(rt2, SHARE.into(), false, cx)));
            cx.notify();
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_))
                        && v.editor.is_some()
                        && v.title_input.read(cx).buffer.text == "Draft"
                })
            })
        });

        host.update(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().clone();
            v.update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Final".into(), cx));
                v.mark_local_edit(cx);
            });
        });

        // Release Save 1 while the new debounce for "Final" is still pending.
        save1_release.store(true, Ordering::SeqCst);
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child
                    .as_ref()
                    .is_some_and(|v| v.read(cx).web_edit.base_revision == 5)
            })
        });

        // Save 1's ack MUST NOT clear `dirty` or `pending_close_save` for "Final".
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(
                v.web_edit.is_dirty(),
                "newer edit in reopened view must stay dirty after earlier save ack"
            );
            let pending = v
                .web_edit
                .pending_close_save()
                .expect("pending_close_save must be retained for newer edit");
            assert_eq!(pending.draft.title, "Final");
            assert_eq!(pending.base_revision, 5);
        });

        // Closing the reopened tab flushes "Final" against rev 5 -> rev 6.
        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let finish_deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
            if !snap.saving && snap.latest_revision == Some(6) {
                break;
            }
            assert!(
                std::time::Instant::now() < finish_deadline,
                "newer edit Final did not save to revision 6"
            );
            std::thread::sleep(Duration::from_millis(15));
        }

        drop(save1_mock);
        drop(save2_mock);
        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn regaining_edit_access_resumes_retained_draft_save_with_original_base(
        cx: &mut gpui::TestAppContext,
    ) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("regain_edit.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("editor", true),
        );
        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let rt1 = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| CloseableSharedNoteHost {
            child: Some(cx.new(|cx| SharedNoteView::new(rt1, SHARE.into(), false, cx))),
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });

        // Edit at rev 2, then downgrade to viewer before debounce fires.
        host.update(cx, |h, cx| {
            h.child.as_ref().unwrap().update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Retained Draft".into(), cx));
                v.mark_local_edit(cx);
            });
        });
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("viewer", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(1)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(
                    |v| matches!(&v.read(cx).state, State::Ready(n) if n.capability == "viewer"),
                )
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(v.web_edit.is_dirty());
            assert!(v.web_edit.debounce.is_none());
            assert!(v.web_edit.pending_close_save().is_none());
        });

        // 1. Regain editor access at the SAME revision (rev 2): debounce & close-save must
        //    re-arm and save the retained draft against baseRevision == 2 -> rev 3 without typing.
        let same_rev_save_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 2,
                    "title": "Retained Draft"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 3,
                    "title": "Retained Draft",
                    "body": test_doc("Original body"),
                    "attachments": [],
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T12:00:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("editor", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(2)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    matches!(&v.read(cx).state, State::Ready(n) if n.capability == "editor" && n.content_revision == 2)
                })
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(
                v.web_edit.debounce.is_some(),
                "debounce must re-arm when edit access returns at same revision"
            );
            let pending = v
                .web_edit
                .pending_close_save()
                .expect("pending_close_save must be restored when edit access returns");
            assert_eq!(pending.base_revision, 2);
            assert_eq!(pending.draft.title, "Retained Draft");
        });

        // Closing immediately without typing flushes the retained draft to rev 3.
        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
            if !snap.saving && snap.latest_revision == Some(3) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(15));
        }
        drop(same_rev_save_mock);

        // 2. Reopen at rev 3, edit, downgrade to viewer, then regain editor access at a NEWER
        //    remote revision (rev 4): original CAS base_revision == 3 must be preserved so a
        //    conflict surfaces cleanly instead of clobbering rev 4.
        let rt2 = runtime.clone();
        host.update(cx, |h, cx| {
            h.child = Some(cx.new(|cx| SharedNoteView::new(rt2, SHARE.into(), false, cx)));
            cx.notify();
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(&v.state, State::Ready(n) if n.content_revision == 3)
                        && v.editor.is_some()
                })
            })
        });
        host.update(cx, |h, cx| {
            h.child.as_ref().unwrap().update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Second Draft".into(), cx));
                v.mark_local_edit(cx);
            });
        });
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            3,
            "Retained Draft",
            &test_doc("Original body"),
            ("viewer", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(3)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(
                    |v| matches!(&v.read(cx).state, State::Ready(n) if n.capability == "viewer"),
                )
            })
        });

        let conflict_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 3,
                    "title": "Second Draft"
                })))
                .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                    "code": "snapshot_conflict",
                    "snapshot": {
                        "shareId": SHARE,
                        "schemaVersion": 1,
                        "contentRevision": 4,
                        "title": "Remote Rev 4",
                        "body": test_doc("Remote rev 4 body"),
                        "attachments": [],
                        "webEditable": true,
                        "accessVersion": 1,
                        "publishedAt": "2026-07-21T12:05:00Z"
                    }
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            4,
            "Remote Rev 4",
            &test_doc("Remote rev 4 body"),
            ("editor", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(4)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    matches!(&v.read(cx).state, State::Ready(n) if n.capability == "editor" && n.content_revision == 4)
                })
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(v.web_edit.debounce.is_some());
            let pending = v.web_edit.pending_close_save().unwrap();
            assert_eq!(pending.base_revision, 3);
            assert_eq!(pending.draft.title, "Second Draft");
        });

        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while cloud
            .shared_note_save_snapshot(ACCOUNT, SHARE)
            .conflict
            .is_none()
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(15));
        }
        drop(conflict_mock);

        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn regaining_editor_access_while_save_in_flight_restores_close_save_for_newer_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Condvar, Mutex};
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        struct BlockingOnceResponder {
            entered: Arc<(Mutex<bool>, Condvar)>,
            release: Arc<(Mutex<bool>, Condvar)>,
            response: ResponseTemplate,
        }

        struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);

        impl ReleaseOnDrop {
            fn release(&self) {
                let (lock, cvar) = &*self.0;
                *lock.lock().unwrap_or_else(|err| err.into_inner()) = true;
                cvar.notify_all();
            }
        }

        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.release();
            }
        }

        impl wiremock::Respond for BlockingOnceResponder {
            fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
                {
                    let (lock, cvar) = &*self.entered;
                    *lock.lock().unwrap_or_else(|err| err.into_inner()) = true;
                    cvar.notify_all();
                }
                let (lock, cvar) = &*self.release;
                let mut released = lock.lock().unwrap_or_else(|err| err.into_inner());
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !*released {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (next, timeout) = cvar
                        .wait_timeout(released, remaining)
                        .unwrap_or_else(|err| err.into_inner());
                    released = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
                self.response.clone()
            }
        }

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("regain_while_saving.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("editor", true),
        );
        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let draft_a_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 2,
                    "title": "Draft A"
                })))
                .respond_with(BlockingOnceResponder {
                    entered: entered.clone(),
                    release: release.clone(),
                    response: ResponseTemplate::new(200).set_body_json(json!({
                        "shareId": SHARE,
                        "schemaVersion": 1,
                        "contentRevision": 3,
                        "title": "Draft A",
                        "body": test_doc("Original body"),
                        "attachments": [],
                        "webEditable": true,
                        "accessVersion": 1,
                        "publishedAt": "2026-07-21T12:00:00Z"
                    })),
                })
                .expect(1)
                .mount_as_scoped(&server),
        );
        // Mount Draft B's mock before parking Draft A inside wiremock's responder so mounting does
        // not contend with wiremock's internal mock registry lock while Draft A is blocked.
        let draft_b_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 3,
                    "title": "Draft B"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 4,
                    "title": "Draft B",
                    "body": test_doc("Original body"),
                    "attachments": [],
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T12:01:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );
        // Declared after mocks so unwinding signals `BlockingOnceResponder` before mock/server drop.
        let release_guard = ReleaseOnDrop(release.clone());

        let rt_handle = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| CloseableSharedNoteHost {
            child: Some(cx.new(|cx| SharedNoteView::new(rt_handle, SHARE.into(), false, cx))),
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });

        // 1. Start saving Draft A and wait until its HTTP request is in flight.
        host.update(cx, |h, cx| {
            h.child.as_ref().unwrap().update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Draft A".into(), cx));
                v.mark_local_edit(cx);
                v.flush_web_edit(cx);
            });
        });
        {
            let (lock, cvar) = &*entered;
            let mut arrived = lock.lock().unwrap();
            while !*arrived {
                let (next, timeout) = cvar.wait_timeout(arrived, Duration::from_secs(3)).unwrap();
                assert!(!timeout.timed_out(), "Draft A save did not reach server");
                arrived = next;
            }
        }

        // 2. While Draft A is still saving, type Draft B, downgrade to viewer, then regain editor.
        host.update(cx, |h, cx| {
            h.child.as_ref().unwrap().update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Draft B".into(), cx));
                v.mark_local_edit(cx);
            });
        });
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("viewer", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(1)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(
                    |v| matches!(&v.read(cx).state, State::Ready(n) if n.capability == "viewer"),
                )
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(v.web_edit.is_saving());
            assert!(v.web_edit.is_dirty());
            assert!(v.web_edit.debounce.is_none());
            assert!(v.web_edit.pending_close_save().is_none());
        });

        // Regain editor access while Draft A is STILL in flight: pending_close_save must be
        // rebuilt with Draft B and original base_revision == 2.
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            2,
            "Original",
            &test_doc("Original body"),
            ("editor", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(2)));
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(
                    |v| matches!(&v.read(cx).state, State::Ready(n) if n.capability == "editor"),
                )
            })
        });
        host.read_with(cx, |h, cx| {
            let v = h.child.as_ref().unwrap().read(cx);
            assert!(v.web_edit.is_saving());
            let pending = v.web_edit.pending_close_save().expect(
                "pending_close_save must be restored even while an older save is in flight",
            );
            assert_eq!(pending.base_revision, 2);
            assert_eq!(pending.draft.title, "Draft B");
        });

        // 3. Close the tab BEFORE Draft A returns, then release Draft A: coordinator must
        //    serialize Draft B behind Draft A and land both rev 3 and rev 4.
        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        release_guard.release();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
            if !snap.saving && snap.latest_revision == Some(4) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected Draft B close save to serialize behind Draft A and reach rev 4"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
        drop(draft_a_mock);
        drop(draft_b_mock);

        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn durable_shared_note_hydrates_attachments_on_update_and_verifies_on_open(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use anlg_attachment_sync_core::TransferPaths;
        use sha2::{Digest, Sha256};
        use uuid::Uuid;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        use crate::product::cloud::shared_attachments::SharedAttachmentCacheRunner;

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        let sha256_hex = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("durable_attachments.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);
        let paths = TransferPaths::new(
            directory.path().join("cache"),
            directory.path().join("data"),
        );
        let resolver = SharedAttachmentResolver::with_paths(cloud.clone(), paths.clone());
        let cache_runner = SharedAttachmentCacheRunner::with_paths(cloud.clone(), paths.clone());

        let img_id = Uuid::new_v4().to_string();
        let pdf_id = Uuid::new_v4().to_string();
        let audio_id = Uuid::new_v4().to_string();
        let img_bytes = b"\x89PNG\r\n\x1a\nshared-image-bytes".to_vec();
        let pdf_bytes = b"%PDF-1.7 durable shared deck".to_vec();
        let audio_bytes = b"OggS durable shared recording".to_vec();
        let img_sha = sha256_hex(&img_bytes);
        let pdf_sha = sha256_hex(&pdf_bytes);
        let audio_sha = sha256_hex(&audio_bytes);

        let body = json!({
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Durable shared body"}]},
                {"type": "image", "attrs": {"sharedAttachmentId": img_id}},
                {"type": "fileAttachment", "attrs": {"sharedAttachmentId": pdf_id}}
            ]
        });
        let attachments_json = json!([
            {
                "id": img_id,
                "filename": "whiteboard.png",
                "contentType": "image/png",
                "sizeBytes": img_bytes.len(),
                "sha256": img_sha
            },
            {
                "id": pdf_id,
                "filename": "slides.pdf",
                "contentType": "application/pdf",
                "sizeBytes": pdf_bytes.len(),
                "sha256": pdf_sha
            },
            {
                "id": audio_id,
                "filename": "meeting.ogg",
                "contentType": "audio/ogg",
                "sizeBytes": audio_bytes.len(),
                "sha256": audio_sha
            }
        ]);

        // Seed durable shared note cache and pending attachment cache rows.
        {
            let body_str = body.to_string();
            let att_str = attachments_json.to_string();
            let img_id = img_id.clone();
            let pdf_id = pdf_id.clone();
            let audio_id = audio_id.clone();
            let img_sha = img_sha.clone();
            let pdf_sha = pdf_sha.clone();
            let audio_sha = audio_sha.clone();
            let img_len = img_bytes.len() as i64;
            let pdf_len = pdf_bytes.len() as i64;
            let audio_len = audio_bytes.len() as i64;
            futures::executor::block_on(
                runtime
                    .service(move |services| async move {
                        let pool = services.db.pool();
                        sqlx::query(
                            "INSERT INTO shared_session_cache
                              (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                               title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                             VALUES (?, ?, ?, 'remote-session', 1, 2, 'Shared Deck', ?, ?, 'viewer', 0, 1, 0, '2026-07-21T10:00:00Z')",
                        )
                        .bind(SHARE)
                        .bind(ACCOUNT)
                        .bind(ACCOUNT)
                        .bind(body_str)
                        .bind(att_str)
                        .execute(pool)
                        .await
                        .unwrap();
                        for (att_id, filename, mime, size, sha) in [
                            (img_id, "whiteboard.png", "image/png", img_len, img_sha),
                            (pdf_id, "slides.pdf", "application/pdf", pdf_len, pdf_sha),
                            (audio_id, "meeting.ogg", "audio/ogg", audio_len, audio_sha),
                        ] {
                            sqlx::query(
                                "INSERT INTO shared_session_attachment_cache
                                  (viewer_user_id, share_id, attachment_id, filename, content_type,
                                   size_bytes, sha256, availability, access_version)
                                 VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', 1)",
                            )
                            .bind(ACCOUNT)
                            .bind(SHARE)
                            .bind(att_id)
                            .bind(filename)
                            .bind(mime)
                            .bind(size)
                            .bind(sha)
                            .execute(pool)
                            .await
                            .unwrap();
                        }
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }

        // Mount download-grant + signed-storage mocks for all 3 durable attachments.
        for (att_id, filename, mime, bytes, sha) in [
            (&img_id, "whiteboard.png", "image/png", &img_bytes, &img_sha),
            (
                &pdf_id,
                "slides.pdf",
                "application/pdf",
                &pdf_bytes,
                &pdf_sha,
            ),
            (
                &audio_id,
                "meeting.ogg",
                "audio/ogg",
                &audio_bytes,
                &audio_sha,
            ),
        ] {
            let signed_path = format!(
                "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE}/{att_id}.sna1"
            );
            let signed_url = format!("{}{signed_path}?token=durable-tok", server.uri());
            rt.block_on(
                Mock::given(method("POST"))
                    .and(path(format!(
                        "/shared-notes/access/{SHARE}/attachments/{att_id}/download"
                    )))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "id": att_id,
                        "filename": filename,
                        "contentType": mime,
                        "sizeBytes": bytes.len(),
                        "sha256": sha,
                        "signedUrl": signed_url,
                        "expiresAt": "2099-01-01T00:00:00Z"
                    })))
                    .expect(1)
                    .mount(&server),
            );
            rt.block_on(
                Mock::given(method("GET"))
                    .and(path(signed_path))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                    .expect(1)
                    .mount(&server),
            );
        }

        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
            cx.set_global(resolver);
        });

        let opened_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_capture = opened_paths.clone();
        let rt_handle = runtime.clone();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut view = SharedNoteView::new(rt_handle, SHARE.into(), false, cx);
            view.open_handler = Some(Arc::new(move |path: &Path| {
                opened_capture.lock().unwrap().push(path.to_path_buf());
                Ok(())
            }));
            view
        });

        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(v.state, State::Ready(_)) && v.editor.is_some()
            })
        });

        // 1. Before downloads finish, document attrs are hydrated from the manifest and
        //    attachments show as pending with no resolved local path.
        view.read_with(cx, |v, _| {
            let State::Ready(note) = &v.state else {
                panic!("expected Ready state");
            };
            assert_eq!(note.body["content"][1]["attrs"]["alt"], "whiteboard.png");
            assert_eq!(note.body["content"][2]["attrs"]["name"], "slides.pdf");
            assert_eq!(
                note.body["content"][2]["attrs"]["mimeType"],
                "application/pdf"
            );
            assert_eq!(
                note.body["content"][2]["attrs"]["size"],
                pdf_bytes.len() as u64
            );
            assert_eq!(note.attachments.len(), 3);
            assert!(
                note.attachments
                    .iter()
                    .all(|a| a.availability == "pending" && a.local_path.is_none())
            );
        });

        // 2. Run the background durable attachment cache runner and bump `SharedAttachmentsUpdated`:
        //    SharedNoteView must resolve all 3 attachments and push inline previews to EditorPane.
        let report = rt
            .block_on(cache_runner.run_pass(&CancellationToken::new()))
            .unwrap();
        assert_eq!(report.updated, 3);
        cx.update(|_, cx| cx.set_global(SharedAttachmentsUpdated(1)));

        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(&v.state, State::Ready(note) if note.attachments.iter().all(|a| a.availability == "present" && a.local_path.is_some()))
            })
        });

        let (resolved_img, resolved_pdf, resolved_audio) = view.read_with(cx, |v, cx| {
            let State::Ready(note) = &v.state else {
                panic!("expected Ready state");
            };
            let editor = v.editor.as_ref().unwrap().read(cx);
            let img_preview = editor
                .attachment_preview_path(&img_id)
                .unwrap()
                .to_path_buf();
            let pdf_preview = editor
                .attachment_preview_path(&pdf_id)
                .unwrap()
                .to_path_buf();
            let audio_path = note
                .attachments
                .iter()
                .find(|a| a.id == audio_id)
                .and_then(|a| a.local_path.clone())
                .unwrap();
            assert!(v.audio_players.contains_key(&audio_id));
            (img_preview, pdf_preview, audio_path)
        });
        assert_eq!(std::fs::read(&resolved_img).unwrap(), img_bytes);
        assert_eq!(std::fs::read(&resolved_pdf).unwrap(), pdf_bytes);
        assert_eq!(std::fs::read(&resolved_audio).unwrap(), audio_bytes);

        // 3. Opening the durable PDF verifies via SharedAttachmentResolver::resolve_durable and
        //    passes the verified cached path to the opener.
        let pdf_for_open = pdf_id.clone();
        view.update(cx, |v, cx| {
            v.open_shared_attachment(pdf_for_open, None, cx);
        });
        settle_view(cx, |_| !opened_paths.lock().unwrap().is_empty());
        assert_eq!(*opened_paths.lock().unwrap(), vec![resolved_pdf.clone()]);

        // 4. Deleting the cached file on disk before opening triggers self-healing: opener is NOT
        //    called, UI reverts to pending with an error, and SQLite row transitions back to pending.
        std::fs::remove_file(&resolved_pdf).unwrap();
        opened_paths.lock().unwrap().clear();
        let pdf_for_missing = pdf_id.clone();
        view.update(cx, |v, cx| {
            v.open_shared_attachment(pdf_for_missing, None, cx);
        });
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| v.attachment_error.is_some())
        });
        assert!(opened_paths.lock().unwrap().is_empty());
        view.read_with(cx, |v, _| {
            let State::Ready(note) = &v.state else {
                panic!("expected Ready state");
            };
            let pdf_item = note.attachments.iter().find(|a| a.id == pdf_id).unwrap();
            assert_eq!(pdf_item.availability, "pending");
            assert!(pdf_item.local_path.is_none());
        });
        let db_availability: String = futures::executor::block_on(
            runtime
                .service(move |services| async move {
                    Ok(sqlx::query_scalar(
                        "SELECT availability FROM shared_session_attachment_cache
                         WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
                    )
                    .bind(ACCOUNT)
                    .bind(SHARE)
                    .bind(pdf_id)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(db_availability, "pending");

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn handoff_preview_hydrates_attachment_manifest_and_cleans_up_lease_scope(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use anlg_attachment_sync_core::TransferPaths;
        use sha2::{Digest, Sha256};
        use uuid::Uuid;
        use wiremock::{
            Mock, MockServer, Request as WireRequest, ResponseTemplate,
            matchers::{method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        let sha256_hex = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("preview_attachments.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);
        let paths = TransferPaths::new(
            directory.path().join("cache"),
            directory.path().join("data"),
        );
        let resolver = SharedAttachmentResolver::with_paths(cloud.clone(), paths.clone());

        let request_id = Uuid::new_v4().to_string();
        let img_id = Uuid::new_v4().to_string();
        let pdf_id = Uuid::new_v4().to_string();
        let audio_id = Uuid::new_v4().to_string();
        let img_bytes = b"\x89PNG\r\n\x1a\npreview-image-bytes".to_vec();
        let pdf_bytes = b"%PDF-1.7 handoff preview pdf".to_vec();
        let audio_bytes = b"OggS handoff preview audio".to_vec();
        let img_sha = sha256_hex(&img_bytes);
        let pdf_sha = sha256_hex(&pdf_bytes);
        let audio_sha = sha256_hex(&audio_bytes);

        let captured_lease: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        {
            let captured_lease = captured_lease.clone();
            let img_id = img_id.clone();
            let pdf_id = pdf_id.clone();
            let audio_id = audio_id.clone();
            let img_sha = img_sha.clone();
            let pdf_sha = pdf_sha.clone();
            let audio_sha = audio_sha.clone();
            let img_len = img_bytes.len();
            let pdf_len = pdf_bytes.len();
            let audio_len = audio_bytes.len();
            rt.block_on(
                Mock::given(method("POST"))
                    .and(path("/shared-notes/handoffs/claim"))
                    .respond_with(move |req: &WireRequest| {
                        let req_json: Value = serde_json::from_slice(&req.body).unwrap();
                        *captured_lease.lock().unwrap() =
                            req_json["leaseId"].as_str().map(str::to_owned);
                        ResponseTemplate::new(200).set_body_json(json!({
                            "shareId": SHARE,
                            "schemaVersion": 1,
                            "contentRevision": 3,
                            "title": "Handoff Preview Note",
                            "body": {
                                "type": "doc",
                                "content": [
                                    {"type": "paragraph", "content": [{"type": "text", "text": "Preview text"}]},
                                    {"type": "image", "attrs": {"sharedAttachmentId": img_id}},
                                    {"type": "fileAttachment", "attrs": {"sharedAttachmentId": pdf_id}}
                                ]
                            },
                            "attachments": [
                                {
                                    "id": img_id,
                                    "filename": "diagram.png",
                                    "contentType": "image/png",
                                    "sizeBytes": img_len,
                                    "sha256": img_sha
                                },
                                {
                                    "id": pdf_id,
                                    "filename": "brief.pdf",
                                    "contentType": "application/pdf",
                                    "sizeBytes": pdf_len,
                                    "sha256": pdf_sha
                                },
                                {
                                    "id": audio_id,
                                    "filename": "recap.ogg",
                                    "contentType": "audio/ogg",
                                    "sizeBytes": audio_len,
                                    "sha256": audio_sha
                                }
                            ],
                            "leaseExpiresAt": "2099-01-01T00:00:00Z",
                            "publishedAt": "2026-07-21T10:00:00Z"
                        }))
                    })
                    .expect(1)
                    .mount(&server),
            );
        }

        for (att_id, filename, mime, bytes, sha) in [
            (&img_id, "diagram.png", "image/png", &img_bytes, &img_sha),
            (
                &pdf_id,
                "brief.pdf",
                "application/pdf",
                &pdf_bytes,
                &pdf_sha,
            ),
            (
                &audio_id,
                "recap.ogg",
                "audio/ogg",
                &audio_bytes,
                &audio_sha,
            ),
        ] {
            let signed_path = format!(
                "/storage/v1/object/sign/shared-note-attachments/{ACCOUNT}/{SHARE}/{att_id}.sna1"
            );
            let signed_url = format!("{}{signed_path}?token=preview-tok", server.uri());
            let captured_lease = captured_lease.clone();
            let att_id_owned = att_id.clone();
            let filename_owned = filename.to_owned();
            let mime_owned = mime.to_owned();
            let len = bytes.len();
            let sha_owned = sha.clone();
            rt.block_on(
                Mock::given(method("POST"))
                    .and(path(format!(
                        "/shared-notes/handoffs/attachments/{att_id}/download"
                    )))
                    .respond_with(move |req: &WireRequest| {
                        let req_json: Value = serde_json::from_slice(&req.body).unwrap();
                        let expected_lease = captured_lease.lock().unwrap().clone();
                        assert_eq!(req_json["leaseId"].as_str(), expected_lease.as_deref());
                        ResponseTemplate::new(200).set_body_json(json!({
                            "id": att_id_owned,
                            "filename": filename_owned,
                            "contentType": mime_owned,
                            "sizeBytes": len,
                            "sha256": sha_owned,
                            "signedUrl": signed_url,
                            "expiresAt": "2099-01-01T00:00:00Z"
                        }))
                    })
                    .expect(1)
                    .mount(&server),
            );
            rt.block_on(
                Mock::given(method("GET"))
                    .and(path(signed_path))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                    .expect(1)
                    .mount(&server),
            );
        }

        cx.update(|cx| {
            cx.set_global(SharingCloud(cloud.clone()));
            cx.set_global(resolver);
        });

        let opened_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_capture = opened_paths.clone();
        let rt_handle = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| {
            let child = cx.new(|cx| {
                let mut view = SharedNoteView::new(rt_handle, request_id, true, cx);
                view.open_handler = Some(Arc::new(move |path: &Path| {
                    opened_capture.lock().unwrap().push(path.to_path_buf());
                    Ok(())
                }));
                view
            });
            CloseableSharedNoteHost { child: Some(child) }
        });

        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    v.editor.is_some()
                        && matches!(&v.state, State::Ready(note)
                            if note.attachments.len() == 3
                                && note.attachments.iter().all(|a| a.availability == "present" && a.local_path.is_some()))
                })
            })
        });

        let (lease_id, preview_img_path, preview_pdf_path, preview_audio_path) =
            host.read_with(cx, |h, cx| {
                let v = h.child.as_ref().unwrap().read(cx);
                let State::Ready(note) = &v.state else {
                    panic!("expected Ready state");
                };
                assert_eq!(note.body["content"][1]["attrs"]["alt"], "diagram.png");
                assert_eq!(note.body["content"][2]["attrs"]["name"], "brief.pdf");
                assert_eq!(
                    note.body["content"][2]["attrs"]["mimeType"],
                    "application/pdf"
                );
                assert_eq!(
                    note.body["content"][2]["attrs"]["size"],
                    pdf_bytes.len() as u64
                );
                let snapshot = v.preview_snapshot.as_ref().unwrap();
                assert_eq!(
                    Some(snapshot.lease_id.as_str()),
                    captured_lease.lock().unwrap().as_deref()
                );
                let editor = v.editor.as_ref().unwrap().read(cx);
                let img_path = editor
                    .attachment_preview_path(&img_id)
                    .unwrap()
                    .to_path_buf();
                let pdf_path = editor
                    .attachment_preview_path(&pdf_id)
                    .unwrap()
                    .to_path_buf();
                let audio_path = note
                    .attachments
                    .iter()
                    .find(|a| a.id == audio_id)
                    .and_then(|a| a.local_path.clone())
                    .unwrap();
                assert!(v.audio_players.contains_key(&audio_id));
                (snapshot.lease_id.clone(), img_path, pdf_path, audio_path)
            });

        assert!(preview_img_path.starts_with(paths.shared_preview_cache_root()));
        assert!(preview_pdf_path.starts_with(paths.shared_preview_cache_root()));
        assert!(preview_audio_path.starts_with(paths.shared_preview_cache_root()));
        assert_eq!(std::fs::read(&preview_img_path).unwrap(), img_bytes);
        assert_eq!(std::fs::read(&preview_pdf_path).unwrap(), pdf_bytes);
        assert_eq!(std::fs::read(&preview_audio_path).unwrap(), audio_bytes);

        // Opening the preview PDF resolves from the cached lease scope without re-fetching.
        let pdf_for_open = pdf_id.clone();
        host.update(cx, |h, cx| {
            h.child
                .as_ref()
                .unwrap()
                .update(cx, |v, cx| v.open_shared_attachment(pdf_for_open, None, cx));
        });
        settle_view(cx, |_| !opened_paths.lock().unwrap().is_empty());
        assert_eq!(
            *opened_paths.lock().unwrap(),
            vec![preview_pdf_path.clone()]
        );

        // Dropping the preview tab cleans up its `preview:{leaseId}` disk cache scope.
        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();

        let lease_scope = paths
            .shared_scope_path(&format!(
                "{}{lease_id}",
                anlg_attachment_sync_core::SHARED_PREVIEW_SCOPE_PREFIX
            ))
            .unwrap();
        assert!(
            !lease_scope.exists() && !preview_pdf_path.exists(),
            "closing a handoff preview tab must remove its preview lease cache scope"
        );
    }

    #[gpui::test]
    fn stale_cache_read_finishing_after_acknowledged_body_save_preserves_body_for_title_only_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use uuid::Uuid;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("stale_cache_after_ack.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);

        let att_id = Uuid::new_v4().to_string();
        let att_sha = "a".repeat(64);
        let att_manifest = json!([{
            "id": att_id,
            "filename": "notes.pdf",
            "contentType": "application/pdf",
            "sizeBytes": 1024,
            "sha256": att_sha
        }]);
        let rev1_body = test_doc("Body rev 1");
        let rev2_body = test_doc("Body rev 2");

        {
            let body_str = rev1_body.to_string();
            let att_str = att_manifest.to_string();
            let att_id = att_id.clone();
            let att_sha = att_sha.clone();
            futures::executor::block_on(
                runtime
                    .service(move |services| async move {
                        let pool = services.db.pool();
                        sqlx::query(
                            "INSERT INTO shared_session_cache
                              (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
                               title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
                             VALUES (?, ?, ?, 'remote-session', 1, 1, 'Initial Title', ?, ?, 'editor', 0, 1, 1, '2026-07-21T10:00:00Z')",
                        )
                        .bind(SHARE)
                        .bind(ACCOUNT)
                        .bind(ACCOUNT)
                        .bind(body_str)
                        .bind(att_str)
                        .execute(pool)
                        .await
                        .unwrap();
                        sqlx::query(
                            "INSERT INTO shared_session_attachment_cache
                              (viewer_user_id, share_id, attachment_id, filename, content_type,
                               size_bytes, sha256, availability, access_version)
                             VALUES (?, ?, ?, 'notes.pdf', 'application/pdf', 1024, ?, 'pending', 1)",
                        )
                        .bind(ACCOUNT)
                        .bind(SHARE)
                        .bind(att_id)
                        .bind(att_sha)
                        .execute(pool)
                        .await
                        .unwrap();
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }

        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let rt_handle = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| SharedNoteView::new(rt_handle, SHARE.into(), false, cx));
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(&v.state, State::Ready(n) if n.content_revision == 1 && n.attachments.len() == 1)
                    && v.editor.is_some()
            })
        });

        // 1. Hold a rev-1 cache load in flight (with a non-body attachment availability change).
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let release_slot = Arc::new(Mutex::new(Some(release_rx)));
        view.update(cx, |v, _| {
            let entered = entered.clone();
            let release_slot = release_slot.clone();
            v.cache_read_barrier = Some(Arc::new(move || {
                let entered = entered.clone();
                let release = release_slot.lock().unwrap().take();
                Box::pin(async move {
                    entered.store(true, Ordering::SeqCst);
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                })
            }));
        });

        {
            let att_id = att_id.clone();
            futures::executor::block_on(
                runtime
                    .service(move |services| async move {
                        sqlx::query(
                            "UPDATE shared_session_attachment_cache
                             SET availability = 'downloading'
                             WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?",
                        )
                        .bind(ACCOUNT)
                        .bind(SHARE)
                        .bind(att_id)
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }
        cx.update(|_, cx| cx.set_global(SharedAttachmentsUpdated(1)));
        settle_view(cx, |_| entered.load(Ordering::SeqCst));
        view.update(cx, |v, _| {
            v.cache_read_barrier = None;
        });

        // 2. While the rev-1 cache read is paused, save a rev-2 body edit and receive its ack.
        let save_rev2_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 1,
                    "title": "Initial Title",
                    "body": rev2_body,
                    "attachmentIds": [att_id]
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "title": "Initial Title",
                    "body": rev2_body,
                    "attachments": att_manifest,
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T10:05:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );
        let rev2_doc = parse_shared_document(&rev2_body).unwrap();
        view.update(cx, |v, cx| {
            v.editor.as_ref().unwrap().update(cx, |editor, cx| {
                editor.replace_external_document(rev2_doc, false, cx);
            });
            v.mark_local_edit(cx);
            v.flush_web_edit(cx);
        });
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                !v.web_edit.is_dirty()
                    && !v.web_edit.is_saving()
                    && v.web_edit.base_revision == 2
                    && v.editor_revision_loaded == Some(2)
            })
        });
        drop(save_rev2_mock);

        // 3. Release the stale rev-1 cache result: non-body attachment state must update, while
        //    the editor document, base_revision, and Ready note body/revision stay at rev 2.
        let _ = release_tx.send(());
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                matches!(&v.state, State::Ready(n) if n.attachments.first().is_some_and(|a| a.availability == "downloading"))
            })
        });
        view.read_with(cx, |v, cx| {
            assert_eq!(v.web_edit.base_revision, 2);
            assert_eq!(v.editor_revision_loaded, Some(2));
            let State::Ready(note) = &v.state else {
                panic!("expected Ready state");
            };
            assert_eq!(note.content_revision, 2);
            assert_eq!(note.title, "Initial Title");
            assert_eq!(note.body, rev2_body);
            let editor_body = canonicalize_shared_note_document(
                &v.editor
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .document_value()
                    .unwrap(),
                &v.web_edit.attachment_ids,
            );
            assert_eq!(editor_body, rev2_body);
        });

        // 4. Perform a title-only edit: outgoing save MUST retain the rev-2 body against base 2.
        let save_rev3_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 2,
                    "title": "Renamed Title Only",
                    "body": rev2_body,
                    "attachmentIds": [att_id]
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 3,
                    "title": "Renamed Title Only",
                    "body": rev2_body,
                    "attachments": att_manifest,
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T10:10:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );
        view.update(cx, |v, cx| {
            v.title_input.update(cx, |input, cx| {
                input.set_text("Renamed Title Only".into(), cx)
            });
            v.mark_local_edit(cx);
            v.flush_web_edit(cx);
        });
        settle_view(cx, |cx| {
            view.read_with(cx, |v, _| {
                !v.web_edit.is_dirty() && !v.web_edit.is_saving() && v.web_edit.base_revision == 3
            })
        });
        drop(save_rev3_mock);

        // 5. A stale rev-1 cache read carrying a permission downgrade still applies access changes
        //    without clobbering the acknowledged rev-3 body/title/revision.
        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            1,
            "Initial Title",
            &rev1_body,
            ("viewer", true),
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(2)));
        settle_view(cx, |cx| {
            view.read_with(
                cx,
                |v, _| matches!(&v.state, State::Ready(n) if n.capability == "viewer"),
            )
        });
        view.read_with(cx, |v, cx| {
            assert!(!v.is_controls_editable());
            assert_eq!(v.web_edit.base_revision, 3);
            let State::Ready(note) = &v.state else {
                panic!("expected Ready state");
            };
            assert_eq!(note.content_revision, 3);
            assert_eq!(note.title, "Renamed Title Only");
            assert_eq!(note.body, rev2_body);
            let editor_body = canonicalize_shared_note_document(
                &v.editor
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .document_value()
                    .unwrap(),
                &v.web_edit.attachment_ids,
            );
            assert_eq!(editor_body, rev2_body);
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn dropping_view_after_save_completes_before_ui_poll_does_not_reenqueue_stale_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("zombie_drop_save.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = setup_cloud_fixture(&runtime, &server, ACCOUNT);

        seed_cached_share(
            &runtime,
            ACCOUNT,
            SHARE,
            1,
            "Initial",
            &test_doc("Initial body"),
            ("editor", true),
        );
        cx.update(|cx| {
            set_account(cx, ACCOUNT);
            cx.set_global(SharingCloud(cloud.clone()));
        });

        let save_once_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 1,
                    "title": "Saved Draft A"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "title": "Saved Draft A",
                    "body": test_doc("Initial body"),
                    "attachments": [],
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T12:00:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );
        // Any zombie second PUT rebased onto rev 2 must never fire.
        let forbid_zombie_put = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/web-edit")))
                .and(body_partial_json(json!({
                    "baseRevision": 2
                })))
                .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                    "code": "snapshot_conflict",
                    "snapshot": {
                        "shareId": SHARE,
                        "schemaVersion": 1,
                        "contentRevision": 3,
                        "title": "Remote Rev 3",
                        "body": test_doc("Remote rev 3 body"),
                        "attachments": [],
                        "webEditable": true,
                        "accessVersion": 1,
                        "publishedAt": "2026-07-21T12:01:00Z"
                    }
                })))
                .expect(0)
                .mount_as_scoped(&server),
        );

        let rt_handle = runtime.clone();
        let (host, cx) = cx.add_window_view(|_, cx| CloseableSharedNoteHost {
            child: Some(cx.new(|cx| SharedNoteView::new(rt_handle, SHARE.into(), false, cx))),
        });
        settle_view(cx, |cx| {
            host.read_with(cx, |h, cx| {
                h.child.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    matches!(v.state, State::Ready(_)) && v.editor.is_some()
                })
            })
        });

        let mut saved_gen = 0u64;
        host.update(cx, |h, cx| {
            h.child.as_ref().unwrap().update(cx, |v, cx| {
                v.title_input
                    .update(cx, |input, cx| input.set_text("Saved Draft A".into(), cx));
                v.mark_local_edit(cx);
                saved_gen = v.web_edit.save_generation;
                v.flush_web_edit(cx);
                assert!(v.web_edit.is_saving());
                assert!(
                    v.web_edit.pending_close_save().is_none(),
                    "submitted draft must not keep a duplicate pending close save"
                );
            });
        });

        // Wait for the background coordinator to finish rev 1 -> rev 2 WITHOUT polling GPUI's
        // `save_updates_task`, then drop the view immediately.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
            if !snap.saving && snap.latest_revision == Some(2) {
                assert_eq!(snap.acknowledged_generation, saved_gen);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "initial save did not commit rev 2"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        host.update(cx, |h, cx| {
            h.child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        // Even a direct late enqueue of the already-acknowledged generation must be ignored.
        cloud.enqueue_shared_note_save(
            ACCOUNT.into(),
            SHARE.into(),
            1,
            SharedNoteDraft {
                title: "Saved Draft A".into(),
                body: test_doc("Initial body"),
                attachment_ids: vec![],
                editor_revision: Some(1),
                generation: saved_gen,
            },
        );
        std::thread::sleep(Duration::from_millis(80));

        let final_snap = cloud.shared_note_save_snapshot(ACCOUNT, SHARE);
        assert!(!final_snap.saving);
        assert_eq!(final_snap.latest_revision, Some(2));
        assert!(final_snap.conflict.is_none());

        drop(forbid_zombie_put);
        drop(save_once_mock);
        drop(host);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
