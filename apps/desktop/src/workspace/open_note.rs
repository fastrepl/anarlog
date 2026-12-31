mod auto_title;
pub(super) mod brief;
mod event_contacts;
mod export_modal;
mod header;
mod home;
mod meeting_info;
pub(super) mod meeting_records;
mod memo;
mod summary;
mod tab_slide;
mod versions;

pub use meeting_info::Clock;
pub(crate) use summary::{SummaryEvent, SummaryJobs};

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{
    CancellationToken, DocumentId, DocumentSnapshot, Generation, OpenSession, RenameSession,
    RuntimeHandle, SessionId,
};
use futures::FutureExt;
use gpui::{
    AnyElement, AnyView, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    Interpolate, MouseButton, MouseDownEvent, Pixels, Point, Render, SharedString, Stateful,
    Subscription, Task, Window, canvas, div, prelude::*, px, rgb, svg,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use tab_slide::{TabPill, TabSlide};

use super::{
    folder_picker::{FolderPicker, FolderPickerEvent},
    library::{OpenNote, folder_label},
    navigation::Route,
    resource_list,
    templates::{self, Library, Template},
};
use crate::ui::a11y::Accessible;
use crate::{
    application::toasts,
    chat::note_width,
    contracts::{EditorEvent, EditorInit, LaneContext, MeetingIntent, WorkspaceEvent},
    editor::{
        EditorPane, EditorReadOnlyLocks, EditorReadOnlyReason, WATCH_NOTICE_DELAY,
        WATCH_RETRY_DELAYS,
        find::{FindBar, FindTarget},
        holds::{EditorRevisions, NoteHolds},
        menu::EditorRequest,
        persistence::Flush,
        title::first_line_title,
        transcript::{TranscriptEvent, TranscriptView},
    },
    meeting::{
        MeetingServices,
        live::{LiveState, SessionMode},
        player_view::PlayerView,
        upload::{self, Job, UploadEvent, Uploads},
        widgets::spinner,
    },
    product::{
        account,
        cloud::shared_view::parse_attachments,
        sharing::{
            self, SharePopover, SharePopoverEvent, SharingCloud,
            attachments::{
                SessionShareAttachment, add_shared_attachment_ids,
                match_shared_attachments_to_local,
            },
            comments::{
                CommentsController, CommentsEvent, CommentsPopover, CommentsPopoverEvent,
                ManagedShareSnapshotInput, ReconciliationOutcome, WebEditBase, anchor_comments,
            },
            shared_note::{SharedNotesSynced, canonicalize_shared_note_document},
        },
        trial,
    },
    ui::{
        components::floating,
        input::{InputEvent, TextInput},
        text::TextBuffer,
        theme::{Theme, radius, theme},
    },
};
use export_modal::{ExportEvent, ExportModal};
use meeting_info::{MeetingInfo, MeetingInfoEvent};

#[derive(Default)]
enum NoteLoadPhase {
    #[default]
    Idle,
    Opening {
        session: SessionId,
        generation: Generation,
        cancel: CancellationToken,
    },
}

impl NoteLoadPhase {
    fn is_opening(&self) -> bool {
        matches!(self, Self::Opening { .. })
    }

    fn cancel(&mut self) {
        if let Self::Opening { cancel, .. } = std::mem::take(self) {
            cancel.cancel();
        }
    }

    fn matches(&self, generation: Generation) -> bool {
        matches!(self, Self::Opening { generation: current, .. } if *current == generation)
    }
}

#[derive(Default)]
pub(super) enum RenameState {
    #[default]
    Idle,
    Saving {
        generation: u64,
        pending_rerun: bool,
        waiters: Vec<futures::channel::oneshot::Sender<desktop_runtime::Result<()>>>,
        failed: Option<TitleFailure>,
    },
    Failed(TitleFailure),
    Reloading {
        generation: u64,
        cancel: CancellationToken,
        draft: TitleDraft,
        waiters: Vec<futures::channel::oneshot::Sender<desktop_runtime::Result<()>>>,
        failed: Option<TitleFailure>,
    },
}

pub(super) struct TitleDraft {
    text: String,
    marked: Option<Range<usize>>,
}

#[derive(Clone)]
pub(super) struct TitleFailure {
    source: Option<DocumentId>,
    unavailable: bool,
}

impl RenameState {
    fn is_saving(&self) -> bool {
        matches!(self, Self::Saving { .. })
    }

    fn is_reloading(&self) -> bool {
        matches!(self, Self::Reloading { .. })
    }

    fn failure(&self) -> Option<&TitleFailure> {
        match self {
            Self::Failed(failure)
            | Self::Reloading {
                failed: Some(failure),
                ..
            } => Some(failure),
            _ => None,
        }
    }

    fn replaces(&self, title: &TextBuffer) -> bool {
        matches!(self, Self::Reloading { draft, .. }
            if title.text == draft.text
                && (title.marked.is_none() || title.marked == draft.marked))
    }

    fn retried(&self) -> Option<&TitleFailure> {
        match self {
            Self::Saving { failed, .. } => failed.as_ref(),
            _ => self.failure(),
        }
    }

    fn is_failed(&self) -> bool {
        self.failure().is_some()
    }

    fn is_unavailable(&self) -> bool {
        self.failure().is_some_and(|failure| failure.unavailable)
    }

    fn matches(&self, generation: u64) -> bool {
        matches!(
            self,
            Self::Saving { generation: current, .. } | Self::Reloading { generation: current, .. }
                if *current == generation
        )
    }
}

pub struct NoteView {
    runtime: RuntimeHandle,
    title: Entity<TextInput>,
    typing_title: bool,
    current: Option<Arc<OpenSession>>,
    content: Option<AnyView>,
    message: String,
    message_locale: &'static str,
    load_phase: NoteLoadPhase,
    load_generation: Generation,
    rename_state: RenameState,
    rename_generation: u64,
    unstored: bool,
    title_actions: [FocusHandle; 3],
    first_title: Option<Arc<str>>,
    newer_session: Option<(Arc<OpenSession>, Arc<OpenSession>)>,
    named_refresh: Option<Arc<str>>,
    mode: SessionMode,
    starting: bool,
    stopped: bool,
    live_hover: LiveHover,
    live_focus: FocusHandle,
    audio: Option<PathBuf>,
    audio_task: Option<Task<()>>,
    batch: Option<Job>,
    retrying: bool,
    menu_note_content: bool,
    transcript_events: Vec<Subscription>,
    transcript_state: (bool, bool),
    player: Option<Entity<PlayerView>>,
    menu: bool,
    menu_index: Option<usize>,
    menu_focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    details: Details,
    view: Option<NoteTab>,
    removing_summary: Option<Arc<str>>,
    summary_removals: HashSet<Arc<str>>,
    tab_slide: Option<TabSlide>,
    tab_room: Rc<Cell<(Pixels, Pixels)>>,
    summary_editors: HashMap<DocumentId, SummaryEditor>,
    summary_locks: EditorReadOnlyLocks,
    transcript: Option<Entity<TranscriptView>>,
    details_task: Option<Task<()>>,
    details_resume: Arc<Notify>,
    details_pending: bool,
    details_failed: bool,
    keep_open: bool,
    reopen_task: Option<Task<()>>,
    details_notice: bool,
    share: Option<(SessionId, Entity<SharePopover>, Subscription)>,
    share_comments: Option<(SessionId, String, Entity<CommentsController>, Subscription)>,
    published_share_summary_id: Option<DocumentId>,
    published_share_key: Option<(String, u64)>,
    deferred_share_reconciliation: Option<SessionId>,
    comments_open: bool,
    comments_popover: Option<(Entity<CommentsPopover>, Subscription)>,
    share_lookup_cancel: CancellationToken,
    model: Option<summary::ModelState>,
    picker: Option<summary::TemplatePicker>,
    templates: Arc<Library>,
    templates_cancel: CancellationToken,
    memo_template: Option<(SessionId, Arc<str>)>,
    memo_saved: Option<Subscription>,
    edited_notes: HashSet<SessionId>,
    folder_picker: Entity<FolderPicker>,
    folder_open: bool,
    home: home::HomeState,
    clock: Clock,
    day: Option<chrono::NaiveDate>,
    floating_bar_enabled: bool,
    full_width: bool,
    always_on_top: Option<bool>,
    meeting_info: Option<(Entity<MeetingInfo>, Subscription)>,
    window: gpui::AnyWindowHandle,
    menu_bounds: Option<gpui::Bounds<Pixels>>,
    metadata_bounds: Rc<Cell<gpui::Bounds<Pixels>>>,
    export: Option<(Entity<ExportModal>, Subscription)>,
    tab_menu: Option<(Point<Pixels>, TabMenu, bool)>,
    tab_held: Option<Subscription>,
    pending_edits: Entity<super::edit_review::PendingEdits>,
    versions: versions::Versions,
    standalone: bool,
    title_bar: Option<AnyView>,
    find: Entity<FindBar>,
    brief: Option<Arc<brief::Brief>>,
    brief_job: brief::BriefJob,
    automation_client: Option<super::automation_runner::AutomationClient>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct LiveHover {
    stop: bool,
    transcript: bool,
    open: bool,
    shown: bool,
    dismissed: bool,
    task: Option<Task<()>>,
}

struct SummaryEditor {
    editor: Entity<EditorPane>,
    heading: Option<String>,
    retitled: bool,
    applied_save_seq: u64,
    conflict: bool,
    _subscriptions: [Subscription; 3],
}

#[derive(Clone, Debug, PartialEq)]
enum TabMenu {
    Memo,
    Summary(Arc<str>),
}

impl EventEmitter<WorkspaceEvent> for NoteView {}
impl EventEmitter<EditorEvent> for NoteView {}
impl EventEmitter<EditorRequest> for NoteView {}

#[derive(Clone)]
pub enum NoteEvent {
    Opened(Arc<OpenSession>),
    Failed,
    TitleUpdated(Arc<OpenSession>),
    RenameFailed,
    Request(OpenNote),
    OpenTemplates,
    Open(Route),
    OpenFloatingPanel,
    OpenReview(Arc<str>),
}

impl EventEmitter<NoteEvent> for NoteView {}

#[derive(Default)]
struct Details {
    metadata: meeting_info::Metadata,
    title: Option<Arc<str>>,
    folder_path: Arc<str>,
    folder_id: Option<Arc<str>>,
    memo: (String, String),
    event_ended: bool,
    has_transcript: bool,
    awaits_retry: bool,
    summaries: Vec<DocumentSnapshot>,
    unstored: HashSet<Arc<str>>,
    summary_meta: HashMap<Arc<str>, (Arc<str>, Arc<str>)>,
    event_text: String,
    participants: usize,
    is_welcome: Option<bool>,
    lock_row: Option<(&'static str, &'static str, bool)>,
    home: home::Home,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum NoteTab {
    Summary(Arc<str>),
    Memos,
    Transcript,
}

fn value_has_non_empty_text(node: &Value) -> bool {
    node.get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
        || node
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|children| children.iter().any(value_has_non_empty_text))
}

fn snapshot_has_content(snapshot: &DocumentSnapshot) -> bool {
    if snapshot.body_format.as_ref() == "prosemirror_json" {
        serde_json::from_str::<Value>(snapshot.body.as_ref())
            .is_ok_and(|doc| value_has_non_empty_text(&doc))
    } else {
        !snapshot.body.trim().is_empty()
    }
}

fn note_tabs(summaries: &[Arc<str>], transcript: bool) -> Vec<NoteTab> {
    let mut tabs: Vec<NoteTab> = summaries.iter().cloned().map(NoteTab::Summary).collect();
    tabs.push(NoteTab::Memos);
    if transcript {
        tabs.push(NoteTab::Transcript);
    }
    tabs
}

fn current_tab(chosen: Option<&NoteTab>, live: bool, tabs: &[NoteTab]) -> NoteTab {
    let first_summary = tabs
        .iter()
        .find(|tab| matches!(tab, NoteTab::Summary(_)))
        .cloned();
    match chosen {
        Some(tab) if tabs.contains(tab) => tab.clone(),
        Some(NoteTab::Summary(_)) if !live => first_summary.unwrap_or(NoteTab::Memos),
        Some(_) => NoteTab::Memos,
        None if live => NoteTab::Memos,
        None => first_summary.unwrap_or(NoteTab::Memos),
    }
}

fn summary_ids(details: &[Value], session: &SessionId, transcript_done: bool) -> Vec<Arc<str>> {
    let placeholder = |row: &Value| {
        row["kind"] == "summary"
            && row["template_id"] == ""
            && row["body"] == ""
            && row["title"] == "Summary"
            && row["created_at"] == row["updated_at"]
            && row["generation_metadata_json"] == "{}"
    };
    let ids: Vec<Arc<str>> = details
        .iter()
        .filter(|row| !placeholder(row) || details.iter().all(&placeholder))
        .filter_map(|row| row["id"].as_str().map(Into::into))
        .collect();
    if ids.is_empty() && transcript_done {
        vec![format!("summary:{}", session.0).into()]
    } else {
        ids
    }
}

fn summary_written(document: &DocumentSnapshot) -> bool {
    if document.body_format.as_ref() == "markdown" {
        !document.body.trim().is_empty()
    } else {
        first_line_title(&document.body).is_some()
    }
}

pub(crate) fn summary_unwritten(body_format: &str, body: &str) -> bool {
    body_format == "prosemirror_json"
        && serde_json::from_str::<Value>(body)
            .is_ok_and(|body| body == json!({"type": "doc", "content": []}))
}

pub(crate) fn summary_has_content(body: &str, title: &str) -> bool {
    const TEXT_CONTAINER_TYPES: &[&str] = &[
        "doc",
        "heading",
        "paragraph",
        "text",
        "codeBlock",
        "blockquote",
        "bulletList",
        "orderedList",
        "listItem",
    ];
    fn collect_text(node: &Value) -> String {
        let own = node["text"].as_str().unwrap_or_default();
        let children = node["content"]
            .as_array()
            .map(|children| children.iter().map(collect_text).collect::<String>())
            .unwrap_or_default();
        format!("{own}{children}")
    }
    fn has_meaningful_content(node: &Value) -> bool {
        if node["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
        {
            return true;
        }
        let Some(node_type) = node["type"].as_str() else {
            return true;
        };
        if !TEXT_CONTAINER_TYPES.contains(&node_type) {
            return true;
        }
        node["content"]
            .as_array()
            .is_some_and(|children| children.iter().any(has_meaningful_content))
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    if !trimmed.starts_with('{') {
        return true;
    }
    let Ok(doc) = serde_json::from_str::<Value>(trimmed) else {
        return true;
    };
    if !doc.is_object() || doc["type"] != "doc" {
        return true;
    }
    let blocks = doc["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let synthesized_title = blocks.first().is_some_and(|first| {
        !title.trim().is_empty()
            && first["type"] == "heading"
            && first["attrs"].as_object().is_some_and(|attrs| {
                attrs.len() == 1 && attrs.get("level").and_then(Value::as_i64) == Some(1)
            })
            && collect_text(first).trim() == title.trim()
            && !first["content"].as_array().is_some_and(|children| {
                children.iter().any(|child| {
                    child["type"] != "text"
                        || child["text"].as_str().is_none_or(|t| t.trim().is_empty())
                        || child["marks"]
                            .as_array()
                            .is_some_and(|marks| !marks.is_empty())
                })
            })
    });
    blocks[usize::from(synthesized_title)..]
        .iter()
        .any(has_meaningful_content)
}

fn summary_document_has_body(mut document: Value, title: &str) -> bool {
    fn blocks(document: &mut Value) -> Option<&mut Vec<Value>> {
        document.get_mut("content")?.as_array_mut()
    }
    if let Some(blocks) = blocks(&mut document)
        && blocks
            .first()
            .is_some_and(|block| block["type"] == "heading")
    {
        blocks.remove(0);
    }
    let title = title.trim();
    if !title.is_empty()
        && first_line_title(&document.to_string()).as_deref() == Some(title)
        && let Some(blocks) = blocks(&mut document)
    {
        blocks.remove(0);
    }
    summary_has_content(&document.to_string(), "")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MenuAction {
    MoveTo,
    Home,
    VersionHistory,
    Listen { start: bool },
    Retranscribe,
    UploadAudio,
    UploadTranscript,
    ShowAudio,
    Export,
    OpenWindow,
    FloatingPanel,
    AlwaysOnTop,
    Delete,
    Lock,
}

struct MenuItem {
    action: MenuAction,
    icon: &'static str,
    label: &'static str,
    disabled: bool,
    checked: bool,
    separator_before: bool,
}

impl MenuItem {
    fn new(action: MenuAction, icon: &'static str, label: &'static str) -> Self {
        Self {
            action,
            icon,
            label,
            disabled: false,
            checked: false,
            separator_before: false,
        }
    }

    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

const DETAILS_FAILED: &str =
    "Couldn't load the latest note details. Reopen this note to try again.";
const DETAILS_INCOMPLETE: &str = "Some details of this note can't be shown.";
const NOTE_UNAVAILABLE: &str = "This note is unavailable.";
const REOPEN_DELAY: Duration = Duration::from_secs(5);
const NOTE_MENU_WIDTH: f32 = 224.;
const SUBMENU_GAP: f32 = 4.;

fn menu_row_top(items: &[MenuItem], action: MenuAction) -> Option<Pixels> {
    let index = items.iter().position(|item| item.action == action)?;
    let separator = |item: &MenuItem| if item.separator_before { 9. } else { 0. };
    let above = items[..index]
        .iter()
        .map(|item| separator(item) + 32.)
        .sum::<f32>();
    Some(px(9. + above + separator(&items[index])))
}

fn note_submenu(
    top: Pixels,
    preferred: f32,
    room: Option<Pixels>,
    card: impl IntoElement,
) -> impl IntoElement {
    let menu = gpui::Bounds::new(
        gpui::point(px(-1.), top),
        gpui::size(px(NOTE_MENU_WIDTH), px(0.)),
    );
    let width = room.map_or(px(preferred), |room| room.min(px(preferred)));
    div().absolute().top_0().left_0().child(
        gpui::anchored()
            .position_mode(gpui::AnchoredPositionMode::Local)
            .attach(menu, gpui::Anchor::TopRight)
            .anchor(gpui::Anchor::TopLeft)
            .offset(gpui::point(px(SUBMENU_GAP), px(0.)))
            .child(div().w(width).child(card)),
    )
}

fn menu_rows(groups: Vec<Vec<MenuItem>>) -> Vec<MenuItem> {
    let mut rows = Vec::new();
    for group in groups.into_iter().filter(|group| !group.is_empty()) {
        let separator = !rows.is_empty();
        for (index, mut item) in group.into_iter().enumerate() {
            item.separator_before = separator && index == 0;
            rows.push(item);
        }
    }
    rows
}

fn stored_markdown(body: &str, format: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if format == "markdown" || !trimmed.starts_with('{') {
        return trimmed.to_owned();
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .map(|document| document_markdown(&document))
        .unwrap_or_default()
}

fn document_markdown(document: &Value) -> String {
    anlg_tiptap::tiptap_json_to_md(document)
        .map(|markdown| markdown.trim().to_owned())
        .unwrap_or_default()
}

fn adjacent_tab(tabs: &[NoteTab], current: &NoteTab, forward: bool) -> Option<NoteTab> {
    let index = tabs.iter().position(|tab| tab == current)?;
    let next = if forward {
        (index + 1) % tabs.len()
    } else {
        (index + tabs.len() - 1) % tabs.len()
    };
    tabs.get(next).cloned()
}

fn confirm_published_summary_id(
    cache_row: &Value,
    journal_row: Option<&Value>,
    summary_rows: &[Value],
    attachment_rows: &[Value],
    previous_key: Option<&(String, u64)>,
    previous_summary_id: Option<&DocumentId>,
) -> Option<DocumentId> {
    let share_id = cache_row["share_id"].as_str()?;
    let content_revision = cache_row["content_revision"].as_u64()?;

    if let Some(journal) = journal_row
        .and_then(|row| row["value_json"].as_str())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        && journal["share_id"].as_str() == Some(share_id)
        && journal["revision"].as_u64() == Some(content_revision)
        && let Some(recorded_id) = journal["summary_id"].as_str()
    {
        return summary_rows
            .iter()
            .any(|row| row["id"].as_str() == Some(recorded_id))
            .then(|| DocumentId(recorded_id.into()));
    }

    if previous_key.is_some_and(|(sh, rev)| sh == share_id && *rev == content_revision)
        && let Some(prev_id) = previous_summary_id
        && summary_rows
            .iter()
            .any(|row| row["id"].as_str() == Some(prev_id.0.as_ref()))
    {
        return Some(prev_id.clone());
    }

    let primary = summary_rows.first()?;
    let primary_id = primary["id"].as_str()?;
    let published_body: Value = serde_json::from_str(cache_row["body_json"].as_str()?).ok()?;
    let published_attachments: Vec<Value> = cache_row["attachments_json"]
        .as_str()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let allowed_attachment_ids: Vec<String> = published_attachments
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    let local_body_raw = primary["body"].as_str()?;
    let local_doc: Value = match primary["body_format"].as_str().unwrap_or_default() {
        "prosemirror_json" => serde_json::from_str(local_body_raw).ok()?,
        "markdown" => anlg_tiptap::md_to_tiptap_json(local_body_raw).ok()?,
        _ => return None,
    };
    let local_attachments: Vec<SessionShareAttachment> = attachment_rows
        .iter()
        .filter_map(|row| {
            Some(SessionShareAttachment {
                id: row["id"].as_str()?.to_owned(),
                filename: row["filename"].as_str().unwrap_or_default().to_owned(),
                content_type: row["content_type"].as_str().unwrap_or_default().to_owned(),
                size_bytes: row["size_bytes"]
                    .as_u64()
                    .or_else(|| {
                        row["size_bytes"]
                            .as_i64()
                            .and_then(|value| u64::try_from(value).ok())
                    })
                    .unwrap_or(0),
                sha256: row["sha256"].as_str().unwrap_or_default().to_owned(),
                source_type: row["source_type"].as_str().unwrap_or_default().to_owned(),
                source_id: row["source_id"].as_str().unwrap_or_default().to_owned(),
                cloud_sync_enabled: row["cloud_sync_enabled"].as_i64().unwrap_or(0) == 1
                    || row["cloud_sync_enabled"].as_bool().unwrap_or(false),
                cloud_object_key: row["cloud_object_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                local_present: row["local_availability"].as_str() == Some("present"),
            })
        })
        .collect();
    let projected_local = match parse_attachments(&Value::Array(published_attachments)) {
        Ok(shared_attachments) => {
            let local_to_shared =
                match_shared_attachments_to_local(&local_attachments, &shared_attachments);
            add_shared_attachment_ids(&local_doc, &local_attachments, &local_to_shared)
        }
        Err(_) => local_doc,
    };
    let canonical_local =
        canonicalize_shared_note_document(&projected_local, &allowed_attachment_ids);
    let canonical_published =
        canonicalize_shared_note_document(&published_body, &allowed_attachment_ids);
    (canonical_local == canonical_published).then(|| DocumentId(primary_id.into()))
}

impl NoteView {
    pub fn new(runtime: RuntimeHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let title_placeholder = crate::i18n::t("Untitled", cx);
        let title_label = crate::i18n::t("Session title", cx);
        let title = cx.new(|cx| {
            TextInput::new(title_placeholder, cx)
                .inline()
                .breadcrumb()
                .multiline()
                .rows(1, Some(4))
                .label(title_label)
        });
        let input = cx.subscribe_in(&title, window, |this, _, event, window, cx| {
            match event {
                InputEvent::Submitted => {
                    if this.summary_locks.is_empty() && !this.versions.is_restoring_title() {
                        this.rename(cx);
                    }
                    window.blur(cx);
                }
                InputEvent::Rejected => this.report((
                    "Title input is limited to 4096 bytes.".into(),
                    crate::i18n::SOURCE_LOCALE,
                )),
                InputEvent::Changed => {
                    if let Some(session_id) = this.current.as_ref().map(|s| s.summary.id.clone()) {
                        EditorRevisions::record_title_edit(&session_id, cx);
                    }
                    this.typing_title |=
                        this.has_unsaved_title(cx) || this.title.read(cx).buffer.marked.is_some();
                }
            }
            cx.notify();
        });
        let blur = cx.on_blur(&title.focus_handle(cx), window, |this, window, cx| {
            if !trial::interrupted(&this.title, window, cx)
                && !this
                    .shown_title_actions()
                    .iter()
                    .any(|action| action.is_focused(window))
            {
                this.leave_title(cx);
            }
        });
        let deactivated = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && trial::covers(&this.title, window, cx) {
                this.leave_title(cx);
            }
        });
        let uploads = Uploads::global(cx);
        let summary_jobs = summary::SummaryJobs::global(cx);
        let mut subscriptions = vec![
            input,
            blur,
            deactivated,
            cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
                let placeholder = crate::i18n::t("Untitled", cx);
                this.title.update(cx, |input, cx| {
                    input.set_placeholder(placeholder);
                    cx.notify();
                });
                cx.notify();
            }),
            cx.observe_global::<MeetingServices>(|this, cx| this.load_audio(cx)),
            cx.observe_global::<NoteHolds>(|this, cx| this.hold_title(cx)),
            cx.observe_global::<super::automation_runner::PreparingBrief>(|_, cx| cx.notify()),
            cx.observe_global::<crate::application::lock::AppLock>(|this, cx| {
                this.sync_opened_meeting(cx)
            }),
            cx.observe_self(|this, cx| this.sync_opened_meeting(cx)),
            cx.on_release({
                let view = cx.entity_id();
                move |_, cx| super::automation_runner::OpenedMeetings::set(view, None, cx)
            }),
            cx.observe_global::<account::Account>(|this, cx| {
                this.load_active_share(cx);
                this.sync_opened_meeting(cx);
            }),
            cx.observe_global::<SharedNotesSynced>(|this, cx| this.load_active_share(cx)),
            cx.observe(&uploads, |this, _, cx| this.sync_batch(cx)),
            cx.subscribe(&uploads, |this, _, event, cx| match event {
                UploadEvent::AudioChanged(session) => {
                    if this.current.as_ref().map(|current| &current.summary.id) == Some(session) {
                        this.load_audio(cx);
                    }
                }
                UploadEvent::Transcribed(session) => this.transcribed(session.clone(), cx),
            }),
            cx.observe(&summary_jobs, |_, _, cx| cx.notify()),
            cx.subscribe(&summary_jobs, |this, _, event, cx| match event {
                summary::SummaryEvent::AutoStarted(session) => {
                    if this.session_id() == Some(session)
                        && !this.stopped
                        && this.view != Some(NoteTab::Transcript)
                    {
                        this.view = None;
                        this.removing_summary = None;
                        this.close_kept_version(cx);
                        cx.notify();
                    }
                }
                summary::SummaryEvent::Completed {
                    session,
                    document,
                    named_title,
                    ..
                } => {
                    if this.session_id() == Some(session) {
                        if this
                            .summary_editors
                            .get(document)
                            .is_some_and(|summary| !summary.editor.read(cx).is_dirty())
                        {
                            this.summary_editors.remove(document);
                        }
                        if named_title.is_some() {
                            this.refresh_session(named_title.clone(), cx);
                        }
                        cx.notify();
                    }
                }
            }),
        ];
        if let Some(live) = LiveState::global(cx) {
            subscriptions.push(cx.observe(&live, |this, _, cx| this.live_changed(cx)));
        }
        let folder_picker =
            cx.new(|cx| FolderPicker::new(runtime.clone(), floating::panel_radius(), cx));
        subscriptions.push(cx.subscribe_in(
            &folder_picker,
            window,
            |this, _, event, window, cx| this.folder_picked(event, window, cx),
        ));
        let pending_edits = cx.new(|cx| super::edit_review::PendingEdits::new(runtime.clone(), cx));
        subscriptions.push(cx.subscribe(
            &pending_edits,
            |_, _, event: &super::edit_review::OpenReview, cx| {
                cx.emit(NoteEvent::OpenReview(event.0.clone()))
            },
        ));
        let templates_cancel = CancellationToken::new();
        resource_list::follow(
            &runtime,
            templates::LIBRARY_SQL,
            templates_cancel.clone(),
            cx,
            |this, rows, cx| {
                if let Ok(rows) = rows {
                    this.templates = Arc::new(templates::decode_library(&rows));
                    cx.notify();
                }
            },
        );
        Self {
            runtime,
            title,
            typing_title: false,
            current: None,
            content: None,
            message: "Select a note from your local library.".into(),
            load_phase: NoteLoadPhase::Idle,
            load_generation: Generation::default(),
            message_locale: crate::i18n::SOURCE_LOCALE,
            rename_state: RenameState::Idle,
            rename_generation: 0,
            unstored: false,
            title_actions: std::array::from_fn(|_| cx.focus_handle()),
            first_title: None,
            newer_session: None,
            named_refresh: None,
            mode: SessionMode::Inactive,
            starting: false,
            stopped: false,
            live_hover: LiveHover::default(),
            live_focus: cx.focus_handle().tab_stop(true),
            audio: None,
            audio_task: None,
            batch: None,
            retrying: false,
            menu_note_content: false,
            transcript_events: Vec::new(),
            transcript_state: (false, false),
            player: None,
            menu: false,
            menu_index: None,
            menu_focus: cx.focus_handle(),
            return_focus: None,
            details: Details::default(),
            view: None,
            removing_summary: None,
            summary_removals: HashSet::new(),
            tab_slide: None,
            tab_room: Rc::default(),
            summary_editors: HashMap::new(),
            summary_locks: EditorReadOnlyLocks::empty(),
            transcript: None,
            details_task: None,
            details_resume: Arc::default(),
            details_pending: false,
            details_failed: false,
            keep_open: false,
            reopen_task: None,
            details_notice: false,
            share: None,
            share_comments: None,
            published_share_summary_id: None,
            published_share_key: None,
            deferred_share_reconciliation: None,
            comments_open: false,
            comments_popover: None,
            share_lookup_cancel: CancellationToken::new(),
            model: None,
            picker: None,
            templates: Arc::default(),
            templates_cancel,
            memo_template: None,
            memo_saved: None,
            edited_notes: HashSet::new(),
            folder_picker,
            folder_open: false,
            home: Default::default(),
            clock: Clock::default(),
            day: None,
            floating_bar_enabled: true,
            full_width: false,
            always_on_top: None,
            meeting_info: None,
            window: window.window_handle(),
            menu_bounds: None,
            metadata_bounds: Rc::default(),
            export: None,
            tab_menu: None,
            tab_held: None,
            pending_edits,
            versions: Default::default(),
            standalone: false,
            title_bar: None,
            find: cx.new(FindBar::new),
            brief: None,
            brief_job: brief::BriefJob::default(),
            automation_client: None,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn set_automation_client(
        &mut self,
        client: Option<super::automation_runner::AutomationClient>,
    ) {
        self.automation_client = client;
    }

    pub fn set_standalone(&mut self, main: Option<&Entity<Self>>, cx: &mut Context<Self>) {
        self.standalone = true;
        if let Some(main) = main {
            self.clock = main.read(cx).clock;
            self.full_width = main.read(cx).full_width;
            self._subscriptions.push(cx.observe(main, |this, main, cx| {
                this.set_clock(main.read(cx).clock, cx);
                this.set_full_width(main.read(cx).full_width, cx);
                this.follow_day(cx);
            }));
        }
    }

    pub(super) fn set_title_bar(&mut self, leading: AnyView) {
        self.title_bar = Some(leading);
    }

    fn toggle_share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        if self.share.take().is_some() {
            cx.notify();
            return;
        }
        let runtime = self.runtime.clone();
        let popover = cx.new(|cx| SharePopover::new(session.clone(), runtime, window, cx));
        let subscription = cx.subscribe(&popover, |this, _, event, cx| {
            this.share = None;
            if let SharePopoverEvent::Open(route) = event {
                cx.emit(WorkspaceEvent::Product(route.clone()));
            }
            this.load_active_share(cx);
            cx.notify();
        });
        self.share = Some((session, popover, subscription));
        cx.notify();
    }

    fn toggle_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.share_comments.is_none() {
            return;
        }
        self.comments_open = !self.comments_open;
        if self.comments_open {
            self.ensure_comments_popover(window, cx);
            if let Some((_, _, controller, _)) = &self.share_comments {
                controller.update(cx, |ctrl, cx| ctrl.refresh(cx));
            }
        } else {
            self.comments_popover = None;
        }
        cx.notify();
    }

    fn ensure_comments_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.comments_open {
            self.comments_popover = None;
            return;
        }
        if self.comments_popover.is_some() {
            return;
        }
        let Some((_, _, controller, _)) = &self.share_comments else {
            return;
        };
        let controller = controller.clone();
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

    fn clear_share_comments(&mut self, cx: &mut Context<Self>) {
        if let Some((_, _, controller, _)) = self.share_comments.take() {
            controller.update(cx, |ctrl, cx| ctrl.detach_editor(cx));
        }
        self.published_share_summary_id = None;
        self.published_share_key = None;
        self.deferred_share_reconciliation = None;
        self.comments_open = false;
        self.comments_popover = None;
    }

    fn attach_share_comments_to_summary(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, controller, _)) = &self.share_comments else {
            return;
        };
        let editor = self
            .published_share_summary_id
            .as_ref()
            .filter(|id| {
                self.details
                    .summaries
                    .iter()
                    .any(|summary| &summary.id == *id)
            })
            .and_then(|id| self.summary_editors.get(id))
            .map(|summary| summary.editor.clone());
        match editor {
            Some(editor) => controller.update(cx, |ctrl, cx| ctrl.attach_editor(&editor, cx)),
            None => controller.update(cx, |ctrl, cx| ctrl.detach_editor(cx)),
        }
    }

    fn load_active_share(&mut self, cx: &mut Context<Self>) {
        self.share_lookup_cancel.cancel();
        let Some(session_id) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            self.clear_share_comments(cx);
            return;
        };
        let Some(viewer) = account::current(cx).user.map(|u| u.id) else {
            self.clear_share_comments(cx);
            return;
        };
        let cached_managed = sharing::managed(&session_id, cx).map(|m| m.share_id.to_string());
        self.share_lookup_cancel = CancellationToken::new();
        let cancel = self.share_lookup_cancel.clone();
        let session_for_sql = session_id.clone();
        let viewer_for_sql = viewer.clone();
        let journal_key = format!("gpui.share.{}.{}", viewer.as_ref(), session_id.0.as_ref());
        let reply = self.runtime.read(cancel.clone(), move |services| async move {
            let cache_rows = services
                .executor
                .execute(
                    "SELECT share_id, workspace_id, content_revision, title, body_json, attachments_json,
                            web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json
                     FROM shared_session_cache
                     WHERE viewer_user_id = ? AND session_id = ? AND manage_access = 1
                     LIMIT 1"
                        .into(),
                    vec![json!(viewer_for_sql), json!(session_for_sql)],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            let journal_rows = services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id = ? LIMIT 1".into(),
                    vec![json!(journal_key)],
                )
                .await
                .unwrap_or_default();
            let summary_rows = services
                .executor
                .execute(
                    "SELECT id, body, body_format
                     FROM session_documents
                     WHERE session_id = ? AND kind IN ('summary', 'template_output') AND deleted_at IS NULL
                     ORDER BY sort_order, id"
                        .into(),
                    vec![json!(session_for_sql)],
                )
                .await
                .unwrap_or_default();
            let attachment_rows = services
                .executor
                .execute(
                    "SELECT
                       attachment.id,
                       attachment.filename,
                       attachment.content_type,
                       attachment.size_bytes,
                       attachment.sha256,
                       attachment.source_type,
                       attachment.source_id,
                       attachment.cloud_sync_enabled,
                       attachment.cloud_object_key,
                       COALESCE(local.availability, 'absent') AS local_availability
                     FROM session_attachments AS attachment
                     LEFT JOIN attachment_local_state AS local
                       ON local.attachment_id = attachment.id
                     WHERE attachment.session_id = ?
                       AND attachment.deleted_at IS NULL
                     ORDER BY attachment.source_type = 'session_audio' DESC,
                       attachment.filename COLLATE NOCASE,
                       attachment.id"
                        .into(),
                    vec![json!(session_for_sql)],
                )
                .await
                .unwrap_or_default();
            Ok((cache_rows, journal_rows, summary_rows, attachment_rows))
        });
        cx.spawn(async move |this, cx| {
            let loaded = match reply {
                Ok(reply) => reply.receive().await.ok(),
                Err(_) => None,
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.current.as_ref().map(|s| &s.summary.id) != Some(&session_id) {
                    return;
                }
                if account::current(cx).user.as_ref().map(|u| u.id.as_ref())
                    != Some(viewer.as_ref())
                {
                    return;
                }
                let (row, journal_row, summary_rows, attachment_rows) = match loaded {
                    Some((cache_rows, journal_rows, summary_rows, attachment_rows)) => (
                        cache_rows.into_iter().next(),
                        journal_rows.into_iter().next(),
                        summary_rows,
                        attachment_rows,
                    ),
                    None => (None, None, Vec::new(), Vec::new()),
                };
                let resolved = if let Some(ref row) = row {
                    row["share_id"]
                        .as_str()
                        .map(|id| (id.to_owned(), row["content_revision"].as_u64()))
                } else {
                    cached_managed.map(|id| (id, None))
                };

                if let Some((share_id, content_revision)) = resolved {
                    let same = this
                        .share_comments
                        .as_ref()
                        .is_some_and(|(sid, sh, _, _)| sid == &session_id && sh == &share_id);
                    if same {
                        if let Some((_, _, controller, _)) = &this.share_comments {
                            controller.update(cx, |ctrl, cx| {
                                ctrl.update_access(true, true, content_revision, cx);
                            });
                        }
                    } else {
                        this.clear_share_comments(cx);
                        let controller = cx.new(|cx| {
                            CommentsController::new(
                                share_id.clone(),
                                true,
                                true,
                                content_revision,
                                cx,
                            )
                        });
                        let sub =
                            cx.subscribe(&controller, |this, _, event: &CommentsEvent, cx| {
                                if matches!(event, CommentsEvent::OpenRequested) {
                                    this.comments_open = true;
                                    cx.notify();
                                }
                            });
                        this.share_comments =
                            Some((session_id.clone(), share_id.clone(), controller, sub));
                        this.comments_popover = None;
                    }

                    let confirmed_summary_id = row.as_ref().and_then(|row| {
                        confirm_published_summary_id(
                            row,
                            journal_row.as_ref(),
                            &summary_rows,
                            &attachment_rows,
                            this.published_share_key.as_ref(),
                            this.published_share_summary_id.as_ref(),
                        )
                    });
                    this.published_share_summary_id = confirmed_summary_id;
                    this.published_share_key = this
                        .published_share_summary_id
                        .as_ref()
                        .map(|_| (share_id.clone(), content_revision.unwrap_or(0)));
                    this.attach_share_comments_to_summary(cx);

                    if let Some(row) = row
                        && let Some(body) = row["body_json"]
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        && let Some(cloud) = cx.try_global::<SharingCloud>().map(|c| c.0.clone())
                    {
                        let web_edit_base = if row["web_edit_base_content_revision"].is_null() {
                            Some(None)
                        } else if let Some(base_rev) =
                            row["web_edit_base_content_revision"].as_u64()
                            && let Some(base_title) = row["web_edit_base_title"].as_str()
                            && let Some(base_body) = row["web_edit_base_body_json"]
                                .as_str()
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        {
                            Some(Some(WebEditBase {
                                content_revision: base_rev,
                                title: base_title.to_owned(),
                                body: base_body,
                            }))
                        } else {
                            None
                        };
                        if let Some(web_edit_base) = web_edit_base {
                            let attachments = row["attachments_json"]
                                .as_str()
                                .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                                .unwrap_or_default();
                            let input = ManagedShareSnapshotInput {
                                account_id: viewer.to_string(),
                                share_id: row["share_id"].as_str().unwrap_or_default().to_owned(),
                                session_id: session_id.0.to_string(),
                                workspace_id: row["workspace_id"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                                content_revision: row["content_revision"]
                                    .as_u64()
                                    .unwrap_or(1)
                                    .max(1),
                                title: row["title"].as_str().unwrap_or_default().to_owned(),
                                body,
                                attachments,
                                web_edit_base,
                            };
                            let reconcile_session = session_id.clone();
                            let reconcile_viewer = viewer.clone();
                            cx.spawn(async move |this, cx| {
                                let outcome = cloud.reconcile_managed_share_snapshot(input).await;
                                let _ = this.update(cx, |this, cx| {
                                    if this.current.as_ref().map(|s| &s.summary.id)
                                        != Some(&reconcile_session)
                                        || account::current(cx).user.as_ref().map(|u| u.id.as_ref())
                                            != Some(reconcile_viewer.as_ref())
                                    {
                                        return;
                                    }
                                    match outcome {
                                        Ok(ReconciliationOutcome::Deferred) => {
                                            this.deferred_share_reconciliation =
                                                Some(reconcile_session);
                                        }
                                        Ok(ReconciliationOutcome::Imported) => {
                                            if this.deferred_share_reconciliation.as_ref()
                                                == Some(&reconcile_session)
                                            {
                                                this.deferred_share_reconciliation = None;
                                            }
                                            this.load_active_share(cx);
                                        }
                                        Ok(_) => {
                                            if this.deferred_share_reconciliation.as_ref()
                                                == Some(&reconcile_session)
                                            {
                                                this.deferred_share_reconciliation = None;
                                            }
                                        }
                                        Err(_) => {}
                                    }
                                });
                            })
                            .detach();
                        }
                    }
                } else {
                    this.clear_share_comments(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn retry_deferred_share_reconciliation(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.deferred_share_reconciliation.as_ref() == Some(session_id) {
            self.deferred_share_reconciliation = None;
            self.load_active_share(cx);
        }
    }

    fn schedule_owner_auto_publish(&self, session_id: SessionId, cx: &mut Context<Self>) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|c| c.0.clone()) else {
            return;
        };
        cloud.schedule_managed_share_auto_publish(session_id, Duration::from_millis(1000));
    }

    pub fn has_unsaved_title(&self, cx: &gpui::App) -> bool {
        self.rename_state.is_saving()
            || self.current.as_ref().is_some_and(|session| {
                self.title.read(cx).buffer.text.as_str() != session.summary.title.as_ref()
            })
    }

    pub fn is_versions_busy(&self) -> bool {
        self.versions.is_busy()
    }

    pub fn save_title(&mut self, cx: &mut Context<Self>) -> Option<Flush> {
        if !self.has_unsaved_title(cx) {
            return None;
        }
        self.rename(cx);
        self.title_flush(cx)
    }

    pub(super) fn save_heading_title(&mut self, cx: &mut Context<Self>) -> Option<Flush> {
        self.apply_saved_summary_headings(false, cx);
        self.save_title(cx)
    }

    fn title_flush(&mut self, cx: &gpui::App) -> Option<Flush> {
        if self.rename_state.is_reloading()
            && !self.rename_state.replaces(&self.title.read(cx).buffer)
        {
            return None;
        }
        let (RenameState::Saving { waiters, .. } | RenameState::Reloading { waiters, .. }) =
            &mut self.rename_state
        else {
            return None;
        };
        let (tx, rx) = futures::channel::oneshot::channel();
        waiters.push(tx);
        Some(rx)
    }

    pub(super) fn resend_first_title(&mut self, id: &SessionId, cx: &mut Context<Self>) -> bool {
        if self.session_id() != Some(id) {
            return false;
        }
        self.unstored = false;
        let Some(first) = &self.first_title else {
            return false;
        };
        if self.rename_state.is_saving()
            || self.is_versions_busy()
            || !self.summary_locks.is_empty()
            || NoteHolds::held(cx, id)
        {
            return true;
        }
        let buffer = &self.title.read(cx).buffer;
        if self.rename_state.is_failed()
            && buffer.marked.is_none()
            && buffer.text.as_str() == first.as_ref()
        {
            self.rename(cx);
        }
        false
    }

    pub fn is_busy(&self) -> bool {
        self.rename_state.is_saving() || self.rename_state.is_reloading() || self.versions.is_busy()
    }

    pub fn can_close(&self, cx: &gpui::App) -> bool {
        !self.is_busy() && !self.has_unsaved_title(cx) && !self.has_unsaved_summary(cx)
    }

    pub(super) fn is_writers_paused_or_closing(&self) -> bool {
        self.summary_locks
            .contains(EditorReadOnlyReason::WritersPaused)
            || self
                .summary_locks
                .contains(EditorReadOnlyReason::WindowClosing)
    }

    fn live_changed(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &self.current else {
            return;
        };
        let mode = LiveState::mode(cx, &session.summary.id);
        let ended = mode == SessionMode::Inactive && self.mode != SessionMode::Inactive;
        let stopped = mode == SessionMode::Finalizing && self.mode == SessionMode::Active;
        if mode != self.mode || mode != SessionMode::Inactive {
            self.mode = mode;
            cx.notify();
        }
        if mode == SessionMode::Active {
            self.stopped = false;
        } else if stopped {
            self.stopped = true;
            self.live_hover = LiveHover::default();
            self.find.update(cx, |find, cx| find.close(cx));
            self.close_kept_version(cx);
            self.view = None;
            self.removing_summary = None;
        }
        if ended {
            self.player = None;
            self.load_audio(cx);
        }
    }

    fn sync_batch(&mut self, cx: &mut Context<Self>) {
        let batch = self.current.as_ref().and_then(|session| {
            Uploads::global(cx)
                .read(cx)
                .job(&session.summary.id)
                .cloned()
        });
        let retrying = self
            .session_id()
            .is_some_and(|session| Uploads::global(cx).read(cx).retrying(session));
        if retrying != self.retrying {
            self.retrying = retrying;
            cx.notify();
        }
        if batch != self.batch {
            if matches!(batch, Some(Job::Running { .. })) {
                self.stopped = false;
            }
            self.batch = batch;
            cx.notify();
        }
    }

    fn load_audio(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(services)) = (&self.current, cx.try_global::<MeetingServices>())
        else {
            return;
        };
        let id = session.summary.id.clone();
        let Ok(reply) = services.capture.audio_path(id.clone()) else {
            return;
        };
        self.audio_task = Some(cx.spawn(async move |this, cx| {
            let path = reply.await.ok().and_then(Result::ok);
            let _ = this.update(cx, |this, cx| {
                if this.session_id() != Some(&id) {
                    return;
                }
                this.audio_task = None;
                cx.notify();
                if this.audio == path {
                    return;
                }
                this.audio = path;
                this.player = None;
                if let Some(transcript) = &this.transcript {
                    let audio = this.audio.clone();
                    transcript.update(cx, |transcript, cx| transcript.set_audio(audio, cx));
                }
            });
        }));
        cx.notify();
    }

    pub fn set_content(
        &mut self,
        session_id: &SessionId,
        content: AnyView,
        cx: &mut Context<Self>,
    ) {
        if self
            .current
            .as_ref()
            .is_some_and(|session| &session.summary.id == session_id)
        {
            if let Ok(editor) = content.clone().downcast::<EditorPane>() {
                let header = self.note_header(false, cx);
                editor.update(cx, |editor, _| editor.set_first_block(header));
                self.adopt_brief_editor(&editor, cx);
                if let Some(service) = editor.read(cx).attachment_service() {
                    for summary in self.summary_editors.values() {
                        summary.editor.update(cx, |summary, cx| {
                            summary.set_attachment_service(service.clone(), cx)
                        });
                    }
                }
            }
            self.memo_saved = content.clone().downcast::<EditorPane>().ok().map(|editor| {
                let session = session_id.clone();
                cx.subscribe(&editor, move |this, _, event: &EditorEvent, cx| {
                    if let EditorEvent::Saved(snapshot) = event {
                        this.text_saved();
                        if session.0.as_ref() != "anarlog-onboarding-demo-v1"
                            && this.details.is_welcome == Some(false)
                            && snapshot_has_content(snapshot)
                            && this.edited_notes.insert(session.clone())
                        {
                            crate::telemetry::track("note_edited", &[("has_content", json!(true))]);
                        }
                        this.memo_saved(&session, cx);
                        this.retry_deferred_share_reconciliation(&session, cx);
                    }
                })
            });
            self.observe_memo(&content, cx);
            self.content = Some(content);
            self.clear_message();
            cx.notify();
        }
    }

    pub fn cancel_open(&mut self) {
        self.load_generation.advance();
        self.load_phase.cancel();
    }

    fn set_rename_state(&mut self, next: RenameState) -> RenameState {
        let previous = std::mem::replace(&mut self.rename_state, next);
        if let RenameState::Reloading { cancel, .. } = &previous
            && !self.rename_state.is_reloading()
        {
            cancel.cancel();
        }
        previous
    }

    fn reset_title_lifecycle(&mut self, waiter_result: impl Fn() -> desktop_runtime::Result<()>) {
        if let RenameState::Saving { waiters, .. } | RenameState::Reloading { waiters, .. } =
            self.set_rename_state(RenameState::Idle)
        {
            resolve_rename_waiters(waiters, waiter_result);
        }
        self.newer_session = None;
        self.named_refresh = None;
        self.unstored = false;
        self.first_title = None;
    }

    pub fn remove_sessions(&mut self, ids: &[SessionId], cx: &mut Context<Self>) {
        let _ = self.cancel_brief(ids, &[], cx);
        if let Some(jobs) = summary::SummaryJobs::try_global(cx) {
            jobs.update(cx, |jobs, cx| jobs.cancel_sessions(ids, cx));
        }
        if matches!(&self.load_phase, NoteLoadPhase::Opening { session, .. } if ids.contains(session))
        {
            self.cancel_open();
        }
        if self
            .current
            .as_ref()
            .is_some_and(|session| ids.contains(&session.summary.id))
        {
            self.reset_title_lifecycle(|| Err(desktop_runtime::ServiceError::Cancelled));
            self.cancel_open();
            self.current = None;
            self.reset_details();
            self.content = None;
            self.message.clear();
            self.title
                .update(cx, |title, cx| title.set_text(String::new(), cx));
            self.hold_title(cx);
            cx.notify();
        }
    }

    fn reset_details(&mut self) {
        self.folder_open = false;
        self.meeting_info = None;
        self.export = None;
        self.tab_menu = None;
        self.details = Details::default();
        self.details_task = None;
        self.details_pending = false;
        self.details_failed = false;
        self.keep_open = false;
        self.reopen_task = None;
        self.details_notice = false;
        self.view = None;
        self.removing_summary = None;
        self.tab_slide = None;
        self.stopped = false;
        self.live_hover = LiveHover::default();
        self.summary_editors.clear();
        self.transcript = None;
        self.transcript_events.clear();
        self.transcript_state = (false, false);
        self.audio = None;
        self.audio_task = None;
        self.player = None;
        self.picker = None;
        self.versions.reset();
        self.brief = None;
        self.share_lookup_cancel.cancel();
        self.share_comments = None;
        self.published_share_summary_id = None;
        self.published_share_key = None;
        self.deferred_share_reconciliation = None;
        self.comments_open = false;
        self.comments_popover = None;
        self.home = Default::default();
    }

    fn restore_title(&mut self, cx: &mut Context<Self>) {
        if self.rename_state.is_saving()
            || self.rename_state.is_reloading()
            || self.load_phase.is_opening()
        {
            return;
        }
        if self.rename_state.is_failed() {
            self.first_title = None;
            self.reload_title(false, cx);
            return;
        }
        if let Some((base, newer)) = self.newer_session.take()
            && self
                .current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &base))
        {
            self.current = Some(newer.clone());
            cx.emit(NoteEvent::TitleUpdated(newer));
        }
        if self.current.is_some() {
            self.show_saved_title(cx);
            self.message.clear();
            self.set_rename_state(RenameState::Idle);
            cx.notify();
        }
    }

    fn leave_title(&mut self, cx: &mut Context<Self>) {
        if self.summary_locks.is_empty() && !self.versions.is_restoring_title() {
            self.rename(cx);
            self.typing_title = false;
            if self.newer_session.is_some() && !self.has_unsaved_title(cx) {
                self.restore_title(cx);
            }
            self.reopen_retitled_summaries(false, cx);
        }
    }

    fn shown_title_actions(&self) -> &[FocusHandle] {
        match self.rename_state.retried() {
            Some(failure) if failure.unavailable => &self.title_actions,
            Some(_) => &self.title_actions[..2],
            None => &[],
        }
    }

    fn step_title_actions(
        &mut self,
        back: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let title = self.title.focus_handle(cx);
        let actions = self.shown_title_actions();
        let next = match actions.iter().position(|action| action.is_focused(window)) {
            Some(0) if back => Some(&title),
            Some(index) if back => actions.get(index - 1),
            Some(index) => actions.get(index + 1),
            None if back
                || !title.is_focused(window)
                || self.title.read(cx).buffer.marked.is_some() =>
            {
                return false;
            }
            None if actions.is_empty() => return false,
            None => actions.first(),
        };
        if let Some(next) = next {
            next.focus(window, cx);
        } else {
            if let Some(transcript) = &self.transcript
                && self.is_transcript_tab_selected()
            {
                transcript.focus_handle(cx).focus(window, cx);
            } else if !crate::ui::input::focus_editor_at_start(window, cx) {
                title.focus(window, cx);
            }
            self.leave_title(cx);
        }
        true
    }

    fn reopen_retitled_summaries(&mut self, renamed_elsewhere: bool, cx: &mut Context<Self>) {
        let title = self.title.read(cx).buffer.text.trim().to_owned();
        self.summary_editors.retain(|_, summary| {
            if summary
                .editor
                .update(cx, |editor, cx| editor.follow_title(&title, cx))
            {
                summary.heading = Some(title.clone());
            }
            let keeps_first_line =
                renamed_elsewhere || summary.editor.read(cx).has_title_below_first_line();
            if keeps_first_line
                && summary.heading.as_ref().is_some_and(|first| {
                    summary
                        .editor
                        .update(cx, |editor, _| editor.keep_first_line(first, &title))
                })
            {
                summary.retitled = false;
                return true;
            }
            let editor = summary.editor.read(cx);
            let dirty = editor.is_dirty();
            let loading = editor.is_loading();
            let current = summary.heading.as_deref() == Some(title.as_str())
                || !dirty
                    && editor.awaits_attachment()
                    && (renamed_elsewhere || editor.has_title(&title));
            if current {
                summary
                    .editor
                    .update(cx, |editor, _| editor.set_title(&title));
            }
            summary.retitled = keeps_first_line && loading && !current;
            current || dirty || summary.retitled
        });
    }

    fn show_saved_title(&mut self, cx: &mut Context<Self>) {
        self.typing_title = false;
        if let Some(session) = &self.current {
            self.title.update(cx, |title, cx| {
                title.set_text(session.summary.title.to_string(), cx)
            });
            self.reopen_retitled_summaries(true, cx);
        }
    }

    fn drop_title_draft(&mut self, cx: &mut Context<Self>) {
        if matches!(&self.rename_state, RenameState::Failed(failure) if failure.unavailable) {
            self.reload_title(true, cx);
        }
    }

    fn reload_title(&mut self, drop_draft: bool, cx: &mut Context<Self>) {
        let Some(session) = &self.current else {
            return;
        };
        let session_id = session.summary.id.clone();
        let title = &self.title.read(cx).buffer;
        let draft = TitleDraft {
            text: title.text.clone(),
            marked: title.marked.clone(),
        };
        self.rename_generation = self.rename_generation.wrapping_add(1);
        let generation = self.rename_generation;
        let cancel = CancellationToken::new();
        let reply = self
            .runtime
            .open_session(session_id.clone(), cancel.clone());
        self.set_rename_state(RenameState::Reloading {
            generation,
            cancel,
            draft,
            waiters: Vec::new(),
            failed: self.rename_state.failure().cloned(),
        });
        self.report(("Loading saved title…".into(), crate::i18n::SOURCE_LOCALE));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                if !this.rename_state.matches(generation) || this.session_id() != Some(&session_id)
                {
                    return;
                }
                let unchanged = this.rename_state.replaces(&this.title.read(cx).buffer);
                let unavailable = !this.unstored
                    && matches!(result, Err(desktop_runtime::ServiceError::Conflict));
                let failure = this.rename_state.failure().cloned();
                let keep_draft = drop_draft && result.is_ok() && failure.is_some();
                let drop_draft = drop_draft && unavailable && unchanged && failure.is_some();
                let next = match failure {
                    Some(_) if drop_draft => {
                        this.show_saved_title(cx);
                        RenameState::Idle
                    }
                    Some(failure) if keep_draft || result.is_err() => {
                        RenameState::Failed(TitleFailure {
                            unavailable,
                            ..failure
                        })
                    }
                    _ => RenameState::Idle,
                };
                let RenameState::Reloading { waiters, .. } = this.set_rename_state(next) else {
                    return;
                };
                let reason = match &result {
                    Err(error) => error.to_string(),
                    Ok(_) if keep_draft => desktop_runtime::ServiceError::Conflict.to_string(),
                    Ok(_) => desktop_runtime::ServiceError::Busy.to_string(),
                };
                match result {
                    Ok(_) if keep_draft => {
                        this.report(title_not_saved(
                            &desktop_runtime::ServiceError::Conflict,
                            cx,
                        ));
                        cx.emit(NoteEvent::RenameFailed);
                    }
                    Ok(session) => {
                        let session = Arc::new(session);
                        this.current = Some(session.clone());
                        if unchanged {
                            this.show_saved_title(cx);
                        }
                        this.newer_session = None;
                        this.message.clear();
                        cx.emit(NoteEvent::TitleUpdated(session));
                    }
                    Err(error) => {
                        this.report(this.title_not_loaded(&error, cx));
                        cx.emit(match &this.current {
                            Some(session) if drop_draft => NoteEvent::TitleUpdated(session.clone()),
                            _ => NoteEvent::RenameFailed,
                        });
                    }
                }
                let unsaved = this.has_unsaved_title(cx);
                resolve_rename_waiters(waiters, || match unsaved {
                    true => Err(desktop_runtime::ServiceError::Failed(
                        reason.as_str().into(),
                    )),
                    false => Ok(()),
                });
                this.settle_named_refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn report(&mut self, (message, locale): (String, &'static str)) {
        self.message = message;
        self.message_locale = locale;
    }

    fn clear_message(&mut self) {
        if !self.rename_state.is_failed() {
            self.message.clear();
        }
    }

    fn title_not_loaded(
        &self,
        error: &desktop_runtime::ServiceError,
        cx: &gpui::App,
    ) -> (String, &'static str) {
        if self.rename_state.is_unavailable() {
            return title_unavailable(cx);
        }
        if matches!(error, desktop_runtime::ServiceError::Conflict) {
            return crate::i18n::tf_resolved(NOTE_UNAVAILABLE, &[], cx);
        }
        if !self.rename_state.is_failed() {
            return crate::i18n::tf_resolved(DETAILS_FAILED, &[], cx);
        }
        crate::i18n::tf_resolved(
            "Couldn't load the saved title. {restore} will replace what you typed with the saved title.",
            &[("restore", crate::i18n::t("Restore", cx))],
            cx,
        )
    }

    pub fn open(&mut self, id: SessionId, cx: &mut Context<Self>) {
        if self.versions.is_busy() {
            self.report((
                "Finish resolving or restoring this note before changing notes.".into(),
                crate::i18n::SOURCE_LOCALE,
            ));
            cx.notify();
            return;
        }
        if self.has_unsaved_title(cx) {
            self.report((
                "Save or restore your title before changing notes.".into(),
                crate::i18n::SOURCE_LOCALE,
            ));
            cx.notify();
            return;
        }
        if self.has_unsaved_summary(cx) {
            self.report((
                "Save or restore your summary edits before changing notes.".into(),
                crate::i18n::SOURCE_LOCALE,
            ));
            cx.notify();
            return;
        }
        self.drop_meeting_info();
        self.load_phase.cancel();
        let generation = self.load_generation.advance();
        let cancel = CancellationToken::new();
        let reply = self.runtime.open_session(id.clone(), cancel.clone());
        self.load_phase = NoteLoadPhase::Opening {
            session: id,
            generation,
            cancel,
        };
        self.message.clear();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                if !this.load_phase.matches(generation) {
                    return;
                }
                this.load_phase = NoteLoadPhase::Idle;
                match result {
                    Ok(session) => {
                        if this.has_unsaved_title(cx)
                            || this.has_unsaved_summary(cx)
                            || this.versions.is_busy()
                        {
                            this.report((
                                "The note changed while opening another. Save or restore it first."
                                    .into(),
                                crate::i18n::SOURCE_LOCALE,
                            ));
                            cx.emit(NoteEvent::Failed);
                            cx.notify();
                        } else {
                            this.show(session, cx);
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "note could not be opened");
                        cx.emit(NoteEvent::Failed);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn show(&mut self, session: OpenSession, cx: &mut Context<Self>) {
        self.reset_title_lifecycle(|| Err(desktop_runtime::ServiceError::Cancelled));
        self.typing_title = false;
        self.cancel_open();
        self.find.update(cx, |find, cx| find.close(cx));
        self.content = None;
        self.menu = false;
        self.reset_details();
        self.details.folder_path = session.summary.folder_path.clone();
        self.watch_details(session.summary.id.clone(), cx);
        self.watch_conflicts(session.summary.id.clone(), cx);
        let session = Arc::new(session);
        cx.emit(NoteEvent::Opened(session.clone()));
        cx.emit(WorkspaceEvent::OpenEditor {
            session_id: session.summary.id.clone(),
            document: session
                .note
                .clone()
                .unwrap_or_else(|| DocumentSnapshot::unsaved_note(session.summary.id.clone())),
        });
        self.title.update(cx, |title, cx| {
            title.set_text(session.summary.title.to_string(), cx)
        });
        self.message.clear();
        self.mode = LiveState::mode(cx, &session.summary.id);
        self.starting = false;
        self.stopped = self.mode == SessionMode::Finalizing;
        let id = session.summary.id.0.clone();
        self.pending_edits
            .update(cx, |banner, cx| banner.set_session(Some(id), cx));
        self.unstored = session
            .note
            .as_ref()
            .is_some_and(DocumentSnapshot::awaits_first_store);
        self.current = Some(session);
        self.hold_title(cx);
        self.sync_batch(cx);
        self.load_audio(cx);
        self.load_model(cx);
        self.load_brief(cx);
        self.load_active_share(cx);
        cx.notify();
    }

    pub(super) fn set_stored(&mut self, id: &SessionId) {
        if self.session_id() == Some(id) {
            self.unstored = false;
        }
    }

    pub(super) fn set_starting(&mut self, starting: bool, cx: &mut Context<Self>) {
        self.starting = starting;
        cx.notify();
    }

    fn load_model(&mut self, cx: &mut Context<Self>) {
        let Ok(reply) = summary::load_model(&self.runtime) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Ok(model) = reply.receive().await {
                let _ = this.update(cx, |this, cx| {
                    this.model = Some(model);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn watch_details(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.details_task = None;
        self.details_pending = true;
        let runtime = self.runtime.clone();
        let resume = self.details_resume.clone();
        let query = format!(
            "SELECT s.*,
               (SELECT title FROM sessions WHERE id = s.id) AS title,
               (SELECT f.id FROM folders f WHERE f.path = s.folder_path AND f.deleted_at IS NULL
                 LIMIT 1) AS folder_id,
               EXISTS (SELECT 1 FROM transcripts t WHERE t.session_id = s.id AND t.deleted_at IS NULL
                 AND CASE WHEN json_valid(t.words_json) THEN json_array_length(t.words_json) ELSE 0 END > 0
               ) AS has_transcript,
               EXISTS (SELECT 1 FROM app_settings a WHERE a.id = 'capture_retry:' || s.id
               ) AS awaits_retry,
               (SELECT json_object('body', m.body, 'body_format', m.body_format)
                FROM session_documents m WHERE m.session_id = s.id AND m.kind = 'note'
                  AND m.deleted_at IS NULL
                ORDER BY m.id = m.session_id DESC, m.created_at, m.id LIMIT 1
               ) AS memo,
               (SELECT json_group_array(json_object(
                  'id', d.id, 'session_id', d.session_id, 'kind', d.kind, 'title', d.title,
                  'template_id', d.template_id, 'body_format', d.body_format, 'body', d.body,
                  'created_at', d.created_at, 'updated_at', d.updated_at,
                  'generation_metadata_json', d.generation_metadata_json))
                FROM (SELECT * FROM session_documents WHERE session_id = s.id
                  AND kind IN ('summary', 'template_output') AND deleted_at IS NULL
                  ORDER BY sort_order, id) d
               ) AS summaries,
               {home}
             FROM ({info}) s",
            home = home::HOME_SQL,
            info = meeting_info::INFO_QUERY
        );
        self.details_task = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let mut delays = WATCH_RETRY_DELAYS.iter();
            let mut overdue = None;
            loop {
                let _ = resume.notified().now_or_never();
                let opened = async {
                    runtime
                        .follow_query(query.clone(), vec![json!(id)])?
                        .receive()
                        .await
                }
                .await;
                let error = match opened {
                    Err(error) => error,
                    Ok(mut watch) => {
                        let error = loop {
                            let rows = watch.snapshots.borrow_and_update().rows.clone();
                            if let Some(error) = watch
                                .terminal_error()
                                .or_else(|| watch.errors.try_recv().ok())
                            {
                                break Some(error);
                            }
                            let following = watch.follows_changes();
                            if following {
                                delays = WATCH_RETRY_DELAYS.iter();
                                overdue = None;
                            }
                            if this
                                .update(cx, |this, cx| {
                                    this.details_loaded(&id, rows.first(), following, cx)
                                })
                                .is_err()
                            {
                                break None;
                            }
                            if !following {
                                break Some(desktop_runtime::ServiceError::Failed(
                                    "note details are not following changes".into(),
                                ));
                            }
                            if watch.snapshots.changed().await.is_err() {
                                break None;
                            }
                        };
                        let _ = watch.unsubscribe().await;
                        let Some(error) = error else {
                            return;
                        };
                        error
                    }
                };
                tracing::debug!(%error, "note details could not be loaded");
                let retryable = matches!(
                    error,
                    desktop_runtime::ServiceError::Busy | desktop_runtime::ServiceError::Failed(_)
                ) && !desktop_runtime::QueryWatch::opened_oversized(&error);
                let delay = delays.next().filter(|_| retryable);
                let updated = this.update(cx, |this, cx| {
                    this.details_pending = false;
                    this.details_failed = true;
                    this.details_notice |= delay.is_none();
                    cx.notify();
                });
                if updated.is_err() {
                    return;
                }
                if let Some(delay) = delay {
                    if overdue.is_none() {
                        let notice = executor.timer(WATCH_NOTICE_DELAY);
                        let this = this.clone();
                        overdue = Some(cx.spawn(async move |cx| {
                            notice.await;
                            let _ = this.update(cx, |this, cx| {
                                this.details_notice = true;
                                cx.notify();
                            });
                        }));
                    }
                    executor.timer(*delay).await;
                } else if retryable {
                    resume.notified().await;
                } else {
                    return;
                }
            }
        }));
    }

    fn details_loaded(
        &mut self,
        id: &SessionId,
        row: Option<&Value>,
        following: bool,
        cx: &mut Context<Self>,
    ) {
        if self.session_id() != Some(id) {
            return;
        }
        self.details_pending = false;
        self.details_failed &= !following;
        self.details_notice &= !following;
        if let Some(row) = row {
            self.apply_details(row, cx);
            self.follow_stored_title(cx);
            self.attach_share_comments_to_summary(cx);
        }
        cx.notify();
    }

    fn apply_details(&mut self, row: &Value, cx: &gpui::App) {
        let summaries: Vec<Value> = row["summaries"]
            .as_str()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        let stored = |id: &DocumentId| {
            summaries
                .iter()
                .any(|row| row["id"].as_str() == Some(id.0.as_ref()))
        };
        let mut drafts = std::mem::take(&mut self.details.summaries);
        drafts.retain(|summary| {
            !stored(&summary.id)
                && self
                    .summary_editors
                    .get(&summary.id)
                    .is_some_and(|summary| summary.editor.read(cx).is_dirty())
        });
        self.summary_editors
            .retain(|id, _| stored(id) || drafts.iter().any(|draft| draft.id == *id));
        let visible = summary_ids(&summaries, &SessionId("".into()), false);
        let summary_meta = summaries
            .iter()
            .filter_map(|row| {
                let text = |key: &str| Arc::<str>::from(row[key].as_str().unwrap_or_default());
                Some((
                    row["id"].as_str()?.into(),
                    (text("title"), text("template_id")),
                ))
            })
            .chain(drafts.iter().filter_map(|draft| {
                self.details
                    .summary_meta
                    .get_key_value(&draft.id.0)
                    .map(|(id, meta)| (id.clone(), meta.clone()))
            }))
            .collect();
        let event = row["event_json"]
            .as_str()
            .and_then(|event| serde_json::from_str::<Value>(event).ok())
            .unwrap_or_default();
        let memo = row["memo"]
            .as_str()
            .and_then(|memo| serde_json::from_str::<Value>(memo).ok())
            .unwrap_or_default();
        let unstored: HashSet<_> = drafts.iter().map(|draft| draft.id.0.clone()).collect();
        let folder_path: Arc<str> = row["folder_path"].as_str().unwrap_or_default().into();
        let summaries: Vec<DocumentSnapshot> = summaries
            .into_iter()
            .filter(|row| {
                row["id"]
                    .as_str()
                    .is_some_and(|id| visible.iter().any(|visible| visible.as_ref() == id))
            })
            .filter_map(|row| serde_json::from_value(row).ok())
            .chain(drafts)
            .collect();
        self.details = Details {
            metadata: meeting_info::Metadata::from_row(row),
            title: row["title"].as_str().map(Into::into),
            folder_id: row["folder_id"].as_str().map(Into::into),
            folder_path,
            memo: (
                memo["body"].as_str().unwrap_or_default().to_owned(),
                memo["body_format"].as_str().unwrap_or_default().to_owned(),
            ),
            summary_meta,
            event_text: format!(
                "{} {}",
                event["title"].as_str().unwrap_or_default(),
                event["description"].as_str().unwrap_or_default()
            ),
            participants: event["participants"].as_array().map_or(0, Vec::len),
            is_welcome: Some(event["tracking_id"].as_str() == Some("anarlog-onboarding-demo-v1")),
            lock_row: self.details.lock_row,
            home: home::Home::parse(row["home"].as_str()),
            event_ended: row["event_json"]
                .as_str()
                .and_then(|event| serde_json::from_str::<Value>(event).ok())
                .and_then(|event| {
                    chrono::DateTime::parse_from_rfc3339(event["ended_at"].as_str()?).ok()
                })
                .is_some_and(|ended| ended <= chrono::Utc::now()),
            has_transcript: row["has_transcript"].as_i64().unwrap_or(0) != 0
                || row["has_transcript"].as_bool().unwrap_or(false),
            awaits_retry: row["awaits_retry"].as_i64() == Some(1),
            summaries,
            unstored,
        };
    }

    fn tabs(&self) -> Vec<NoteTab> {
        let Some(session) = &self.current else {
            return Vec::new();
        };
        let ids: Vec<Arc<str>> = self
            .details
            .summaries
            .iter()
            .map(|summary| summary.id.0.clone())
            .filter(|id| !self.summary_removals.contains(id))
            .collect();
        let inactive = self.mode == SessionMode::Inactive;
        let ids = if ids.is_empty() && (self.stopped || self.details.has_transcript && inactive) {
            summary_ids(&[], &session.summary.id, true)
        } else {
            ids
        };
        let transcript = self.transcript_state.0
            || self.mode != SessionMode::Active
                && (self.has_recording()
                    || self.details.awaits_retry
                    || self.retrying
                    || !inactive
                    || self.batch.is_some());
        note_tabs(&ids, transcript)
    }

    pub fn session_id(&self) -> Option<&SessionId> {
        self.current.as_ref().map(|session| &session.summary.id)
    }

    fn editors(&self) -> Vec<Entity<EditorPane>> {
        self.content
            .clone()
            .and_then(|content| content.downcast::<EditorPane>().ok())
            .into_iter()
            .chain(
                self.summary_editors
                    .values()
                    .map(|summary| summary.editor.clone()),
            )
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn edit_title_draft(&mut self, title: String, cx: &mut Context<Self>) {
        self.title.update(cx, |input, cx| input.set_text(title, cx));
    }

    #[cfg(test)]
    pub(super) fn open_summary_editor_for_test(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<EditorPane>> {
        if let Some(summary) = self.summary_editors.get(&DocumentId(id.into())) {
            return Some(summary.editor.clone());
        }
        let session = self.current.as_ref()?.clone();
        let document = self
            .details
            .summaries
            .iter()
            .find(|summary| summary.id.0.as_ref() == id)?
            .clone();
        Some(self.open_summary_editor(
            &session.summary.id,
            document,
            session.summary.title.to_string(),
            window,
            cx,
        ))
    }

    #[cfg(test)]
    pub(super) fn memo_editor_for_test(&self) -> Option<Entity<EditorPane>> {
        self.memo_editor()
    }

    pub fn dirty_memo(&self, cx: &gpui::App) -> Option<(SessionId, Entity<EditorPane>)> {
        self.session_id().cloned().zip(
            self.memo_editor()
                .filter(|editor| editor.read(cx).is_dirty()),
        )
    }

    pub fn flush_drafts(
        &mut self,
        ids: &[SessionId],
        dirty_memos: &[(SessionId, Entity<EditorPane>)],
        cx: &mut Context<Self>,
    ) -> Vec<Flush> {
        let mut flushes = Vec::new();
        if self.session_id().is_some_and(|id| ids.contains(id)) && self.versions.is_busy() {
            let (tx, rx) = futures::channel::oneshot::channel();
            let _ = tx.send(Err(desktop_runtime::ServiceError::Busy));
            flushes.push(rx);
            return flushes;
        }
        if let Some(flush) = self.cancel_brief(ids, dirty_memos, cx) {
            flushes.push(flush);
        }
        if !self.session_id().is_some_and(|id| ids.contains(id)) {
            return flushes;
        }
        self.rename(cx);
        flushes.extend(self.title_flush(cx));
        flushes.extend(self.editors().into_iter().filter_map(|editor| {
            editor.update(cx, |editor, _| editor.is_dirty().then(|| editor.flush()))
        }));
        if let Some(transcript) = &self.transcript {
            flushes.extend(transcript.update(cx, |transcript, cx| transcript.flush(false, cx)));
        }
        flushes
    }

    fn apply_saved_summary_headings(&mut self, allow_held: bool, cx: &mut Context<Self>) {
        if !allow_held && self.session_id().is_some_and(|id| NoteHolds::held(cx, id)) {
            return;
        }
        let mut next_title = None;
        for summary in self.summary_editors.values_mut() {
            let Some((save_seq, snapshot)) = summary.editor.read(cx).saved_snapshot() else {
                continue;
            };
            if save_seq <= summary.applied_save_seq {
                continue;
            }
            summary.applied_save_seq = save_seq;
            let heading = first_line_title(&snapshot.body);
            let current = self.current.as_ref().map(|session| &session.summary.title);
            if summary.heading != heading {
                summary.heading = heading.clone();
                if let Some(title) = heading {
                    summary.editor.update(cx, |editor, _| {
                        editor.set_title(&title);
                        if current.is_some_and(|current| current.as_ref() != title) {
                            editor.forget_replaced_titles();
                        }
                    });
                    next_title = Some((title, snapshot.id));
                }
            } else if let (Some(first), Some(title)) = (heading, current) {
                summary
                    .editor
                    .update(cx, |editor, _| editor.keep_first_line(&first, title));
            }
        }
        if let Some((title, source)) = next_title
            && let Some(session_id) = self
                .current
                .as_ref()
                .filter(|session| session.summary.title.as_ref() != title)
                .map(|session| session.summary.id.clone())
        {
            EditorRevisions::record_title_edit(&session_id, cx);
            self.title.update(cx, |input, cx| input.set_text(title, cx));
            self.reopen_retitled_summaries(false, cx);
            self.rename_from(Some(source), cx);
        }
    }

    pub fn flush_summary_renames(
        &mut self,
        ids: &[SessionId],
        cx: &mut Context<Self>,
    ) -> Vec<Flush> {
        if !self.session_id().is_some_and(|id| ids.contains(id)) {
            return Vec::new();
        }
        self.apply_saved_summary_headings(true, cx);
        self.title_flush(cx).into_iter().collect()
    }

    pub(super) fn hold_title(&mut self, cx: &mut Context<Self>) {
        let deletion_held = self.session_id().is_some_and(|id| NoteHolds::held(cx, id));
        self.title.update(cx, |title, cx| {
            title.set_read_only(
                deletion_held
                    || !self.summary_locks.is_empty()
                    || self.versions.is_restoring_title(),
                cx,
            )
        });
        if let Some(id) = self
            .brief_job
            .session()
            .cloned()
            .filter(|id| NoteHolds::held(cx, id))
        {
            let _ = self.cancel_brief(std::slice::from_ref(&id), &[], cx);
        }
        if !deletion_held {
            self.apply_saved_summary_headings(false, cx);
        }
    }

    pub fn shown_summary(&self) -> Option<Arc<str>> {
        self.current.as_ref()?;
        let tabs = self.tabs();
        match current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs) {
            NoteTab::Summary(id) => Some(id),
            _ => None,
        }
    }

    pub fn editable_summary_shown(&self) -> bool {
        let Some(session) = &self.current else {
            return false;
        };
        let tabs = self.tabs();
        let NoteTab::Summary(id) =
            current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs)
        else {
            return false;
        };
        self.details
            .summaries
            .iter()
            .find(|summary| summary.id.0 == id)
            .is_some_and(|summary| summary_has_content(&summary.body, &session.summary.title))
    }

    fn has_recording(&self) -> bool {
        self.details.has_transcript || self.audio.is_some()
    }

    fn meeting_over(&self) -> bool {
        self.mode != SessionMode::Active && (self.details.event_ended || self.has_recording())
    }

    pub(crate) fn rename(&mut self, cx: &mut Context<Self>) {
        if !self.rename_state.replaces(&self.title.read(cx).buffer) {
            self.retry_title(cx);
        }
    }

    fn retry_title(&mut self, cx: &mut Context<Self>) {
        let source = match self.rename_state.failure() {
            Some(failure) => failure.source.clone(),
            None => self
                .shown_summary()
                .map(DocumentId)
                .filter(|id| self.summary_editors.contains_key(id)),
        };
        self.rename_from(source, cx);
    }

    fn rename_from(&mut self, source: Option<DocumentId>, cx: &mut Context<Self>) {
        if let RenameState::Saving { pending_rerun, .. } = &mut self.rename_state {
            *pending_rerun = true;
            if let Some(first) = &mut self.first_title {
                *first = self.title.read(cx).buffer.text.as_str().into();
            }
            return;
        }
        if self.versions.is_busy() {
            return;
        }
        let Some(session) = self.current.clone() else {
            return;
        };
        let title: Arc<str> = self.title.read(cx).buffer.text.as_str().into();
        self.first_title = (self.unstored && title != session.summary.title).then(|| title.clone());
        if title == session.summary.title {
            if self.rename_state.is_failed() {
                if let RenameState::Reloading { failed, .. } = &mut self.rename_state {
                    *failed = None;
                } else {
                    self.set_rename_state(RenameState::Idle);
                }
                self.message.clear();
                cx.notify();
            }
            return;
        }
        if self.load_phase.is_opening() {
            self.cancel_open();
        }
        let session_id = session.summary.id.clone();
        let reply = self.runtime.rename_session_with_editor(
            RenameSession {
                base: session.summary.clone(),
                title: title.clone(),
            },
            source.clone(),
        );
        self.rename_generation = self.rename_generation.wrapping_add(1);
        let generation = self.rename_generation;
        let failed = self.rename_state.failure().cloned();
        let unavailable = self.rename_state.is_unavailable();
        if failed.is_some() {
            self.report(crate::i18n::tf_resolved("Saving...", &[], cx));
        } else {
            self.message.clear();
        }
        let waiters = match &mut self.rename_state {
            RenameState::Reloading { waiters, .. } => std::mem::take(waiters),
            _ => Vec::new(),
        };
        self.set_rename_state(RenameState::Saving {
            generation,
            pending_rerun: false,
            waiters,
            failed,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                if !this.rename_state.matches(generation) || this.session_id() != Some(&session_id)
                {
                    return;
                }
                let next = match &result {
                    Ok(_) => RenameState::Idle,
                    Err(error) => RenameState::Failed(TitleFailure {
                        source,
                        unavailable: unavailable
                            && matches!(error, desktop_runtime::ServiceError::Conflict),
                    }),
                };
                let RenameState::Saving {
                    pending_rerun,
                    waiters,
                    ..
                } = this.set_rename_state(next)
                else {
                    return;
                };
                match result {
                    Ok(session) => {
                        this.text_saved();
                        let updated = Arc::new(session);
                        this.current = Some(updated.clone());
                        this.newer_session = None;
                        this.typing_title = this.has_unsaved_title(cx)
                            || this.title.read(cx).buffer.marked.is_some();
                        cx.emit(NoteEvent::TitleUpdated(updated));
                        this.message.clear();
                        this.retry_deferred_share_reconciliation(&session_id, cx);
                        this.schedule_owner_auto_publish(session_id.clone(), cx);
                        if pending_rerun
                            && !this.rename_state.is_saving()
                            && this.session_id() == Some(&session_id)
                        {
                            this.rename_from(None, cx);
                        }
                        if let RenameState::Saving { waiters: next, .. } = &mut this.rename_state {
                            next.extend(waiters);
                        } else {
                            resolve_rename_waiters(waiters, || Ok(()));
                        }
                    }
                    Err(error) => {
                        this.report(if this.rename_state.is_unavailable() {
                            title_unavailable(cx)
                        } else {
                            title_not_saved(&error, cx)
                        });
                        cx.emit(NoteEvent::RenameFailed);
                        let reason: Arc<str> = error.to_string().into();
                        resolve_rename_waiters(waiters, || {
                            Err(desktop_runtime::ServiceError::Failed(reason.clone()))
                        });
                    }
                }
                this.settle_named_refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn menu_items(&self, cx: &gpui::App) -> Vec<MenuItem> {
        use MenuAction::*;
        let live = self.mode != SessionMode::Inactive;
        let (listen_icon, listen_label) = if live {
            (
                "editor/MicOff01Icon.svg",
                crate::i18n::t("Stop recording", cx),
            )
        } else if self.has_recording() {
            (
                "editor/Mic01Icon.svg",
                crate::i18n::t("Resume recording", cx),
            )
        } else {
            (
                "editor/Mic01Icon.svg",
                crate::i18n::t("Start recording", cx),
            )
        };
        let mut always_on_top = MenuItem::new(
            AlwaysOnTop,
            "editor/PinIcon.svg",
            crate::i18n::t("Always on Top", cx),
        )
        .disabled(self.always_on_top.is_none());
        always_on_top.checked = self.always_on_top == Some(true);
        menu_rows(vec![
            vec![
                MenuItem::new(Listen { start: !live }, listen_icon, listen_label)
                    .disabled(!live && self.starting || self.mode == SessionMode::Finalizing),
                MenuItem::new(
                    MoveTo,
                    "workspace/Folder01Icon.svg",
                    crate::i18n::t("Move to", cx),
                ),
            ],
            [
                Some(MenuItem::new(
                    VersionHistory,
                    "editor/HistoryIcon.svg",
                    crate::i18n::t("Version history", cx),
                )),
                self.details.lock_row.map(|(icon, label, disabled)| {
                    MenuItem::new(Lock, icon, label).disabled(disabled)
                }),
            ]
            .into_iter()
            .flatten()
            .collect(),
            self.recording_menu_items(cx),
            [
                self.home_menu_item(cx),
                Some(MenuItem::new(
                    Export,
                    "editor/FileDownloadIcon.svg",
                    crate::i18n::t("Export", cx),
                )),
            ]
            .into_iter()
            .flatten()
            .collect(),
            [
                (!self.standalone).then(|| {
                    MenuItem::new(
                        OpenWindow,
                        "editor/AppWindowIcon.svg",
                        crate::i18n::t("Open in New Window", cx),
                    )
                }),
                (self.floating_bar_enabled && self.mode == SessionMode::Active).then(|| {
                    MenuItem::new(
                        FloatingPanel,
                        "chat/PictureInPictureIcon.svg",
                        crate::i18n::t("Open floating panel", cx),
                    )
                }),
                Some(always_on_top),
            ]
            .into_iter()
            .flatten()
            .collect(),
            vec![
                MenuItem::new(Delete, "editor/TrashIcon.svg", crate::i18n::t("Delete", cx))
                    .disabled(self.versions.is_busy()),
            ],
        ])
    }

    pub fn set_clock(&mut self, clock: Clock, cx: &mut Context<Self>) {
        if self.clock == clock {
            return;
        }
        self.clock = clock;
        if let Some((info, _)) = &self.meeting_info {
            info.update(cx, |info, cx| info.set_clock(clock, cx));
        }
        cx.notify();
    }

    pub(super) fn follow_day(&mut self, cx: &mut Context<Self>) {
        let today = self.clock.day(chrono::Utc::now());
        if self.day.replace(today) != Some(today) {
            cx.notify();
        }
    }

    pub fn set_floating_bar_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.floating_bar_enabled != enabled {
            self.floating_bar_enabled = enabled;
            cx.notify();
        }
    }

    pub fn set_full_width(&mut self, full_width: bool, cx: &mut Context<Self>) {
        if self.full_width != full_width {
            self.full_width = full_width;
            cx.notify();
        }
    }

    pub fn step_view(&mut self, forward: bool, cx: &mut Context<Self>) {
        let tabs = self.tabs();
        let current = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        if let Some(tab) = adjacent_tab(&tabs, &current, forward) {
            self.picker = None;
            self.select_tab(tab, cx);
        }
    }

    fn open_meeting_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        if self.meeting_info.is_some() {
            return;
        }
        self.close_menu(window, cx);
        self.return_focus = window.focused(cx);
        let runtime = self.runtime.clone();
        let clock = self.clock;
        let handle = self.window;
        let info = cx.new(|cx| MeetingInfo::new(runtime, session, clock, handle, cx));
        let subscription = cx.subscribe(&info, |this, _, event, cx| match event {
            MeetingInfoEvent::OpenContact(human) => {
                this.meeting_info = None;
                cx.emit(NoteEvent::Open(Route::Human(human.clone())));
                cx.notify();
            }
            MeetingInfoEvent::OpenTemplates => {
                this.meeting_info = None;
                cx.emit(NoteEvent::OpenTemplates);
                cx.notify();
            }
            MeetingInfoEvent::DateChanged => this.refresh_session(None, cx),
        });
        let subscription = Subscription::join(subscription, info.read(cx).cancel_on_drop());
        info.focus_handle(cx).focus(window, cx);
        self.meeting_info = Some((info, subscription));
        cx.notify();
    }

    fn folder_route(&self) -> Route {
        match &self.details.folder_id {
            Some(id) => Route::Folder(id.clone()),
            None => Route::Folders,
        }
    }

    fn open_move_to(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.folder_open || self.current.is_none() {
            return;
        }
        self.folder_open = true;
        let path = self.details.folder_path.clone();
        self.folder_picker
            .update(cx, |picker, cx| picker.open(path, window, cx));
        cx.notify();
    }

    fn close_move_to(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.folder_open) {
            self.menu_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn settle_named_refresh(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        match self.named_refresh.take() {
            Some(named_title) => self.refresh_session(Some(named_title), cx),
            None => self.follow_stored_title(cx),
        }
    }

    fn follow_stored_title(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(stored)) = (&self.current, &self.details.title) else {
            return;
        };
        if self.is_busy() {
            return;
        }
        if session.summary.title == *stored {
            self.newer_session = None;
        } else {
            self.refresh_session(None, cx);
        }
    }

    fn refresh_session(&mut self, named_title: Option<Arc<str>>, cx: &mut Context<Self>) {
        let Some(id) = self.session_id().cloned() else {
            return;
        };
        let generation = self.rename_generation;
        let reply = self
            .runtime
            .open_session(id.clone(), CancellationToken::new());
        cx.spawn(async move |this, cx| {
            let Ok(session) = async { reply?.receive().await }.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.session_id() != Some(&id) {
                    return;
                }
                if this.is_busy() || this.rename_generation != generation {
                    if named_title.is_some() {
                        this.named_refresh = named_title;
                    }
                    this.settle_named_refresh(cx);
                    return;
                }
                let generated = named_title.as_deref() == Some(session.summary.title.as_ref());
                if generated {
                    this.summary_editors
                        .retain(|_, summary| summary.editor.read(cx).is_dirty());
                }
                let previous = this.current.as_ref().map(|s| s.summary.title.clone());
                let stored = session.summary.title.clone();
                if previous.as_ref() != Some(&stored) {
                    let input = this.title.read(cx).buffer.text.clone();
                    let draft = input != *stored
                        && (this.typing_title || previous.as_deref() != Some(input.as_str()));
                    if draft && !generated {
                        this.newer_session =
                            this.current.clone().map(|base| (base, Arc::new(session)));
                        return;
                    }
                    if !draft {
                        if input != *stored {
                            this.title
                                .update(cx, |title, cx| title.set_text(stored.to_string(), cx));
                        }
                        this.reopen_retitled_summaries(true, cx);
                    }
                    let session = Arc::new(session);
                    this.current = Some(session.clone());
                    cx.emit(NoteEvent::TitleUpdated(session));
                    if this.rename_state.is_failed() {
                        this.rename(cx);
                    }
                } else {
                    this.current = Some(Arc::new(session));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_always_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(previous) = self.always_on_top else {
            return;
        };
        let levels = crate::platform::window_level::window_level(cx);
        match levels.set_always_on_top(window, !previous) {
            Ok(()) => self.always_on_top = Some(!previous),
            Err(error) => tracing::warn!(%error, "always on top failed"),
        }
        cx.notify();
    }

    pub(crate) fn open_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let tabs = self.tabs();
        let viewed_summary =
            match current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs) {
                NoteTab::Summary(id) => Some(DocumentId(id)),
                _ => None,
            };
        let runtime = self.runtime.clone();
        let editors = self
            .editors()
            .iter()
            .map(|editor| editor.downgrade())
            .collect();
        let modal = cx.new(|cx| {
            ExportModal::new(
                runtime,
                session.summary.id.clone(),
                session.summary.title.clone(),
                viewed_summary,
                editors,
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(&modal, window, |this, _, event, window, cx| {
            let ExportEvent::Close = event;
            this.export = None;
            if let Some(focus) = this.return_focus.take() {
                focus.focus(window, cx);
            }
            cx.notify();
        });
        self.export = Some((modal, subscription));
        cx.notify();
    }

    fn folder_picked(
        &mut self,
        event: &FolderPickerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(window, cx);
        match event {
            FolderPickerEvent::Choose { path, create } => {
                if let Some(session) = &self.current {
                    cx.emit(NoteEvent::Request(OpenNote::Move {
                        ids: vec![session.summary.id.clone()].into(),
                        folder: path.clone(),
                        create: *create,
                    }));
                }
            }
            FolderPickerEvent::SeeAll => cx.emit(NoteEvent::Open(self.folder_route())),
            FolderPickerEvent::Dismiss => {}
        }
        if let Some(focus) = self.return_focus.take() {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn tab_menu_items(&self, menu: &TabMenu, cx: &gpui::App) -> Vec<(&'static str, bool, bool)> {
        match menu {
            TabMenu::Memo => vec![("Copy", self.memo_markdown(cx).is_empty(), false)],
            TabMenu::Summary(id) => {
                let generating = self
                    .current
                    .as_ref()
                    .zip(summary::SummaryJobs::try_global(cx))
                    .and_then(|(session, jobs)| {
                        jobs.read(cx)
                            .job(&session.summary.id)
                            .map(|job| (job.shows(id), job.running()))
                    })
                    .is_some_and(|(shows, running)| shows && running);
                let empty = self.summary_markdown(id, cx).is_empty();
                let unstored = self.summary_unstored(id, cx);
                let primary = self.tabs().into_iter().find_map(|tab| match tab {
                    NoteTab::Summary(id) => Some(id),
                    _ => None,
                });
                let mut items = vec![
                    ("Copy", empty, false),
                    ("Regenerate", generating || unstored, false),
                ];
                if unstored || primary.as_ref() != Some(id) {
                    items.push(("Remove", generating, true));
                }
                items
            }
        }
    }

    fn open_tab_menu(
        &mut self,
        position: Point<Pixels>,
        menu: TabMenu,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_id().cloned() else {
            return;
        };
        let rows = self.tab_menu_items(&menu, cx);
        let on_draft = self.is_draft_menu(&menu, cx);
        let items: Vec<_> = rows
            .iter()
            .map(|(msgid, disabled, separated)| {
                let item =
                    resource_list::MenuItem::new(crate::i18n::t(msgid, cx)).disabled(*disabled);
                if *separated {
                    item.after_separator()
                } else {
                    item
                }
            })
            .collect();
        let chosen = menu.clone();
        if !resource_list::native_context_menu(
            position,
            &items,
            window,
            cx,
            move |this, index, _, cx| {
                if let Some((msgid, false, _)) = rows.get(index)
                    && this.is_draft_menu(&chosen, cx) == on_draft
                {
                    this.choose_native_tab_menu(&session, chosen, msgid, cx);
                }
            },
        ) {
            self.tab_menu = Some((position, menu, on_draft));
        }
        self.removing_summary = None;
        cx.notify();
    }

    fn is_draft_menu(&self, menu: &TabMenu, cx: &gpui::App) -> bool {
        matches!(menu, TabMenu::Summary(id) if self.summary_unstored(id, cx))
    }

    fn choose_open_tab_menu(&mut self, label: &str, cx: &mut Context<Self>) {
        if let Some((_, menu, on_draft)) = self.tab_menu.take()
            && self.is_draft_menu(&menu, cx) == on_draft
            && let Some(session) = self.session_id().cloned()
        {
            self.choose_native_tab_menu(&session, menu, label, cx);
        }
        cx.notify();
    }

    fn choose_native_tab_menu(
        &mut self,
        session: &SessionId,
        menu: TabMenu,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        use crate::application::lock;

        if self.session_id() != Some(session)
            || self.load_phase.is_opening()
            || lock::note_access(session, cx) != lock::NoteAccess::Open
        {
            return;
        }
        let target = match &menu {
            TabMenu::Memo => NoteTab::Memos,
            TabMenu::Summary(id) => NoteTab::Summary(id.clone()),
        };
        let active = current_tab(
            self.view.as_ref(),
            self.mode == SessionMode::Active,
            &self.tabs(),
        );
        if active == target
            && self
                .tab_menu_items(&menu, cx)
                .iter()
                .any(|&(action, disabled, _)| action == label && !disabled)
        {
            self.choose_tab_menu(menu, label, cx);
        }
    }

    fn choose_tab_menu(&mut self, menu: TabMenu, label: &str, cx: &mut Context<Self>) {
        self.tab_menu = None;
        match (menu, label) {
            (TabMenu::Memo, "Copy") => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(self.memo_markdown(cx)));
                toasts::localized_success(
                    crate::i18n::t_resolved("Memo copied to clipboard", cx),
                    cx,
                );
            }
            (TabMenu::Summary(id), "Copy") => {
                let markdown = self.summary_markdown(&id, cx);
                if !markdown.is_empty() {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(markdown));
                    let title = self.summary_title(&id, cx);
                    toasts::localized_success(
                        crate::i18n::tf_resolved(
                            "{title} copied to clipboard",
                            &[("title", &title)],
                            cx,
                        ),
                        cx,
                    );
                }
            }
            (TabMenu::Summary(_), "Regenerate") => self.regenerate(cx),
            (TabMenu::Summary(id), "Remove") => self.remove_summary(id, cx),
            _ => {}
        }
        cx.notify();
    }

    fn summary_template(&self, template_id: &str) -> Option<&Template> {
        self.templates
            .templates
            .iter()
            .find(|template| &*template.id == template_id && !template_id.is_empty())
    }

    fn summary_title(&self, id: &str, cx: &gpui::App) -> SharedString {
        let (raw, template_id) = self
            .details
            .summary_meta
            .get(id)
            .cloned()
            .unwrap_or_default();
        summary::tab_title_for_locale(
            &raw,
            self.summary_template(&template_id),
            &template_id,
            crate::i18n::current_locale(cx),
        )
    }

    fn summary_unstored(&self, id: &str, cx: &gpui::App) -> bool {
        self.details.unstored.contains(id)
            || self
                .summary_editors
                .get(&DocumentId(id.into()))
                .is_some_and(|summary| summary.editor.read(cx).is_remotely_deleted())
    }

    fn memo_markdown(&self, cx: &gpui::App) -> String {
        if self.is_viewing_kept_version() {
            return String::new();
        }
        let Some(memo) = self
            .memo_editor()
            .filter(|memo| !memo.read(cx).load_failed())
        else {
            let (body, format) = &self.details.memo;
            return stored_markdown(body, format);
        };
        let memo = memo.read(cx);
        if !memo.is_loaded() {
            return String::new();
        }
        if memo.is_dirty() {
            return memo
                .document_value()
                .map(|draft| document_markdown(&draft))
                .unwrap_or_default();
        }
        let saved = &memo.init.document;
        stored_markdown(&saved.body, &saved.body_format)
    }

    fn summary_markdown(&self, id: &str, cx: &gpui::App) -> String {
        if let Some(editor) = self
            .summary_editors
            .get(&DocumentId(id.into()))
            .map(|summary| summary.editor.read(cx))
            .filter(|editor| !editor.load_failed())
        {
            if editor.is_dirty() {
                return editor
                    .document_value()
                    .map(|draft| document_markdown(&draft))
                    .unwrap_or_default();
            }
            let saved = &editor.init.document;
            return stored_markdown(&saved.body, &saved.body_format);
        }
        self.details
            .summaries
            .iter()
            .find(|summary| &*summary.id.0 == id)
            .map(|summary| stored_markdown(&summary.body, &summary.body_format))
            .unwrap_or_default()
    }

    fn remove_summary(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.clear_message();
        let session = self.session_id().cloned();
        let removed = id.clone();
        let tabs = self.tabs();
        let current = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        if current == NoteTab::Summary(id.clone())
            && let Some(index) = tabs.iter().position(|tab| *tab == current)
            && index > 0
        {
            self.view = Some(tabs[index - 1].clone());
            self.removing_summary = Some(id.clone());
        }
        cx.notify();
        if self.summary_unstored(&id, cx) {
            self.removing_summary = None;
            self.summary_editors.remove(&DocumentId(id.clone()));
            if self.details.unstored.remove(&id) || self.details_failed {
                self.details.summaries.retain(|summary| summary.id.0 != id);
            }
            return;
        }
        if !self.summary_removals.insert(id.clone()) {
            return;
        }
        let source = session.clone();
        let reply = self.runtime.submit(move |services| async move {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            services
                .executor
                .execute(
                    "UPDATE session_documents SET deleted_at = ?, updated_at = ? WHERE id = ?
                     AND session_id = ? AND kind IN ('summary', 'template_output')
                     AND deleted_at IS NULL"
                        .into(),
                    vec![json!(now), json!(now), json!(id), json!(source)],
                )
                .await
                .map_err(super::mutations::failure)?;
            Ok(())
        });
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.summary_removals.remove(&removed);
                cx.notify();
                if let Err(error) = result {
                    let (reason, _) = crate::i18n::action_error(&error, cx);
                    let message = crate::i18n::tf_resolved(
                        "Could not remove the summary: {error}",
                        &[("error", &reason)],
                        cx,
                    );
                    if this.session_id() != session.as_ref() || this.load_phase.is_opening() {
                        toasts::localized_error(message, cx);
                        return;
                    }
                    if this.removing_summary.take_if(|id| *id == removed).is_some()
                        && this
                            .details
                            .summaries
                            .iter()
                            .any(|summary| summary.id.0 == removed)
                    {
                        this.select_tab(NoteTab::Summary(removed), cx);
                    }
                    this.report(message);
                } else if this.session_id() == session.as_ref() {
                    this.details
                        .summaries
                        .retain(|summary| summary.id.0 != removed);
                    this.summary_editors.remove(&DocumentId(removed));
                }
            });
        })
        .detach();
    }

    fn recording_menu_items(&self, cx: &gpui::App) -> Vec<MenuItem> {
        let row = MenuItem::new;
        let running = matches!(self.batch, Some(Job::Running { .. }));
        let inactive = self.mode == SessionMode::Inactive && !running && !self.retrying;
        let mut items = Vec::new();
        if self.audio.is_some() && !self.details.has_transcript && inactive {
            items.push(row(
                MenuAction::Retranscribe,
                "editor/RefreshIcon.svg",
                crate::i18n::t("Re-transcribe", cx),
            ));
        }
        if !self.has_recording() && !self.menu_note_content && inactive {
            items.push(row(
                MenuAction::UploadAudio,
                "editor/AudioWaveformIcon.svg",
                crate::i18n::t("Upload audio", cx),
            ));
            items.push(row(
                MenuAction::UploadTranscript,
                "editor/FileTextIcon.svg",
                crate::i18n::t("Upload transcript", cx),
            ));
        }
        if self.audio.is_some() {
            items.push(row(
                MenuAction::ShowAudio,
                "meeting/FolderOpenIcon.svg",
                if cfg!(target_os = "macos") {
                    crate::i18n::t("Show Audio in Finder", cx)
                } else if cfg!(target_os = "windows") {
                    crate::i18n::t("Show Audio in Explorer", cx)
                } else {
                    crate::i18n::t("Show Audio in Folder", cx)
                },
            ));
        }
        items
    }

    fn current_note_has_content(&self, cx: &gpui::App) -> bool {
        let tabs = self.tabs();
        match current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs) {
            NoteTab::Summary(_) => self.editable_summary_shown(),
            NoteTab::Transcript => self.details.has_transcript,
            NoteTab::Memos => self
                .memo_editor()
                .is_some_and(|editor| !editor.read(cx).is_pristine()),
        }
    }

    fn step_menu(&mut self, forward: bool, cx: &gpui::App) {
        let items = self.menu_items(cx);
        let enabled: Vec<usize> = (0..items.len())
            .filter(|index| !items[*index].disabled)
            .collect();
        self.menu_index = super::resource_list::step_menu(self.menu_index, &enabled, forward);
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = false;
        self.folder_open = false;
        if self.menu_focus.contains_focused(window, cx)
            && let Some(focus) = self.return_focus.take()
        {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn drop_meeting_info(&mut self) {
        self.meeting_info = None;
    }

    fn close_meeting_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((info, _)) = self.meeting_info.take() else {
            return;
        };
        self.load_brief(cx);
        if info.focus_handle(cx).contains_focused(window, cx)
            && let Some(focus) = self.return_focus.take()
        {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn choose_menu(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            MenuAction::MoveTo => return self.open_move_to(window, cx),
            MenuAction::AlwaysOnTop => return self.toggle_always_on_top(window, cx),
            _ => {}
        }
        let keep_focus = action == MenuAction::Export;
        let return_focus = keep_focus.then(|| self.return_focus.clone()).flatten();
        self.close_menu(window, cx);
        if keep_focus {
            self.return_focus = return_focus;
        }
        let Some(session) = &self.current else {
            return;
        };
        let id = session.summary.id.clone();
        match action {
            MenuAction::Listen { start } => self.start_or_stop(start, cx),
            MenuAction::Retranscribe => {
                let runtime = self.runtime.clone();
                Uploads::global(cx)
                    .update(cx, |uploads, cx| uploads.retranscribe(&runtime, id, cx));
            }
            MenuAction::UploadAudio => {
                let runtime = self.runtime.clone();
                Uploads::global(cx)
                    .update(cx, |uploads, cx| uploads.upload_audio(&runtime, id, cx));
            }
            MenuAction::UploadTranscript => {
                let runtime = self.runtime.clone();
                Uploads::global(cx).update(cx, |uploads, cx| {
                    uploads.upload_transcript(&runtime, id, cx)
                });
            }
            MenuAction::ShowAudio => {
                Uploads::global(cx).update(cx, |uploads, cx| uploads.show_audio(id, cx));
            }
            MenuAction::Export => self.open_export(window, cx),
            MenuAction::OpenWindow => cx.emit(NoteEvent::Request(OpenNote::Window(id))),
            MenuAction::FloatingPanel => cx.emit(NoteEvent::OpenFloatingPanel),
            MenuAction::VersionHistory => self.open_history(window, cx),
            MenuAction::Delete => {
                if self.versions.is_busy() {
                    self.report((
                        "Finish resolving or restoring this note before deleting it.".into(),
                        crate::i18n::SOURCE_LOCALE,
                    ));
                    cx.notify();
                } else {
                    cx.emit(NoteEvent::Request(OpenNote::Delete(vec![id].into())));
                }
            }
            MenuAction::Lock => super::note_lock::toggle_from_menu(id, cx),
            MenuAction::Home => self.choose_home(cx),
            MenuAction::MoveTo | MenuAction::AlwaysOnTop => {}
        }
    }

    fn start_or_stop(&mut self, start: bool, cx: &mut Context<Self>) {
        if start && self.starting {
            return;
        }
        if let Some(session) = &self.current {
            let session_id = session.summary.id.clone();
            cx.emit(WorkspaceEvent::Meeting(
                if start && self.mode != SessionMode::Finalizing {
                    MeetingIntent::Start { session_id }
                } else {
                    MeetingIntent::Stop {
                        sessions: vec![session_id],
                    }
                },
            ));
        }
    }

    fn select_tab(&mut self, tab: NoteTab, cx: &mut Context<Self>) {
        if self.view.as_ref() != Some(&tab) {
            self.find.update(cx, |find, cx| find.close(cx));
            self.close_kept_version(cx);
        }
        let tabs = self.tabs();
        let current = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        if current != tab {
            let still =
                cx.reduce_motion() || (!cx.is_test() && crate::platform::os::reduce_motion());
            self.tab_slide = (!still).then(|| {
                TabSlide::new(
                    self.tab_slide.as_ref(),
                    &tabs,
                    &current,
                    tab.clone(),
                    cx.background_executor().now(),
                )
            });
        }
        self.view = Some(tab);
        self.removing_summary = None;
        cx.notify();
    }

    fn searchable(&self, cx: &gpui::App) -> bool {
        let tab = current_tab(
            self.view.as_ref(),
            self.mode == SessionMode::Active,
            &self.tabs(),
        );
        self.current.is_some()
            && !(tab == NoteTab::Memos && self.is_viewing_kept_version())
            && self.find_target(&tab, cx).is_some()
    }

    pub(crate) fn find_shortcut(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = event.keystroke.modifiers;
        let replace = match event.keystroke.key.as_str() {
            "f" => false,
            "h" => true,
            _ => return false,
        };
        if !modifiers.secondary(cx) || modifiers.shift || modifiers.alt || !self.searchable(cx) {
            return false;
        }
        self.find.update(cx, |find, cx| {
            if replace {
                find.toggle_replace(window, cx)
            } else {
                find.toggle(window, cx)
            }
        });
        true
    }

    fn text_focus(&self, window: &Window, cx: &gpui::App) -> Option<(FindTarget, FocusHandle)> {
        if self.load_phase.is_opening()
            || !self.searchable(cx)
            || self.tab_menu.is_some()
            || self.is_choosing_home()
        {
            return None;
        }
        let tab = current_tab(
            self.view.as_ref(),
            self.mode == SessionMode::Active,
            &self.tabs(),
        );
        let (target, _) = self.find_target(&tab, cx)?;
        if let FindTarget::Transcript(transcript) = &target
            && transcript.upgrade()?.read(cx).menu_open()
        {
            return None;
        }
        let focus = target
            .focus_handle(cx)
            .filter(|focus| focus.is_rendered(window))?;
        Some((target, focus))
    }

    pub(crate) fn text_is_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.text_focus(window, cx)
            .is_some_and(|(_, focus)| focus.is_focused(window))
    }

    pub(crate) fn tab_to_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((target, focus)) = self.text_focus(window, cx) else {
            return false;
        };
        if let FindTarget::Editor(editor) = target {
            crate::log_err!(editor.update(cx, |editor, cx| {
                gpui::EntityInputHandler::unmark_text(editor, window, cx)
            }));
        }
        focus.focus(window, cx);
        self.removing_summary = None;
        self.tab_held = Some(cx.on_blur(&focus, window, |this, _, _| this.tab_held = None));
        true
    }

    fn shown_editor(&self, tab: &NoteTab) -> Option<Entity<EditorPane>> {
        match tab {
            NoteTab::Summary(id) => self
                .summary_editors
                .get(&DocumentId(id.clone()))
                .map(|summary| summary.editor.clone()),
            NoteTab::Memos => self.memo_editor(),
            NoteTab::Transcript => None,
        }
    }

    fn shows_unopened_text(&self, cx: &gpui::App) -> bool {
        let tab = current_tab(
            self.view.as_ref(),
            self.mode == SessionMode::Active,
            &self.tabs(),
        );
        self.shown_editor(&tab)
            .is_some_and(|editor| editor.read(cx).load_failed())
    }

    fn find_target(&self, tab: &NoteTab, cx: &gpui::App) -> Option<(FindTarget, bool)> {
        match tab {
            NoteTab::Summary(_) | NoteTab::Memos => self
                .shown_editor(tab)
                .filter(|editor| !editor.read(cx).load_failed())
                .map(|editor| (FindTarget::Editor(editor.downgrade()), true)),
            NoteTab::Transcript => self
                .transcript
                .as_ref()
                .filter(|_| self.current.is_some())
                .map(|view| (FindTarget::Transcript(view.downgrade()), false)),
        }
    }

    fn summary_view(
        &mut self,
        id: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        let session = self.current.clone()?;
        let colors = theme(window);
        let document = self
            .details
            .summaries
            .iter()
            .find(|summary| &summary.id.0 == id)
            .cloned();
        let has_content = document.as_ref().is_some_and(summary_written);
        let unwritten = !has_content
            && document
                .as_ref()
                .is_some_and(|document| summary_unwritten(&document.body_format, &document.body));
        if let Some(state) = self.summary_state(
            id,
            document.as_ref().map(|document| &document.id),
            has_content,
            unwritten,
            colors,
            cx,
        ) {
            return Some((state, false));
        }
        let document = document?;
        let title = self.title.focus_handle(cx);
        let typing_title = title.is_focused(window) && title.is_rendered(window);
        let editor = match self.summary_editors.get(&document.id) {
            Some(summary)
                if summary.editor.read(cx).is_dirty()
                    || !summary.retitled
                        && summary.editor.read(cx).init.document.updated_at
                            >= document.updated_at =>
            {
                summary.editor.clone()
            }
            _ if typing_title => return Some((div().flex_1().into_any_element(), false)),
            _ => {
                let title = self.title.read(cx).buffer.text.clone();
                self.open_summary_editor(&session.summary.id, document, title, window, cx)
            }
        };
        if crate::telemetry::first_summary_viewed_pending() && self.shows_summary_body(&editor, cx)
        {
            crate::telemetry::track_first_summary_viewed(self.details.is_welcome != Some(false));
        }
        Some((
            div()
                .debug_selector(|| "summary-editor".into())
                .capture_any_mouse_down(cx.listener(|this, _, _, _| this.removing_summary = None))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(editor)
                .into_any_element(),
            true,
        ))
    }

    fn shows_summary_body(&self, editor: &Entity<EditorPane>, cx: &gpui::App) -> bool {
        let Some(session) = &self.current else {
            return false;
        };
        let editor = editor.read(cx);
        editor.is_loaded()
            && editor
                .document_value()
                .is_some_and(|document| summary_document_has_body(document, &session.summary.title))
    }

    fn open_summary_editor(
        &mut self,
        session_id: &SessionId,
        document: DocumentSnapshot,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorPane> {
        let init = EditorInit {
            session_id: session_id.clone(),
            document: document.clone(),
            return_focus: self.title.focus_handle(cx),
        };
        let keeps_first_line = self
            .summary_editors
            .get(&document.id)
            .is_some_and(|summary| {
                summary.retitled || summary.editor.read(cx).has_title_below_first_line()
            });
        let runtime = self.runtime.clone();
        let attachments = self
            .memo()
            .and_then(|memo| memo.read(cx).attachment_service());
        let summary_locks = self.summary_locks;
        let header = self.note_header(true, cx);
        let editor = cx.new(|cx| {
            let open = if keeps_first_line {
                EditorPane::titled_below_first_line
            } else {
                EditorPane::titled
            };
            let mut editor = open(
                LaneContext { runtime },
                init,
                title.clone().into(),
                window,
                cx,
            );
            editor.set_first_block(header);
            editor.set_placeholder(None);
            for reason in summary_locks.reasons() {
                editor.lock_read_only(reason, cx);
            }
            if let Some(service) = attachments {
                editor.set_attachment_service(service, cx);
            }
            editor
        });
        let id = document.id.clone();
        let subscriptions = [
            cx.subscribe(&editor, {
                let id = id.clone();
                move |this, _, event: &EditorEvent, cx| this.summary_event(&id, event, cx)
            }),
            cx.subscribe(&editor, |_, _, request: &EditorRequest, cx| {
                cx.emit(request.clone())
            }),
            cx.observe(&editor, {
                let id = id.clone();
                move |this, editor, cx| {
                    let Some(summary) = this.summary_editors.get_mut(&id) else {
                        return;
                    };
                    let editor = editor.read(cx);
                    let applied = || {
                        editor
                            .saved_snapshot()
                            .is_none_or(|(saved, _)| saved <= summary.applied_save_seq)
                    };
                    if let Some(first) = editor
                        .replaced_title()
                        .or_else(|| editor.saved_first_line().filter(|_| applied()))
                    {
                        summary.heading = Some(first);
                    }
                    let conflict = editor.save_conflict();
                    if summary.conflict != conflict || editor.load_failed() {
                        summary.conflict = conflict;
                        cx.notify();
                    }
                }
            }),
        ];
        let heading = match title.trim() {
            "" => first_line_title(&document.body),
            title => Some(title.to_owned()),
        };
        self.summary_editors.insert(
            id,
            SummaryEditor {
                editor: editor.clone(),
                heading,
                retitled: false,
                applied_save_seq: 0,
                conflict: false,
                _subscriptions: subscriptions,
            },
        );
        self.attach_share_comments_to_summary(cx);
        editor
    }

    fn summary_event(&mut self, id: &DocumentId, event: &EditorEvent, cx: &mut Context<Self>) {
        match event {
            EditorEvent::Saved(_) => {
                self.text_saved();
                self.apply_saved_summary_headings(false, cx);
                if let Some(session_id) = self.current.as_ref().map(|s| s.summary.id.clone()) {
                    self.retry_deferred_share_reconciliation(&session_id, cx);
                    self.schedule_owner_auto_publish(session_id, cx);
                }
                cx.notify();
            }
            EditorEvent::Dirty { dirty, .. } => {
                if *dirty && self.shown_summary().as_ref() == Some(&id.0) {
                    self.removing_summary = None;
                }
                cx.notify();
            }
            EditorEvent::SaveFailed { .. } => cx.notify(),
            event => cx.emit(event.clone()),
        }
    }

    pub fn has_unsaved_summary(&self, cx: &gpui::App) -> bool {
        self.summary_editors
            .values()
            .any(|summary| summary.editor.read(cx).is_dirty())
    }

    pub(crate) fn has_unsaved_transcript(&self, cx: &gpui::App) -> bool {
        self.transcript
            .as_ref()
            .is_some_and(|transcript| transcript.read(cx).has_blocking_drafts(cx))
    }

    fn text_saved(&mut self) {
        self.details_resume.notify_one();
        self.reopen_task = None;
    }

    fn update_keep_open(&mut self, cx: &mut Context<Self>) {
        let warned = self.details_failed
            || self
                .meeting_info
                .as_ref()
                .is_some_and(|(info, _)| info.read(cx).details_failed());
        let unsaved = warned
            && (self.has_unsaved_title(cx)
                || self.has_unsaved_transcript(cx)
                || self
                    .editors()
                    .iter()
                    .any(|editor| editor.read(cx).may_hold_only_copy()));
        if unsaved || !warned {
            self.keep_open = unsaved;
            self.reopen_task = None;
        } else if self.keep_open && self.reopen_task.is_none() {
            self.reopen_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REOPEN_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.keep_open = false;
                    this.reopen_task = None;
                    cx.notify();
                });
            }));
        }
        if let Some((info, _)) = &self.meeting_info {
            let keep_open = self.keep_open || self.shows_unopened_text(cx);
            info.update(cx, |info, _| info.keep_open = keep_open);
        }
    }

    pub fn summary_busy(&self, session: &str, cx: &gpui::App) -> bool {
        self.current
            .as_ref()
            .is_some_and(|current| current.summary.id.0.as_ref() == session)
            && (!self.summary_locks.is_empty() || self.has_unsaved_summary(cx))
    }

    pub fn takes_summary_edit(&self, session: &str, cx: &gpui::App) -> bool {
        self.current
            .as_ref()
            .is_some_and(|current| current.summary.id.0.as_ref() == session)
            && !self.summary_busy(session, cx)
            && matches!(
                crate::application::lock::note_access(&SessionId(session.into()), cx),
                crate::application::lock::NoteAccess::Open
            )
    }

    pub fn flush_summaries(&mut self, read_only: bool, cx: &mut Context<Self>) -> Vec<Flush> {
        self.flush_summaries_with_reason(
            read_only.then_some(EditorReadOnlyReason::WritersPaused),
            cx,
        )
    }

    pub fn lock_summaries(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        self.summary_locks.insert(reason);
        if matches!(
            reason,
            EditorReadOnlyReason::WritersPaused | EditorReadOnlyReason::WindowClosing
        ) {
            self.abort_brief(cx);
        }
        for summary in self.summary_editors.values() {
            summary
                .editor
                .update(cx, |editor, cx| editor.lock_read_only(reason, cx));
        }
        if let Some(transcript) = &self.transcript {
            let locked = !self.summary_locks.is_empty();
            transcript.update(cx, |transcript, cx| transcript.set_read_only(locked, cx));
        }
        self.hold_title(cx);
    }

    pub fn flush_summaries_with_reason(
        &mut self,
        lock: Option<EditorReadOnlyReason>,
        cx: &mut Context<Self>,
    ) -> Vec<Flush> {
        if let Some(reason) = lock {
            self.lock_summaries(reason, cx);
        }
        self.summary_editors
            .values()
            .filter_map(|summary| {
                summary
                    .editor
                    .update(cx, |editor, _| editor.is_dirty().then(|| editor.flush()))
            })
            .collect()
    }

    pub(crate) fn title_flush_error(
        error: desktop_runtime::ServiceError,
        cx: &gpui::App,
    ) -> desktop_runtime::ServiceError {
        use desktop_runtime::ServiceError;
        match &error {
            ServiceError::Failed(reason)
                if reason.as_ref() != ServiceError::Conflict.to_string() =>
            {
                ServiceError::Failed(crate::i18n::unsaved_text_error(&error, cx).0.into())
            }
            _ => error,
        }
    }

    pub(crate) fn flush_error(
        &self,
        error: desktop_runtime::ServiceError,
        cx: &gpui::App,
    ) -> desktop_runtime::ServiceError {
        match self
            .summary_editors
            .values()
            .map(|summary| summary.editor.read(cx))
            .find(|editor| editor.has_failed_save())
        {
            Some(editor) => editor.flush_error(error, cx),
            None => error,
        }
    }

    pub(crate) fn transcript_quit_error(
        &self,
        error: desktop_runtime::ServiceError,
        cx: &gpui::App,
    ) -> desktop_runtime::ServiceError {
        match &self.transcript {
            Some(transcript) => transcript.read(cx).quit_error(error, cx),
            None => error,
        }
    }

    pub fn flush_transcript(&mut self, read_only: bool, cx: &mut Context<Self>) -> Vec<Flush> {
        let Some(transcript) = &self.transcript else {
            return Vec::new();
        };
        transcript.update(cx, |transcript, cx| transcript.flush(read_only, cx))
    }

    pub fn reveal_transcript_conflict(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(transcript) = self.transcript.clone() else {
            return false;
        };
        let revealed =
            transcript.update(cx, |transcript, cx| transcript.reveal_conflicted_draft(cx));
        if revealed {
            self.transcript_state = (true, transcript.read(cx).edit_mode());
            self.select_tab(NoteTab::Transcript, cx);
        }
        revealed
    }

    pub fn resume_summaries(&mut self, cx: &mut Context<Self>) {
        self.unlock_summaries(EditorReadOnlyReason::WritersPaused, cx);
    }

    pub fn unlock_summaries(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        self.summary_locks.remove(reason);
        self.hold_title(cx);
        for summary in self.summary_editors.values() {
            summary
                .editor
                .update(cx, |editor, cx| editor.unlock_read_only(reason, cx));
        }
        if let Some(transcript) = &self.transcript {
            let locked = !self.summary_locks.is_empty();
            transcript.update(cx, |transcript, cx| transcript.set_read_only(locked, cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn transcript(&self) -> Option<Entity<TranscriptView>> {
        self.transcript.clone()
    }

    #[cfg(test)]
    pub(crate) fn select_transcript_tab(&mut self, cx: &mut Context<Self>) {
        self.select_tab(NoteTab::Transcript, cx);
    }

    #[cfg(test)]
    pub(crate) fn select_memos_tab(&mut self, cx: &mut Context<Self>) {
        self.select_tab(NoteTab::Memos, cx);
    }

    pub(crate) fn is_transcript_tab_selected(&self) -> bool {
        let tabs = self.tabs();
        current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs)
            == NoteTab::Transcript
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_state.is_saving()
    }

    pub(crate) fn summary_editor_for(&self, id: &str) -> Option<Entity<EditorPane>> {
        self.summary_editors
            .get(&DocumentId(id.into()))
            .map(|summary| summary.editor.clone())
    }

    #[cfg(test)]
    pub(crate) fn summary_editors(&self) -> Vec<Entity<EditorPane>> {
        self.summary_editors
            .values()
            .map(|summary| summary.editor.clone())
            .collect()
    }

    fn view_switcher(
        &self,
        tabs: &[NoteTab],
        current: &NoteTab,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now = cx.background_executor().now();
        if self.tab_slide.is_some() {
            window.request_animation_frame();
        }
        let shares: Vec<f32> = tabs
            .iter()
            .map(|tab| {
                self.tab_slide
                    .as_ref()
                    .and_then(|slide| slide.share(tab, now))
                    .unwrap_or(if tab == current { 1. } else { 0. })
            })
            .collect();
        let views_label = crate::i18n::t_resolved("Session note views", cx);
        let memos_label = crate::i18n::t_shared("Memos", cx);
        let transcript_label = crate::i18n::t_shared("Transcript", cx);
        let (free, taken) = self.tab_room.get();
        let icons: f32 = tabs.iter().map(|tab| tab_slide::icon_size(tab) + 22.).sum();
        let room = free + taken - px(icons + 2.);
        let mut pill_opacity = 1.;
        let items: Vec<_> = tabs
            .iter()
            .zip(&shares)
            .enumerate()
            .map(|(index, (tab, &share))| {
                let active = tab == current;
                let summary = match tab {
                    NoteTab::Summary(id) => {
                        let template_id = self
                            .details
                            .summary_meta
                            .get(id)
                            .map(|(_, template_id)| template_id.clone())
                            .unwrap_or_default();
                        let template = self.summary_template(&template_id).cloned();
                        let (running, failed) = self
                            .current
                            .as_ref()
                            .zip(summary::SummaryJobs::try_global(cx))
                            .and_then(|(session, jobs)| {
                                jobs.read(cx)
                                    .job(&session.summary.id)
                                    .filter(|job| job.shows(id))
                                    .map(|job| (job.running(), !job.running()))
                            })
                            .unwrap_or_else(|| (self.summary_stage(id, cx).is_some(), false));
                        Some((
                            self.summary_title(id, cx),
                            template,
                            (!template_id.is_empty()).then_some(template_id),
                            running,
                            failed,
                        ))
                    }
                    _ => None,
                };
                let size = tab_slide::icon_size(tab);
                let (path, label): (&str, SharedString) = match tab {
                    NoteTab::Summary(_) => (
                        "editor/SparklesIcon.svg",
                        summary
                            .as_ref()
                            .map(|summary| summary.0.clone())
                            .unwrap_or_default(),
                    ),
                    NoteTab::Memos => ("editor/TextAlignLeftIcon.svg", memos_label.clone()),
                    NoteTab::Transcript => {
                        ("editor/TranscriptAudioIcon.svg", transcript_label.clone())
                    }
                };
                let target = tab.clone();
                let transcript = matches!(tab, NoteTab::Transcript);
                let finalizing = transcript
                    && (self.mode == SessionMode::Finalizing
                        || matches!(self.batch, Some(Job::Running { .. })));
                let group = SharedString::from(format!("note-tab-{index}"));
                let generating = summary.as_ref().is_some_and(|summary| summary.3);
                let failed = summary.as_ref().is_some_and(|summary| summary.4);
                let summary_tab = summary.is_some();
                let editable_transcript = matches!(tab, NoteTab::Transcript)
                    && self.mode == SessionMode::Inactive
                    && self.details.has_transcript;
                let transcript_editing = editable_transcript
                    && self
                        .transcript
                        .as_ref()
                        .is_some_and(|transcript| transcript.read(cx).edit_mode());
                let shown = active || share > 0.;
                let full = if summary_tab { 62. } else { 40. };
                let muted = colors.muted_foreground.opacity(0.7);
                let tint = if active {
                    colors.foreground
                } else {
                    Hsla::interpolate(muted, colors.foreground, share)
                };
                let text = if failed && shown {
                    self.error_color(colors)
                } else {
                    tint
                };
                if generating {
                    pill_opacity -= 0.3 * share;
                }
                let used = summary
                    .as_ref()
                    .map(|summary| summary.2.clone())
                    .unwrap_or_default();
                let tab_icon = if let Some((_, template, _, _, _)) = &summary {
                    self.summary_glyph(template.as_ref(), generating, tint)
                } else if finalizing {
                    spinner("note-tab-finalizing", 16., tint).into_any_element()
                } else if active {
                    icon(path, size, tint).into_any_element()
                } else {
                    icon(path, size, tint)
                        .group_hover(group.clone(), |style| style.text_color(colors.foreground))
                        .into_any_element()
                };
                div()
                    .id(("note-tab", index))
                    .when(transcript, |view| {
                        view.debug_selector(|| "note-transcript-tab".into())
                    })
                    .a11y_tab(label.clone(), active)
                    .when(active && summary_tab, |view| {
                        view.aria_expanded(self.picker.is_some())
                    })
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(radius::FULL)
                    .flex()
                    .when(!shown, |view| view.flex_shrink_0())
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(text)
                    .when(shown, |view| {
                        let rest = size + 20.;
                        view.min_w(px(rest + (full - rest) * share)).max_w(px(224.))
                    })
                    .hover(|view| {
                        if active {
                            let left = (1. - 2. * share).max(0.);
                            view.bg(colors.background.opacity(0.6 * left))
                        } else {
                            view.bg(colors.background.opacity(0.6))
                                .text_color(colors.foreground)
                        }
                    })
                    .when(generating, |view| view.opacity(1. - 0.3 * share))
                    .when(active && generating, |view| view.cursor_not_allowed())
                    .when(
                        active && matches!(tab, NoteTab::Summary(_) | NoteTab::Memos),
                        |view| {
                            let menu = match tab {
                                NoteTab::Summary(id) => TabMenu::Summary(id.clone()),
                                _ => TabMenu::Memo,
                            };
                            view.on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    this.picker = None;
                                    this.open_tab_menu(event.position, menu.clone(), window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                        },
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if active && summary_tab {
                            if !generating && this.picker.is_none() {
                                this.open_picker(window, cx);
                            }
                        } else if active && editable_transcript {
                            if let Some(transcript) = &this.transcript {
                                transcript.update(cx, |transcript, cx| {
                                    let editing = transcript.edit_mode();
                                    transcript.set_edit_mode(!editing, cx)
                                });
                            }
                            cx.notify();
                        } else {
                            this.select_tab(target.clone(), cx)
                        }
                    }))
                    .when(active && transcript, |view| {
                        view.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                                if let Some(transcript) = &this.transcript {
                                    transcript.update(cx, |transcript, cx| {
                                        transcript.open_tab_menu(event.position, window, cx)
                                    });
                                }
                                cx.stop_propagation();
                            }),
                        )
                    })
                    .group(group)
                    .child(tab_icon)
                    .when(shown, |view| {
                        let trailing = if summary_tab {
                            Some("editor/ArrowDown01Icon.svg")
                        } else if editable_transcript && transcript_editing {
                            Some("editor/CheckmarkCircle02Icon.svg")
                        } else {
                            editable_transcript.then_some("editor/PencilEdit01Icon.svg")
                        };
                        let width = (share < 1.).then(|| {
                            let label = tab_slide::label_width(&label, window) + px(6.);
                            let trailing = px(if trailing.is_some() { 20. } else { 0. });
                            (label + trailing)
                                .min(px(204. - size))
                                .min(room)
                                .max(px(full - size - 20.))
                        });
                        let details = div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.))
                            .pl(px(6.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(label),
                            )
                            .children(trailing.map(|path| icon(path, 14., text)));
                        view.child(match width {
                            Some(width) => div()
                                .flex()
                                .min_w_0()
                                .overflow_hidden()
                                .w(width * share + px(10.))
                                .mr(px(-10.))
                                .child(
                                    details
                                        .flex_shrink_0()
                                        .w(width)
                                        .opacity((2. * share - 1.).max(0.)),
                                ),
                            None => details,
                        })
                    })
                    .when(active && summary_tab, |view| {
                        view.relative().when_some(
                            self.template_picker(used.clone(), generating, colors, cx),
                            |view, picker| {
                                view.child(
                                    div().absolute().top(px(28.)).left_0().child(
                                        gpui::deferred(
                                            gpui::anchored().snap_to_window().child(picker),
                                        )
                                        .with_priority(1),
                                    ),
                                )
                            },
                        )
                    })
            })
            .collect();
        let pill = TabPill::new(shares, pill_opacity);
        div()
            .on_children_prepainted(pill.measure())
            .id("note-views")
            .a11y_group(gpui::Role::TabList, views_label.text)
            .a11y_language(views_label.locale)
            .flex()
            .min_w_0()
            .overflow_x_scroll()
            .h(px(28.))
            .p(px(2.))
            .gap(px(2.))
            .items_center()
            .rounded(radius::FULL)
            .bg(colors.foreground.opacity(0.1))
            .child(pill.paint(colors))
            .children(items)
    }

    fn top_player(&mut self, colors: Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.mode != SessionMode::Inactive {
            return None;
        }
        let path = self.audio.clone()?;
        let playback = cx.try_global::<MeetingServices>()?.playback.clone();
        let player = self
            .player
            .get_or_insert_with(|| {
                let recording = self
                    .current
                    .as_ref()
                    .map(|session| (self.runtime.clone(), session.summary.id.clone()));
                cx.new(|cx| {
                    let mut player = PlayerView::new(playback, cx);
                    player.open(path, cx);
                    if let Some((runtime, session)) = recording {
                        player.set_recording(runtime, session);
                    }
                    player
                })
            })
            .clone();
        Some(
            div().flex_shrink_0().px_1().pt_1().pb_2().child(
                div()
                    .rounded(radius::FULL)
                    .overflow_hidden()
                    .bg(colors.card.opacity(0.8))
                    .when_else(
                        self.full_width,
                        |pill| pill.pl(px(6.)).pr_4(),
                        |pill| pill.px_2(),
                    )
                    .child(player),
            ),
        )
    }

    fn meeting_control(&self, colors: Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        (self.mode != SessionMode::Finalizing && self.meeting_over())
            .then(|| self.share_button(colors, cx))
    }

    fn share_button(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let popover = self
            .share
            .as_ref()
            .filter(|(session, ..)| self.current.as_ref().map(|s| &s.summary.id) == Some(session))
            .map(|(_, popover, _)| popover.clone());
        let open = popover.is_some();
        let tint = if open {
            colors.foreground
        } else {
            colors.muted_foreground
        };
        let share = crate::i18n::t_resolved("Share", cx);
        div()
            .relative()
            .flex_shrink_0()
            .child(
                div()
                    .id("share-note")
                    .a11y_button(share.text)
                    .a11y_language(share.locale)
                    .aria_expanded(open)
                    .size(px(28.))
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(tint)
                    .when(open, |view| view.bg(colors.accent))
                    .hover(|view| view.bg(colors.accent).text_color(colors.foreground))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_share(window, cx)))
                    .group("note-share")
                    .child(
                        icon("editor/Share08Icon.svg", 16., tint)
                            .group_hover("note-share", |style| style.text_color(colors.foreground)),
                    ),
            )
            .when_some(popover, |view, popover| {
                view.child(sharing::anchor(popover))
            })
    }

    pub(crate) fn set_bottom_inset(&self, inset: Pixels, cx: &mut Context<Self>) {
        for editor in self.editors() {
            editor.update(cx, |editor, cx| editor.set_bottom_inset(inset, cx));
        }
    }

    pub(crate) fn dock(
        &mut self,
        shown: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (Option<Stateful<Div>>, Option<AnyElement>) {
        let button = shown.then(|| self.dock_record(window, cx)).flatten();
        if button.is_none() || self.mode != SessionMode::Active {
            self.live_hover = LiveHover::default();
            return (button, None);
        }
        let focused = self.live_focus.is_focused(window);
        if !focused && !self.live_hover.stop && !self.live_hover.transcript {
            self.live_hover.dismissed = false;
        }
        let open = !self.live_hover.dismissed && (focused || self.live_hover.open);
        let transcript_tab =
            current_tab(self.view.as_ref(), true, &self.tabs()) == NoteTab::Transcript;
        let popover = (open && !transcript_tab)
            .then(|| self.live_transcript_popover(window, cx))
            .flatten();
        self.live_hover.shown = popover.is_some();
        (button, popover)
    }

    fn hover_live(&mut self, change: impl FnOnce(&mut LiveHover), cx: &mut Context<Self>) {
        change(&mut self.live_hover);
        let delay = if self.live_hover.stop || self.live_hover.transcript {
            self.live_hover.dismissed = false;
            crate::meeting::floating::HOVER_OPEN_DELAY
        } else {
            crate::meeting::floating::HOVER_CLOSE_DELAY
        };
        self.live_hover.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                this.live_hover.open = this.live_hover.stop || this.live_hover.transcript;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(crate) fn dismiss_live_transcript(&mut self, cx: &mut Context<Self>) -> bool {
        let shown = std::mem::take(&mut self.live_hover.shown);
        if shown {
            self.live_hover.open = false;
            self.live_hover.dismissed = true;
            self.live_hover.task = None;
            cx.notify();
        }
        shown
    }

    fn live_transcript_popover(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.session_id()?.clone();
        let height = (f32::from(window.viewport_size().height) * 0.45).clamp(160., 380.);
        let transcript = self.transcript_view(session, cx);
        Some(
            crate::ui::components::floating::panel(theme(window))
                .id("live-transcript")
                .debug_selector(|| "live-transcript".into())
                .occlude()
                .w_full()
                .max_w(px(420.))
                .h(px(height))
                .overflow_hidden()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    let hovered = *hovered;
                    this.hover_live(|hover| hover.transcript = hovered, cx)
                }))
                .child(transcript)
                .into_any_element(),
        )
    }

    fn transcript_view(
        &mut self,
        session: SessionId,
        cx: &mut Context<Self>,
    ) -> Entity<TranscriptView> {
        if let Some(transcript) = &self.transcript {
            return transcript.clone();
        }
        let runtime = self.runtime.clone();
        let audio = self.audio.clone();
        let read_only = !self.summary_locks.is_empty();
        let transcript = cx.new(|cx| {
            let mut view = TranscriptView::new(runtime, session, cx);
            view.set_audio(audio, cx);
            if read_only {
                view.set_read_only(true, cx);
            }
            view
        });
        self.transcript_state = (false, false);
        self.transcript_events = vec![
            cx.subscribe(&transcript, |this, _, event, cx| match event {
                TranscriptEvent::ResumeListening => {
                    if this.mode == SessionMode::Inactive {
                        this.start_or_stop(true, cx)
                    }
                }
                TranscriptEvent::OpenTranscriptionSettings => {
                    cx.emit(NoteEvent::Open(Route::settings("transcription")))
                }
            }),
            cx.observe(&transcript, |this, transcript, cx| {
                let view = transcript.read(cx);
                let state = (view.has_blocking_drafts(cx), view.edit_mode());
                if this.transcript_state != state {
                    if state.0 {
                        this.reopen_task = None;
                    }
                    this.transcript_state = state;
                    cx.notify();
                }
            }),
        ];
        self.transcript = Some(transcript.clone());
        transcript
    }

    pub(crate) fn dock_record(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let current = self.current.as_ref()?;
        if self.mode == SessionMode::Finalizing {
            return None;
        }
        let starting = self.starting && self.mode == SessionMode::Inactive;
        if self.mode == SessionMode::Inactive
            && !starting
            && (self.load_phase.is_opening()
                || self.details_pending
                || !cx.has_global::<MeetingServices>()
                || self.audio_task.is_some()
                || self.has_recording())
        {
            return None;
        }
        if crate::application::lock::note_access(&current.summary.id, cx)
            != crate::application::lock::NoteAccess::Open
        {
            return None;
        }
        let recording = self.mode == SessionMode::Active;
        let label = crate::i18n::t_resolved(
            if recording {
                "Stop"
            } else if self.details.is_welcome == Some(true) {
                "Join & record"
            } else {
                "Record"
            },
            cx,
        );
        let listening = recording.then(|| crate::chat::LiveDock {
            listening: crate::i18n::t("Listening…", cx)
                .trim_end_matches(['…', '.'])
                .to_owned()
                .into(),
            amplitude: LiveState::global(cx)
                .and_then(|live| {
                    live.read(cx)
                        .session(&current.summary.id)
                        .map(|live| live.amplitude)
                })
                .unwrap_or_default(),
            hovered: self.live_hover.stop || self.live_focus.is_focused(window),
        });
        Some(
            crate::chat::dock_button(
                "record-note",
                label,
                listening,
                !starting,
                None,
                None,
                window,
                cx,
            )
            .when(!starting, |button| {
                button
                    .on_click(cx.listener(move |this, _, _, cx| this.start_or_stop(!recording, cx)))
                    .a11y_press(cx, move |this, _, cx| this.start_or_stop(!recording, cx))
            })
            .when(recording, |button| {
                button
                    .track_focus(&self.live_focus)
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        let hovered = *hovered;
                        this.hover_live(|hover| hover.stop = hovered, cx)
                    }))
            }),
        )
    }

    fn open_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_meeting_info(window, cx);
        self.return_focus = window.focused(cx);
        self.menu_note_content = self.current_note_has_content(cx);
        self.menu = true;
        self.menu_index = None;
        self.always_on_top = crate::platform::window_level::window_level(cx)
            .always_on_top(window)
            .ok();
        self.menu_focus.focus(window, cx);
        cx.notify();
    }

    fn header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_comments_popover(window, cx);
        let colors = theme(window);
        let has_share_comments = self.share_comments.is_some();
        let comment_count = self
            .share_comments
            .as_ref()
            .map_or(0, |(_, _, ctrl, _)| ctrl.read(cx).count());
        let comments_open = self.comments_open;
        let comments_popover = self
            .comments_popover
            .as_ref()
            .map(|(popover, _)| popover.clone());
        let tabs = self.tabs();
        let current = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        let switcher = tabs.len() > 1;
        let header = div()
            .relative()
            .flex()
            .min_w_0()
            .when_else(
                self.title_bar.is_some(),
                |header| header.h_full().flex_1(),
                |header| {
                    header
                        .h(super::sidebar::title_bar_height(cx))
                        .flex_shrink_0()
                },
            )
            .when(self.standalone, |v| {
                v.pl(crate::zoom::window_controls_gutter(cx)).child(
                    super::sidebar::back_home(colors, cx)
                        .flex_shrink_0()
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(NoteEvent::Open(Route::Home)))),
                )
            })
            .pr(px(8.))
            .items_center()
            .gap(px(2.))
            .on_mouse_down(MouseButton::Left, |_, window, cx| window.blur(cx))
            .child(crate::platform::windows::title_area().child({
                let room = self.tab_room.clone();
                canvas(
                    move |free, _, _| room.set((free.size.width, room.get().1)),
                    |_, (), _, _| {},
                )
                .size_full()
            }))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .when(switcher, |view| {
                        view.child(
                            div()
                                .flex()
                                .min_w_0()
                                .mr_2()
                                .on_children_prepainted({
                                    let room = self.tab_room.clone();
                                    move |tabs, _, _| {
                                        room.set((room.get().0, tabs[0].size.width));
                                    }
                                })
                                .child(self.view_switcher(&tabs, &current, colors, window, cx)),
                        )
                    })
                    .when(has_share_comments, |view| {
                        let tint = if comments_open {
                            colors.foreground
                        } else {
                            colors.muted_foreground
                        };
                        view.child(
                            div()
                                .relative()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .id("note-comments")
                                        .a11y_button("Comments")
                                        .aria_expanded(comments_open)
                                        .h(px(28.))
                                        .rounded(radius::FULL)
                                        .flex()
                                        .items_center()
                                        .when_else(
                                            comment_count > 0,
                                            |btn| btn.px(px(10.)).gap(px(4.)),
                                            |btn| btn.w(px(28.)).justify_center(),
                                        )
                                        .text_xs()
                                        .text_color(tint)
                                        .when(comments_open, |btn| btn.bg(colors.accent))
                                        .hover(|btn| {
                                            btn.bg(colors.accent).text_color(colors.foreground)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_comments(window, cx)
                                        }))
                                        .child(icon("editor/QuotesIcon.svg", 15., tint))
                                        .when(comment_count > 0, |btn| {
                                            btn.child(comment_count.to_string())
                                        }),
                                )
                                .when_some(comments_popover, |holder, popover| {
                                    holder.child(anchor_comments(popover))
                                }),
                        )
                    })
                    .children(self.meeting_control(colors, cx))
                    .child({
                        let more = crate::i18n::t_resolved("More", cx);
                        div()
                            .id("note-more")
                            .debug_selector(|| "note-more".into())
                            .a11y_button(more.text)
                            .a11y_language(more.locale)
                            .aria_expanded(self.menu)
                            .size(px(28.))
                            .flex_shrink_0()
                            .rounded(radius::FULL)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(colors.muted_foreground)
                            .hover(|view| view.bg(colors.accent).text_color(colors.foreground))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.menu {
                                    this.close_menu(window, cx);
                                } else {
                                    this.open_menu(window, cx);
                                }
                            }))
                            .group("note-more")
                            .child(
                                icon(
                                    "editor/MoreHorizontalIcon.svg",
                                    16.,
                                    colors.muted_foreground,
                                )
                                .group_hover("note-more", |style| {
                                    style.text_color(colors.foreground)
                                }),
                            )
                    }),
            );
        match &self.title_bar {
            Some(leading) => super::sidebar::title_bar(leading, header, cx).into_any_element(),
            None => header.into_any_element(),
        }
    }

    fn menu(&self, colors: Theme, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.menu_items(cx);
        let room = self.menu_bounds.map(|menu| {
            let inset = window.client_inset().unwrap_or_default();
            let viewport = window.viewport_size().width;
            (menu.left() - inset).max(viewport - inset - menu.right()) - px(SUBMENU_GAP)
        });
        let entity = cx.entity().downgrade();
        let measured = self.menu_bounds;
        let more = crate::i18n::t_resolved("More", cx);
        let move_to_top = menu_row_top(&items, MenuAction::MoveTo).filter(|_| self.folder_open);
        floating::ring(colors)
            .id("note-actions")
            .debug_selector(|| "note-actions".into())
            .a11y_group(gpui::Role::Menu, more.text)
            .a11y_language(more.locale)
            .absolute()
            .top(super::sidebar::title_bar_height(cx) / 2. + px(16.))
            .right(px(8.))
            .w(px(NOTE_MENU_WIDTH))
            .occlude()
            .track_focus(&self.menu_focus)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let bounds = bounds.dilate(px(1.));
                        if measured != Some(bounds) {
                            window.defer(cx, move |_, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if this.menu_bounds != Some(bounds) {
                                        this.menu_bounds = Some(bounds);
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => this.close_menu(window, cx),
                    "up" => this.step_menu(false, cx),
                    "down" => this.step_menu(true, cx),
                    "right" => {
                        let items = this.menu_items(cx);
                        if this
                            .menu_index
                            .and_then(|index| items.get(index))
                            .is_some_and(|item| item.action == MenuAction::MoveTo)
                        {
                            this.open_move_to(window, cx);
                        }
                    }
                    "left" => this.close_move_to(window, cx),
                    "enter" => {
                        let items = this.menu_items(cx);
                        if let Some(item) = this.menu_index.and_then(|index| items.get(index)) {
                            this.choose_menu(item.action, window, cx);
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .child(floating::panel(colors).p(floating::MENU_PADDING).children(
                items.into_iter().enumerate().flat_map(|(index, item)| {
                    let separator = item.separator_before.then(|| {
                        div()
                            .mx(px(-4.))
                            .my_1()
                            .h(px(1.))
                            .bg(colors.muted)
                            .into_any_element()
                    });
                    let destructive = item.action == MenuAction::Delete;
                    let sub_open = (item.action == MenuAction::MoveTo).then_some(self.folder_open);
                    let highlighted = self.menu_index == Some(index) || sub_open == Some(true);
                    let action = item.action;
                    let row = div()
                        .id(("note-action", index))
                        .map(|row| {
                            if item.action == MenuAction::AlwaysOnTop {
                                row.a11y_menu_check(item.label, item.checked)
                            } else {
                                row.a11y_menu_item(item.label)
                            }
                        })
                        .a11y_disabled(item.disabled)
                        .when_some(sub_open, |row, open| row.aria_expanded(open))
                        .when(self.menu_index == Some(index), |row| {
                            row.aria_active_descendant()
                        })
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py(px(6.))
                        .rounded(floating::inner_radius(floating::MENU_PADDING))
                        .text_sm()
                        .line_height(px(20.))
                        .when(destructive, |view| view.text_color(colors.alert_foreground))
                        .on_hover(cx.listener(move |this, hovering: &bool, window, cx| {
                            if !*hovering {
                                return;
                            }
                            if action == MenuAction::MoveTo {
                                this.open_move_to(window, cx);
                            } else {
                                this.close_move_to(window, cx);
                            }
                        }))
                        .when_else(
                            item.disabled,
                            |view| view.opacity(0.5),
                            |view| {
                                view.cursor_pointer()
                                    .when(highlighted, |view| {
                                        view.bg(if destructive {
                                            neutral(colors, 0xfef2f2, 0x450a0a)
                                        } else {
                                            colors.accent
                                        })
                                    })
                                    .hover(|view| {
                                        view.bg(if destructive {
                                            neutral(colors, 0xfef2f2, 0x450a0a)
                                        } else {
                                            colors.accent
                                        })
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.choose_menu(action, window, cx)
                                    }))
                            },
                        )
                        .child(icon(
                            item.icon,
                            16.,
                            if destructive {
                                colors.alert_foreground
                            } else {
                                colors.popover_foreground
                            },
                        ))
                        .child(div().flex_1().child(item.label))
                        .when(sub_open.is_some(), |view| {
                            view.child(icon(
                                "editor/ArrowRight01Icon.svg",
                                16.,
                                colors.popover_foreground,
                            ))
                        })
                        .when(item.checked, |view| {
                            view.child(icon("editor/CheckIcon.svg", 16., colors.popover_foreground))
                        })
                        .into_any_element();
                    separator.into_iter().chain([row])
                }),
            ))
            .when_some(move_to_top, |view, top| {
                let select_folder = crate::i18n::t_resolved("Select folder", cx);
                view.child(note_submenu(
                    top,
                    224.,
                    room,
                    crate::i18n::locale_scope(
                        "note-folder-picker-locale",
                        select_folder.locale,
                        floating::ring(colors)
                            .w_full()
                            .id("note-folder-picker")
                            .debug_selector(|| "note-folder-picker".into())
                            .a11y_dialog(select_folder.text)
                            .pb_0()
                            .occlude()
                            .on_key_down(|event: &gpui::KeyDownEvent, _, cx| {
                                if matches!(
                                    event.keystroke.key.as_str(),
                                    "up" | "down" | "left" | "right" | "enter" | "tab"
                                ) {
                                    cx.stop_propagation();
                                }
                            })
                            .child(self.folder_picker.clone()),
                    ),
                ))
            })
    }

    fn meeting_info_popover(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let (info, _) = self.meeting_info.as_ref()?;
        let label = crate::i18n::t_resolved("Meeting info", cx);
        let room =
            window.viewport_size().width - window.client_inset().unwrap_or_default() * 2. - px(16.);
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(self.metadata_bounds.get().bottom_left())
                    .offset(gpui::point(px(0.), px(SUBMENU_GAP)))
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        floating::ring(colors)
                            .id("note-meeting-info")
                            .debug_selector(|| "note-meeting-info".into())
                            .a11y_group(gpui::Role::Group, label.text)
                            .a11y_language(label.locale)
                            .w(px(288.).min(room))
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_key_down(cx.listener(
                                |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if event.keystroke.key == "escape" {
                                        this.close_meeting_info(window, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(info.clone()),
                    ),
            )
            .with_priority(2),
        )
    }

    fn close_floating(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        self.close_meeting_info(window, cx);
    }

    fn menu_backdrop(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(
                    div()
                        .id("note-actions-backdrop")
                        .w(window.viewport_size().width)
                        .h(window.viewport_size().height)
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_floating(window, cx)),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, window, cx| this.close_floating(window, cx)),
                        ),
                ),
        )
        .with_priority(1)
    }

    fn tab_menu_view(
        &self,
        position: Point<Pixels>,
        menu: TabMenu,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let items = self.tab_menu_items(&menu, cx);
        gpui::deferred(
            gpui::anchored().position(position).snap_to_window().child(
                resource_list::context_menu(colors)
                    .id("note-tab-menu")
                    .role(gpui::Role::Menu)
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.tab_menu = None;
                        cx.notify();
                    }))
                    .children(items.into_iter().flat_map(|(msgid, disabled, separated)| {
                        let label = crate::i18n::t_resolved(msgid, cx);
                        let separator = separated
                            .then(|| div().my_1().h(px(1.)).bg(colors.border).into_any_element());
                        let row = crate::i18n::locale_scope(
                            SharedString::from(format!("note-tab-menu-locale-{msgid}")),
                            label.locale,
                            div()
                                .id(SharedString::from(format!("note-tab-menu-{msgid}")))
                                .a11y_menu_item(label.text)
                                .a11y_disabled(disabled)
                                .h(px(30.))
                                .px_3()
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .text_sm()
                                .when_else(
                                    disabled,
                                    |row| row.opacity(0.5),
                                    |row| {
                                        row.cursor_pointer()
                                            .hover(|style| style.bg(colors.accent))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.choose_open_tab_menu(msgid, cx)
                                            }))
                                    },
                                )
                                .child(label.text),
                        )
                        .into_any_element();
                        separator.into_iter().chain([row])
                    })),
            ),
        )
        .with_priority(1)
    }
}

fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

fn is_dark(colors: Theme) -> bool {
    colors.background.l < 0.5
}

fn neutral(colors: Theme, light: u32, dark: u32) -> Hsla {
    rgb(if is_dark(colors) { dark } else { light }).into()
}

fn loading_skeleton(colors: Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .px_4()
        .py_5()
        .child(
            div()
                .h_5()
                .w(gpui::relative(0.6))
                .rounded(radius::SM)
                .bg(colors.muted),
        )
        .child(
            div()
                .h_4()
                .w(gpui::relative(0.8))
                .rounded(radius::SM)
                .bg(colors.muted.opacity(0.8)),
        )
        .child(
            div()
                .h_4()
                .w(gpui::relative(2. / 3.))
                .rounded(radius::SM)
                .bg(colors.muted.opacity(0.7)),
        )
}

fn title_unavailable(cx: &gpui::App) -> (String, &'static str) {
    crate::i18n::unsaved_text_error(
        &desktop_runtime::ServiceError::Failed(NOTE_UNAVAILABLE.into()),
        cx,
    )
}

fn title_not_saved(
    error: &desktop_runtime::ServiceError,
    cx: &gpui::App,
) -> (String, &'static str) {
    if matches!(error, desktop_runtime::ServiceError::Conflict) {
        return crate::i18n::tf_resolved(
            "The note was changed or deleted, so the title wasn't saved. {restore} will replace what you typed with the saved title.",
            &[("restore", crate::i18n::t("Restore", cx))],
            cx,
        );
    }
    let (reason, _) = crate::i18n::action_error(error, cx);
    crate::i18n::tf_resolved("Title not saved: {error}", &[("error", &reason)], cx)
}

fn resolve_rename_waiters(
    waiters: Vec<futures::channel::oneshot::Sender<desktop_runtime::Result<()>>>,
    result: impl Fn() -> desktop_runtime::Result<()>,
) {
    for waiter in waiters {
        let _ = waiter.send(result());
    }
}

impl Drop for NoteView {
    fn drop(&mut self) {
        self.load_phase.cancel();
        self.set_rename_state(RenameState::Idle);
        self.templates_cancel.cancel();
    }
}

impl Render for NoteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.title_actions[self.shown_title_actions().len()..]
            .iter()
            .any(|action| action.is_focused(window))
        {
            let summary = self
                .shown_summary()
                .filter(|_| !self.title.focus_handle(cx).is_rendered(window))
                .and_then(|id| self.shown_editor(&NoteTab::Summary(id)));
            match summary {
                Some(editor) => {
                    editor.update(cx, |editor, cx| editor.focus_at_start(window, cx));
                }
                None => {
                    self.title
                        .update(cx, |title, cx| title.focus_at_end(window, cx));
                }
            }
        }
        let summary = self.current.as_ref().map(|session| &session.summary);
        if let Some(gate) = super::note_lock::gate(summary, window, cx) {
            return match &self.title_bar {
                Some(leading) => div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(super::sidebar::title_bar(
                        leading,
                        crate::platform::windows::title_area(),
                        cx,
                    ))
                    .child(gate),
                None => gate,
            };
        }
        self.details.lock_row =
            summary.and_then(|summary| super::note_lock::menu_row(&summary.id, cx));
        self.update_keep_open(cx);
        let colors = theme(window);
        let full_width = self.full_width;
        let loading = self.load_phase.is_opening();
        let ready = self.current.is_some() && !loading;
        let tabs = self.tabs();
        let current = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        let now = cx.background_executor().now();
        self.tab_slide
            .take_if(|slide| !slide.running(&tabs, &current, now));
        let mut title_in_body = ready && current == NoteTab::Memos && self.memo_editor().is_some();
        let plain = current == NoteTab::Memos
            && tabs.len() == 1
            && self.mode == SessionMode::Inactive
            && !self.meeting_over();
        let title_date = self
            .details
            .metadata
            .title_date(&self.title.read(cx).buffer.text, self.clock);
        self.title.update(cx, |title, _| {
            title.set_editor_keys(plain);
            title.set_title_date(title_date.clone());
        });
        let body = match &current {
            NoteTab::Summary(id) if ready => {
                self.summary_view(&id.clone(), window, cx)
                    .map(|(view, titled)| {
                        title_in_body = titled;
                        view
                    })
            }
            NoteTab::Transcript if ready => self.current.clone().map(|session| {
                let transcript = self.transcript_view(session.summary.id.clone(), cx);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .when_some(self.top_player(colors, cx), |view, player| {
                        view.child(note_width(player, full_width))
                    })
                    .child(div().flex_1().min_h_0().child(transcript))
                    .into_any_element()
            }),
            _ => self.content.clone().map(|content| {
                div()
                    .relative()
                    .size_full()
                    .child(content)
                    .into_any_element()
            }),
        };
        for summary in self.summary_editors.values() {
            summary.editor.update(cx, |editor, cx| {
                editor.set_title_date(title_date.clone(), cx)
            });
        }
        let body = match (body, &self.current) {
            (Some(content), Some(session)) if current != NoteTab::Transcript => Some(
                upload::audio_drop_target(
                    content,
                    colors,
                    self.runtime.clone(),
                    session.summary.id.clone(),
                    window,
                    cx,
                )
                .into_any_element(),
            ),
            (body, _) => body,
        };
        for editor in self
            .editors()
            .into_iter()
            .chain(self.kept_version_preview())
        {
            editor.update(cx, |editor, cx| editor.set_full_width(full_width, cx));
        }
        if let Some(transcript) = &self.transcript {
            transcript.update(cx, |transcript, cx| {
                transcript.set_full_width(full_width, cx)
            });
        }
        let kept_version = (ready && current == NoteTab::Memos)
            .then(|| self.kept_version_view(colors, cx))
            .flatten();
        let target = (ready && kept_version.is_none())
            .then(|| self.find_target(&current, cx))
            .flatten();
        let kept_visible = kept_version.is_some();
        let body = kept_version.or(body);
        let searchable = target.is_some();
        if self.find.read(cx).visible()
            && let Some(unopened) = self
                .shown_editor(&current)
                .filter(|editor| editor.read(cx).load_failed())
        {
            let focused = self.find.focus_handle(cx).contains_focused(window, cx);
            self.find.update(cx, |find, cx| find.close(cx));
            if focused {
                unopened.focus_handle(cx).focus(window, cx);
            }
        }
        self.find.update(cx, |find, cx| {
            let replace = target.as_ref().is_some_and(|(_, replace)| *replace);
            find.set_target(target.map(|(target, _)| target), replace, cx)
        });
        let find_shown = searchable && self.find.read(cx).visible();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .capture_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, _| {
                if event.keystroke.key == "tab" {
                    this.tab_held = None;
                }
            }))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let handled = if this.tab_held.is_some() && event.keystroke.key == "tab"
                    || event.keystroke.key == "escape" && this.dismiss_live_transcript(cx)
                {
                    true
                } else if event.keystroke.key == "tab"
                    && !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && !modifiers.function
                {
                    this.step_title_actions(modifiers.shift, window, cx)
                } else if event.keystroke.key == "escape" {
                    let find = this.find.clone();
                    let close = this.searchable(cx) && find.read(cx).visible();
                    if close {
                        find.update(cx, |find, cx| find.dismiss(window, cx));
                    }
                    close
                } else {
                    this.find_shortcut(event, window, cx)
                };
                if handled {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && this.title.focus_handle(cx).is_focused(window)
                    && this.title.read(cx).buffer.marked.is_none()
                    && (this.has_unsaved_title(cx) || this.newer_session.is_some())
                {
                    this.restore_title(cx);
                    cx.stop_propagation();
                }
            }))
            .when(ready, |view| view.child(self.header(window, cx)))
            .when_some(
                self.title_bar.as_ref().filter(|_| !ready),
                |view, leading| {
                    view.child(super::sidebar::title_bar(
                        leading,
                        crate::platform::windows::title_area(),
                        cx,
                    ))
                },
            )
            .when(ready, |view| {
                view.child(note_width(self.pending_edits.clone(), full_width))
            })
            .when(find_shown, |view| {
                view.child(note_width(
                    div().px_3().pt_1().child(self.find.clone()),
                    full_width,
                ))
            })
            .when(loading, |view| {
                view.child(note_width(loading_skeleton(colors), full_width))
            })
            .when(!self.message.is_empty(), |view| {
                let rename_error = self.rename_state.is_failed();
                let actions = self.shown_title_actions();
                let saving = self.rename_state.is_saving();
                view.child(note_width(
                    div()
                        .id("note-message")
                        .a11y_status_language(
                            self.message.clone(),
                            rename_error,
                            self.message_locale,
                        )
                        .px_3()
                        .py_1()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(self.message.clone())
                        .when(!actions.is_empty(), |view| {
                            let retry = crate::i18n::t_resolved("Retry", cx);
                            let restore = crate::i18n::t_resolved("Restore", cx);
                            let drop = crate::i18n::t_resolved("Don't save", cx);
                            let action =
                                |id: &'static str, label: crate::i18n::LocalizedText, focus| {
                                    div()
                                        .id(id)
                                        .track_focus(focus)
                                        .flex_none()
                                        .rounded(radius::SM)
                                        .focus_visible(|style| style.bg(colors.accent))
                                        .a11y_button(label.text)
                                        .a11y_disabled_language(saving, label.locale)
                                        .when(saving, |button| button.opacity(0.5))
                                        .when(!saving, |button| button.cursor_pointer())
                                        .child(label.text)
                                };
                            let [retry_focus, restore_focus, drop_focus] = &self.title_actions;
                            view.child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(action("retry-title", retry, retry_focus).on_click(
                                        cx.listener(|this, _, _, cx| this.retry_title(cx)),
                                    ))
                                    .child(
                                        action("restore-title", restore, restore_focus).on_click(
                                            cx.listener(|this, _, _, cx| this.restore_title(cx)),
                                        ),
                                    )
                                    .when(actions.contains(drop_focus), |row| {
                                        row.child(action("drop-title", drop, drop_focus).on_click(
                                            cx.listener(|this, _, _, cx| this.drop_title_draft(cx)),
                                        ))
                                    }),
                            )
                        }),
                    full_width,
                ))
            })
            .when(
                self.details_notice && self.message.is_empty() && !loading,
                |view| {
                    let failed = crate::i18n::t_resolved(
                        if self.keep_open || self.shows_unopened_text(cx) {
                            DETAILS_INCOMPLETE
                        } else {
                            DETAILS_FAILED
                        },
                        cx,
                    );
                    view.child(note_width(
                        div()
                            .id("note-details-failed")
                            .a11y_status_language(failed.text, false, failed.locale)
                            .px_3()
                            .py_1()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(failed.text),
                        full_width,
                    ))
                },
            )
            .children(
                ready
                    .then(|| self.conflict_banner(colors, cx))
                    .flatten()
                    .map(|banner| note_width(banner, full_width)),
            )
            .when(ready && (!title_in_body || kept_visible), |view| {
                view.child(note_width(
                    div().pt_2().child(self.body_header(true, colors, cx)),
                    full_width,
                ))
            })
            .when_some(body, |view, content| {
                view.child(div().flex().flex_col().flex_1().min_h_0().child(content))
            })
            .when(self.menu || self.meeting_info.is_some(), |view| {
                view.child(self.menu_backdrop(window, cx))
            })
            .children(self.meeting_info_popover(colors, window, cx))
            .when(self.menu, |view| {
                view.child(gpui::deferred(self.menu(colors, window, cx)).with_priority(2))
            })
            .when_some(self.tab_menu.clone(), |view, (position, menu, _)| {
                view.child(self.tab_menu_view(position, menu, colors, cx))
            })
            .when_some(
                self.export.as_ref().map(|(modal, _)| modal.clone()),
                |view, modal| view.child(modal),
            )
            .children(self.history_dialog(colors, window, cx))
            .children(self.home_dialog(colors, window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_with_only_its_heading_is_not_counted_as_viewed() {
        let heading = |text: &str| {
            json!({
                "type": "heading",
                "attrs": {"level": 1},
                "content": [{"type": "text", "text": text}],
            })
        };
        let paragraph =
            json!({"type": "paragraph", "content": [{"type": "text", "text": "Shipped"}]});
        let doc = |blocks: Vec<Value>| json!({"type": "doc", "content": blocks}).to_string();
        for (body_format, body, viewed) in [
            ("markdown", "# Standup".to_owned(), false),
            ("markdown", "\n## Standup  \n\n".to_owned(), false),
            ("markdown", "Standup\n=======".to_owned(), false),
            ("markdown", "Standup".to_owned(), false),
            ("markdown", "# Standup\n\n- Shipped".to_owned(), true),
            ("markdown", "#hashtag only".to_owned(), true),
            ("markdown", "  \n".to_owned(), false),
            (
                "prosemirror_json",
                doc(vec![heading("Renamed since")]),
                false,
            ),
            (
                "prosemirror_json",
                doc(vec![heading("Standup"), paragraph.clone()]),
                true,
            ),
            ("prosemirror_json", doc(vec![paragraph]), true),
            (
                "prosemirror_json",
                doc(vec![
                    json!({"type": "paragraph", "content": [{"type": "text", "text": "Standup"}]}),
                ]),
                false,
            ),
            (
                "prosemirror_json",
                doc(vec![json!({"type": "paragraph"})]),
                false,
            ),
        ] {
            let document = match body_format {
                "markdown" => anlg_tiptap::md_to_tiptap_json(&body).unwrap(),
                _ => serde_json::from_str(&body).unwrap(),
            };
            assert_eq!(
                summary_document_has_body(document, "Standup"),
                viewed,
                "{body}"
            );
        }
    }

    #[test]
    fn note_tabs_follow_shipping_switcher_rules() {
        let summary: Arc<str> = "summary-1".into();
        let tabs = note_tabs(std::slice::from_ref(&summary), true);
        assert_eq!(
            tabs,
            [
                NoteTab::Summary(summary.clone()),
                NoteTab::Memos,
                NoteTab::Transcript
            ]
        );
        assert_eq!(
            current_tab(None, false, &tabs),
            NoteTab::Summary(summary.clone())
        );
        assert_eq!(current_tab(None, true, &tabs), NoteTab::Memos);
        let gone = NoteTab::Summary("removed".into());
        assert_eq!(
            current_tab(Some(&gone), false, &tabs),
            NoteTab::Summary(summary)
        );
        assert_eq!(
            current_tab(Some(&NoteTab::Transcript), false, &note_tabs(&[], false)),
            NoteTab::Memos
        );
    }

    #[test]
    fn overflow_menu_separates_only_groups_that_have_rows() {
        let row = |action| MenuItem::new(action, "", "");
        let rows = menu_rows(vec![
            vec![row(MenuAction::MoveTo)],
            vec![],
            vec![row(MenuAction::Export), row(MenuAction::OpenWindow)],
        ]);
        assert_eq!(
            rows.iter()
                .map(|row| (row.action, row.separator_before))
                .collect::<Vec<_>>(),
            [
                (MenuAction::MoveTo, false),
                (MenuAction::Export, true),
                (MenuAction::OpenWindow, false)
            ]
        );
    }

    #[test]
    fn command_option_arrows_cycle_the_note_views() {
        let tabs = note_tabs(&["summary".into()], true);
        assert_eq!(
            adjacent_tab(&tabs, &NoteTab::Transcript, true),
            Some(NoteTab::Summary("summary".into()))
        );
        assert_eq!(
            adjacent_tab(&tabs, &NoteTab::Memos, false),
            Some(NoteTab::Summary("summary".into()))
        );
    }

    struct FakeLevel(std::cell::Cell<bool>);

    impl crate::platform::window_level::WindowLevel for FakeLevel {
        fn always_on_top(&self, _: &Window) -> desktop_runtime::Result<bool> {
            Ok(self.0.get())
        }

        fn set_always_on_top(&self, _: &Window, on: bool) -> desktop_runtime::Result<()> {
            self.0.set(on);
            Ok(())
        }
    }

    #[gpui::test]
    fn always_on_top_sets_the_window_level_and_stays_open(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let level = std::rc::Rc::new(FakeLevel(std::cell::Cell::new(false)));
        cx.update(|cx| cx.set_global(crate::platform::window_level::WindowLevels(level.clone())));
        let window = cx.add_window(|window, cx| NoteView::new(runtime.clone(), window, cx));
        window
            .update(cx, |note, window, cx| {
                note.menu = true;
                note.always_on_top = crate::platform::window_level::window_level(cx)
                    .always_on_top(window)
                    .ok();
                note.choose_menu(MenuAction::AlwaysOnTop, window, cx);
                assert!(note.menu);
                let item = note
                    .menu_items(cx)
                    .into_iter()
                    .find(|item| item.action == MenuAction::AlwaysOnTop)
                    .unwrap();
                assert!(item.checked && !item.disabled);
            })
            .unwrap();
        assert!(level.0.get());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn summary_editor_is_not_collapsed_by_the_audio_drop_target(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Design critique".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let body = json!({"type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Decisions"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Keep the calendar step optional."}]}
        ]})
        .to_string();
        let id = session.clone();
        let insert = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                         VALUES ('critique-summary', ?, 'summary', '', 'prosemirror_json', ?, 0)"
                            .into(),
                        vec![json!(id), json!(body)],
                    )
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(insert.receive()).unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(session, cx));
        let mut summary = None;
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            summary = cx.debug_bounds("summary-editor");
            if summary.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let summary = summary.expect("the Summary tab shows its editor");
        assert!(
            summary.size.height > px(200.),
            "summary editor collapsed to {summary:?}"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_title_bar_header_keeps_more_in_a_minimum_width_window(cx: &mut gpui::TestAppContext) {
        struct Leading;
        impl Render for Leading {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().flex_shrink_0().w(px(126.))
            }
        }
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Quarterly planning".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let body = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hire two engineers."}]}
        ]})
        .to_string();
        let words = json!([{"text": "Hello"}]).to_string();
        let id = session.clone();
        let insert = runtime
            .submit(move |services| async move {
                for (sql, params) in [
                    (
                        "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                         VALUES ('planning-summary', ?, 'summary', 'Leadership offsite planning and hiring review', 'prosemirror_json', ?, 0)",
                        vec![json!(id), json!(body)],
                    ),
                    (
                        "INSERT INTO transcripts (id, session_id, words_json) VALUES ('planning-transcript', ?, ?)",
                        vec![json!(id), json!(words)],
                    ),
                    (
                        "UPDATE sessions SET folder_path = 'Clients/Northwind enterprise renewals' WHERE id = ?",
                        vec![json!(id)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })?;
                }
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(insert.receive()).unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let leading = cx.new(|_| Leading);
        note.update(cx, |note, cx| {
            note.set_title_bar(leading.into());
            note.open(session, cx);
        });
        cx.simulate_resize(gpui::size(px(500.), px(600.)));
        let mut settled = false;
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            settled = note.read_with(cx, |note, _| {
                note.tabs().len() == 3 && !note.details.folder_path.is_empty()
            });
            if settled {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(settled, "the note opens with three tabs and a folder");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let more = cx.debug_bounds("note-more").expect("the header shows More");
        assert!(
            more.right() <= px(500.),
            "More overflows the window: {more:?}"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn meeting_info_opens_under_the_date_and_stays_in_the_window(cx: &mut gpui::TestAppContext) {
        struct Leading;
        impl Render for Leading {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().flex_shrink_0().w(px(126.))
            }
        }
        struct Pane {
            note: Entity<NoteView>,
            aside: Pixels,
        }
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .child(div().flex_1().min_w_0().h_full().child(self.note.clone()))
                    .child(div().flex_shrink_0().w(self.aside))
            }
        }
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Quarterly planning".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (pane, cx) = cx.add_window_view(|window, cx| Pane {
            note: cx.new(|cx| NoteView::new(runtime.clone(), window, cx)),
            aside: px(0.),
        });
        let note = pane.read_with(cx, |pane, _| pane.note.clone());
        let leading = cx.new(|_| Leading);
        note.update(cx, |note, cx| {
            note.set_title_bar(leading.into());
            note.open(open.summary.id.clone(), cx);
        });
        let window = gpui::size(px(910.), px(600.));
        cx.simulate_resize(window);
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..400 {
            draw(cx);
            if cx.debug_bounds("note-calendar").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let date = cx
            .debug_bounds("note-calendar")
            .expect("a note without an event shows its date");
        cx.simulate_click(date.center(), gpui::Modifiers::none());
        for (width, aside) in [(910., 0.), (910., 320.), (500., 0.), (420., 0.)] {
            let window = gpui::size(px(width), window.height);
            cx.simulate_resize(window);
            pane.update(cx, |pane, cx| {
                pane.aside = px(aside);
                cx.notify();
            });
            draw(cx);
            draw(cx);
            let date = cx.debug_bounds("note-calendar").unwrap();
            let info = cx
                .debug_bounds("note-meeting-info")
                .expect("the date opens Meeting info");
            assert!(cx.debug_bounds("note-actions").is_none());
            assert_eq!(info.left(), date.left());
            assert!(
                info.top() >= date.bottom() && info.top() <= date.bottom() + px(8.),
                "Meeting info {info:?} isn't under the date {date:?}"
            );
            assert!(
                info.right() <= window.width && info.bottom() <= window.height,
                "Meeting info {info:?} leaves the window"
            );
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn install_recording_services(
        runtime: &RuntimeHandle,
        directory: &std::path::Path,
        cx: &mut gpui::VisualTestContext,
    ) {
        use crate::meeting::{capture::CaptureService, playback::Playback};

        struct Vault(PathBuf);
        impl anlg_storage::StorageRuntime for Vault {
            fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }

            fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
        }

        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(Vault(directory.into())),
            Arc::new(|_| Box::pin(async { Err(desktop_runtime::ServiceError::Closed) })),
        )
        .unwrap();
        cx.update(|_, cx| {
            cx.set_global(MeetingServices {
                capture,
                playback: Playback::test_channel().0,
                vault: directory.into(),
            });
        });
    }

    fn recording_workspace<'a>(
        cx: &'a mut gpui::TestAppContext,
        directory: &std::path::Path,
    ) -> (
        RuntimeHandle,
        Entity<crate::workspace::WorkspaceView>,
        &'a mut gpui::VisualTestContext,
    ) {
        use crate::workspace::WorkspaceView;

        cx.executor().allow_parking();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.join("library.sqlite"),
        })
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let lane = LaneContext {
            runtime: runtime.clone(),
        };
        let (workspace, cx) =
            cx.add_window_view(|window, cx| WorkspaceView::new(lane, ready, window, cx));
        settle(cx, |_| {
            matches!(
                *runtime.state().borrow(),
                desktop_runtime::RuntimeState::Ready
            )
        });
        (runtime, workspace, cx)
    }

    #[gpui::test]
    fn the_dock_centers_standalone_actions_and_hides_record_after_capture(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::chat::state::ChatEvent;
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        let (chat, note) =
            workspace.read_with(cx, |view, _| (view.chat().clone(), view.note().clone()));
        let switch = |cx: &mut gpui::VisualTestContext, event| {
            chat.update_in(cx, |chat, window, cx| chat.event(event, window, cx));
            settle(cx, |_| true);
        };
        let centered = |cx: &mut gpui::VisualTestContext, selector| {
            let panel = cx.debug_bounds("chat-right-panel").unwrap();
            let button = cx.debug_bounds(selector).unwrap();
            assert!((button.center().x - panel.left() / 2.).abs() <= px(1.));
            assert!(button.right() < panel.left());
            assert!(cx.debug_bounds("chat-cta").is_none());
        };
        assert!(cx.debug_bounds("chat-new-note").is_some());
        assert!(cx.debug_bounds("chat-cta").is_some());
        switch(cx, ChatEvent::OpenRightPanel);
        centered(cx, "chat-new-note");
        switch(cx, ChatEvent::Close);
        let session =
            block_on(runtime.create_note("Weekly sync".into()).unwrap().receive()).unwrap();
        workspace.update(cx, |view, cx| {
            view.open_session(session.summary.id.clone(), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some() && !note.details_pending
            })
        });
        assert!(cx.debug_bounds("record-note").is_none());
        install_recording_services(&runtime, directory.path(), cx);
        settle(cx, |cx| cx.debug_bounds("record-note").is_some());
        let record = cx.debug_bounds("record-note").unwrap();
        let ask = cx.debug_bounds("chat-cta").unwrap();
        assert!(record.right() < ask.left());
        switch(cx, ChatEvent::OpenRightPanel);
        centered(cx, "record-note");
        let recorded = block_on(runtime.create_note("Recorded".into()).unwrap().receive()).unwrap();
        let audio =
            crate::meeting::retention::session_directory(directory.path(), &recorded.summary.id)
                .unwrap();
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("audio.wav"), []).unwrap();
        note.update(cx, |note, cx| {
            note.show(recorded.clone(), cx);
            note.show(session.clone(), cx);
        });
        settle(cx, |cx| cx.debug_bounds("record-note").is_some());
        note.update(cx, |note, cx| note.show(recorded, cx));
        settle(cx, |cx| note.read_with(cx, |note, _| note.audio.is_some()));
        assert!(cx.debug_bounds("record-note").is_none());
        assert!(cx.debug_bounds("chat-cta").is_none());
        switch(cx, ChatEvent::Close);
        let full = cx.debug_bounds("chat-cta").unwrap();
        assert_eq!((full.left(), full.right()), (record.left(), ask.right()));
        switch(cx, ChatEvent::Open);
        assert!(cx.debug_bounds("chat-cta").is_none());
        assert!(cx.debug_bounds("record-note").is_none());
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![json!(session.summary.id.0), json!(r#"[{"text":"Hello"}]"#)],
        );
        note.update_in(cx, |note, window, cx| {
            note.show(session, cx);
            assert!(note.dock_record(window, cx).is_none());
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.has_transcript)
        });
        switch(cx, ChatEvent::OpenRightPanel);
        assert!(cx.debug_bounds("record-note").is_none());
        note.update(cx, |note, cx| {
            note.mode = SessionMode::Active;
            cx.notify();
        });
        settle(cx, |_| true);
        centered(cx, "record-note");
        note.update(cx, |note, cx| {
            note.mode = SessionMode::Finalizing;
            cx.notify();
        });
        settle(cx, |_| true);
        assert!(cx.debug_bounds("record-note").is_none());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_recorded_note_keeps_its_tabs_when_every_watch_is_taken(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        install_recording_services(&runtime, directory.path(), cx);
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = block_on(runtime.create_note("Weekly sync".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![
                json!(session.0),
                json!(r#"[{"id":"w","text":"Hello","start_ms":0,"end_ms":500,"channel":0}]"#),
            ],
        );
        let mut taken = Vec::new();
        while let Ok(watch) = block_on(
            runtime
                .watch_query("SELECT 1".into(), vec![])
                .unwrap()
                .receive(),
        ) {
            taken.push(watch);
        }
        workspace.update(cx, |view, cx| view.open_session(session, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some() && !note.details_pending
            })
        });
        note.read_with(cx, |note, _| {
            assert_eq!(note.message, "");
            assert!(note.tabs().contains(&NoteTab::Transcript));
        });
        assert!(cx.debug_bounds("record-note").is_none());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_offers_retry_when_its_interrupted_recording_is_all_it_has(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        install_recording_services(&runtime, directory.path(), cx);
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = block_on(runtime.create_note("Weekly sync".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO app_settings (id, value_json) VALUES ('capture_retry:' || ?, ?)",
            vec![json!(session.0), json!(r#"["chunk"]"#)],
        );
        workspace.update(cx, |view, cx| view.open_session(session, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.tabs().contains(&NoteTab::Transcript))
        });
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        settle(cx, |cx| cx.debug_bounds("transcript-retry").is_some());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn note_content_lines_up_with_the_ask_bar_unless_full_width_is_on(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        install_recording_services(&runtime, directory.path(), cx);
        let (playback, _commands) = crate::meeting::playback::Playback::test_channel();
        cx.update(|_, cx| cx.global_mut::<MeetingServices>().playback = playback);
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = block_on(runtime.create_note("Weekly sync".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let audio =
            crate::meeting::retention::session_directory(directory.path(), &session).unwrap();
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("audio.wav"), []).unwrap();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![
                json!(session.0),
                json!(r#"[{"id":"w","text":"Hello","start_ms":0,"end_ms":500,"channel":0}]"#),
            ],
        );
        workspace.update(cx, |view, cx| view.open_session(session, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.audio.is_some() && note.details.has_transcript
            })
        });
        let edges = |cx: &mut gpui::VisualTestContext, selector, inset: f32| {
            settle(cx, |cx| cx.debug_bounds(selector).is_some());
            let bounds = cx.debug_bounds(selector).unwrap();
            (bounds.left() + px(inset), bounds.right() - px(inset))
        };
        for width in [1440., 910., 420.] {
            cx.simulate_resize(gpui::size(px(width), px(600.)));
            for full_width in [false, true] {
                workspace.update(cx, |view, cx| view.set_note_full_width(full_width, cx));
                settle(cx, |_| true);
                let bar = edges(cx, "chat-cta", 0.);
                let expected = if full_width {
                    (px(12.), px(width - 12.))
                } else {
                    bar
                };
                note.update(cx, |note, cx| note.select_memos_tab(cx));
                settle(cx, |_| true);
                assert_eq!(edges(cx, "note-body-header", 12.), expected);
                note.update(cx, |note, cx| note.select_transcript_tab(cx));
                settle(cx, |_| true);
                assert_eq!(edges(cx, "note-body-header", 12.), expected);
                assert_eq!(edges(cx, "transcript-segment-0", 8.), expected);
                if !full_width {
                    assert_eq!(edges(cx, "play-pause", 0.).0, bar.0);
                    assert_eq!(edges(cx, "waveform", 0.).1, bar.1);
                }
            }
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_recording_tab_fits_a_long_translated_label(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new("ru")));
        let id = futures::executor::block_on(
            runtime.create_note("Weekly sync".into()).unwrap().receive(),
        )
        .unwrap()
        .summary
        .id;
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        workspace.update(cx, |view, cx| view.open_session(id, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.tabs().is_empty())
        });
        for width in [910., 420.] {
            cx.simulate_resize(gpui::size(px(width), px(600.)));
            note.update(cx, |note, cx| {
                note.mode = SessionMode::Finalizing;
                note.select_transcript_tab(cx);
            });
            settle(cx, |cx| cx.debug_bounds("note-transcript-tab").is_some());
            let tab = cx.debug_bounds("note-transcript-tab").unwrap();
            let more = cx.debug_bounds("note-more").unwrap();
            assert!(tab.right() <= more.left(), "{tab:?} covers {more:?}");
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn reversing_a_tab_switch_continues_from_where_the_tab_is(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        let id = futures::executor::block_on(
            runtime.create_note("Weekly sync".into()).unwrap().receive(),
        )
        .unwrap()
        .summary
        .id;
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        workspace.update(cx, |view, cx| view.open_session(id, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.tabs().is_empty())
        });
        note.update(cx, |note, cx| {
            note.mode = SessionMode::Finalizing;
            cx.notify();
        });
        settle(cx, |cx| cx.debug_bounds("note-transcript-tab").is_some());
        let width = |cx: &mut gpui::VisualTestContext, after: u64| {
            cx.executor().advance_clock(Duration::from_millis(after));
            note.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            cx.debug_bounds("note-transcript-tab").unwrap().size.width
        };
        let closed = width(cx, 1000);
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        assert_eq!(width(cx, 0), closed);
        let midway = width(cx, 60);
        assert!(midway > closed);
        note.update(cx, |note, cx| note.select_memos_tab(cx));
        assert_eq!(width(cx, 0), midway);
        assert_eq!(width(cx, 1000), closed);
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        let open = width(cx, 1000);
        assert!(open > midway);
        note.update(cx, |note, cx| note.select_memos_tab(cx));
        width(cx, 1000);
        cx.update(|_, cx| cx.set_reduce_motion(true));
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        assert_eq!(width(cx, 0), open);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn set_live(cx: &mut gpui::VisualTestContext, session: &SessionId, mode: Option<SessionMode>) {
        let live = mode.map(|mode| {
            let mut live = crate::meeting::live::LiveMeeting::new(session.clone(), mode);
            live.amplitude = 0.4;
            live
        });
        cx.update(|_, cx| {
            LiveState::global(cx)
                .unwrap()
                .update(cx, |state, cx| state.set(live, cx))
        });
        settle(cx, |_| true);
    }

    fn live_note<'a>(
        cx: &'a mut gpui::TestAppContext,
        directory: &std::path::Path,
    ) -> (
        RuntimeHandle,
        Entity<crate::workspace::WorkspaceView>,
        Entity<NoteView>,
        SessionId,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(LiveState::install);
        let (runtime, workspace, cx) = recording_workspace(cx, directory);
        install_recording_services(&runtime, directory, cx);
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = runtime.create_note("Weekly sync".into()).unwrap().receive();
        let id = futures::executor::block_on(open).unwrap().summary.id;
        workspace.update(cx, |view, cx| view.open_session(id.clone(), cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| cx.debug_bounds("record-note").is_some());
        (runtime, workspace, note, id, cx)
    }

    fn hover(cx: &mut gpui::VisualTestContext, at: gpui::Point<Pixels>) {
        cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
        cx.executor().advance_clock(Duration::from_millis(250));
        settle(cx, |_| true);
    }

    #[gpui::test]
    fn listening_shows_stop_and_the_live_transcript_only_on_hover(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, note, id, cx) = live_note(cx, directory.path());
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        for locale in ["en", "ru"] {
            cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new(locale)));
            set_live(cx, &id, Some(SessionMode::Active));
            assert_eq!(
                note.read_with(cx, |note, _| note.tabs()),
                [NoteTab::Memos],
                "the meeting keeps only the memo"
            );
            let away = gpui::point(px(450.), px(120.));
            hover(cx, away);
            let button = cx.debug_bounds("record-note").unwrap();
            assert!(cx.debug_bounds("dock-listening").is_some());
            assert!(cx.debug_bounds("dock-stop").is_none());
            assert!(cx.debug_bounds("live-transcript").is_none());

            hover(cx, button.center());
            assert!(cx.debug_bounds("dock-stop").is_some());
            assert_eq!(cx.debug_bounds("record-note"), Some(button));
            let popover = cx.debug_bounds("live-transcript").unwrap();
            assert!(popover.bottom() <= button.top());

            hover(cx, popover.center());
            assert!(cx.debug_bounds("live-transcript").is_some());
            assert!(cx.debug_bounds("dock-listening").is_some());
            hover(cx, away);
            assert!(cx.debug_bounds("live-transcript").is_none());

            hover(cx, button.center());
            cx.simulate_keystrokes("escape");
            settle(cx, |_| true);
            assert!(cx.debug_bounds("live-transcript").is_none());
            assert_eq!(
                note.read_with(cx, |note, _| note.session_id().cloned()),
                Some(id.clone())
            );
        }

        hover(cx, gpui::point(px(450.), px(120.)));
        note.update_in(cx, |note, window, cx| note.live_focus.focus(window, cx));
        settle(cx, |cx| cx.debug_bounds("live-transcript").is_some());
        assert!(cx.debug_bounds("dock-stop").is_some());
        cx.simulate_keystrokes("escape");
        settle(cx, |_| true);
        assert!(cx.debug_bounds("live-transcript").is_none());

        hover(cx, gpui::point(px(450.), px(120.)));
        let button = cx.debug_bounds("record-note").unwrap();
        hover(cx, button.center());
        assert!(cx.debug_bounds("live-transcript").is_some());
        workspace.update(cx, |view, cx| view.open_route(Route::Folders, false, cx));
        settle(cx, |cx| cx.debug_bounds("record-note").is_none());
        assert!(
            !note.update(cx, |note, cx| note.dismiss_live_transcript(cx)),
            "Esc is free for the next screen"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_accepted_stop_opens_the_summary_once(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _, note, id, cx) = live_note(cx, directory.path());
        let shown = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, _| {
                current_tab(
                    note.view.as_ref(),
                    note.mode == SessionMode::Active,
                    &note.tabs(),
                )
            })
        };
        set_live(cx, &id, Some(SessionMode::Active));
        note.update(cx, |note, cx| note.select_memos_tab(cx));
        let button = cx.debug_bounds("record-note").unwrap();
        let ask = cx.debug_bounds("chat-cta").unwrap();
        hover(cx, button.center());
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        settle(cx, |_| true);
        assert!(
            cx.debug_bounds("dock-stop").is_some(),
            "Stop stays until the recording ends"
        );
        assert!(cx.debug_bounds("live-transcript").is_some());
        assert_eq!(shown(cx), NoteTab::Memos);

        set_live(cx, &id, Some(SessionMode::Finalizing));
        assert!(cx.debug_bounds("record-note").is_none());
        assert!(cx.debug_bounds("live-transcript").is_none());
        let full = cx.debug_bounds("chat-cta").unwrap();
        assert_eq!((full.left(), full.right()), (button.left(), ask.right()));
        assert!(matches!(shown(cx), NoteTab::Summary(_)));
        assert!(cx.debug_bounds("summary-progress").is_some());

        note.update(cx, |note, cx| note.select_memos_tab(cx));
        set_live(cx, &id, Some(SessionMode::Finalizing));
        cx.update(|_, cx| {
            summary::SummaryJobs::global(cx).update(cx, |_, cx| {
                cx.emit(summary::SummaryEvent::AutoStarted(id.clone()))
            })
        });
        settle(cx, |_| true);
        assert_eq!(shown(cx), NoteTab::Memos);

        note.update(cx, |note, cx| note.step_view(true, cx));
        assert_eq!(shown(cx), NoteTab::Transcript);
        note.update(cx, |note, cx| note.step_view(true, cx));
        set_live(cx, &id, None);
        settle(cx, |cx| cx.debug_bounds("summary-no-transcript").is_some());
        assert!(cx.debug_bounds("summary-progress").is_none());

        set_live(cx, &id, Some(SessionMode::Active));
        assert_eq!(shown(cx), NoteTab::Memos);
        assert!(cx.debug_bounds("live-transcript").is_none());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn recording_controls_send_the_action_they_show(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        install_recording_services(&runtime, directory.path(), cx);
        let id = futures::executor::block_on(
            runtime.create_note("Weekly sync".into()).unwrap().receive(),
        )
        .unwrap()
        .summary
        .id;
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let sent = sent.clone();
            cx.subscribe(&note, move |_, event: &WorkspaceEvent, _| {
                if let WorkspaceEvent::Meeting(intent) = event {
                    sent.borrow_mut().push(format!("{intent:?}"));
                }
            })
            .detach();
        });
        workspace.update(cx, |view, cx| view.open_session(id.clone(), cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| cx.debug_bounds("record-note").is_some());
        let start = format!(
            "{:?}",
            MeetingIntent::Start {
                session_id: id.clone()
            }
        );
        let stop = format!(
            "{:?}",
            MeetingIntent::Stop {
                sessions: vec![id.clone()]
            }
        );
        use SessionMode::*;
        let mut wrong = Vec::new();
        for (shown, clicked, expected) in [
            (Active, Inactive, &stop),
            (Active, Finalizing, &stop),
            (Inactive, Active, &start),
            (Inactive, Finalizing, &stop),
            (Active, Active, &stop),
            (Inactive, Inactive, &start),
        ] {
            for in_menu in [false, true] {
                note.update(cx, |note, cx| {
                    note.mode = shown;
                    cx.notify();
                });
                settle(cx, |_| true);
                let more = cx.debug_bounds("note-more").expect("the header shows More");
                let target = if in_menu {
                    cx.simulate_click(more.center(), gpui::Modifiers::none());
                    settle(cx, |cx| cx.debug_bounds("note-actions").is_some());
                    let menu = cx.debug_bounds("note-actions").unwrap();
                    let top = note.read_with(cx, |note, cx| {
                        let items = note.menu_items(cx);
                        let listen = items
                            .iter()
                            .find(|item| matches!(item.action, MenuAction::Listen { .. }))
                            .map(|item| item.action)
                            .unwrap();
                        menu_row_top(&items, listen).unwrap()
                    });
                    gpui::point(menu.left() + px(40.), menu.top() + top + px(16.))
                } else {
                    cx.debug_bounds("record-note")
                        .expect("the dock shows Record or Stop")
                        .center()
                };
                cx.simulate_mouse_down(target, MouseButton::Left, gpui::Modifiers::none());
                note.update(cx, |note, _| note.mode = clicked);
                cx.simulate_mouse_up(target, MouseButton::Left, gpui::Modifiers::none());
                let got = std::mem::take(&mut *sent.borrow_mut());
                if got != [expected.clone()] {
                    let control = if in_menu { "menu" } else { "dock" };
                    wrong.push(format!(
                        "{control} shown {shown:?}, released {clicked:?}: {got:?}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");

        cx.update(|_, cx| {
            crate::application::lock::install_for_test(runtime.clone(), [id.clone()].into(), cx)
        });
        note.update(cx, |_, cx| cx.notify());
        settle(cx, |cx| cx.debug_bounds("note-more").is_none());
        assert!(cx.debug_bounds("record-note").is_none());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn move_to_in_the_more_menu_files_the_note(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let create = |title: &str| {
            futures::executor::block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap()
        };
        let filed = create("Pricing review").summary.id;
        for folder in (1..=12)
            .map(|n| format!("Team {n:02}"))
            .chain(["Clients".into()])
        {
            futures::executor::block_on(super::super::folder_picker::move_notes(
                &runtime,
                vec![filed.clone()].into(),
                folder.into(),
                true,
            ))
            .unwrap();
        }
        let id = create("Quarterly planning").summary.id;
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let moves = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let moves = moves.clone();
            cx.subscribe(&note, move |_, event: &NoteEvent, _| {
                if let NoteEvent::Request(OpenNote::Move {
                    ids,
                    folder,
                    create,
                }) = event
                {
                    moves
                        .borrow_mut()
                        .push((ids.clone(), folder.clone(), *create));
                }
            })
            .detach();
        });
        note.update(cx, |note, cx| note.open(id.clone(), cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.current.is_some())
        });
        let more = cx.debug_bounds("note-more").expect("the header shows More");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-actions").is_some());
        let menu = cx.debug_bounds("note-actions").unwrap();
        let move_to = menu_row(&note, MenuAction::MoveTo, cx);
        cx.simulate_click(move_to, gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-folder-picker").is_some());
        let picker = cx.debug_bounds("note-folder-picker").unwrap();
        assert!(
            !picker.intersects(&menu),
            "the folder picker {picker:?} covers the menu {menu:?}"
        );
        settle(cx, |cx| cx.debug_bounds("folder-picker:Clients").is_some());
        assert_eq!(
            cx.debug_bounds("folder-picker:Clients")
                .unwrap()
                .size
                .height,
            px(28.),
            "a list longer than the picker scrolls instead of squeezing its rows"
        );
        cx.simulate_input("Clients");
        settle(cx, |cx| cx.debug_bounds("folder-picker:Team 01").is_none());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (ids, folder, create) = moves.borrow_mut().pop().expect("picking a folder moves");
        assert_eq!(
            (&*ids, &*folder, create),
            (&[id.clone()][..], "Clients", false)
        );
        assert!(note.read_with(cx, |note, _| !note.menu && !note.folder_open));
        futures::executor::block_on(super::super::folder_picker::move_notes(
            &runtime, ids, folder, create,
        ))
        .unwrap();
        assert_eq!(
            execute(
                &runtime,
                "SELECT folder_path FROM sessions WHERE id = ?",
                vec![json!(id.0.as_ref())],
            )[0]["folder_path"],
            json!("Clients")
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn menu_row(
        note: &Entity<NoteView>,
        action: MenuAction,
        cx: &mut gpui::VisualTestContext,
    ) -> gpui::Point<Pixels> {
        let menu = cx.debug_bounds("note-actions").unwrap();
        let top = note
            .read_with(cx, |note, cx| menu_row_top(&note.menu_items(cx), action))
            .unwrap();
        gpui::point(menu.left() + px(40.), menu.top() + top + px(16.))
    }

    #[gpui::test]
    fn leaving_move_to_keeps_the_menu_focused(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Quarterly planning".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(open.summary.id.clone(), cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.current.is_some())
        });
        let more = cx.debug_bounds("note-more").expect("the header shows More");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-actions").is_some());
        let move_to = menu_row(&note, MenuAction::MoveTo, cx);
        cx.simulate_mouse_move(move_to, None, gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-folder-picker").is_some());
        let history = menu_row(&note, MenuAction::VersionHistory, cx);
        cx.simulate_mouse_move(history, None, gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-folder-picker").is_none());
        assert!(
            cx.update(|window, cx| note.read(cx).menu_focus.is_focused(window)),
            "the menu lost focus"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(note.read_with(cx, |note, _| !note.menu && note.current.is_some()));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn closing_meeting_info_hands_focus_back(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = futures::executor::block_on(
            runtime
                .create_note("Quarterly planning".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        workspace.update(cx, |view, cx| view.open_session(open.summary.id, cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| cx.debug_bounds("note-calendar").is_some());
        let title = note.read_with(cx, |note, cx| note.title.focus_handle(cx));
        cx.update(|window, cx| title.focus(window, cx));
        let date = cx.debug_bounds("note-calendar").unwrap().center();
        for outside in [false, true] {
            cx.simulate_click(date, gpui::Modifiers::none());
            settle(cx, |cx| cx.debug_bounds("note-meeting-info").is_some());
            assert!(cx.update(|window, cx| {
                let (info, _) = note.read(cx).meeting_info.as_ref().unwrap();
                info.focus_handle(cx).contains_focused(window, cx)
            }));
            if outside {
                cx.simulate_click(gpui::point(px(800.), px(500.)), gpui::Modifiers::none());
            } else {
                cx.simulate_keystrokes("tab escape");
            }
            settle(cx, |cx| cx.debug_bounds("note-meeting-info").is_none());
            assert!(cx.update(|window, _| title.is_focused(window)));
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_more_menu_offers_retranscribe_only_for_audio_without_a_transcript(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, cx) = recording_workspace(cx, directory.path());
        install_recording_services(&runtime, directory.path(), cx);
        let note = workspace.read_with(cx, |view, _| view.note().clone());
        let open = block_on(runtime.create_note("Weekly sync".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        let actions = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| {
                note.menu_items(cx)
                    .iter()
                    .map(|item| item.action)
                    .collect::<Vec<_>>()
            })
        };
        let first = [MenuAction::Listen { start: true }, MenuAction::MoveTo];

        workspace.update(cx, |view, cx| view.open_session(session.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some() && !note.details_pending && note.audio_task.is_none()
            })
        });
        let empty = actions(cx);
        assert_eq!(empty[..2], first);
        assert_eq!(empty.last(), Some(&MenuAction::Delete));
        assert!(!empty.contains(&MenuAction::Retranscribe));

        let audio =
            crate::meeting::retention::session_directory(directory.path(), &session).unwrap();
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("audio.wav"), []).unwrap();
        note.update(cx, |note, cx| note.load_audio(cx));
        settle(cx, |cx| note.read_with(cx, |note, _| note.audio.is_some()));
        let recorded = actions(cx);
        assert_eq!(recorded[..2], first);
        assert!(recorded.contains(&MenuAction::Retranscribe));
        note.update(cx, |note, _| note.mode = SessionMode::Finalizing);
        assert!(!actions(cx).contains(&MenuAction::Retranscribe));
        note.update(cx, |note, _| note.mode = SessionMode::Inactive);

        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![json!(session.0), json!(r#"[{"text":"Hello"}]"#)],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.has_transcript)
        });
        let transcribed = actions(cx);
        assert!(!transcribed.contains(&MenuAction::Retranscribe));
        assert!(transcribed.contains(&MenuAction::ShowAudio));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn pressing_outside_move_to_hands_focus_back(cx: &mut gpui::TestAppContext) {
        struct Pane {
            note: Entity<NoteView>,
            focus: FocusHandle,
        }
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .track_focus(&self.focus)
                    .child(self.note.clone())
            }
        }
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Quarterly planning".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (pane, cx) = cx.add_window_view(|window, cx| Pane {
            note: cx.new(|cx| NoteView::new(runtime.clone(), window, cx)),
            focus: cx.focus_handle(),
        });
        let (note, focus) = pane.read_with(cx, |pane, _| (pane.note.clone(), pane.focus.clone()));
        note.update(cx, |note, cx| note.open(open.summary.id.clone(), cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.current.is_some())
        });
        let more = cx.debug_bounds("note-more").expect("the header shows More");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-actions").is_some());
        let move_to = menu_row(&note, MenuAction::MoveTo, cx);
        cx.simulate_mouse_move(move_to, None, gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-folder-picker").is_some());
        assert!(!cx.update(|window, _| focus.is_focused(window)));
        cx.simulate_click(gpui::point(px(40.), px(500.)), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(note.read_with(cx, |note, _| !note.menu && !note.folder_open));
        assert!(
            cx.update(|window, _| focus.is_focused(window)),
            "focus did not return to the pane"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn see_all_folders_and_the_breadcrumb_open_the_notes_folder(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let id = futures::executor::block_on(
            runtime
                .create_note("Weekly product sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        futures::executor::block_on(super::super::folder_picker::move_notes(
            &runtime,
            vec![id.clone()].into(),
            "Research".into(),
            true,
        ))
        .unwrap();
        let folder: Arc<str> = execute(
            &runtime,
            "SELECT id FROM folders WHERE path = 'Research'",
            vec![],
        )[0]["id"]
            .as_str()
            .unwrap()
            .into();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let routes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let routes = routes.clone();
            cx.subscribe(&note, move |_, event: &NoteEvent, _| {
                if let NoteEvent::Open(route) = event {
                    routes.borrow_mut().push(route.clone());
                }
            })
            .detach();
        });
        note.update(cx, |note, cx| note.open(id, cx));
        cx.simulate_resize(gpui::size(px(910.), px(600.)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.folder_id.is_some())
                && cx.debug_bounds("note-breadcrumb-folder").is_some()
        });
        let breadcrumb = cx.debug_bounds("note-breadcrumb-folder").unwrap();
        cx.simulate_click(breadcrumb.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            routes.borrow_mut().pop(),
            Some(Route::Folder(folder.clone()))
        );

        let more = cx.debug_bounds("note-more").expect("the header shows More");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-actions").is_some());
        let move_to = menu_row(&note, MenuAction::MoveTo, cx);
        cx.simulate_click(move_to, gpui::Modifiers::none());
        settle(cx, |cx| cx.debug_bounds("note-folder-picker").is_some());
        let picker = cx.debug_bounds("note-folder-picker").unwrap();
        cx.simulate_click(
            gpui::point(picker.center().x, picker.bottom() - px(12.)),
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert_eq!(routes.borrow_mut().pop(), Some(Route::Folder(folder)));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_streaming_summary_scrolls_with_the_wheel(cx: &mut gpui::TestAppContext) {
        use futures::StreamExt;

        type Events = futures::channel::mpsc::UnboundedReceiver<
            Result<crate::meeting::ai::ProviderEvent, desktop_runtime::ServiceError>,
        >;
        struct StreamedSummary(std::sync::Mutex<Option<Events>>);
        impl crate::meeting::ai::ProviderAdapter for StreamedSummary {
            fn stream(
                &self,
                _request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<
                    futures::stream::BoxStream<
                        'static,
                        Result<crate::meeting::ai::ProviderEvent, desktop_runtime::ServiceError>,
                    >,
                    desktop_runtime::ServiceError,
                >,
            > {
                let events = self.0.lock().unwrap().take().expect("one summary request");
                Box::pin(async move { Ok(events.boxed()) })
            }
        }
        let (events, receiver) = futures::channel::mpsc::unbounded();
        let lines = |range: std::ops::RangeInclusive<u32>| {
            crate::meeting::ai::ProviderEvent::Text(
                range
                    .map(|line| format!("- Point {line} from the roadmap discussion\n"))
                    .collect(),
            )
        };
        events.unbounded_send(Ok(lines(1..=80))).unwrap();
        let provider = Arc::new(StreamedSummary(std::sync::Mutex::new(Some(receiver))));

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Roadmap sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let words = "We agreed to ship the pricing page next week after legal review and to move support to a shared channel. "
            .repeat(3)
            .split_whitespace()
            .enumerate()
            .map(|(index, word)| {
                json!({
                    "id": format!("w-{index}"),
                    "text": word,
                    "start_ms": index as i64 * 300,
                    "end_ms": index as i64 * 300 + 250,
                    "channel": 0,
                })
            })
            .collect::<Vec<_>>();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-roadmap', ?, ?)",
            vec![json!(session.0), json!(json!(words).to_string())],
        );
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('current_llm_provider', '\"openai\"'), ('current_llm_model', '\"gpt-5\"')",
            vec![],
        );
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(
                        async move { Ok(provider as Arc<dyn crate::meeting::ai::ProviderAdapter>) },
                    )
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        cx.update(|cx| {
            cx.set_global(crate::meeting::ai_view::AiViewServices {
                ai,
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            crate::ui::theme::UiFonts::init(cx);
        });
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some() && !note.load_phase.is_opening()
            })
        });
        note.update(cx, |note, cx| note.generate_summary(None, None, cx));
        let streamed = |cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(50));
            cx.debug_bounds("summary-streaming")
                .filter(|bounds| bounds.size.height > px(1000.))
        };
        settle(cx, |cx| streamed(cx).is_some());
        let before = streamed(cx).unwrap();
        cx.simulate_event(gpui::ScrollEvent {
            position: gpui::point(before.left() + px(40.), px(300.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-400.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let after = cx.debug_bounds("summary-streaming").unwrap();
        assert!(
            after.top() < before.top(),
            "the streamed summary stayed at {:?} after the wheel",
            before.top()
        );
        events.unbounded_send(Ok(lines(81..=120))).unwrap();
        settle(cx, |cx| {
            streamed(cx).is_some_and(|bounds| bounds.size.height > after.size.height)
        });
        assert_eq!(
            cx.debug_bounds("summary-streaming").unwrap().top(),
            after.top(),
            "more streamed text moved the reader"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_empty_summary_left_by_a_failed_run_offers_generate_after_a_restart(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Welcome to Anarlog".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('current_llm_provider', '\"ollama\"'), ('current_llm_model', '\"qwen3:1.7b\"')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, template_id, title, body_format, body, sort_order)
             VALUES ('failed-summary', ?, 'summary', '', 'Summary', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[]}', 0)",
            vec![json!(session.0)],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(session, cx));
        let mut generate = None;
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            generate = cx.debug_bounds("generate-summary");
            if generate.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            generate.is_some(),
            "the empty summary offers Generate summary"
        );
        assert!(cx.debug_bounds("summary-editor").is_none());

        let cleared =
            futures::executor::block_on(runtime.create_note("Cleared".into()).unwrap().receive())
                .unwrap();
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, template_id, title, body_format, body, sort_order)
             VALUES ('cleared-summary', ?, 'summary', '', 'Summary', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}', 0)",
            vec![json!(cleared.summary.id.0)],
        );
        note.update(cx, |note, cx| note.open(cleared.summary.id.clone(), cx));
        let mut editor = None;
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            editor = cx.debug_bounds("summary-editor");
            if editor.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(editor.is_some(), "a cleared summary opens its editor");
        assert!(cx.debug_bounds("generate-summary").is_none());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_recorded_note_without_a_summary_takes_a_typed_title(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-recorded', ?, ?)",
            vec![
                json!(session.0),
                json!(r#"[{"id":"w-0","text":"Hello","start_ms":0,"end_ms":250,"channel":0}]"#),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(session, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some()
                    && !note.load_phase.is_opening()
                    && note.details.has_transcript
            })
        });
        cx.update(|window, cx| {
            let title = note.read(cx).title.focus_handle(cx);
            title.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Retro");
        assert_eq!(
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text.clone()),
            "Retro",
            "the title takes typing before the note has a summary"
        );
        cx.simulate_keystrokes("enter");
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|current| current.summary.title.as_ref() == "Retro")
            })
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_finishing_mid_title_leaves_the_typing_in_the_title(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body)
             VALUES ('summary', ?, 'summary', '', 'prosemirror_json', ?)",
            vec![
                json!(session.0),
                json!(json!({"type": "doc", "content": []}).to_string()),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        cx.update(|window, _| window.activate_window());
        note.update(cx, |note, cx| note.open(session, cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some()
                    && !note.load_phase.is_opening()
                    && !note.details.summaries.is_empty()
            })
        });
        cx.update(|window, cx| {
            let title = note.read(cx).title.focus_handle(cx);
            title.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Ret");
        execute(
            &runtime,
            "UPDATE session_documents SET body = ? WHERE id = 'summary'",
            vec![json!(
                json!({"type": "doc", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "Ship it."}]}
                ]})
                .to_string()
            )],
        );
        let summary = DocumentId("summary".into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.details.summaries.iter().any(summary_written)
            })
        });
        cx.simulate_input("ro");
        assert_eq!(
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text.clone()),
            "Retro",
            "the finished summary doesn't take the title's typing"
        );
        cx.simulate_keystrokes("enter");
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.current
                    .as_ref()
                    .is_some_and(|current| current.summary.title.as_ref() == "Retro")
                    && note
                        .summary_editors
                        .get(&summary)
                        .and_then(|summary| summary.editor.read(cx).document_body())
                        .and_then(|body| first_line_title(&body))
                        .as_deref()
                        == Some("Retro")
            })
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn enter_in_the_header_title_saves_it_whole(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("".into()).unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-recorded', ?, ?)",
            vec![
                json!(session.0),
                json!(r#"[{"id":"w-0","text":"Hello","start_ms":0,"end_ms":250,"channel":0}]"#),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        cx.update(|window, _| window.activate_window());
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.is_some()
                    && !note.load_phase.is_opening()
                    && note.tabs().contains(&NoteTab::Transcript)
            })
        });
        let init = EditorInit {
            session_id: session.clone(),
            document: open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let memo = cx.update(|window, cx| {
            let runtime = runtime.clone();
            cx.new(|cx| EditorPane::new(LaneContext { runtime }, init, window, cx))
        });
        note.update(cx, |note, cx| {
            note.set_content(&session, memo.clone().into(), cx);
            note.select_tab(NoteTab::Memos, cx);
        });
        settle(cx, |cx| memo.read_with(cx, |memo, _| memo.is_loaded()));
        let memo_body = memo.read_with(cx, |memo, _| memo.document_body());
        note.update(cx, |note, cx| note.select_tab(NoteTab::Transcript, cx));
        cx.update(|window, cx| {
            let title = note.read(cx).title.focus_handle(cx);
            title.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Retro");
        cx.simulate_keystrokes("left left enter");
        assert_eq!(
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text.clone()),
            "Retro",
            "the title keeps the text after the caret"
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|current| current.summary.title.as_ref() == "Retro")
            })
        });
        assert_eq!(
            memo.read_with(cx, |memo, _| memo.document_body()),
            memo_body,
            "the hidden memo is unchanged"
        );
        note.update(cx, |note, cx| note.select_tab(NoteTab::Memos, cx));
        cx.simulate_resize(gpui::size(px(540.), px(600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let header = cx.debug_bounds("note-body-title").unwrap();
        assert!(header.top() >= cx.debug_bounds("note-more").unwrap().bottom());
        cx.simulate_click(header.center(), gpui::Modifiers::none());
        let title = note.read_with(cx, |note, _| note.title.clone());
        let composed = "회의록 — Long project kickoff and design review for the next release";
        title.update_in(cx, |title, window, cx| {
            use gpui::EntityInputHandler as _;
            assert!(title.focus_handle(cx).is_focused(window));
            title.replace_and_mark_text_in_range(Some(0..5), "ㅎ", Some(1..1), window, cx);
            title.replace_text_in_range(None, composed, window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let wrapped = cx.debug_bounds("note-body-title").unwrap();
        assert!(wrapped.size.height > header.size.height);
        assert!(cx.debug_bounds("note-metadata").unwrap().top() >= wrapped.bottom());
        cx.simulate_keystrokes("enter");
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|s| s.summary.title.as_ref() == composed)
            })
        });
        assert_eq!(
            memo.read_with(cx, |memo, _| memo.document_body()),
            memo_body
        );
        memo.update_in(cx, |memo, window, cx| memo.focus_at_start(window, cx));
        cx.simulate_keystrokes("up");
        title.update_in(cx, |title, window, cx| {
            assert!(title.focus_handle(cx).is_focused(window));
            assert!(title.buffer.cursor > 0 && title.buffer.cursor < composed.len());
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct SummaryFixture {
        runtime: RuntimeHandle,
        open: OpenSession,
        note: Entity<NoteView>,
        _directory: tempfile::TempDir,
    }

    fn summary_body(title: &str, text: &str) -> String {
        json!({"type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": title}]},
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}
        ]})
        .to_string()
    }

    fn execute(runtime: &RuntimeHandle, sql: &'static str, params: Vec<Value>) -> Vec<Value> {
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), params)
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap()
    }

    fn stored_body(runtime: &RuntimeHandle, id: &str) -> String {
        execute(
            runtime,
            "SELECT body FROM session_documents WHERE id = ?",
            vec![json!(id)],
        )[0]["body"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..600 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the note did not settle");
    }

    fn summary_fixture<'a>(
        cx: &'a mut gpui::TestAppContext,
        title: &str,
        summaries: &[&'static str],
    ) -> (SummaryFixture, &'a mut gpui::VisualTestContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap();
        for (order, id) in summaries.iter().enumerate() {
            execute(
                &runtime,
                "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                 VALUES (?, ?, 'summary', '', 'prosemirror_json', ?, ?)",
                vec![
                    json!(id),
                    json!(open.summary.id),
                    json!(summary_body(title, "Body")),
                    json!(order),
                ],
            );
        }
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.open(open.summary.id.clone(), cx));
        let first = DocumentId(summaries[0].into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&first))
        });
        let fixture = SummaryFixture {
            runtime,
            open,
            note,
            _directory: directory,
        };
        (fixture, cx)
    }

    const REFUSE_REMOVAL: &str = "CREATE TRIGGER refuse_removal BEFORE UPDATE OF deleted_at ON session_documents BEGIN SELECT RAISE(ABORT, 'busy'); END";

    #[gpui::test]
    fn a_failed_summary_removal_returns_to_the_edited_summary_until_a_retry_removes_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let second = NoteTab::Summary("second".into());
        note.update(cx, |note, cx| note.select_tab(second.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .get(&DocumentId("second".into()))
                    .is_some_and(|summary| summary.editor.read(cx).is_loaded())
            })
        });
        let editor = summary_editor(&note, "second", cx);
        let edited = summary_body("Standup", "Edited");
        edit_summary(&editor, edited, cx);
        drop(editor);
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        note.update(cx, |note, cx| note.remove_summary("second".into(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, cx| {
            assert_eq!(note.view.as_ref(), Some(&second));
            assert!(note.tabs().contains(&second));
            let body = note.summary_editors[&DocumentId("second".into())]
                .editor
                .read(cx)
                .document_body()
                .unwrap();
            assert!(body.contains("Edited"), "{body}");
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        assert!(stored_body(&fixture.runtime, "second").contains("Edited"));

        execute(&fixture.runtime, "DROP TRIGGER refuse_removal", vec![]);
        note.update(cx, |note, cx| note.remove_summary("second".into(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.summaries.len() == 1)
        });
        note.read_with(cx, |note, _| {
            assert!(!note.tabs().contains(&second));
            assert_eq!(note.view, Some(NoteTab::Summary("first".into())));
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_late_summary_removal_failure_keeps_the_tab_chosen_since(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let first = NoteTab::Summary("first".into());
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
            note.remove_summary("second".into(), cx);
            assert_eq!(note.view.as_ref(), Some(&first));
            note.select_tab(NoteTab::Memos, cx);
            note.select_tab(first.clone(), cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| assert_eq!(note.view.as_ref(), Some(&first)));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn removing_a_summary_again_waits_for_the_removal_already_running(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let second = NoteTab::Summary("second".into());
        note.update(cx, |note, cx| note.select_tab(second.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .get(&DocumentId("second".into()))
                    .is_some_and(|summary| summary.editor.read(cx).is_loaded())
            })
        });
        execute(
            &fixture.runtime,
            "CREATE TABLE refused_removals (id TEXT)",
            vec![],
        );
        execute(
            &fixture.runtime,
            "CREATE TRIGGER refuse_first_removal BEFORE UPDATE OF deleted_at ON session_documents
             WHEN NOT EXISTS (SELECT 1 FROM refused_removals)
             BEGIN INSERT INTO refused_removals VALUES (OLD.id); SELECT RAISE(FAIL, 'busy'); END",
            vec![],
        );
        let remove_twice = |cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, cx| {
                note.remove_summary("second".into(), cx);
                note.remove_summary("second".into(), cx);
                assert_eq!(note.view, Some(NoteTab::Summary("first".into())));
            })
        };

        remove_twice(cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| assert_eq!(note.view.as_ref(), Some(&second)));
        let editor = summary_editor(&note, "second", cx);
        edit_summary(&editor, summary_body("Standup", "Typed later"), cx);
        drop(editor);
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        assert!(stored_body(&fixture.runtime, "second").contains("Typed later"));
        note.read_with(cx, |note, _| assert!(note.tabs().contains(&second)));

        remove_twice(cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.summaries.len() == 1)
        });
        note.read_with(cx, |note, _| {
            assert!(!note.tabs().contains(&second));
            assert_eq!(note.view, Some(NoteTab::Summary("first".into())));
            assert_eq!(note.message, "");
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_being_removed_cannot_be_opened_until_its_removal_fails(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second", "third"]);
        let note = fixture.note.clone();
        let tab = |id: &'static str| NoteTab::Summary(id.into());
        let summaries = |note: &NoteView| {
            let mut tabs = note.tabs();
            tabs.retain(|tab| matches!(tab, NoteTab::Summary(_)));
            tabs
        };
        let remove_both = |cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, cx| {
                note.select_tab(tab("second"), cx);
                note.remove_summary("second".into(), cx);
                assert_eq!(summaries(note), [tab("first"), tab("third")]);
                note.select_tab(tab("third"), cx);
                note.remove_summary("third".into(), cx);
                assert_eq!(summaries(note), [tab("first")]);
                assert_eq!(note.shown_summary().as_deref(), Some("first"));
            })
        };
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        remove_both(cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| summaries(note).len() == 3)
        });
        note.read_with(cx, |note, _| {
            assert_eq!(note.shown_summary().as_deref(), Some("third"));
            assert_ne!(note.message, "");
        });

        execute(&fixture.runtime, "DROP TRIGGER refuse_removal", vec![]);
        remove_both(cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                assert_eq!(summaries(note), [tab("first")]);
                note.details.summaries.len() == 1
            })
        });
        note.read_with(cx, |note, _| {
            assert_eq!(note.shown_summary().as_deref(), Some("first"));
            assert_eq!(note.message, "");
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    fn unsaved_summary(
        fixture: &SummaryFixture,
        id: &'static str,
        cx: &mut gpui::VisualTestContext,
    ) {
        let note = &fixture.note;
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary(id.into()), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .get(&DocumentId(id.into()))
                    .is_some_and(|summary| summary.editor.read(cx).is_loaded())
            })
        });
        execute(&fixture.runtime, REFUSE_TEXT, vec![]);
        let editor = summary_editor(note, id, cx);
        edit_summary(&editor, summary_body("Standup", "Typed here"), cx);
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.has_failed_save())
        });
    }

    const REFUSE_TEXT: &str =
        "CREATE TRIGGER IF NOT EXISTS refuse_text BEFORE UPDATE OF body ON session_documents
         BEGIN SELECT RAISE(ABORT, 'busy'); END";

    const REMOVE_ELSEWHERE: &str =
        "UPDATE session_documents SET deleted_at = '2099-01-01T00:00:00.000Z' WHERE id = ?";

    #[gpui::test]
    fn tabbing_into_a_summary_keeps_it_when_an_earlier_removal_fails(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let first = NoteTab::Summary("first".into());
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
            note.remove_summary("second".into(), cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        note.update_in(cx, |note, window, cx| {
            window.blur(cx);
            assert!(note.tab_to_text(window, cx));
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| assert_eq!(note.view.as_ref(), Some(&first)));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_unsaved_summary_removed_elsewhere_stays_until_it_is_removed_here(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let second = NoteTab::Summary("second".into());
        unsaved_summary(&fixture, "second", cx);
        execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!("second")]);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.unstored.contains("second"))
        });
        note.read_with(cx, |note, cx| {
            assert_eq!(note.shown_summary().as_deref(), Some("second"));
            assert!(note.summary_markdown("second", cx).contains("Typed here"));
        });

        execute(
            &fixture.runtime,
            "UPDATE session_documents SET deleted_at = NULL WHERE id = ?",
            vec![json!("second")],
        );
        note.update(cx, |note, cx| {
            note.remove_summary("second".into(), cx);
            assert!(!note.has_unsaved_summary(cx));
            assert!(!note.tabs().contains(&second));
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.tabs().contains(&second))
        });
        let stored = execute(
            &fixture.runtime,
            "SELECT deleted_at FROM session_documents WHERE id = ?",
            vec![json!("second")],
        );
        assert_eq!(stored[0]["deleted_at"], Value::Null);
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_draft_whose_summary_moved_to_another_note_closes_without_changing_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let menu = || TabMenu::Summary("first".into());
        unsaved_summary(&fixture, "first", cx);
        let other = futures::executor::block_on(
            fixture
                .runtime
                .create_note("Other".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET session_id = ? WHERE id = 'first'",
            vec![json!(other.summary.id)],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.unstored.contains("first"))
        });
        let stored = || {
            execute(
                &fixture.runtime,
                "SELECT * FROM session_documents WHERE id = 'first'",
                vec![],
            )
        };
        let moved = stored();

        note.update(cx, |note, cx| {
            assert_eq!(note.shown_summary().as_deref(), Some("first"));
            assert_eq!(
                note.tab_menu_items(&menu(), cx),
                [
                    ("Copy", false, false),
                    ("Regenerate", true, false),
                    ("Remove", false, true)
                ]
            );
            note.choose_native_tab_menu(&session, menu(), "Copy", cx);
            let copied = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap();
            assert!(copied.contains("Typed here"), "{copied}");
            note.choose_native_tab_menu(&session, menu(), "Remove", cx);
            assert!(!note.has_unsaved_summary(cx));
            assert_ne!(note.shown_summary().as_deref(), Some("first"));
        });
        cx.run_until_parked();
        assert_eq!(stored(), moved);
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn unsaved_summaries_can_be_removed_after_the_details_fail(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let remove = |id: &'static str, cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, cx| {
                note.select_tab(NoteTab::Summary(id.into()), cx);
                note.choose_native_tab_menu(&session, TabMenu::Summary(id.into()), "Remove", cx);
            });
            settle(cx, |cx| {
                note.read_with(cx, |note, _| {
                    !note.summary_editors.contains_key(&DocumentId(id.into()))
                        && !note.tabs().contains(&NoteTab::Summary(id.into()))
                })
            });
        };
        unsaved_summary(&fixture, "second", cx);
        unsaved_summary(&fixture, "first", cx);
        execute(
            &fixture.runtime,
            "ALTER TABLE folders RENAME TO folders_away",
            vec![],
        );
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET sort_order = sort_order + 1",
            vec![],
        );
        settle(cx, |cx| note.read_with(cx, |note, _| note.details_failed));
        execute(
            &fixture.runtime,
            "ALTER TABLE folders_away RENAME TO folders",
            vec![],
        );

        execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!("first")]);
        let first = summary_editor(&note, "first", cx);
        settle(cx, |cx| {
            first.read_with(cx, |editor, _| editor.is_remotely_deleted())
        });
        drop(first);
        note.read_with(cx, |note, cx| assert!(note.has_unsaved_summary(cx)));
        remove("second", cx);
        remove("first", cx);
        note.read_with(cx, |note, cx| {
            assert!(!note.has_unsaved_summary(cx));
            assert_eq!(note.message, "");
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_menu_opened_on_a_draft_does_not_remove_the_restored_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        let session = json!(fixture.open.summary.id);
        unsaved_summary(&fixture, "first", cx);
        execute(
            &fixture.runtime,
            "UPDATE sessions SET deleted_at = '2099-01-01T00:00:00.000Z' WHERE id = ?",
            vec![session.clone()],
        );
        execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!("first")]);
        let editor = summary_editor(&note, "first", cx);
        let gone = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.is_remotely_deleted())
        };
        settle(cx, gone);
        note.update(cx, |note, cx| {
            let menu = TabMenu::Summary("first".into());
            let on_draft = note.is_draft_menu(&menu, cx);
            note.tab_menu = Some((Point::default(), menu, on_draft));
        });

        execute(
            &fixture.runtime,
            "UPDATE session_documents SET deleted_at = NULL, updated_at = '2099-01-02T00:00:00.000Z' WHERE id = ?",
            vec![json!("first")],
        );
        execute(
            &fixture.runtime,
            "UPDATE sessions SET deleted_at = NULL WHERE id = ?",
            vec![session],
        );
        settle(cx, |cx| !gone(cx));
        drop(editor);
        note.update(cx, |note, cx| {
            note.choose_open_tab_menu("Remove", cx);
            assert!(note.tab_menu.is_none());
            assert!(note.summary_removals.is_empty());
            assert!(note.has_unsaved_summary(cx));
            note.summary_editors.clear();
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn copying_a_saved_summary_after_the_details_fail_takes_the_saved_text(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        let editor = summary_editor(&note, "first", cx);
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_loaded())
        });
        note.update(cx, |note, _| {
            note.details_task = None;
            note.details_failed = true;
        });
        edit_summary(&editor, summary_body("Standup", "Typed here"), cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        note.read_with(cx, |note, cx| {
            assert!(note.summary_markdown("first", cx).contains("Typed here"));
        });
        drop(editor);
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn copying_a_draft_too_large_to_save_takes_the_text_on_screen(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let editor = summary_editor(&note, "first", cx);
        execute(&fixture.runtime, REFUSE_TEXT, vec![]);
        let href = "x".repeat(desktop_runtime::MAX_DOCUMENT_BYTES - 1000);
        let body = json!({ "type": "doc", "content": [{ "type": "paragraph", "content": [
            { "type": "text", "text": "Link", "marks": [{ "type": "link", "attrs": { "href": href } }] }
        ] }] });
        edit_summary(&editor, body.to_string(), cx);
        editor.update_in(cx, |editor, window, cx| {
            let text = "Typed here ".repeat(100);
            gpui::EntityInputHandler::replace_text_in_range(editor, None, &text, window, cx);
            assert!(editor.document_body().is_none());
        });
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.has_failed_save())
        });
        drop(editor);
        for removed in [false, true] {
            if removed {
                execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!("first")]);
                settle(cx, |cx| {
                    note.read_with(cx, |note, _| note.details.unstored.contains("first"))
                });
            }
            note.update(cx, |note, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("Before".into()));
                let menu = TabMenu::Summary("first".into());
                note.choose_native_tab_menu(&session, menu, "Copy", cx);
                let copied = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap();
                assert!(copied.contains("Typed here"));
                assert!(
                    note.summary_editors
                        .contains_key(&DocumentId("first".into()))
                );
            });
        }
        note.update(cx, |note, cx| {
            let menu = TabMenu::Summary("first".into());
            note.choose_native_tab_menu(&session, menu, "Remove", cx);
            assert!(note.summary_editors.is_empty());
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_draft_is_not_regenerated_from_a_picker_opened_before(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        unsaved_summary(&fixture, "first", cx);
        note.update_in(cx, |note, window, cx| note.open_picker(window, cx));
        execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!("first")]);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.details.unstored.contains("first"))
        });
        note.update(cx, |note, cx| {
            note.regenerate(cx);
            assert!(
                summary::SummaryJobs::global(cx)
                    .read(cx)
                    .job(&session)
                    .is_none()
            );
            note.summary_editors.clear();
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_menu_left_open_on_another_tab_does_not_regenerate_the_shown_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let session = fixture.open.summary.id.clone();
        fixture.note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
            let menu = TabMenu::Summary("second".into());
            note.tab_menu = Some((Point::default(), menu, false));
            note.select_tab(NoteTab::Summary("first".into()), cx);
            note.choose_open_tab_menu("Regenerate", cx);
            assert!(
                summary::SummaryJobs::global(cx)
                    .read(cx)
                    .job(&session)
                    .is_none()
            );
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_finished_removal_leaves_the_next_note_alone(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let other = futures::executor::block_on(
            fixture
                .runtime
                .create_note("Other".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        note.update(cx, |note, cx| {
            note.remove_summary("second".into(), cx);
            note.current = Some(Arc::new(other));
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_removals.is_empty())
        });
        note.read_with(cx, |note, _| {
            assert!(note.tabs().contains(&NoteTab::Summary("second".into())));
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_removal_leaves_the_opened_template_picker_on_its_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);
        note.update_in(cx, |note, window, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
            note.remove_summary("second".into(), cx);
            note.open_picker(window, cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| {
            assert_eq!(note.shown_summary().as_deref(), Some("first"));
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_removal_leaves_the_summary_being_typed_in_open(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);
        let first = summary_editor(&note, "first", cx);
        settle(cx, |cx| first.read_with(cx, |editor, _| editor.is_loaded()));
        for click in [false, true] {
            note.update(cx, |note, cx| {
                note.select_tab(NoteTab::Summary("second".into()), cx);
                note.remove_summary("second".into(), cx);
                assert!(note.message.is_empty());
                if !click {
                    first.update(cx, |editor, cx| {
                        editor.replace_content(&summary_body("Standup", "Typed here"), cx)
                    });
                }
            });
            if click {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                let editor = cx.debug_bounds("summary-editor").unwrap();
                cx.simulate_click(editor.center(), gpui::Modifiers::default());
            }
            settle(cx, |cx| {
                note.read_with(cx, |note, _| !note.message.is_empty())
            });
            note.read_with(cx, |note, _| {
                assert_eq!(note.shown_summary().as_deref(), Some("first"));
                assert!(note.tabs().contains(&NoteTab::Summary("second".into())));
            });
        }
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_removal_does_not_select_a_summary_that_is_gone(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second", "third"]);
        let note = fixture.note.clone();
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("third".into()), cx);
            note.remove_summary("third".into(), cx);
            note.details
                .summaries
                .retain(|summary| &*summary.id.0 != "third");
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| {
            assert_eq!(note.shown_summary().as_deref(), Some("second"));
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_summary_removal_closes_find_before_returning(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        note.update_in(cx, |note, window, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
            note.remove_summary("second".into(), cx);
            note.find
                .update(cx, |find, cx| find.toggle_replace(window, cx));
            assert!(note.find.read(cx).visible());
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, cx| {
            assert_eq!(note.view, Some(NoteTab::Summary("second".into())));
            assert!(!note.find.read(cx).visible());
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_summary_removal_is_not_reported_on_the_next_note(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        cx.update(|_, cx| toasts::install(cx));
        let note = fixture.note.clone();
        let next = futures::executor::block_on(
            fixture
                .runtime
                .create_note("Next".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        execute(&fixture.runtime, REFUSE_REMOVAL, vec![]);

        note.update(cx, |note, cx| {
            note.remove_summary("second".into(), cx);
            note.show(next.clone(), cx);
        });
        let failure = "Could not remove the summary: Something went wrong. Try again.";
        settle(cx, |cx| cx.update(|_, cx| toasts::is_showing(failure, cx)));
        note.read_with(cx, |note, _| {
            assert_eq!(note.session_id(), Some(&next.summary.id));
            assert_eq!(note.message, "");
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn native_memo_copy_does_not_read_a_different_note(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "New note", &["summary"]);
        fixture.note.update(cx, |note, cx| {
            let session = &fixture.open.summary.id;
            note.view = Some(NoteTab::Memos);
            note.details.memo = ("Private memo".into(), "markdown".into());
            note.choose_native_tab_menu(session, TabMenu::Memo, "Copy", cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("Private memo".into())
            );
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("unchanged".into()));
            note.choose_native_tab_menu(&SessionId("previous".into()), TabMenu::Memo, "Copy", cx);
            crate::application::lock::install_for_test(
                fixture.runtime.clone(),
                [session.clone()].into(),
                cx,
            );
            note.choose_native_tab_menu(session, TabMenu::Memo, "Copy", cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("unchanged".into())
            );
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn copying_a_memo_takes_the_text_on_screen(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["summary"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let document = fixture.open.note.clone().unwrap();
        let memo_id = document.id.clone();
        let open = |document: DocumentSnapshot, cx: &mut gpui::VisualTestContext| {
            let init = EditorInit {
                session_id: session.clone(),
                document,
                return_focus: cx.update(|_, cx| cx.focus_handle()),
            };
            let runtime = fixture.runtime.clone();
            let memo = cx.update(|window, cx| {
                cx.new(|cx| EditorPane::new(LaneContext { runtime }, init, window, cx))
            });
            note.update(cx, |note, cx| {
                note.set_content(&session, memo.clone().into(), cx);
                note.select_tab(NoteTab::Memos, cx);
            });
            settle(cx, |cx| {
                memo.read_with(cx, |memo, _| memo.is_loaded() || memo.load_failed())
            });
            memo
        };
        let copied = |cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("Before".into()));
                note.choose_native_tab_menu(&session, TabMenu::Memo, "Copy", cx);
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap()
            })
        };

        note.update(cx, |note, _| {
            note.details_task = None;
            note.details.memo = ("Stored".into(), "unknown".into());
        });
        let mut unreadable = document.clone();
        unreadable.body_format = "unknown".into();
        open(unreadable, cx).read_with(cx, |memo, _| assert!(memo.load_failed()));
        assert_eq!(copied(cx), "Stored");

        let memo = open(document, cx);
        let write = |content: Value, cx: &mut gpui::VisualTestContext| {
            let body = json!({ "type": "doc", "content": content }).to_string();
            memo.update(cx, |memo, cx| memo.replace_content(&body, cx));
        };
        let words = |text: &str| {
            json!([
                { "type": "heading", "attrs": { "level": 2 }, "content": [{ "type": "text", "text": "Plan" }] },
                { "type": "paragraph", "content": [
                    { "type": "text", "text": text, "marks": [{ "type": "bold" }] }
                ] }
            ])
        };

        write(words("Saved"), cx);
        settle(cx, |cx| memo.read_with(cx, |memo, _| !memo.is_dirty()));
        assert_eq!(copied(cx), "## Plan\n\n**Saved**");

        execute(&fixture.runtime, REFUSE_TEXT, vec![]);
        write(json!([{ "type": "paragraph" }]), cx);
        assert_eq!(copied(cx), "Before");
        write(words("Unsaved"), cx);
        assert_eq!(copied(cx), "## Plan\n\n**Unsaved**");

        execute(&fixture.runtime, REMOVE_ELSEWHERE, vec![json!(memo_id)]);
        settle(cx, |cx| {
            memo.read_with(cx, |memo, _| memo.is_remotely_deleted())
        });
        assert_eq!(copied(cx), "## Plan\n\n**Unsaved**");

        execute(
            &fixture.runtime,
            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
             VALUES ('other', 'sessions', ?, 'title', json_quote('Retro'))",
            vec![json!(session)],
        );
        settle(cx, |cx| {
            note.update_in(cx, |note, window, cx| {
                note.view_kept_version(window, cx);
                note.is_viewing_kept_version()
            })
        });
        assert_eq!(copied(cx), "Before");
        memo.read_with(cx, |memo, _| assert!(memo.is_dirty()));
        assert!(futures::executor::block_on(fixture.runtime.shutdown()).is_err());
    }

    fn make_details_unreadable(fixture: &SummaryFixture) {
        execute(
            &fixture.runtime,
            "INSERT INTO session_participants (id, session_id, display_name)
             VALUES ('unreadable', ?, CAST(x'ff' AS TEXT))",
            vec![json!(fixture.open.summary.id)],
        );
    }

    fn make_details_readable(runtime: &RuntimeHandle) {
        execute(runtime, "DELETE FROM session_participants", vec![]);
    }

    fn advance_between_reads(
        runtime: &RuntimeHandle,
        cx: &mut gpui::VisualTestContext,
    ) -> Duration {
        let metrics = runtime.metrics();
        let step = Duration::from_secs((metrics.completed == metrics.accepted).into());
        cx.executor().advance_clock(step);
        step
    }

    fn add_summary(fixture: &SummaryFixture, id: &'static str) {
        execute(
            &fixture.runtime,
            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
             VALUES (?, ?, 'summary', '', 'prosemirror_json', ?, 9)",
            vec![
                json!(id),
                json!(fixture.open.summary.id),
                json!(summary_body("Standup", "Body")),
            ],
        );
    }

    #[gpui::test]
    fn a_short_failed_read_does_not_strand_the_summary_list(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        make_details_unreadable(&fixture);
        note.update(cx, |note, cx| {
            note.open(fixture.open.summary.id.clone(), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                !note.load_phase.is_opening() && !note.details_pending
            })
        });
        note.read_with(cx, |note, _| assert!(note.details.summaries.is_empty()));
        make_details_readable(&fixture.runtime);
        add_summary(&fixture, "second");

        settle(cx, |cx| {
            advance_between_reads(&fixture.runtime, cx);
            note.read_with(cx, |note, _| {
                !note.details_notice && note.tabs().contains(&NoteTab::Summary("second".into()))
            })
        });
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_opened_with_oversized_details_is_not_read_again(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        note.update(cx, |note, _| note.details_task = None);
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body = printf('%.*c', 9000000, 'x')
             WHERE id IN ('first', 'second')",
            vec![],
        );
        note.update(cx, |note, cx| {
            note.open(fixture.open.summary.id.clone(), cx)
        });
        settle(cx, |cx| note.read_with(cx, |note, _| note.details_failed));
        note.read_with(cx, |note, _| assert!(note.details_notice));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_save_resumes_note_details_that_stayed_unreadable(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first"]);
        let note = fixture.note.clone();
        make_details_unreadable(&fixture);
        let waited = Cell::new(Duration::ZERO);
        settle(cx, |cx| {
            waited.set(waited.get() + advance_between_reads(&fixture.runtime, cx));
            waited.get() > 2 * WATCH_NOTICE_DELAY
        });
        note.read_with(cx, |note, _| assert!(note.details_notice));
        make_details_readable(&fixture.runtime);
        add_summary(&fixture, "second");

        let editor = summary_editor(&note, "first", cx);
        edit_summary(&editor, summary_body("Standup", "Edited"), cx);
        settle(cx, |cx| {
            advance_between_reads(&fixture.runtime, cx);
            note.read_with(cx, |note, _| {
                !note.details_notice && note.tabs().contains(&NoteTab::Summary("second".into()))
            })
        });
        drop(editor);
        assert!(stored_body(&fixture.runtime, "first").contains("Edited"));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    fn summary_editor(
        note: &Entity<NoteView>,
        id: &str,
        cx: &mut gpui::VisualTestContext,
    ) -> Entity<EditorPane> {
        note.read_with(cx, |note, _| {
            note.summary_editors[&DocumentId(id.into())].editor.clone()
        })
    }

    fn edit_summary(editor: &Entity<EditorPane>, body: String, cx: &mut gpui::VisualTestContext) {
        settle(cx, |cx| {
            editor.update(cx, |editor, cx| {
                if !editor.is_dirty() {
                    editor.replace_content(&body, cx)
                }
            });
            editor.read_with(cx, |editor, _| editor.is_dirty())
        });
    }

    #[gpui::test]
    fn advice_to_reopen_waits_for_the_last_save_and_for_updates_to_resume(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["first", "second"]);
        let note = fixture.note.clone();
        let editor = summary_editor(&note, "first", cx);
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_loaded())
        });
        note.update(cx, |note, _| {
            note.details_task = None;
            note.details_failed = true;
        });
        let held_after = |seconds: u64, cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_secs(seconds));
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            note.read_with(cx, |note, _| note.keep_open)
        };
        for text in ["Once", "Twice"] {
            edit_summary(&editor, summary_body("Standup", text), cx);
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| !editor.is_dirty())
            });
            assert!(held_after(3, cx), "{text}");
        }
        assert!(!held_after(3, cx));

        execute(
            &fixture.runtime,
            "CREATE TRIGGER hold_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'held'); END",
            vec![],
        );
        edit_summary(&editor, summary_body("Standup", "Held"), cx);
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx)
        });
        assert!(held_after(6, cx));
        execute(&fixture.runtime, "DROP TRIGGER hold_text", vec![]);
        editor.update(cx, |editor, cx| editor.retry_save(cx));
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET updated_at = CAST(x'ff' AS TEXT) WHERE id = 'first'",
            vec![],
        );
        settle(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            editor.read_with(cx, |editor, _| editor.is_watch_stopped_message())
        });
        assert!(note.read_with(cx, |note, _| note.keep_open));
        editor.update(cx, |editor, cx| editor.replace_content("{", cx));
        assert!(!editor.read_with(cx, |editor, _| editor.is_watch_stopped_message()));
        assert!(held_after(3, cx));
        assert!(held_after(3, cx));

        execute(
            &fixture.runtime,
            "UPDATE session_documents SET updated_at = '2099-01-01T00:00:00.000Z' WHERE id = 'first'",
            vec![],
        );
        editor.read_with(cx, |editor, _| editor.resume_watch());
        settle(cx, |cx| !held_after(1, cx));
    }

    #[gpui::test]
    fn a_save_that_no_frame_saw_restarts_the_wait_for_advice_to_reopen(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _workspace, _, cx) =
            crate::workspace::shell::tests::shortcut_workspace(cx, directory.path());
        let open =
            futures::executor::block_on(runtime.create_note("Planning".into()).unwrap().receive())
                .unwrap();
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body)
             VALUES ('summary', ?, 'summary', '', 'prosemirror_json', ?)",
            vec![
                json!(open.summary.id),
                json!(summary_body("Planning", "Body")),
            ],
        );
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![
                json!(open.summary.id),
                json!(r#"[{"id":"w","text":"Hello","start_ms":0,"end_ms":500,"channel":0}]"#),
            ],
        );
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            crate::note_window::NoteWindow::new(
                runtime.clone(),
                open,
                directory.path().to_path_buf(),
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let note = note_window.read_with(cx, |view, _| view.note());
        settle(cx, |cx| {
            note_window.read_with(cx, |view, cx| view.is_editor_loaded(cx))
                && note.read_with(cx, |note, _| {
                    note.details.has_transcript && !note.summary_editors.is_empty()
                })
        });
        let memo = note.read_with(cx, |note, _| note.memo().unwrap());
        let summary = summary_editor(&note, "summary", cx);
        note.update(cx, |note, cx| note.select_transcript_tab(cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.transcript.is_some())
        });
        let transcript = note.read_with(cx, |note, _| note.transcript.clone().unwrap());
        transcript.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, |cx| {
            transcript.read_with(cx, |view, _| view.has_segment_editor())
        });
        cx.update(|window, cx| window.replace_root(cx, |_, _| gpui::Empty));
        note.update(cx, |note, _| {
            note.details_task = None;
            note.details_failed = true;
        });
        let frame_after = |seconds: u64, cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_secs(seconds));
            cx.run_until_parked();
            note.update(cx, |note, cx| {
                note.update_keep_open(cx);
                note.keep_open
            })
        };

        for text in ["memo", "summary", "transcript", "title"] {
            note.update(cx, |note, _| note.keep_open = true);
            assert!(frame_after(0, cx), "{text}");
            assert!(frame_after(3, cx), "{text}");
            match text {
                "memo" => edit_summary(&memo, summary_body("Agenda", "Typed"), cx),
                "summary" => edit_summary(&summary, summary_body("Planning", "Typed"), cx),
                "transcript" => note.update(cx, |note, cx| {
                    transcript.update(cx, |view, cx| view.edit_first_segment("Typed", cx));
                    note.flush_transcript(false, cx);
                }),
                _ => note.update(cx, |note, cx| {
                    note.edit_title_draft("Typed".into(), cx);
                    note.rename(cx);
                }),
            }
            settle(cx, |cx| {
                note.read_with(cx, |note, cx| {
                    !note.has_unsaved_title(cx)
                        && !note.has_unsaved_transcript(cx)
                        && !note
                            .editors()
                            .iter()
                            .any(|editor| editor.read(cx).is_dirty())
                })
            });
            assert!(frame_after(3, cx), "{text}");
            assert!(!frame_after(6, cx), "{text}");
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_title_only_draft_on_screen_is_not_a_viewed_summary(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Standup", &["summary"]);
        let note = fixture.note.clone();
        let editor = summary_editor(&note, "summary", cx);
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_loaded())
        });
        assert!(
            note.read_with(cx, |note, cx| note.shows_summary_body(&editor, cx)),
            "a clean editor showing the stored summary counts"
        );
        let title_only = json!({"type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Standup"}]}
        ]});
        edit_summary(&editor, title_only.to_string(), cx);
        assert!(!note.read_with(cx, |note, cx| note.shows_summary_body(&editor, cx)));
    }

    #[gpui::test]
    fn a_summary_draft_that_lost_its_save_survives_switching_summaries(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Sync", &["first", "second"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let memo = stored_body(&runtime, &fixture.open.summary.id.0);
        let editor = summary_editor(&note, "first", cx);
        edit_summary(&editor, summary_body("Sync", "Mine"), cx);
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 'first'",
            vec![json!(summary_body("Sync", "Theirs"))],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.conflicted_editors(cx).is_empty())
        });
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx)
        });
        let second = DocumentId("second".into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&second))
        });
        let other =
            futures::executor::block_on(runtime.create_note("Other".into()).unwrap().receive())
                .unwrap();
        note.update(cx, |note, cx| note.open(other.summary.id, cx));
        cx.run_until_parked();
        assert_eq!(
            note.read_with(cx, |note, _| note.session_id().cloned()),
            Some(fixture.open.summary.id.clone()),
            "the unsaved summary holds the note open"
        );
        note.update(cx, |note, cx| note.keep_this_version(cx));
        settle(cx, |cx| {
            stored_body(&runtime, "first").contains("Mine")
                && !note.read_with(cx, |note, cx| note.has_unsaved_summary(cx))
        });
        assert_eq!(stored_body(&runtime, &fixture.open.summary.id.0), memo);
    }

    #[gpui::test]
    fn a_summary_save_after_a_header_rename_keeps_the_new_title(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let revisions = cx.update(|_, cx| cx.default_global::<EditorRevisions>().clone());
        let title = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, _| {
                note.current.as_ref().unwrap().summary.title.to_string()
            })
        };
        let rev_before_title = revisions.current(&session);
        note.update_in(cx, |note, window, cx| {
            note.title.update(cx, |title, cx| {
                title.replace_text_in_range(Some(0..3), "New", window, cx);
            });
            note.rename(cx);
        });
        assert!(
            revisions.current(&session) > rev_before_title,
            "header title edits must advance share-source EditorRevisions"
        );
        settle(cx, |cx| title(cx) == "New");
        let editor = summary_editor(&note, "summary", cx);
        edit_summary(&editor, summary_body("Old", "Edited"), cx);
        settle(cx, |cx| {
            stored_body(&fixture.runtime, "summary").contains("Edited")
                && !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        cx.run_until_parked();
        assert_eq!(title(cx), "New");
        edit_summary(&editor, summary_body("Newest", "Edited"), cx);
        let rev_after_summary_edit = revisions.current(&session);
        settle(cx, |cx| title(cx) == "Newest");
        assert!(
            revisions.current(&session) > rev_after_summary_edit,
            "summary heading renames must advance share-source EditorRevisions"
        );
    }

    #[gpui::test]
    fn renaming_from_memos_does_not_leave_the_previous_title_in_the_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        let (fixture, cx) = summary_fixture(
            cx,
            "Old",
            &["summary", "formatted", "markdown", "paragraph"],
        );
        let mut formatted: Value = serde_json::from_str(&summary_body("Old", "Body")).unwrap();
        formatted["content"][0]["content"] = json!([
            {"type":"text","text":"O","marks":[{"type":"bold"}]},
            {"type":"text","text":"ld\u{00a0}"}
        ]);
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body = ? WHERE id = 'formatted'",
            vec![json!(formatted.to_string())],
        );
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body_format = 'markdown', body = ? WHERE id = 'markdown'",
            vec![json!("\n# **O**ld\n\nBody")],
        );
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body = json_set(body, '$.content[0].type', 'paragraph') WHERE id = 'paragraph'",
            vec![],
        );
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        cx.update(|window, _| window.activate_window());
        for renamed in ["Old ", "New", ""] {
            note.update(cx, |note, cx| note.select_tab(NoteTab::Memos, cx));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let header = cx.debug_bounds("note-body-title").unwrap();
            cx.simulate_click(header.center(), gpui::Modifiers::none());
            let title = note.read_with(cx, |note, _| note.title.clone());
            title.update_in(cx, |title, window, cx| {
                title.replace_text_in_range(
                    Some(0..title.buffer.text.encode_utf16().count()),
                    renamed,
                    window,
                    cx,
                );
            });
            cx.simulate_keystrokes("enter");
            settle(cx, |cx| {
                note.read_with(cx, |note, _| {
                    note.current
                        .as_ref()
                        .is_some_and(|s| s.summary.title.as_ref() == renamed)
                })
            });
            if renamed == "Old " {
                assert_eq!(
                    stored_body(&fixture.runtime, "formatted"),
                    formatted.to_string()
                );
                assert_eq!(
                    stored_body(&fixture.runtime, "markdown"),
                    "\n# **O**ld\n\nBody"
                );
                continue;
            }
            note.update(cx, |note, cx| note.open(session.clone(), cx));
            settle(cx, |cx| {
                note.read_with(cx, |note, _| !note.load_phase.is_opening())
            });
            note.update(cx, |note, cx| {
                note.select_tab(NoteTab::Summary("summary".into()), cx)
            });
            settle(cx, |cx| {
                note.read_with(cx, |note, cx| {
                    note.summary_editors
                        .values()
                        .any(|s| s.editor.read(cx).is_loaded())
                })
            });
            let editor = summary_editor(&note, "summary", cx);
            let mut value = editor.read_with(cx, |editor, _| editor.document_value().unwrap());
            assert_eq!(
                value["content"][0]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default(),
                renamed
            );
            assert_eq!(value["content"][1]["content"][0]["text"], "Body");
            assert_eq!(
                first_line_title(&stored_body(&fixture.runtime, "formatted")).as_deref(),
                Some(renamed)
            );
            assert_eq!(
                first_line_title(&stored_body(&fixture.runtime, "paragraph")).as_deref(),
                Some(renamed)
            );
            let markdown =
                anlg_tiptap::md_to_tiptap_json(&stored_body(&fixture.runtime, "markdown")).unwrap();
            assert_eq!(
                first_line_title(&markdown.to_string()).as_deref(),
                Some(renamed)
            );
            assert_eq!(markdown["content"][1]["content"][0]["text"], "Body");
            if renamed.is_empty() {
                value["content"][1]["content"][0]["text"] = json!("Edited");
                edit_summary(&editor, value.to_string(), cx);
                settle(cx, |cx| {
                    stored_body(&fixture.runtime, "summary").contains("Edited")
                        && note.read_with(cx, |note, cx| note.can_close(cx))
                });
                assert_eq!(
                    execute(
                        &fixture.runtime,
                        "SELECT title FROM sessions WHERE id = ?",
                        vec![json!(session)]
                    )[0]["title"],
                    ""
                );
            }
        }
    }

    #[gpui::test]
    fn switching_summaries_before_save_does_not_exempt_the_visible_heading_from_rename(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["first", "second"]);
        let note = fixture.note.clone();
        let editor = summary_editor(&note, "first", cx);
        edit_summary(&editor, summary_body("New", "Body"), cx);
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|s| s.summary.title.as_ref() == "New")
            })
        });
        let second: Value = serde_json::from_str(&stored_body(&fixture.runtime, "second")).unwrap();
        assert_eq!(second["content"][0]["content"][0]["text"], "New");
        assert_eq!(second["content"][1]["content"][0]["text"], "Body");
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .get(&DocumentId("second".into()))
                    .and_then(|summary| summary.editor.read(cx).document_value())
                    .is_some_and(|body| {
                        body["content"][0]["content"][0]["text"] == "New"
                            && body["content"][1]["content"][0]["text"] == "Body"
                    })
            })
        });
    }

    #[gpui::test]
    fn an_unsaved_summary_heading_keeps_the_header_title_until_it_saves(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["first"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        cx.update(|window, _| window.activate_window());
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
             VALUES ('second', ?, 'summary', '', 'prosemirror_json', ?, 1)",
            vec![
                json!(fixture.open.summary.id),
                json!(json!({"type": "doc", "content": []}).to_string()),
            ],
        );
        let second = NoteTab::Summary("second".into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.tabs().contains(&second))
        });
        let title = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text.clone())
        };
        let editor = summary_editor(&note, "first", cx);
        edit_summary(&editor, summary_body("Edited", "Body"), cx);
        note.update(cx, |note, cx| note.select_tab(second.clone(), cx));
        cx.update(|window, cx| {
            let title = note.read(cx).title.focus_handle(cx);
            title.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Pasted");
        assert_eq!(
            title(cx),
            "Old",
            "the header takes no title while another summary's heading is unsaved"
        );
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty()) && title(cx) == "Edited"
        });
        cx.update(|window, cx| {
            let title = note.read(cx).title.focus_handle(cx);
            title.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Pasted");
        let typed = title(cx);
        assert!(
            typed.contains("Pasted"),
            "the header takes the title once it saves"
        );
        cx.simulate_keystrokes("enter");
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|current| current.summary.title.as_ref() == typed)
            })
        });
    }

    #[gpui::test]
    fn retrying_a_memo_rename_after_opening_summary_updates_the_stored_heading(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let note = fixture.note.clone();
        execute(
            &fixture.runtime,
            "CREATE TRIGGER reject_rename BEFORE UPDATE OF title ON sessions BEGIN SELECT RAISE(ABORT, 'busy'); END",
            vec![],
        );
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Memos, cx);
            note.edit_title_draft("New".into(), cx);
            note.rename(cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.rename_state.is_failed())
        });
        execute(&fixture.runtime, "DROP TRIGGER reject_rename", vec![]);
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("summary".into()), cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        note.update(cx, |note, cx| note.rename(cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.as_ref().unwrap().summary.title.as_ref() == "New"
            })
        });
        assert_eq!(
            first_line_title(&stored_body(&fixture.runtime, "summary")).as_deref(),
            Some("New")
        );
    }

    fn retitle_elsewhere(runtime: &RuntimeHandle, base: &str, title: &str) {
        let session = execute(
            runtime,
            "SELECT id FROM sessions WHERE title = ?",
            vec![json!(base)],
        )[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let open = futures::executor::block_on(
            runtime
                .open_session(SessionId(session.into()), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        futures::executor::block_on(
            runtime
                .rename_session(RenameSession {
                    base: open.summary,
                    title: title.into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    #[gpui::test]
    fn a_title_saved_elsewhere_replaces_the_shown_title_and_summary_heading(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        retitle_elsewhere(&runtime, "Old", "Theirs");
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.title.read(cx).buffer.text == "Theirs"
                    && !note.has_unsaved_title(cx)
                    && note.summary_editors.values().any(|summary| {
                        summary.heading.as_deref() == Some("Theirs")
                            && summary.editor.read(cx).is_loaded()
                    })
            })
        });
        let editor = summary_editor(&note, "summary", cx);
        let shown = editor
            .read_with(cx, |editor, _| editor.document_body())
            .unwrap();
        edit_summary(&editor, shown.replace("Body", "Body edited"), cx);
        settle(cx, |cx| {
            stored_body(&runtime, "summary").contains("edited")
                && !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        let body: Value = serde_json::from_str(&stored_body(&runtime, "summary")).unwrap();
        assert_eq!(body["content"].as_array().unwrap().len(), 2, "{body}");
        assert_eq!(
            first_line_title(&body.to_string()).as_deref(),
            Some("Theirs")
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_edited_before_a_new_title_arrives_keeps_one_heading(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        let headings = |body: &str| {
            serde_json::from_str::<Value>(body).unwrap_or_default()["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block["type"] == "heading")
                .map(|block| block["content"][0]["text"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let store = |body: &str| {
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'summary'",
                vec![json!(body)],
            );
        };
        for (old, new, edit, typed_here) in [
            ("Old", "Newer", " one", false),
            ("Newer", "Newest", " two", false),
            ("Newest", "Latest", " three", true),
        ] {
            settle(cx, |cx| headings(&shown(cx)) == [old]);
            let body = stored_body(&runtime, "summary").replace(old, new);
            store(&body);
            settle(cx, |cx| headings(&shown(cx)) == [old, new]);
            let editor = summary_editor(&note, "summary", cx);
            editor.update(cx, |editor, cx| editor.append_for_test(edit, cx));
            if typed_here {
                note.update(cx, |note, cx| note.edit_title_draft(new.into(), cx));
            }
            retitle_elsewhere(&runtime, old, new);
            settle(cx, |cx| {
                stored_body(&runtime, "summary").contains(edit)
                    && !editor.read_with(cx, |editor, _| editor.is_dirty())
            });
            assert_eq!(headings(&stored_body(&runtime, "summary")), [new]);
            assert_eq!(headings(&shown(cx)), [new]);
            assert_eq!(summary_editor(&note, "summary", cx), editor);
        }
        assert_eq!(
            execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
            "Latest"
        );

        let editor = summary_editor(&note, "summary", cx);
        edit_summary(&editor, shown(cx).replace("Latest", "Ours"), cx);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current.as_ref().unwrap().summary.title.as_ref() == "Ours"
            })
        });
        let body = stored_body(&runtime, "summary").replace("Body", "Their body");
        editor.update_in(cx, |editor, window, cx| {
            let mut theirs = editor.init.document.clone();
            theirs.body = body.into();
            theirs.updated_at = "9999-01-01T00:00:00.000Z".into();
            theirs.observed_seq = None;
            window.blur(cx);
            editor.apply_external_revision(theirs, window, cx);
        });
        settle(cx, |cx| shown(cx).contains("Their body"));
        assert_eq!(headings(&shown(cx)), ["Ours"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn unfinished_input_in_an_edited_summary_never_brings_the_old_title_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .values()
                    .any(|summary| summary.editor.read(cx).is_loaded())
            })
        });
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'summary'",
            vec![json!(
                stored_body(&runtime, "summary").replace("Old", "New")
            )],
        );
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        settle(cx, |cx| {
            shown(cx).contains("Old") && shown(cx).contains("New")
        });
        let editor = summary_editor(&note, "summary", cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.append_for_test(" edited", cx);
            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                editor, None, "日本", None, window, cx,
            );
        });
        retitle_elsewhere(&runtime, "Old", "New");
        settle(cx, |_| stored_body(&runtime, "summary").contains("edited"));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                !note.is_busy() && note.current.as_ref().unwrap().summary.title.as_ref() == "New"
            })
        });
        let body = stored_body(&runtime, "summary");
        assert_eq!(first_line_title(&body).as_deref(), Some("New"), "{body}");
        assert!(!body.contains("日本"));
        editor.update_in(cx, |editor, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(editor, None, "日本語", window, cx);
        });
        settle(cx, |_| stored_body(&runtime, "summary").contains("日本語"));
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                !note.is_busy() && !note.has_unsaved_title(cx)
            })
        });
        let body = stored_body(&runtime, "summary");
        assert_eq!(first_line_title(&body).as_deref(), Some("New"), "{body}");
        assert!(!body.contains("Old"), "{body}");
        assert_eq!(
            execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
            "New"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_old_title_typed_above_the_new_one_is_never_removed(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        settle(cx, |cx| shown(cx).contains("Body"));
        let body = stored_body(&runtime, "summary").replace("Old", "New");
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'summary'",
            vec![json!(body)],
        );
        settle(cx, |cx| {
            shown(cx).contains("Old") && shown(cx).contains("New")
        });
        let editor = summary_editor(&note, "summary", cx);
        let typed = shown(cx).replace("Body", "Body edited");
        editor.update(cx, |editor, cx| editor.replace_content(&typed, cx));
        retitle_elsewhere(&runtime, "Old", "New");
        settle(cx, |cx| {
            stored_body(&runtime, "summary").contains("edited")
                && note.read_with(cx, |note, _| {
                    !note.is_busy()
                        && note.current.as_ref().unwrap().summary.title.as_ref() == "New"
                })
        });
        let kept = |body: &str| body.contains("Old") && body.contains("New");
        assert!(kept(&stored_body(&runtime, "summary")));
        assert!(kept(
            &editor
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap()
        ));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_added_title_goes_when_the_title_field_is_left_and_comments_stay_in_place(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::editor::comment_anchors::ResolvedCommentAnchor;

        let (fixture, cx) = summary_fixture(cx, "Old", &["clean", "edited"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |id: &'static str, cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, id, cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        for id in ["clean", "edited"] {
            note.update(cx, |note, cx| {
                note.select_tab(NoteTab::Summary(id.into()), cx)
            });
            settle(cx, |cx| shown(id, cx).contains("Body"));
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = ?",
                vec![json!(summary_body("New", "Body")), json!(id)],
            );
            settle(cx, |cx| {
                shown(id, cx).contains("Old") && shown(id, cx).contains("New")
            });
        }
        let clean = summary_editor(&note, "clean", cx);
        let anchor = |from, to| ResolvedCommentAnchor {
            comment_id: "comment".into(),
            from,
            to,
        };
        clean.update(cx, |editor, cx| {
            editor.set_comment_anchors(vec![anchor(11, 15)], cx)
        });
        let edited = summary_editor(&note, "edited", cx);
        execute(
            &runtime,
            "CREATE TRIGGER refuse_save BEFORE UPDATE OF body ON session_documents
             BEGIN SELECT RAISE(ABORT, 'busy'); END",
            vec![],
        );
        edited.update(cx, |editor, cx| editor.append_for_test(" edited", cx));
        note.update(cx, |note, cx| note.edit_title_draft("Local".into(), cx));
        retitle_elsewhere(&runtime, "Old", "New");
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.newer_session.is_some())
        });
        note.update(cx, |note, cx| note.restore_title(cx));
        assert!(!shown("edited", cx).contains("Old"));
        assert!(!shown("clean", cx).contains("Old"));
        assert_eq!(summary_editor(&note, "clean", cx), clean);
        clean.read_with(cx, |editor, _| {
            assert_eq!(editor.comment_anchors(), [anchor(6, 10)])
        });
        execute(&runtime, "DROP TRIGGER refuse_save", vec![]);
        edited.update(cx, |editor, cx| editor.append_for_test("!", cx));
        settle(cx, |cx| {
            stored_body(&runtime, "edited").contains("edited!")
                && !edited.read_with(cx, |editor, _| editor.is_dirty())
        });
        assert!(!stored_body(&runtime, "edited").contains("Old"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_file_still_importing_is_never_misplaced_or_lost_by_a_title_saved_elsewhere(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let blocks = |cx: &mut gpui::VisualTestContext| {
            let body = summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default();
            serde_json::from_str::<Value>(&body).unwrap_or_default()["content"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|block| match block["content"][0]["text"].as_str() {
                    Some(text) => text.to_owned(),
                    None => block["type"].as_str().unwrap().to_owned(),
                })
                .collect::<Vec<_>>()
        };
        settle(cx, |cx| blocks(cx) == ["Old", "Body"]);
        let mut body: Value = serde_json::from_str(&summary_body("New", "One")).unwrap();
        body["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "paragraph", "content": [{"type": "text", "text": "Two"}]}));
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'summary'",
            vec![json!(body.to_string())],
        );
        settle(cx, |cx| blocks(cx) == ["Old", "New", "One", "Two"]);
        let editor = summary_editor(&note, "summary", cx);
        let file = fixture._directory.path().join("photo.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\n").unwrap();
        let vault = fixture._directory.path().join("vault");
        let hold = || {
            let (release, held) = futures::channel::oneshot::channel::<()>();
            let reply = runtime
                .submit(move |_| async move {
                    let _ = held.await;
                    Ok(())
                })
                .unwrap();
            (release, reply)
        };

        let (release, reply) = hold();
        editor.update_in(cx, |editor, window, cx| {
            editor.configure_attachments(vault, cx);
            editor.drop_file_for_test(file.clone(), Some(10), window, cx);
            assert!(editor.follow_title("New", cx));
        });
        release.send(()).unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_attachment_importing())
        });
        assert_eq!(blocks(cx), ["New", "One", "Two"]);
        editor.read_with(cx, |editor, _| assert!(editor.awaits_attachment()));

        execute(&runtime, "UPDATE sessions SET title = 'Third'", vec![]);
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == "Third")
        });
        assert_eq!(summary_editor(&note, "summary", cx), editor);
        editor.update(cx, |editor, cx| editor.insert_pending_attachment(cx));
        assert_eq!(
            blocks(cx).iter().filter(|block| *block == "image").count(),
            1
        );

        settle(cx, |cx| {
            stored_body(&runtime, "summary").contains("image")
                && !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.drop_file_for_test(file.clone(), None, window, cx);
        });
        settle(cx, |cx| {
            blocks(cx).iter().filter(|block| *block == "image").count() == 2
        });
        assert!(file.exists());
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_kept_for_a_file_uses_the_title_the_note_ends_with(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary", "other"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        let store = |text: &str| {
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'summary'",
                vec![json!(summary_body("New", text))],
            )
        };
        let retitle = |title: &str, cx: &mut gpui::VisualTestContext| {
            execute(
                &runtime,
                "UPDATE sessions SET title = ?",
                vec![json!(title)],
            );
            settle(cx, |cx| {
                note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == title)
            });
        };
        settle(cx, |cx| shown(cx).contains("Body"));
        store("Body");
        settle(cx, |cx| {
            shown(cx).contains("Old") && shown(cx).contains("New")
        });
        let editor = summary_editor(&note, "summary", cx);
        let file = fixture._directory.path().join("photo.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\n").unwrap();
        let vault = fixture._directory.path().join("vault");
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let reply = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        editor.update_in(cx, |editor, window, cx| {
            editor.configure_attachments(vault, cx);
            editor.drop_file_for_test(file, Some(10), window, cx);
            assert!(editor.follow_title("New", cx));
        });
        release.send(()).unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_attachment_importing())
        });

        retitle("New", cx);
        note.update(cx, |note, cx| note.leave_title(cx));
        assert_eq!(summary_editor(&note, "summary", cx), editor);
        editor.read_with(cx, |editor, _| assert!(editor.awaits_attachment()));

        retitle("Old", cx);
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("other".into()), cx)
        });
        store("Changed");
        settle(cx, |cx| shown(cx).contains("Changed"));
        assert_eq!(summary_editor(&note, "summary", cx), editor);
        assert!(shown(cx).contains("Old"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn redoing_a_pasted_title_keeps_a_later_rename_but_editing_it_renames(
        cx: &mut gpui::TestAppContext,
    ) {
        for (typed, redone) in [("Old", "New"), ("Mine", "Mine")] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let shown = |cx: &mut gpui::VisualTestContext| {
                summary_editor(&note, "summary", cx)
                    .read_with(cx, |editor, _| editor.document_body())
                    .unwrap_or_default()
            };
            let saved = |title: &str, body: &str, cx: &mut gpui::VisualTestContext| {
                settle(cx, |cx| {
                    stored_body(&runtime, "summary").contains(body)
                        && note.read_with(cx, |note, cx| {
                            !note.is_busy() && !note.has_unsaved_summary(cx)
                        })
                });
                assert_eq!(
                    execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
                    title
                );
            };
            settle(cx, |cx| shown(cx).contains("Body"));
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'summary'",
                vec![json!(summary_body("New", "Body"))],
            );
            settle(cx, |cx| {
                shown(cx).contains("Old") && shown(cx).contains("New")
            });
            let editor = summary_editor(&note, "summary", cx);
            editor.update(cx, |editor, cx| {
                editor.replace_for_test(1..4, typed, cx);
                assert!(editor.undo_for_test(cx));
            });
            execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
            settle(cx, |cx| !shown(cx).contains("Old"));
            assert_eq!(summary_editor(&note, "summary", cx), editor);

            editor.update(cx, |editor, cx| editor.redo_for_test(cx));
            saved(redone, typed, cx);
            assert!(shown(cx).contains(typed));
            if typed == "Old" {
                editor.update(cx, |editor, cx| editor.append_for_test(" more", cx));
                saved("New", "more", cx);
                editor.update(cx, |editor, cx| editor.replace_for_test(4..4, " again", cx));
                saved("Old again", "Old again", cx);
                editor.update(cx, |editor, cx| assert!(editor.undo_for_test(cx)));
                settle(cx, |cx| {
                    !stored_body(&runtime, "summary").contains("again")
                        && note.read_with(cx, |note, cx| {
                            !note.is_busy() && !note.has_unsaved_summary(cx)
                        })
                });
                saved("Old", "more", cx);
            }
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_saved_old_title_does_not_gain_a_second_new_one(cx: &mut gpui::TestAppContext) {
        for (typed, late) in [(false, false), (true, false), (false, true)] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let lines = |body: &str| {
                serde_json::from_str::<Value>(body).unwrap()["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|block| {
                        block["content"][0]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect::<Vec<_>>()
            };
            let shown = |cx: &mut gpui::VisualTestContext| {
                summary_editor(&note, "summary", cx)
                    .read_with(cx, |editor, _| editor.document_body())
                    .map(|body| lines(&body))
                    .unwrap_or_default()
            };
            let reaches = |title: &str, expected: &[&str], cx: &mut gpui::VisualTestContext| {
                settle(cx, |cx| {
                    lines(&stored_body(&runtime, "summary")) == expected
                        && shown(cx) == expected
                        && note.read_with(cx, |note, cx| {
                            !note.is_busy()
                                && !note.has_unsaved_summary(cx)
                                && note
                                    .current
                                    .as_ref()
                                    .is_some_and(|session| session.summary.title.as_ref() == title)
                        })
                });
                assert_eq!(
                    execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
                    title
                );
            };
            let store = |body: String| {
                execute(
                    &runtime,
                    "UPDATE session_documents
                     SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE id = 'summary'",
                    vec![json!(body)],
                )
            };
            settle(cx, |cx| shown(cx) == ["Old", "Body"]);
            store(summary_body("New", "Body"));
            settle(cx, |cx| shown(cx) == ["Old", "New", "Body"]);
            let editor = summary_editor(&note, "summary", cx);
            editor.update(cx, |editor, cx| {
                if typed {
                    editor.replace_for_test(1..4, "Old", cx);
                }
                editor.append_for_test(" one", cx)
            });
            if late {
                futures::executor::block_on(editor.update(cx, |editor, _| editor.flush()))
                    .unwrap()
                    .unwrap();
                assert!(editor.read_with(cx, |editor, _| editor.is_dirty()));
                note.update(cx, |note, cx| {
                    note.title
                        .update(cx, |title, cx| title.set_text("New".into(), cx));
                    note.reopen_retitled_summaries(true, cx);
                });
            } else {
                reaches("Old", &["Old", "New", "Body one"], cx);
            }
            execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
            reaches("New", &["Old", "New", "Body one"], cx);
            note.update(cx, |note, cx| note.leave_title(cx));
            assert_eq!(summary_editor(&note, "summary", cx), editor);

            editor.update(cx, |editor, cx| editor.append_for_test(" two", cx));
            reaches("New", &["Old", "New", "Body one two"], cx);
            editor.update(cx, |editor, cx| assert!(editor.undo_for_test(cx)));
            settle(cx, |cx| shown(cx) == ["Old", "New", "Body one"]);
            editor.update(cx, |editor, cx| editor.redo_for_test(cx));
            reaches("New", &["Old", "New", "Body one two"], cx);

            let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
            let body = |text: &str| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
            store(json!({"type": "doc", "content": [heading("Old"), heading("New"), body("Elsewhere")]}).to_string());
            settle(cx, |cx| shown(cx) == ["Old", "New", "Elsewhere"]);
            let editor = summary_editor(&note, "summary", cx);
            editor.update(cx, |editor, cx| editor.append_for_test(" too", cx));
            reaches("New", &["Old", "New", "Elsewhere too"], cx);

            let editor = summary_editor(&note, "summary", cx);
            editor.update(cx, |editor, cx| editor.replace_for_test(4..4, "er", cx));
            reaches("Older", &["Older", "New", "Elsewhere too"], cx);
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_saved_old_title_in_a_markdown_summary_does_not_gain_a_second_new_one(
        cx: &mut gpui::TestAppContext,
    ) {
        for way in ["rename", "change", "conflict", "restore"] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let lines = |body: &str| {
                serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|body| {
                        body["content"].as_array().map(|blocks| {
                            blocks
                                .iter()
                                .filter_map(|block| block["content"][0]["text"].as_str())
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                    })
                    .unwrap_or_default()
            };
            let shown = |cx: &mut gpui::VisualTestContext| {
                summary_editor(&note, "summary", cx)
                    .read_with(cx, |editor, _| editor.document_body())
                    .map(|body| lines(&body))
                    .unwrap_or_default()
            };
            let store = |body: &str, format: &str| {
                execute(
                    &runtime,
                    "UPDATE session_documents
                     SET body = ?, body_format = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE id = 'summary'",
                    vec![json!(body), json!(format)],
                );
            };
            let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
            let elsewhere = "# Old\n\n# New\n\nElsewhere";
            if way == "rename" {
                store(elsewhere, "markdown");
                settle(cx, |cx| shown(cx) == ["Old", "New", "Elsewhere"]);
            } else {
                let body =
                    json!({"type": "paragraph", "content": [{"type": "text", "text": "Body"}]});
                store(
                    &json!({"type": "doc", "content": [heading("Old"), heading("New"), body]})
                        .to_string(),
                    "prosemirror_json",
                );
                settle(cx, |cx| shown(cx) == ["Old", "New", "Body"]);
            }
            execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
            settle(cx, |cx| {
                note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == "New")
            });
            let editor = summary_editor(&note, "summary", cx);
            match way {
                "rename" => {}
                "change" => store(elsewhere, "markdown"),
                "conflict" => {
                    editor.update(cx, |editor, cx| editor.append_for_test(" mine", cx));
                    store(elsewhere, "markdown");
                    settle(cx, |cx| {
                        editor.read_with(cx, |editor, _| editor.save_conflict())
                    });
                    editor.update(cx, |editor, cx| editor.use_external(cx));
                }
                _ => editor
                    .update(cx, |editor, cx| {
                        editor.restore(elsewhere.into(), "markdown".into(), cx)
                    })
                    .detach(),
            }
            settle(cx, |cx| {
                shown(cx).last().is_some_and(|line| line == "Elsewhere")
            });
            assert_eq!(shown(cx), ["Old", "New", "Elsewhere"]);
            summary_editor(&note, "summary", cx)
                .update(cx, |editor, cx| editor.append_for_test(" too", cx));
            settle(cx, |cx| {
                stored_body(&runtime, "summary").contains("Elsewhere too")
                    && note.read_with(cx, |note, cx| {
                        !note.is_busy() && !note.has_unsaved_summary(cx)
                    })
            });
            assert_eq!(
                lines(&stored_body(&runtime, "summary")),
                ["Old", "New", "Elsewhere too"]
            );
            assert_eq!(
                execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
                "New"
            );
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_title_that_arrives_before_the_summary_loads_does_not_add_a_third_line(
        cx: &mut gpui::TestAppContext,
    ) {
        for format in ["markdown", "prosemirror_json"] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let texts = |body: &str| {
                serde_json::from_str::<Value>(body).unwrap_or_default()["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| block["content"][0]["text"].as_str())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let shown = |cx: &mut gpui::VisualTestContext| {
                summary_editor(&note, "summary", cx)
                    .read_with(cx, |editor, _| editor.document_body())
                    .map(|body| texts(&body))
                    .unwrap_or_default()
            };
            let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
            let body = json!({"type": "paragraph", "content": [{"type": "text", "text": "Body"}]});
            let stored = match format {
                "markdown" => "# Old\n\n# New\n\nBody".to_owned(),
                _ => json!({"type": "doc", "content": [heading("Old"), heading("New"), body]})
                    .to_string(),
            };
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, body_format = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'summary'",
                vec![json!(stored), json!(format)],
            );
            settle(cx, |cx| shown(cx) == ["Old", "New", "Body"]);
            note.update(cx, |note, _| note.summary_editors.clear());
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let loading = note.read_with(cx, |note, _| note.summary_editor_for("summary").unwrap());
            assert!(loading.read_with(cx, |editor, _| editor.is_loading()));
            note.update(cx, |note, cx| {
                note.title
                    .update(cx, |title, cx| title.set_text("New".into(), cx));
                note.reopen_retitled_summaries(true, cx);
            });
            execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
            settle(cx, |cx| {
                shown(cx).last().is_some_and(|line| line == "Body")
                    && summary_editor(&note, "summary", cx) != loading
            });
            assert_eq!(shown(cx), ["Old", "New", "Body"]);
            settle(cx, |cx| {
                note.read_with(cx, |note, _| {
                    note.current
                        .as_ref()
                        .is_some_and(|session| session.summary.title.as_ref() == "New")
                })
            });
            summary_editor(&note, "summary", cx)
                .update(cx, |editor, cx| editor.append_for_test(" more", cx));
            settle(cx, |cx| {
                stored_body(&runtime, "summary").contains("Body more")
                    && note.read_with(cx, |note, cx| {
                        !note.is_busy() && !note.has_unsaved_summary(cx)
                    })
            });
            assert_eq!(
                texts(&stored_body(&runtime, "summary")),
                ["Old", "New", "Body more"]
            );
            assert_eq!(
                execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
                "New"
            );
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_first_line_changed_elsewhere_keeps_its_text_format_and_the_note_title(
        cx: &mut gpui::TestAppContext,
    ) {
        let line = |kind: &str, text: &str| {
            let mut block = json!({"type": kind, "content": [{"type": "text", "text": text}]});
            if kind == "heading" {
                block["attrs"] = json!({"level": 1});
            }
            block
        };
        for (hidden, kind, first) in [
            (true, "heading", "Other"),
            (true, "paragraph", "Scratch"),
            (false, "heading", "Other"),
            (false, "paragraph", "Scratch"),
            (false, "paragraph", "Old"),
        ] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary", "second"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let shown = |cx: &mut gpui::VisualTestContext| {
                summary_editor(&note, "summary", cx)
                    .read_with(cx, |editor, _| editor.document_body())
                    .map(|body| serde_json::from_str::<Value>(&body).unwrap()["content"].clone())
                    .unwrap_or_default()
            };
            let has = |lines: &Value, texts: [&str; 3]| {
                lines.as_array().is_some_and(|lines| {
                    lines.len() == 3
                        && lines
                            .iter()
                            .zip(texts)
                            .all(|(line, text)| line["content"][0]["text"] == text)
                })
            };
            let store = |lines: [Value; 3]| {
                execute(
                    &runtime,
                    "UPDATE session_documents
                     SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE id = 'summary'",
                    vec![json!(json!({"type": "doc", "content": lines}).to_string())],
                );
            };
            store([
                line("heading", "Old"),
                line("heading", "New"),
                line("paragraph", "Body"),
            ]);
            settle(cx, |cx| has(&shown(cx), ["Old", "New", "Body"]));
            execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
            settle(cx, |cx| {
                note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == "New")
            });
            if hidden {
                note.update(cx, |note, cx| {
                    note.select_tab(NoteTab::Summary("second".into()), cx)
                });
            }
            store([
                line(kind, first),
                line("heading", "New"),
                line("paragraph", "Elsewhere"),
            ]);
            settle(cx, |cx| has(&shown(cx), [first, "New", "Elsewhere"]));
            note.update(cx, |note, cx| {
                note.select_tab(NoteTab::Summary("summary".into()), cx)
            });
            settle(cx, |cx| has(&shown(cx), [first, "New", "Elsewhere"]));
            summary_editor(&note, "summary", cx)
                .update(cx, |editor, cx| editor.append_for_test(" mine", cx));
            settle(cx, |cx| {
                stored_body(&runtime, "summary").contains("mine")
                    && note.read_with(cx, |note, cx| {
                        !note.is_busy() && !note.has_unsaved_summary(cx)
                    })
            });
            let saved: Value = serde_json::from_str(&stored_body(&runtime, "summary")).unwrap();
            assert!(has(&saved["content"], [first, "New", "Elsewhere mine"]));
            assert_eq!(saved["content"][0]["type"], kind);
            assert_eq!(
                execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
                "New"
            );

            summary_editor(&note, "summary", cx)
                .update(cx, |editor, cx| editor.replace_for_test(1..1, "My ", cx));
            settle(cx, |_| {
                execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"]
                    == format!("My {first}")
            });
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_title_that_arrives_while_one_is_typed_keeps_the_summary_open(
        cx: &mut gpui::TestAppContext,
    ) {
        for file in [false, true] {
            let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
            let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
            let saved = json!({"type": "doc", "content": [
                {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Old"}]},
                {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "New"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Text"}]}
            ]})
            .to_string();
            let saved = if file {
                summary_body("New", "Text")
            } else {
                saved
            };
            execute(
                &runtime,
                "UPDATE session_documents
                 SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'summary'",
                vec![json!(saved)],
            );
            settle(cx, |cx| {
                summary_editor(&note, "summary", cx).read_with(cx, |editor, _| {
                    editor
                        .document_body()
                        .is_some_and(|body| body.contains("Text"))
                })
            });
            let editor = summary_editor(&note, "summary", cx);
            if file {
                let photo = fixture._directory.path().join("photo.png");
                std::fs::write(&photo, b"\x89PNG\r\n\x1a\n").unwrap();
                let vault = fixture._directory.path().join("vault");
                let release = crate::test_support::block_queue(&runtime, "SELECT 1".into(), false);
                editor.update_in(cx, |editor, window, cx| {
                    editor.configure_attachments(vault, cx);
                    editor.drop_file_for_test(photo, Some(10), window, cx);
                    assert!(editor.follow_title("New", cx));
                });
                release();
                settle(cx, |cx| {
                    editor.read_with(cx, |editor, _| !editor.is_attachment_importing())
                });
                execute(&runtime, "UPDATE sessions SET title = 'New'", vec![]);
                settle(cx, |cx| {
                    note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == "New")
                });
            }
            note.update(cx, |note, cx| {
                note.title
                    .update(cx, |title, cx| title.set_text("Local".into(), cx));
                note.typing_title = true;
            });
            let title = if file { "Third" } else { "New" };
            execute(
                &runtime,
                "UPDATE sessions SET title = ?",
                vec![json!(title)],
            );
            settle(cx, |cx| {
                note.read_with(cx, |note, _| note.newer_session.is_some())
            });
            note.update(cx, |note, cx| {
                assert_eq!(note.title.read(cx).buffer.text, "Local");
                note.restore_title(cx);
                assert_eq!(note.title.read(cx).buffer.text, title);
            });
            settle(cx, |cx| note.read_with(cx, |note, _| !note.is_busy()));
            assert_eq!(summary_editor(&note, "summary", cx), editor);
            editor.update(cx, |editor, cx| {
                assert_eq!(editor.awaits_attachment(), file);
                editor.append_for_test(" more", cx);
            });
            if !file {
                settle(cx, |_| stored_body(&runtime, "summary").contains("more"));
                assert_eq!(
                    stored_body(&runtime, "summary")
                        .matches("\"heading\"")
                        .count(),
                    2
                );
            }
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_heading_that_was_just_stored_does_not_rename_the_note_back(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "summary", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        settle(cx, |cx| shown(cx).contains("Body"));
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'summary'",
            vec![json!(summary_body("New", "Body"))],
        );
        settle(cx, |cx| {
            shown(cx).contains("Old") && shown(cx).contains("New")
        });
        let editor = summary_editor(&note, "summary", cx);
        editor.update(cx, |editor, cx| editor.append_for_test(" edited", cx));
        futures::executor::block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        assert!(editor.read_with(cx, |editor, _| editor.is_dirty()));
        editor.update(cx, |editor, cx| assert!(!editor.follow_title("New", cx)));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_title_saved_elsewhere_does_not_stop_a_failed_removal_from_returning(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["first", "second"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            summary_editor(&note, "first", cx)
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap_or_default()
        };
        settle(cx, |cx| shown(cx).contains("Body"));
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'first'",
            vec![json!(summary_body("New", "Body"))],
        );
        settle(cx, |cx| {
            shown(cx).contains("Old") && shown(cx).contains("New")
        });
        let editor = summary_editor(&note, "first", cx);
        editor.update(cx, |editor, cx| editor.append_for_test(" edited", cx));
        execute(&runtime, REFUSE_REMOVAL, vec![]);
        let second = NoteTab::Summary("second".into());
        note.update(cx, |note, cx| {
            note.select_tab(second.clone(), cx);
            note.remove_summary("second".into(), cx);
            editor.update(cx, |editor, cx| assert!(editor.follow_title("New", cx)));
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| !note.message.is_empty())
        });
        note.read_with(cx, |note, _| assert_eq!(note.view.as_ref(), Some(&second)));
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        let body = stored_body(&runtime, "first");
        assert!(body.contains("edited") && !body.contains("Old"), "{body}");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_title_saved_elsewhere_never_replaces_typing(cx: &mut gpui::TestAppContext) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let shown = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text.clone())
        };
        let newer = |cx: &mut gpui::VisualTestContext, title: &str| {
            note.read_with(cx, |note, _| {
                note.newer_session
                    .as_ref()
                    .is_some_and(|(_, newer)| newer.summary.title.as_ref() == title)
            })
        };
        note.update(cx, |note, cx| note.edit_title_draft("Local".into(), cx));
        retitle_elsewhere(&runtime, "Old", "Theirs");
        settle(cx, |cx| newer(cx, "Theirs"));
        assert_eq!(shown(cx), "Local");
        note.update(cx, |note, cx| note.restore_title(cx));
        assert_eq!(shown(cx), "Theirs");

        let replace = |cx: &mut gpui::VisualTestContext, text: &str| {
            note.update_in(cx, |note, window, cx| {
                note.title.update(cx, |title, cx| {
                    title.select_all(cx);
                    gpui::EntityInputHandler::replace_text_in_range(title, None, text, window, cx)
                })
            });
        };
        replace(cx, "Theirs and more");
        replace(cx, "Theirs");
        retitle_elsewhere(&runtime, "Theirs", "Newest");
        settle(cx, |cx| newer(cx, "Newest"));
        assert_eq!(shown(cx), "Theirs");
        note.update(cx, |note, cx| {
            note.leave_title(cx);
        });
        assert_eq!(shown(cx), "Newest");
        assert!(!note.read_with(cx, |note, cx| note.has_unsaved_title(cx)));

        note.update_in(cx, |note, window, cx| {
            note.view = Some(NoteTab::Memos);
            note.title.focus_handle(cx).focus(window, cx);
            cx.notify();
        });
        replace(cx, "Newest and more");
        replace(cx, "Newest");
        retitle_elsewhere(&runtime, "Newest", "Escaped");
        settle(cx, |cx| newer(cx, "Escaped"));
        cx.simulate_keystrokes("escape");
        assert_eq!(shown(cx), "Escaped");

        note.update_in(cx, |note, window, cx| {
            note.edit_title_draft("Composed".into(), cx);
            note.rename(cx);
            note.title.update(cx, |title, cx| {
                title.select_all(cx);
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    title, None, "Composed", None, window, cx,
                )
            });
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                !note.is_busy() && !note.has_unsaved_title(cx)
            })
        });
        retitle_elsewhere(&runtime, "Composed", "Newest");
        settle(cx, |cx| newer(cx, "Newest"));
        note.read_with(cx, |note, cx| {
            let buffer = &note.title.read(cx).buffer;
            assert_eq!(buffer.text, "Composed");
            assert!(buffer.marked.is_some());
        });
        note.update(cx, |note, cx| note.restore_title(cx));
        assert_eq!(shown(cx), "Newest");

        note.update(cx, |note, cx| note.edit_title_draft("Local".into(), cx));
        retitle_elsewhere(&runtime, "Newest", "Briefly");
        settle(cx, |cx| newer(cx, "Briefly"));
        retitle_elsewhere(&runtime, "Briefly", "Newest");
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.newer_session.is_none())
        });
        retitle_elsewhere(&runtime, "Newest", "Final");
        settle(cx, |cx| newer(cx, "Final"));
        note.update(cx, |note, cx| note.rename(cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.rename_state.is_failed())
        });
        assert_eq!(shown(cx), "Local");
        assert_eq!(
            execute(&runtime, "SELECT title FROM sessions", vec![])[0]["title"],
            "Final"
        );

        retitle_elsewhere(&runtime, "Final", "Local");
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                !note.rename_state.is_failed() && !note.has_unsaved_title(cx)
            })
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_title_saved_elsewhere_during_a_version_action_shows_once_it_ends(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        execute(
            &runtime,
            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
             VALUES ('title', 'sessions', ?, 'title', '\"Remote title\"')",
            vec![json!(fixture.open.summary.id)],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.version_conflicts_len() == 1)
        });
        let (release, gate) = futures::channel::oneshot::channel::<()>();
        let _held = runtime
            .submit(move |_| async move {
                let _ = gate.await;
                Ok(())
            })
            .unwrap();
        note.update(cx, |note, cx| note.keep_this_version(cx));
        let renamed = runtime
            .service(|services| async move {
                services
                    .executor
                    .execute("UPDATE sessions SET title = 'Theirs'".into(), vec![])
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(renamed.receive()).unwrap();
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.details.title.as_deref() == Some("Theirs")
            })
        });
        note.read_with(cx, |note, cx| {
            assert!(note.is_versions_busy());
            assert_eq!(note.title.read(cx).buffer.text, "Old");
        });
        release.send(()).unwrap();
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| note.title.read(cx).buffer.text == "Theirs")
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn restoring_the_saved_title_retitles_a_summary_opened_under_the_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["first"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let session = fixture.open.summary.id.clone();
        futures::executor::block_on(
            runtime
                .rename_session(RenameSession {
                    base: fixture.open.summary.clone(),
                    title: "Theirs".into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        note.update(cx, |note, cx| note.edit_title_draft("Local".into(), cx));
        cx.update(|_, cx| {
            SummaryJobs::global(cx).update(cx, |_, cx| {
                cx.emit(SummaryEvent::Completed {
                    session: session.clone(),
                    document: DocumentId("first".into()),
                    title: "Old".into(),
                    named_title: None,
                })
            })
        });
        let first_line = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| {
                note.summary_editors
                    .get(&DocumentId("first".into()))
                    .and_then(|summary| summary.editor.read(cx).document_body())
                    .and_then(|body| first_line_title(&body))
            })
        };
        settle(cx, |cx| first_line(cx).as_deref() == Some("Local"));
        note.update(cx, |note, cx| note.rename(cx));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.rename_state.is_failed())
        });
        note.update(cx, |note, cx| note.restore_title(cx));
        settle(cx, |cx| first_line(cx).as_deref() == Some("Theirs"));
    }

    #[gpui::test]
    fn pressing_restore_on_summary_reopens_the_summary_under_the_saved_title(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        cx.update(|window, _| window.activate_window());
        execute(
            &runtime,
            "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
            vec![],
        );
        let shown = |title: &str, cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| {
                note.summary_editors.values().any(|summary| {
                    let body = summary.editor.read(cx).document_body();
                    body.and_then(|body| first_line_title(&body)).as_deref() == Some(title)
                })
            })
        };
        note.update(cx, |note, cx| {
            note.edit_title_draft("Mine".into(), cx);
            note.leave_title(cx);
        });
        settle(cx, |cx| {
            shown("Mine", cx) && note.read_with(cx, |note, _| note.rename_state.is_failed())
        });
        execute(&runtime, "DROP TRIGGER refuse_title", vec![]);
        note.update_in(cx, |note, window, cx| {
            note.title_actions[1].focus(window, cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                !note.is_busy() && note.title.read(cx).buffer.text == "Old"
            })
        });
        settle(cx, |cx| shown("Old", cx));
        cx.simulate_input("New ");
        settle(cx, |_| {
            first_line_title(&stored_body(&runtime, "summary")).as_deref() == Some("New Old")
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| !note.has_unsaved_summary(cx))
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn summary_editors_share_the_memo_attachments_and_route_their_links(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Sync", &["summary"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();
        let init = EditorInit {
            session_id: session.clone(),
            document: fixture.open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let runtime = fixture.runtime.clone();
        let vault = fixture._directory.path().join("vault");
        let memo = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut memo = EditorPane::new(LaneContext { runtime }, init, window, cx);
                memo.configure_attachments(vault, cx);
                memo
            })
        });
        note.update(cx, |note, cx| note.set_content(&session, memo.into(), cx));
        let summary = summary_editor(&note, "summary", cx);
        assert!(summary.read_with(cx, |summary, _| summary.attachment_service().is_some()));
        let mentioned = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let mentioned = mentioned.clone();
            cx.subscribe(&note, move |_, event: &EditorEvent, _| {
                if let EditorEvent::MentionHuman(id) = event {
                    mentioned.borrow_mut().push(id.clone());
                }
            })
            .detach();
        });
        summary.update(cx, |_, cx| {
            cx.emit(EditorEvent::MentionHuman(desktop_runtime::HumanId(
                "maya".into(),
            )))
        });
        cx.run_until_parked();
        assert_eq!(mentioned.borrow().len(), 1);
    }

    #[test]
    fn untouched_summary_placeholders_hide_behind_real_summaries() {
        let placeholder = json!({"id":"p","kind":"summary","template_id":"","body":"","title":"Summary",
            "created_at":"t","updated_at":"t","generation_metadata_json":"{}"});
        let real = json!({"id":"r","kind":"summary","template_id":"","body":"{}","title":"",
            "created_at":"t","updated_at":"u","generation_metadata_json":"{}"});
        let session = SessionId("s".into());
        assert_eq!(
            summary_ids(&[placeholder.clone(), real], &session, false),
            [Arc::<str>::from("r")]
        );
        assert_eq!(
            summary_ids(&[placeholder], &session, false),
            [Arc::<str>::from("p")]
        );
        assert_eq!(
            summary_ids(&[], &session, true),
            [Arc::<str>::from("summary:s")]
        );
    }

    #[test]
    fn snapshot_has_content_checks_saved_body() {
        let session = SessionId("s".into());
        assert!(!snapshot_has_content(&DocumentSnapshot::unsaved_note(
            session.clone()
        )));
        let whitespace_pm = DocumentSnapshot {
            id: DocumentId("d1".into()),
            session_id: session.clone(),
            body_format: "prosemirror_json".into(),
            body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"   \n\t "}]}]}"#.into(),
            updated_at: "t".into(),
            observed_seq: None,
        };
        assert!(!snapshot_has_content(&whitespace_pm));
        let populated_pm = DocumentSnapshot {
            id: DocumentId("d2".into()),
            session_id: session.clone(),
            body_format: "prosemirror_json".into(),
            body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#.into(),
            updated_at: "t".into(),
            observed_seq: None,
        };
        assert!(snapshot_has_content(&populated_pm));
        let whitespace_md = DocumentSnapshot {
            id: DocumentId("d3".into()),
            session_id: session.clone(),
            body_format: "markdown".into(),
            body: "   \n ".into(),
            updated_at: "t".into(),
            observed_seq: None,
        };
        assert!(!snapshot_has_content(&whitespace_md));
        let populated_md = DocumentSnapshot {
            id: DocumentId("d4".into()),
            session_id: session,
            body_format: "markdown".into(),
            body: "# Notes".into(),
            updated_at: "t".into(),
            observed_seq: None,
        };
        assert!(snapshot_has_content(&populated_md));
    }

    #[gpui::test]
    fn anchored_comments_attach_only_to_published_primary_summary_and_detach_on_change(
        cx: &mut gpui::TestAppContext,
    ) {
        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

        let (fixture, cx) = summary_fixture(cx, "Shared Sync", &["first", "second"]);
        let note = fixture.note.clone();
        let session = fixture.open.summary.id.clone();

        let alpha_body = summary_body("Shared Sync", "Published alpha body");
        let beta_body = summary_body("Shared Sync", "Unpublished beta body");
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body = ? WHERE id = 'first'",
            vec![json!(alpha_body)],
        );
        execute(
            &fixture.runtime,
            "UPDATE session_documents SET body = ? WHERE id = 'second'",
            vec![json!(beta_body)],
        );
        execute(
            &fixture.runtime,
            "INSERT INTO shared_session_cache
              (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
               title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
             VALUES (?, ?, ?, ?, 1, 1, 'Shared Sync', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            vec![
                json!(SHARE),
                json!(ACCOUNT),
                json!(ACCOUNT),
                json!(session.0.as_ref()),
                json!(alpha_body),
            ],
        );

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx);
        });
        let second_id = DocumentId("second".into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&second_id))
        });
        note.update(cx, |note, _| {
            note.summary_editors.remove(&DocumentId("first".into()));
        });
        cx.update(|_, cx| {
            cx.set_global(account::Account {
                user: Some(account::User {
                    id: ACCOUNT.into(),
                    email: Some("owner@example.invalid".into()),
                    created_at: None,
                }),
                ..account::Account::default()
            });
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.published_share_summary_id
                    .as_ref()
                    .map(|d| d.0.as_ref())
                    == Some("first")
            })
        });

        let second = summary_editor(&note, "second", cx);
        assert!(
            !second.read_with(cx, |e, _| e.can_comment()),
            "secondary summary must not receive anchored comment controls"
        );

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("first".into()), cx);
        });
        let first_id = DocumentId("first".into());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&first_id))
        });
        let first = summary_editor(&note, "first", cx);
        assert!(first.read_with(cx, |e, _| e.can_comment()));
        assert!(!second.read_with(cx, |e, _| e.can_comment()));

        execute(
            &fixture.runtime,
            "UPDATE session_documents SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = 'first'",
            vec![],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                !note
                    .details
                    .summaries
                    .iter()
                    .any(|s| s.id.0.as_ref() == "first")
            })
        });
        assert!(
            !first.read_with(cx, |e, _| e.can_comment()),
            "removed published summary must be detached from share comments"
        );
        assert!(
            !second.read_with(cx, |e, _| e.can_comment()),
            "unpublished fallback summary must NOT receive selection comments before it is published"
        );

        cx.update(|_, cx| cx.set_global(SharedNotesSynced(1)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.published_share_summary_id.is_none())
        });
        assert!(!second.read_with(cx, |e, _| e.can_comment()));

        execute(
            &fixture.runtime,
            "UPDATE shared_session_cache
             SET content_revision = 2, body_json = ?
             WHERE viewer_user_id = ? AND share_id = ?",
            vec![json!(beta_body), json!(ACCOUNT), json!(SHARE)],
        );
        cx.update(|_, cx| cx.set_global(SharedNotesSynced(2)));
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.published_share_summary_id
                    .as_ref()
                    .map(|d| d.0.as_ref())
                    == Some("second")
            })
        });
        assert!(
            second.read_with(cx, |e, _| e.can_comment()),
            "summary must receive selection comments once its published snapshot matches"
        );
    }

    #[gpui::test]
    fn deferred_reconciliation_retries_after_editor_flush_recovers_on_save(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{
            collections::HashMap,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::{SystemTime, UNIX_EPOCH},
        };

        use futures::future::BoxFuture;
        use tokio::sync::Mutex;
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

        struct ToggleFlushHost(Arc<AtomicBool>);

        impl CloudHost for ToggleFlushHost {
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
                let fail = self.0.load(Ordering::SeqCst);
                Box::pin(async move {
                    if fail {
                        Err(desktop_runtime::ServiceError::Failed(
                            "Finish composition before flushing".into(),
                        ))
                    } else {
                        Ok(())
                    }
                })
            }
        }

        let (fixture, cx) = summary_fixture(cx, "Base Title", &["summary"]);
        let note = fixture.note.clone();
        let runtime = fixture.runtime.clone();
        let session_id = fixture.open.summary.id.clone();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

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
        futures::executor::block_on(store.write(
            "fixture:session".into(),
            Zeroizing::new(session.to_string()),
        ))
        .unwrap();

        let fail_flush = Arc::new(AtomicBool::new(true));
        let cloud = futures::executor::block_on(CloudServices::new(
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
            Arc::new(ToggleFlushHost(fail_flush.clone())),
        ))
        .unwrap();

        let base_body = stored_body(&runtime, "summary");
        let web_body = summary_body("Web Edited Title", "Collaborator imported edit");
        execute(
            &runtime,
            "INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)",
            vec![json!(ACCOUNT), json!(ACCOUNT)],
        );
        execute(
            &runtime,
            "UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?",
            vec![json!(ACCOUNT), json!(ACCOUNT), json!(session_id.0.as_ref())],
        );
        execute(
            &runtime,
            "INSERT INTO shared_session_cache
              (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
               title, body_json, attachments_json, capability, manage_access, access_version, web_editable,
               web_edit_base_content_revision, web_edit_base_title, web_edit_base_body_json, published_at)
             VALUES (?, ?, ?, ?, 1, 2, 'Web Edited Title', ?, '[]', 'editor', 1, 1, 1,
                     1, 'Base Title', ?, '2026-07-21T12:00:00Z')",
            vec![
                json!(SHARE),
                json!(ACCOUNT),
                json!(ACCOUNT),
                json!(session_id.0.as_ref()),
                json!(web_body),
                json!(base_body),
            ],
        );

        let ack_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/acknowledge_session_share_web_edits"))
                .and(body_json(json!({
                    "p_share_id": SHARE,
                    "p_expected_content_revision": 2
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                    "share_id": SHARE,
                    "acknowledged_content_revision": 2,
                    "was_pending": true
                }])))
                .expect(1)
                .mount_as_scoped(&server),
        );

        cx.update(|_, cx| {
            cx.set_global(SharingCloud(cloud));
            cx.set_global(account::Account {
                user: Some(account::User {
                    id: ACCOUNT.into(),
                    email: Some("fixture@example.invalid".into()),
                    created_at: None,
                }),
                ..account::Account::default()
            });
        });
        settle(cx, |cx| {
            note.read_with(cx, |n, _| {
                n.deferred_share_reconciliation.as_ref() == Some(&session_id)
            })
        });
        assert!(stored_body(&runtime, "summary").contains("Body"));

        fail_flush.store(false, Ordering::SeqCst);
        let snap = note.read_with(cx, |n, _| n.details.summaries[0].clone());
        note.update(cx, |n, cx| {
            n.summary_event(&DocumentId("summary".into()), &EditorEvent::Saved(snap), cx);
        });
        settle(cx, |cx| {
            let web_base_cleared = execute(
                &runtime,
                "SELECT web_edit_base_content_revision FROM shared_session_cache
                 WHERE viewer_user_id = ? AND share_id = ?",
                vec![json!(ACCOUNT), json!(SHARE)],
            )
            .first()
            .is_some_and(|row| row["web_edit_base_content_revision"].is_null());
            stored_body(&runtime, "summary").contains("Collaborator imported edit")
                && web_base_cleared
                && note.read_with(cx, |n, _| n.deferred_share_reconciliation.is_none())
        });
        drop(ack_mock);
    }

    #[gpui::test]
    fn standalone_title_rename_schedules_auto_publish_without_comments_lookup_and_survives_note_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{
            collections::HashMap,
            sync::Arc,
            time::{SystemTime, UNIX_EPOCH},
        };

        use futures::future::BoxFuture;
        use tokio::sync::Mutex;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };
        use zeroize::Zeroizing;

        use crate::product::cloud::{
            CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore,
        };

        const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
        const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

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
                _: SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let (fixture, cx) = summary_fixture(cx, "Initial Title", &["summary"]);
        let note = fixture.note.clone();
        let runtime = fixture.runtime.clone();
        let session_a = fixture.open.summary.id.clone();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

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
        futures::executor::block_on(store.write(
            "fixture:session".into(),
            Zeroizing::new(session.to_string()),
        ))
        .unwrap();
        let cloud = futures::executor::block_on(CloudServices::new(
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
        cx.update(|_, cx| cx.set_global(SharingCloud(cloud)));

        let body_raw = stored_body(&runtime, "summary");
        let body_val: Value = serde_json::from_str(&body_raw).unwrap();
        let baseline_hash =
            crate::product::sharing::comments::hash_share_projection("Initial Title", &body_val);
        execute(
            &runtime,
            "INSERT OR IGNORE INTO workspaces (id, owner_user_id) VALUES (?, ?)",
            vec![json!(ACCOUNT), json!(ACCOUNT)],
        );
        execute(
            &runtime,
            "UPDATE sessions SET workspace_id = ?, owner_user_id = ? WHERE id = ?",
            vec![json!(ACCOUNT), json!(ACCOUNT), json!(session_a.0.as_ref())],
        );
        execute(
            &runtime,
            "INSERT INTO shared_session_cache
              (share_id, viewer_user_id, workspace_id, session_id, schema_version, content_revision,
               title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at)
             VALUES (?, ?, ?, ?, 1, 1, 'Initial Title', ?, '[]', 'editor', 1, 1, 1, '2026-07-21T10:00:00Z')",
            vec![
                json!(SHARE),
                json!(ACCOUNT),
                json!(ACCOUNT),
                json!(session_a.0.as_ref()),
                json!(body_raw),
            ],
        );
        execute(
            &runtime,
            "INSERT INTO session_share_sync_state
               (viewer_user_id, share_id, session_id, acknowledged_content_revision, baseline_source_hash, status, updated_at)
             VALUES (?, ?, ?, 1, ?, 'clean', '2026-07-21T10:00:00Z')",
            vec![
                json!(ACCOUNT),
                json!(SHARE),
                json!(session_a.0.as_ref()),
                json!(baseline_hash),
            ],
        );

        let publish_mock = rt.block_on(
            Mock::given(method("PUT"))
                .and(path(format!("/sync/shares/{SHARE}/snapshot")))
                .and(body_partial_json(json!({
                    "title": "Renamed Shared Title"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "shareId": SHARE,
                    "schemaVersion": 1,
                    "contentRevision": 2,
                    "title": "Renamed Shared Title",
                    "body": body_val,
                    "attachments": [],
                    "webEditable": true,
                    "accessVersion": 1,
                    "publishedAt": "2026-07-21T12:00:00Z"
                })))
                .expect(1)
                .mount_as_scoped(&server),
        );

        assert!(note.read_with(cx, |n, _| n.share_comments.is_none()));

        note.update(cx, |n, cx| {
            n.title
                .update(cx, |t, cx| t.set_text("Renamed Shared Title".into(), cx));
            n.rename(cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |n, _| {
                n.current
                    .as_ref()
                    .is_some_and(|s| s.summary.title.as_ref() == "Renamed Shared Title")
            })
        });

        let other = futures::executor::block_on(
            runtime.create_note("Other Note".into()).unwrap().receive(),
        )
        .unwrap();
        note.update(cx, |n, cx| n.open(other.summary.id.clone(), cx));
        settle(cx, |cx| {
            note.read_with(cx, |n, _| n.session_id() == Some(&other.summary.id))
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            let rev: i64 = futures::executor::block_on(
                runtime
                    .service(|services| async move {
                        Ok(sqlx::query_scalar(
                            "SELECT content_revision FROM shared_session_cache WHERE viewer_user_id = ? AND share_id = ?",
                        )
                        .bind(ACCOUNT)
                        .bind(SHARE)
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            if rev == 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "standalone rename auto-publish did not survive switching notes"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        drop(publish_mock);
    }

    #[test]
    fn confirm_published_summary_id_matches_editor_attachment_with_distinct_source_id() {
        const ATT_SHARED: &str = "55555555-5555-4555-8555-555555555555";
        let sha = "a".repeat(64);
        let published_body = json!({
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Shared note"}]},
                {"type": "image", "attrs": {"sharedAttachmentId": ATT_SHARED}}
            ]
        });
        let local_body = json!({
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Shared note"}]},
                {"type": "image", "attrs": {"attachmentId": "diagram.png", "alt": "Architecture", "width": 640}}
            ]
        });
        let cache_row = json!({
            "share_id": "73d1e15a-9117-4260-8c78-5081a0c5012e",
            "content_revision": 1,
            "body_json": published_body.to_string(),
            "attachments_json": json!([{
                "id": ATT_SHARED,
                "filename": "diagram.png",
                "contentType": "image/png",
                "sizeBytes": 2048,
                "sha256": sha
            }]).to_string()
        });
        let summary_rows = vec![json!({
            "id": "sum-1",
            "body": local_body.to_string(),
            "body_format": "prosemirror_json"
        })];
        let attachment_rows = vec![json!({
            "id": "att-row-1",
            "filename": "diagram.png",
            "content_type": "image/png",
            "size_bytes": 2048,
            "sha256": sha,
            "source_type": "note_upload",
            "source_id": "diagram.png",
            "cloud_sync_enabled": 1,
            "cloud_object_key": "owner/obj.anb1",
            "local_availability": "present"
        })];

        assert_eq!(
            confirm_published_summary_id(
                &cache_row,
                None,
                &summary_rows,
                &attachment_rows,
                None,
                None
            ),
            Some(DocumentId("sum-1".into()))
        );
    }

    #[gpui::test]
    fn summary_completion_invalidates_only_completed_clean_editor_and_preserves_locks(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Sync", &["first", "second"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let first_doc = DocumentId("first".into());
        let second_doc = DocumentId("second".into());

        let first_editor = summary_editor(&note, "first", cx);
        let first_id = first_editor.entity_id();

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("second".into()), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&second_doc))
        });
        let second_editor = summary_editor(&note, "second", cx);
        let second_id = second_editor.entity_id();

        edit_summary(&second_editor, summary_body("Sync", "Saved decision"), cx);
        settle(cx, |cx| {
            stored_body(&runtime, "second").contains("Saved decision")
                && !second_editor.read_with(cx, |editor, _| editor.is_dirty())
        });

        note.update(cx, |note, cx| {
            let _ = note.flush_summaries(true, cx);
        });
        assert!(first_editor.read_with(cx, |editor, _| editor.is_read_only()));
        assert!(second_editor.read_with(cx, |editor, _| editor.is_read_only()));

        let session = fixture.open.summary.id.clone();
        cx.update(|_, cx| {
            SummaryJobs::global(cx).update(cx, |_, cx| {
                cx.emit(SummaryEvent::Completed {
                    session: session.clone(),
                    document: first_doc.clone(),
                    title: "Sync".into(),
                    named_title: None,
                });
            });
        });
        cx.run_until_parked();

        assert!(
            !note.read_with(cx, |note, _| note.summary_editors.contains_key(&first_doc)),
            "completed clean summary editor should be evicted so it reloads fresh"
        );
        let kept_second = summary_editor(&note, "second", cx);
        assert_eq!(
            kept_second.entity_id(),
            second_id,
            "unrelated clean summary editor must stay intact"
        );
        assert!(
            kept_second.read_with(cx, |editor, _| editor.is_read_only()),
            "unrelated clean summary editor must remain locked while writers are paused"
        );

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("first".into()), cx)
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.summary_editors.contains_key(&first_doc))
        });
        let reopened_first = summary_editor(&note, "first", cx);
        assert_ne!(reopened_first.entity_id(), first_id);
        assert!(
            reopened_first.read_with(cx, |editor, _| editor.is_read_only()),
            "recreated summary editor must inherit active pause lock"
        );

        note.update(cx, |note, cx| {
            note.resume_summaries(cx);
            note.select_tab(NoteTab::Summary("second".into()), cx);
        });
        cx.run_until_parked();
        assert!(!reopened_first.read_with(cx, |editor, _| editor.is_read_only()));
        assert!(!kept_second.read_with(cx, |editor, _| editor.is_read_only()));

        cx.update(|window, cx| {
            kept_second.focus_handle(cx).focus(window, cx);
        });
        cx.simulate_keystrokes("secondary-z");
        settle(cx, |cx| {
            stored_body(&runtime, "second").contains("Body")
                && !kept_second.read_with(cx, |editor, _| editor.is_dirty())
        });

        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Summary("first".into()), cx)
        });
        edit_summary(&reopened_first, summary_body("Sync", "Local draft"), cx);
        let dirty_first_id = reopened_first.entity_id();
        cx.update(|_, cx| {
            SummaryJobs::global(cx).update(cx, |_, cx| {
                cx.emit(SummaryEvent::Completed {
                    session,
                    document: first_doc.clone(),
                    title: "Sync".into(),
                    named_title: None,
                });
            });
        });
        cx.run_until_parked();
        let kept_first = summary_editor(&note, "first", cx);
        assert_eq!(kept_first.entity_id(), dirty_first_id);
        assert!(kept_first.read_with(cx, |editor, _| editor.is_dirty()));
    }

    #[gpui::test]
    fn tab_from_the_title_choices_reaches_the_shown_transcript(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _workspace, _, cx) =
            crate::workspace::shell::tests::shortcut_workspace(cx, directory.path());
        let open =
            futures::executor::block_on(runtime.create_note("Planning".into()).unwrap().receive())
                .unwrap();
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t', ?, ?)",
            vec![
                json!(open.summary.id),
                json!(r#"[{"id":"w","text":"Hello","start_ms":0,"end_ms":500,"channel":0}]"#),
            ],
        );
        execute(
            &runtime,
            "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions
             BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
            vec![],
        );
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            crate::note_window::NoteWindow::new(
                runtime.clone(),
                open,
                directory.path().to_path_buf(),
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let note = note_window.read_with(cx, |view, _| view.note());
        settle(cx, |cx| {
            note_window.read_with(cx, |view, cx| view.is_editor_loaded(cx))
                && note.read_with(cx, |note, _| note.details.has_transcript)
        });
        note.update(cx, |note, cx| {
            note.select_tab(NoteTab::Transcript, cx);
            note.edit_title_draft("Mine".into(), cx);
            note.rename(cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.rename_state.is_failed() && note.transcript.is_some()
            })
        });
        note.update_in(cx, |note, window, cx| {
            note.title.focus_handle(cx).focus(window, cx)
        });
        cx.simulate_keystrokes("tab tab tab");
        note.update_in(cx, |note, window, cx| {
            let transcript = note.transcript.as_ref().unwrap().focus_handle(cx);
            assert!(transcript.is_focused(window));
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_first_title_is_sent_again_only_as_it_was_entered(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) =
            crate::workspace::shell::tests::shortcut_workspace(cx, directory.path());
        let note = workspace.read_with(cx, |workspace, _| workspace.note().clone());
        for (case, stored, field) in [
            ("unchanged", "Entered", "Entered"),
            ("entered twice", "Entered twice", "Entered twice"),
            ("typing", "Untitled note", "Entered and more"),
            ("composing", "Untitled note", "Entered"),
            ("restored", "Untitled note", "Entered"),
            ("held", "Entered", "Entered"),
            ("paused", "Entered", "Entered"),
            ("changed elsewhere", "Elsewhere", "Entered"),
            ("left", "Untitled note", "Untitled note"),
        ] {
            let session = OpenSession::unstored("Untitled note".into(), "".into());
            let id = session.summary.id.clone();
            let failed = |cx: &mut gpui::VisualTestContext| {
                note.read_with(cx, |note, _| {
                    matches!(note.rename_state, RenameState::Failed { .. })
                })
            };
            note.update(cx, |note, cx| {
                note.show(session.clone(), cx);
                note.edit_title_draft("Entered".into(), cx);
                note.rename(cx);
                if case == "entered twice" {
                    note.edit_title_draft("Entered twice".into(), cx);
                    note.rename(cx);
                }
            });
            settle(cx, failed);
            let mut hold = None;
            match case {
                "typing" => note.update(cx, |note, cx| {
                    note.edit_title_draft("Entered and more".into(), cx)
                }),
                "composing" => note.update_in(cx, |note, window, cx| {
                    note.title.update(cx, |title, cx| {
                        gpui::EntityInputHandler::replace_and_mark_text_in_range(
                            title,
                            Some(0..7),
                            "Entered",
                            None,
                            window,
                            cx,
                        )
                    })
                }),
                "restored" => {
                    note.update(cx, |note, cx| note.restore_title(cx));
                    settle(cx, failed);
                }
                "held" => hold = Some(cx.update(|_, cx| NoteHolds::hold(vec![id.clone()], cx))),
                "paused" => note.update(cx, |note, cx| {
                    note.lock_summaries(EditorReadOnlyReason::WritersPaused, cx)
                }),
                _ => {}
            }
            futures::executor::block_on(runtime.store_note(session).unwrap().receive()).unwrap();
            match case {
                "changed elsewhere" => {
                    execute(
                        &runtime,
                        "UPDATE sessions SET title = 'Elsewhere' WHERE id = ?",
                        vec![json!(id)],
                    );
                }
                "left" => note.update(cx, |note, cx| {
                    note.show(OpenSession::unstored("Untitled note".into(), "".into()), cx)
                }),
                _ => {}
            }
            let waits = matches!(case, "held" | "paused");
            let resend = |cx: &mut gpui::VisualTestContext| {
                note.update(cx, |note, cx| note.resend_first_title(&id, cx))
            };
            assert_eq!(resend(cx), waits, "{case}");
            if waits {
                assert!(failed(cx), "{case}");
                if let Some(hold) = hold {
                    cx.update(|_, cx| hold.release(cx));
                }
                note.update(cx, |note, cx| note.resume_summaries(cx));
                assert!(!resend(cx), "{case}");
            }
            settle(cx, |cx| note.read_with(cx, |note, _| !note.is_busy()));
            assert!(!resend(cx), "{case}");
            let row = &execute(
                &runtime,
                "SELECT title FROM sessions WHERE id = ?",
                vec![json!(id)],
            )[0];
            assert_eq!(row["title"], json!(stored), "{case}");
            note.read_with(cx, |note, cx| {
                assert_eq!(note.title.read(cx).buffer.text, field, "{case}")
            });
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn title_reload_does_not_block_rename_remove_sessions_clears_busy_and_stale_rename_is_ignored(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("note-lifecycle.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let session_a =
            futures::executor::block_on(runtime.create_note("Alpha".into()).unwrap().receive())
                .unwrap();
        let session_b =
            futures::executor::block_on(runtime.create_note("Beta".into()).unwrap().receive())
                .unwrap();
        let id_a = session_a.summary.id.clone();
        let id_b = session_b.summary.id.clone();

        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let events_sub = events.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&note, move |_, event: &NoteEvent, _| {
                let tag = match event {
                    NoteEvent::TitleUpdated(s) => format!("TitleUpdated:{}", s.summary.id.0),
                    NoteEvent::RenameFailed => "RenameFailed".into(),
                    _ => return,
                };
                events_sub.lock().unwrap().push(tag);
            })
        });

        note.update(cx, |note, cx| note.show(session_a.clone(), cx));
        execute(
            &runtime,
            "UPDATE sessions SET title = 'Remote Alpha', updated_at = '2099-01-01T00:00:00.000Z' WHERE id = ?",
            vec![json!(id_a.0.as_ref())],
        );
        note.update(cx, |note, cx| {
            note.edit_title_draft("Local Draft".into(), cx);
            note.rename(cx);
        });
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.rename_state.is_failed())
        });
        events.lock().unwrap().clear();

        let (reload_gate_tx, reload_gate_rx) = futures::channel::oneshot::channel::<()>();
        let reload_gate = runtime
            .submit(move |_| async move {
                let _ = reload_gate_rx.await;
                Ok(())
            })
            .unwrap();
        note.update(cx, |note, cx| {
            note.restore_title(cx);
            assert!(
                note.rename_state.is_reloading(),
                "restore_title after failure should enter TitleSyncState::Reloading"
            );
            assert!(
                !note.load_phase.is_opening(),
                "title reload must not reuse NoteLoadPhase::Opening"
            );
            note.edit_title_draft("Superseding Draft".into(), cx);
            note.rename(cx);
            assert!(
                note.is_renaming(),
                "rename() must start instead of no-oping"
            );
            assert!(!note.rename_state.is_reloading());
        });
        reload_gate_tx.send(()).unwrap();
        futures::executor::block_on(reload_gate.receive()).unwrap();
        settle(cx, |_| !events.lock().unwrap().is_empty());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["RenameFailed"],
            "rename() must emit an explicit terminal event so WorkspaceView.pending never strands"
        );

        let fresh_a = futures::executor::block_on(
            runtime
                .open_session(id_a.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        note.update(cx, |note, cx| note.show(fresh_a, cx));
        events.lock().unwrap().clear();

        let (rename_gate_tx, rename_gate_rx) = futures::channel::oneshot::channel::<()>();
        let rename_gate = runtime
            .submit(move |_| async move {
                let _ = rename_gate_rx.await;
                Ok(())
            })
            .unwrap();
        note.update(cx, |note, cx| {
            note.edit_title_draft("Alpha Saved Late".into(), cx);
            note.rename(cx);
            assert!(note.is_renaming());
            assert!(note.is_busy());
            note.remove_sessions(std::slice::from_ref(&id_a), cx);
            assert!(
                !note.is_renaming() && !note.is_busy() && !note.has_unsaved_title(cx),
                "remove_sessions must clear rename busy state without leaking"
            );
            note.show(session_b.clone(), cx);
        });
        rename_gate_tx.send(()).unwrap();
        futures::executor::block_on(rename_gate.receive()).unwrap();
        settle(cx, |_| {
            execute(
                &runtime,
                "SELECT title FROM sessions WHERE id = ?",
                vec![json!(id_a.0.as_ref())],
            )[0]["title"]
                .as_str()
                == Some("Alpha Saved Late")
        });
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        note.read_with(cx, |note, cx| {
            assert_eq!(
                note.session_id(),
                Some(&id_b),
                "stale session A rename completion must not overwrite session B"
            );
            assert_eq!(note.title.read(cx).buffer.text, "Beta");
            assert!(!note.is_renaming());
        });
        assert!(
            events.lock().unwrap().is_empty(),
            "stale session A rename completion must not emit TitleUpdated/RenameFailed for B"
        );

        drop(note);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn retype_the_stored_title_during_a_reload(
        cx: &mut gpui::TestAppContext,
        reload_fails: bool,
    ) -> (
        SummaryFixture,
        &mut gpui::VisualTestContext,
        Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        let (fixture, cx) = summary_fixture(cx, "Old", &["summary"]);
        let (note, runtime) = (fixture.note.clone(), fixture.runtime.clone());
        let id = fixture.open.summary.id.clone();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&note, move |_, event: &NoteEvent, _| match event {
                NoteEvent::TitleUpdated(_) => sink.lock().unwrap().push("TitleUpdated"),
                NoteEvent::RenameFailed => sink.lock().unwrap().push("RenameFailed"),
                _ => {}
            })
            .detach()
        });
        let drain = |cx: &mut gpui::VisualTestContext| {
            futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
        };
        execute(
            &runtime,
            "UPDATE sessions SET title = 'Theirs' WHERE id = ?",
            vec![json!(id.0.as_ref())],
        );
        note.update(cx, |note, cx| {
            note.edit_title_draft("Local".into(), cx);
            note.rename(cx);
        });
        drain(cx);
        note.read_with(cx, |note, _| assert!(note.rename_state.is_failed()));
        events.lock().unwrap().clear();

        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let deleted = id.clone();
        let gate = runtime
            .submit(move |services| async move {
                let _ = gate_rx.await;
                if reload_fails {
                    services
                        .executor
                        .execute(
                            "UPDATE sessions SET deleted_at = '2099-01-01T00:00:00.000Z' WHERE id = ?"
                                .into(),
                            vec![json!(deleted.0.as_ref())],
                        )
                        .await
                        .unwrap();
                }
                Ok(())
            })
            .unwrap();
        note.update(cx, |note, cx| {
            note.restore_title(cx);
            assert!(note.is_busy());
            assert_eq!(note.message, "Loading saved title…");
            note.edit_title_draft("Old".into(), cx);
            note.rename(cx);
            assert!(!note.rename_state.is_failed());
            assert!(!note.is_renaming() && note.is_busy());
            assert!(note.message.is_empty());
            assert!(note.save_title(cx).is_none());
            assert!(
                note.flush_summary_renames(std::slice::from_ref(&id), cx)
                    .is_empty()
            );
        });
        gate_tx.send(()).unwrap();
        futures::executor::block_on(gate.receive()).unwrap();
        drain(cx);
        note.read_with(cx, |note, cx| {
            assert!(!note.is_busy());
            assert!(!note.rename_state.is_failed());
            assert_eq!(note.title.read(cx).buffer.text, "Old");
        });
        (fixture, cx, events)
    }

    #[gpui::test]
    fn retyping_the_stored_title_during_a_reload_clears_the_failure_and_adopts_the_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx, events) = retype_the_stored_title_during_a_reload(cx, false);
        fixture.note.read_with(cx, |note, cx| {
            assert!(note.message.is_empty());
            assert_eq!(
                note.current.as_ref().unwrap().summary.title.as_ref(),
                "Theirs"
            );
            assert!(note.has_unsaved_title(cx));
        });
        assert_eq!(events.lock().unwrap().as_slice(), ["TitleUpdated"]);
    }

    #[gpui::test]
    fn retyping_the_stored_title_during_a_reload_that_fails_hides_retry_and_restore(
        cx: &mut gpui::TestAppContext,
    ) {
        let (fixture, cx, events) = retype_the_stored_title_during_a_reload(cx, true);
        let note = fixture.note.clone();
        note.read_with(cx, |note, cx| {
            assert_eq!(note.message, "This note is unavailable.");
            assert_eq!(note.current.as_ref().unwrap().summary.title.as_ref(), "Old");
            assert!(!note.has_unsaved_title(cx));
        });
        assert_eq!(events.lock().unwrap().as_slice(), ["RenameFailed"]);
        note.update(cx, |note, cx| {
            note.restore_title(cx);
            assert!(!note.is_busy());
            assert!(note.message.is_empty());
            assert!(note.save_title(cx).is_none());
        });
    }

    #[gpui::test]
    fn generated_title_shows_in_the_note_and_never_beats_a_title_being_typed(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("generated-title.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let rename = |base: desktop_runtime::SessionSummary, title: &str| {
            futures::executor::block_on(
                runtime
                    .rename_session(RenameSession {
                        base,
                        title: title.into(),
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .summary
        };
        let stored = |id: &SessionId| {
            execute(
                &runtime,
                "SELECT title FROM sessions WHERE id = ?",
                vec![json!(id.0.as_ref())],
            )[0]["title"]
                .clone()
        };
        let open = |cx: &mut gpui::VisualTestContext, draft: Option<&str>| {
            let session =
                futures::executor::block_on(runtime.create_note("".into()).unwrap().receive())
                    .unwrap();
            note.update(cx, |note, cx| {
                note.show(session.clone(), cx);
                if let Some(draft) = draft {
                    note.edit_title_draft(draft.into(), cx);
                }
            });
            let named = rename(session.summary.clone(), "Pricing page launch");
            (session.summary.id, named)
        };
        let complete = |cx: &mut gpui::VisualTestContext, id: &SessionId, named_title: Arc<str>| {
            cx.update(|_, cx| {
                SummaryJobs::global(cx).update(cx, |_, cx| {
                    cx.emit(SummaryEvent::Completed {
                        session: id.clone(),
                        document: DocumentId("summary".into()),
                        title: "Pricing page launch".into(),
                        named_title: Some(named_title),
                    })
                })
            });
        };
        let save_draft = |cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, cx| note.rename(cx));
            settle(cx, |cx| note.read_with(cx, |note, _| !note.is_renaming()));
        };

        let (id, named) = open(cx, None);
        complete(cx, &id, named.title);
        settle(cx, |cx| {
            note.read_with(cx, |note, cx| {
                note.title.read(cx).buffer.text == "Pricing page launch"
                    && !note.has_unsaved_title(cx)
            })
        });

        let (id, named) = open(cx, Some("Q3 pricing review"));
        execute(
            &runtime,
            "UPDATE sessions SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = ?",
            vec![json!(id.0.as_ref())],
        );
        complete(cx, &id, named.title);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                note.current
                    .as_ref()
                    .is_some_and(|current| current.summary.title.as_ref() == "Pricing page launch")
            })
        });
        note.read_with(cx, |note, cx| {
            assert_eq!(note.title.read(cx).buffer.text, "Q3 pricing review")
        });
        save_draft(cx);
        note.read_with(cx, |note, _| assert!(!note.rename_state.is_failed()));
        assert_eq!(stored(&id), json!("Q3 pricing review"));

        let hold = || {
            let (release, gate) = futures::channel::oneshot::channel::<()>();
            let held = runtime
                .submit(move |_| async move {
                    let _ = gate.await;
                    Ok(())
                })
                .unwrap();
            move || {
                release.send(()).unwrap();
                futures::executor::block_on(held.receive()).unwrap();
            }
        };
        let deferred = |cx: &mut gpui::VisualTestContext| {
            settle(cx, |cx| {
                note.read_with(cx, |note, _| note.named_refresh.is_some())
            })
        };

        let (id, named) = open(cx, Some("Hiring plan"));
        let release_reload = hold();
        complete(cx, &id, named.title);
        let release_rename = hold();
        note.update(cx, |note, cx| note.rename(cx));
        release_reload();
        deferred(cx);
        release_rename();
        settle(cx, |_| stored(&id) == json!("Hiring plan"));
        note.read_with(cx, |note, _| assert!(!note.rename_state.is_failed()));

        let (id, named) = open(cx, Some("Launch retro"));
        execute(
            &runtime,
            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
             VALUES ('generated-title', 'sessions', ?, 'title', '\"Remote title\"')",
            vec![json!(id.0.as_ref())],
        );
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.version_conflicts_len() == 1)
        });
        let release_reload = hold();
        complete(cx, &id, named.title);
        let release_version = hold();
        note.update(cx, |note, cx| note.keep_this_version(cx));
        release_reload();
        deferred(cx);
        release_version();
        settle(cx, |cx| {
            note.read_with(cx, |note, _| {
                !note.is_versions_busy()
                    && note.current.as_ref().is_some_and(|current| {
                        current.summary.title.as_ref() == "Pricing page launch"
                    })
            })
        });
        note.read_with(cx, |note, cx| {
            assert_eq!(note.title.read(cx).buffer.text, "Launch retro")
        });
        save_draft(cx);
        note.read_with(cx, |note, _| assert!(!note.rename_state.is_failed()));
        assert_eq!(stored(&id), json!("Launch retro"));

        let (id, named) = open(cx, Some("Local draft"));
        let named_title = named.title.clone();
        rename(named, "Other window");
        complete(cx, &id, named_title);
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.newer_session.is_some())
        });
        save_draft(cx);
        note.read_with(cx, |note, _| assert!(note.rename_state.is_failed()));
        assert_eq!(stored(&id), json!("Other window"));

        drop(note);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn title_saves_after_the_note_is_filed_or_its_recording_notes_the_meeting_app(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let session = futures::executor::block_on(
            runtime
                .create_note("Untitled note".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let id = session.summary.id.clone();
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        note.update(cx, |note, cx| note.show(session, cx));
        let file = |folder: &str| {
            std::thread::sleep(Duration::from_millis(2));
            futures::executor::block_on(super::super::folder_picker::move_notes(
                &runtime,
                vec![id.clone()].into(),
                folder.into(),
                true,
            ))
            .unwrap();
        };
        let save = |cx: &mut gpui::VisualTestContext, title: &str| {
            note.update(cx, |note, cx| {
                note.edit_title_draft(title.into(), cx);
                note.rename(cx);
            });
            settle(cx, |cx| note.read_with(cx, |note, _| !note.is_renaming()));
            note.read_with(cx, |note, _| {
                assert!(!note.rename_state.is_failed(), "{}", note.message)
            });
        };
        let stored = || {
            let row = &execute(
                &runtime,
                "SELECT title, folder_path FROM sessions WHERE id = ?",
                vec![json!(id.0.as_ref())],
            )[0];
            (row["title"].clone(), row["folder_path"].clone())
        };

        file("Clients");
        save(cx, "Acme kickoff");
        assert_eq!(stored(), (json!("Acme kickoff"), json!("Clients")));

        file("Clients/Acme");
        assert_eq!(stored(), (json!("Acme kickoff"), json!("Clients/Acme")));
        save(cx, "Acme kickoff review");
        assert_eq!(
            stored(),
            (json!("Acme kickoff review"), json!("Clients/Acme"))
        );

        std::thread::sleep(Duration::from_millis(2));
        futures::executor::block_on(
            crate::meeting::automation::apps::record_source_apps(
                &runtime,
                id.clone(),
                vec![crate::meeting::automation::apps::MicApp::new(
                    "us.zoom.xos",
                    "zoom.us",
                )],
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        save(cx, "Acme kickoff call");
        assert_eq!(
            stored(),
            (json!("Acme kickoff call"), json!("Clients/Acme"))
        );

        drop(note);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn upload_actions_are_not_offered_while_a_batch_job_runs(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();
        let window = cx.add_window(|window, cx| NoteView::new(runtime.clone(), window, cx));
        window
            .update(cx, |note, _, cx| {
                let uploads = |note: &NoteView| {
                    note.menu_items(cx)
                        .into_iter()
                        .filter(|item| {
                            matches!(
                                item.action,
                                MenuAction::UploadAudio | MenuAction::UploadTranscript
                            )
                        })
                        .count()
                };
                assert_eq!(uploads(note), 2);
                note.batch = Some(Job::Running {
                    phase: crate::meeting::upload::Phase::Importing,
                    percentage: 0.5,
                });
                assert_eq!(uploads(note), 0);
            })
            .unwrap();
    }
}
