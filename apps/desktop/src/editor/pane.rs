mod conflict;
mod toolbar;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    ops::Range,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use desktop_runtime::{
    AttachmentId, CancellationToken, DocumentId, DocumentSnapshot, DocumentWatchEvent, HumanId,
    ServiceError, SessionId,
};
use futures::{StreamExt, channel::oneshot};
use gpui::{
    App, ClipboardItem, Context, DispatchPhase, ElementInputHandler, Entity, EventEmitter,
    FocusHandle, Focusable, ListAlignment, ListOffset, ListState, MouseButton, Pixels, Point,
    SharedString, Subscription, Window, accesskit, canvas, div, list, prelude::*, px,
};

use super::{
    clipboard,
    comment_anchors::{
        CommentAnchor, CommentAnchorHistory, EditorCommentEvent, EditorExternalEvent,
        ResolvedCommentAnchor, capture_comment_anchor, remap_anchors_through_change,
        remap_anchors_through_mapping, remap_anchors_through_replacements,
    },
    document::{
        Document, EditResult, MAX_IMAGE_WIDTH, MIN_IMAGE_WIDTH, image_accessible_label,
        parse_image_metadata,
    },
    drop::BlockDrag,
    find::FindOptions,
    holds::{EditorRevisions, NoteHolds},
    menu::{
        BlockCommand, EditorRequest, MentionCandidate, MentionMenu, MentionResults, MentionTarget,
        SlashMenu,
    },
    model::{EditorModel, Mapping, Selection},
    persistence::{ApplyMergeOutcome, Flush, JournalStatus, RebaseOutcome, SaveEvent, SaveJournal},
    sequence::Measured,
    surface::{self, BlockStyle, ProjectedBlock, RowPlace, VisibleLayout},
};
use crate::{
    contracts::{EditorEvent, EditorInit, LaneContext},
    platform::{context_menu::NativeMenu, spellcheck::SpellChecker},
    product::trial::{KEY_REPEAT_DELAY, KEY_REPEAT_GAP},
    ui::{
        a11y::Accessible,
        caret::Caret,
        input::{InputEvent, TextInput, TitleDate, TitleToEditorAction},
        theme::theme,
    },
    workspace::resource_list::{MenuItem, drawn_menu, native_context_menu},
};

const TOO_LARGE_TITLE: &str = "This text is too large to open.";
const TOO_LARGE_DETAIL: &str = "It's still saved, but it can't be shown or edited here. If you imported it from a file, keep that file.";
const NOT_LOADED_TITLE: &str = "This text couldn't be opened.";
const NOT_LOADED_DETAIL: &str = "Opening it didn't change what's saved, but it can't be shown or edited here. If you imported it from a file, keep that file.";
const REMOTELY_DELETED_MESSAGE: &str =
    "This document was removed remotely; local content retained.";
const EXTERNAL_AVAILABLE_MESSAGE: &str = "A remote revision is available. Your draft and composition are retained; resolve before saving.";
const WATCH_STOPPED_PREFIX: &str = "Document watch stopped:";
const WATCH_STOPPED_MESSAGE: &str =
    "This note stopped updating. Copy all its text to another app before you leave.";
pub(crate) const FLUSH_NOT_READY: &str =
    "Finish composition and loading before flushing the editor";
static SAVE_CONFLICTS: AtomicU64 = AtomicU64::new(1);
const SYNC_PROJECTION_MAX_UNITS: usize = 4_096;
const ACTIVE_SYNC_PROJECTION_MAX_UNITS: usize = 32_768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorBackend {
    LocalJournal,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum EditorReadOnlyReason {
    WritersPaused = 1 << 0,
    WindowClosing = 1 << 1,
    SummaryGenerating = 1 << 2,
    BriefGenerating = 1 << 3,
    SharedReadOnly = 1 << 4,
    RemotelyDeleted = 1 << 5,
}

impl EditorReadOnlyReason {
    pub const ALL: [Self; 6] = [
        Self::WritersPaused,
        Self::WindowClosing,
        Self::SummaryGenerating,
        Self::BriefGenerating,
        Self::SharedReadOnly,
        Self::RemotelyDeleted,
    ];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EditorReadOnlyLocks(u8);

impl EditorReadOnlyLocks {
    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, reason: EditorReadOnlyReason) -> bool {
        (self.0 & (reason as u8)) != 0
    }

    pub fn insert(&mut self, reason: EditorReadOnlyReason) -> bool {
        let bit = reason as u8;
        let changed = (self.0 & bit) == 0;
        self.0 |= bit;
        changed
    }

    pub fn remove(&mut self, reason: EditorReadOnlyReason) -> bool {
        let bit = reason as u8;
        let changed = (self.0 & bit) != 0;
        self.0 &= !bit;
        changed
    }

    pub fn set(&mut self, reason: EditorReadOnlyReason, locked: bool) -> bool {
        if locked {
            self.insert(reason)
        } else {
            self.remove(reason)
        }
    }

    pub const fn has_any_except(self, reason: EditorReadOnlyReason) -> bool {
        (self.0 & !(reason as u8)) != 0
    }

    pub fn reasons(self) -> impl Iterator<Item = EditorReadOnlyReason> {
        EditorReadOnlyReason::ALL
            .into_iter()
            .filter(move |&reason| self.contains(reason))
    }
}

#[derive(Clone, Debug)]
pub(super) enum PendingWatchUpdate {
    Revision(DocumentSnapshot),
    Deleted { observed_seq: Option<u64> },
}

#[derive(Clone, Debug)]
pub(super) struct ExternalRevision {
    pub(super) generation: u64,
    pub(super) snapshot: DocumentSnapshot,
}

#[derive(Clone, Debug)]
pub(super) enum ConflictRemote {
    Loading,
    LoadFailed,
    Ready(ExternalRevision),
}

#[derive(Clone, Debug)]
pub(super) enum SyncState {
    Clean,
    ExternalUpdateDeferred(ExternalRevision),
    Dirty {
        external: Option<ExternalRevision>,
    },
    SaveError {
        external: Option<ExternalRevision>,
    },
    SaveConflict {
        generation: u64,
        remote: ConflictRemote,
    },
    RemotelyDeleted {
        dirty: bool,
        observed_seq: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstStore {
    Missing,
    Seen,
    Settled,
}

#[derive(Clone, Debug)]
pub(super) enum DocumentLifecycle {
    Loading {
        pending_watch: Option<PendingWatchUpdate>,
        watch_error: Option<String>,
    },
    LoadFailed {
        too_large: bool,
    },
    Loaded(SyncState),
}

impl DocumentLifecycle {
    fn advance(&mut self, next: DocumentLifecycle) -> DocumentLifecycle {
        use {DocumentLifecycle::*, SyncState::*};
        let allowed = match (&*self, &next) {
            (Loading { .. }, LoadFailed { .. } | Loaded(Clean | RemotelyDeleted { .. })) => true,
            (Loaded(from), Loaded(ExternalUpdateDeferred(_))) => {
                !matches!(from, RemotelyDeleted { .. })
            }
            (Loaded(from), Loaded(SaveConflict { remote, .. })) => {
                matches!(remote, ConflictRemote::Loading)
                    || matches!(from, SaveConflict { .. } | RemotelyDeleted { .. })
            }
            (Loaded(_), Loaded(_)) => true,
            _ => false,
        };
        debug_assert!(allowed);
        std::mem::replace(self, next)
    }
}

#[derive(Default)]
struct AttachmentImportState {
    importing_epoch: Option<u64>,
    pending_insert: Option<(u64, Vec<super::AttachmentPreview>)>,
}

impl AttachmentImportState {
    fn clear(&mut self) {
        self.importing_epoch = None;
        self.pending_insert = None;
    }
}

struct DropImportContext {
    epoch: u64,
    document_id: DocumentId,
    revision: u64,
    source: Arc<str>,
    target: Option<DropTarget>,
}

type FirstBlock = Rc<dyn Fn(gpui::AnyElement, &mut Window, &mut App) -> gpui::AnyElement>;

#[derive(Clone)]
struct SaveWarning {
    shown: String,
    spoken: SharedString,
    locale: &'static str,
    announce: bool,
}

pub struct EditorPane {
    pub context: LaneContext,
    pub init: EditorInit,
    backend: EditorBackend,
    pub(super) tracks_share_revisions: bool,
    external_emitted_revision: u64,
    pub(super) pending_composition_publish: bool,
    pub(super) model: Option<EditorModel>,
    pub(super) brief_preview_base_model: Option<EditorModel>,
    pub(super) focus: FocusHandle,
    pub(super) caret: Entity<Caret>,
    pub(super) journal: Option<SaveJournal>,
    pub(super) lifecycle: DocumentLifecycle,
    first_store: FirstStore,
    pub(super) message: String,
    save_warning: Option<SaveWarning>,
    unsaved_warning: Option<SaveWarning>,
    save_warnings: u64,
    announce_retry: bool,
    pub(crate) newest_conflict: u64,
    pub(super) list: ListState,
    list_count: usize,
    edited_root: Option<super::document::NodeRef>,
    pub(super) projection: HashMap<u64, Arc<ProjectedBlock>>,
    pub(super) projecting: HashSet<u64>,
    pub(super) layouts: HashMap<u64, VisibleLayout>,
    pub(super) slash: Option<SlashMenu>,
    pub(super) slash_dismissed: Option<usize>,
    placeholder: Option<SharedString>,
    label: Option<SharedString>,
    pub(super) title: Option<SharedString>,
    title_date: Option<TitleDate>,
    pub(super) mention: Option<MentionMenu>,
    mention_results: MentionResults,
    mention_enabled: bool,
    external_mention_provider: bool,
    mention_cancel: Option<CancellationToken>,
    focused: bool,
    takes_remote_when_blank: bool,
    pub(super) read_only: bool,
    read_only_locks: EditorReadOnlyLocks,
    dragging: bool,
    drag_mode: EditorDragMode,
    drag_position: Option<Point<Pixels>>,
    pub(super) drag_scroll: Option<gpui::Task<()>>,
    bottom_inset: Pixels,
    full_width: bool,
    pub(super) compose_key: bool,
    pub(super) wrap_end: bool,
    pub(super) preferred_x: Option<Pixels>,
    ime_caret: Option<(gpui::Bounds<Pixels>, f32)>,
    pub(super) viewport: Option<gpui::Bounds<Pixels>>,
    title_below_first_line: bool,
    pending_reveal: Option<usize>,
    rows_changed: bool,
    clipboard_generation: u64,
    clipboard_edits: Rc<()>,
    pub(super) external_generation: u64,
    in_flight_external_reload: Option<ExternalRevision>,
    pub(super) watch_cancel: CancellationToken,
    watch_resume: Arc<tokio::sync::Notify>,
    watch_stopped: bool,
    pub(super) link_input: Option<LinkEditor>,
    link_entered: Option<(std::time::Instant, std::time::Duration)>,
    toolbar: toolbar::FormatToolbar,
    attachment_service: Option<super::AttachmentService>,
    pub(super) attachment_epoch: u64,
    attachment_cancel: CancellationToken,
    first_block: Option<FirstBlock>,
    footer: Option<gpui::AnyView>,
    attachment_previews: HashMap<String, CachedAttachmentPreview>,
    attachment_loading: HashSet<String>,
    attachment_backup_pending: HashSet<String>,
    attachment_backup_focuses: HashMap<u64, FocusHandle>,
    rendered_attachment_backup_controls: Rc<RefCell<HashSet<u64>>>,
    pending_attachment_backup_focus: Option<PendingAttachmentBackupFocus>,
    device_cloud_sync_enabled: Option<bool>,
    attachment_import: AttachmentImportState,
    #[cfg(test)]
    attachment_tasks_pending: usize,
    pub(super) find: Option<Found>,
    pub(super) changes: Option<ChangeMarks>,
    find_center: Option<usize>,
    pub(super) drop_cursor: Option<DropTarget>,
    drop_block_mode: bool,
    drop_declined: bool,
    pub(super) block_drag: Option<(BlockDrag, Point<Pixels>)>,
    first_block_top: Option<Pixels>,
    hovered_image: Option<u64>,
    pub(super) selected_image: Option<(usize, u64)>,
    pub(super) image_widths: HashMap<u64, Pixels>,
    pub(super) image_container_widths: HashMap<u64, Pixels>,
    pub(super) image_bounds: HashMap<u64, (usize, gpui::Bounds<Pixels>)>,
    pub(super) resize: Option<ImageResize>,
    spell_checker: Arc<dyn SpellChecker>,
    spell_cache: HashMap<u64, (SpellRowKey, Vec<Range<usize>>)>,
    pub(super) spell_pending: HashMap<u64, SpellRowKey>,
    pub(super) spell_generation: u64,
    pub(super) spell_menu: Option<SpellMenu>,
    pub(super) text_menu: Option<TextMenu>,
    a11y_layouts: Rc<RefCell<HashMap<u64, VisibleLayout>>>,
    a11y_scale: Rc<Cell<f32>>,
    pub(super) a11y_map: Rc<RefCell<super::accessibility::A11yEditorMap>>,
    pub(super) comment_anchors: Vec<ResolvedCommentAnchor>,
    comment_root: Option<super::document::NodeRef>,
    comment_history: CommentAnchorHistory,
    pub(super) active_comment_id: Option<Arc<str>>,
    can_comment: bool,
}

#[derive(Clone)]
struct CachedAttachmentPreview {
    generation: u64,
    result: Result<super::AttachmentPreview, super::AttachmentPreviewError>,
}

impl CachedAttachmentPreview {
    #[cfg(test)]
    fn backup(&self) -> Option<&super::AttachmentCloudBackup> {
        match &self.result {
            Ok(preview) => preview.backup.as_ref(),
            Err(error) => error.backup.as_ref(),
        }
    }
}

#[derive(Clone, Debug)]
struct AttachmentBackupTarget {
    row_index: usize,
    node_id: u64,
    doc_id: String,
}

#[derive(Clone, Debug)]
struct PendingAttachmentBackupFocus {
    node_id: u64,
    forward: bool,
    remaining_frames: u8,
}

struct AttachmentTooltip {
    label: SharedString,
    colors: crate::ui::theme::Theme,
}

impl Render for AttachmentTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(crate::ui::theme::radius::MD)
            .border_1()
            .border_color(self.colors.border)
            .bg(self.colors.popover)
            .text_xs()
            .text_color(self.colors.popover_foreground)
            .shadow_md()
            .child(self.label.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum EditorDragMode {
    #[default]
    Character,
    Word(Range<usize>),
    Block(Range<usize>),
}

pub(super) struct LinkEditor {
    pub(super) input: Entity<TextInput>,
    target: Option<(super::document::NodeRef, u64, super::model::Selection)>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DropTarget {
    Caret(usize),
    BlockBoundary(usize),
}

impl DropTarget {
    fn position(self) -> usize {
        match self {
            Self::Caret(position) | Self::BlockBoundary(position) => position,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SpellRowKey {
    kind: String,
    text: SharedString,
    excluded: Vec<Range<usize>>,
}

fn spell_row_key(row: &surface::Row) -> Option<SpellRowKey> {
    if row.kind == "codeBlock" || row.kind == "horizontalRule" || row.text.trim().is_empty() {
        return None;
    }
    let excluded = row
        .spans
        .iter()
        .filter(|span| {
            span.atom
                || span
                    .marks
                    .iter()
                    .any(|mark| matches!(mark["type"].as_str(), Some("code" | "link")))
        })
        .map(|span| span.bytes.clone())
        .collect();
    Some(SpellRowKey {
        kind: row.kind.clone(),
        text: row.text.clone(),
        excluded,
    })
}

#[derive(Clone)]
pub(super) struct SpellMenu {
    pub(super) doc_range: Range<usize>,
    pub(super) revision: u64,
    pub(super) word: String,
    pub(super) suggestions: Vec<String>,
    pub(super) selected: usize,
}

impl SpellMenu {
    fn row_count(&self) -> usize {
        self.suggestions.len().max(1) + 2
    }
}

#[derive(Clone)]
pub(super) struct MenuTarget {
    root: super::document::NodeRef,
    revision: u64,
    selection: Selection,
}

pub(super) struct TextMenu {
    pub(super) target: MenuTarget,
    pub(super) selected: Option<usize>,
    pub(super) scroll: gpui::ScrollHandle,
    position: Point<Pixels>,
}

const TEXT_ACTIONS: [(&str, &str); 4] = [
    ("Cut", "x"),
    ("Copy", "c"),
    ("Paste", "v"),
    ("Select All", "a"),
];

pub(super) struct ImageResize {
    pub(super) id: u64,
    pub(super) start: usize,
    pub(super) left: bool,
    pub(super) origin: Pixels,
    pub(super) initial: Pixels,
    pub(super) max: Pixels,
    pub(super) width: Pixels,
}

pub(super) struct ChangeMarks {
    id: Arc<str>,
    root: super::document::NodeRef,
    revision: u64,
    pub(super) ranges: Vec<std::ops::Range<usize>>,
    pub(super) removed: Vec<(usize, bool)>,
}

impl ChangeMarks {
    pub(super) fn current(&self, model: &EditorModel) -> bool {
        model.revision == self.revision && Arc::ptr_eq(&model.document.root, &self.root)
    }
}

pub(super) struct Found {
    query: String,
    options: FindOptions,
    active: usize,
    pub(super) matches: Vec<std::ops::Range<usize>>,
    root: usize,
}

impl EditorPane {
    pub fn new(
        context: LaneContext,
        init: EditorInit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::create(context, init, None, false, window, cx)
    }

    pub fn titled(
        context: LaneContext,
        init: EditorInit,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::create(context, init, Some(title), false, window, cx)
    }

    pub fn titled_below_first_line(
        context: LaneContext,
        init: EditorInit,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::create(context, init, Some(title), true, window, cx)
    }

    pub fn external(
        context: LaneContext,
        mut document: Document,
        read_only: bool,
        return_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        document.ensure_image_trailing_paragraphs();
        let focus = cx.focus_handle();
        cx.on_focus(&focus, window, |this, _, _| this.focused = true)
            .detach();
        cx.on_blur(&focus, window, |this, _, cx| {
            this.focused = false;
            this.compose_key = false;
            this.ime_caret = None;
            this.resize = None;
            this.dragging = false;
            this.drag_scroll = None;
            this.close_text_menu();
            this.slash = None;
            this.dismiss_mention();
            cx.notify();
        })
        .detach();
        let caret = Caret::new(&focus, window, cx);
        let list_count = document.root.children.render_blocks();
        let list = ListState::new(list_count, ListAlignment::Top, px(400.));
        let mut model = EditorModel::new(document);
        model.read_only = read_only;
        model.allow_underline = false;
        let init = EditorInit {
            session_id: SessionId("external-shared-note".into()),
            document: DocumentSnapshot {
                id: DocumentId("external-shared-note".into()),
                session_id: SessionId("external-shared-note".into()),
                body: EMPTY_PROSEMIRROR_DOC.into(),
                body_format: "prosemirror_json".into(),
                updated_at: "".into(),
                observed_seq: None,
            },
            return_focus,
        };
        Self {
            context,
            init,
            backend: EditorBackend::External,
            tracks_share_revisions: false,
            external_emitted_revision: 0,
            pending_composition_publish: false,
            focus,
            model: Some(model),
            brief_preview_base_model: None,
            journal: None,
            lifecycle: DocumentLifecycle::Loaded(SyncState::Clean),
            first_store: FirstStore::Settled,
            message: String::new(),
            save_warning: None,
            unsaved_warning: None,
            save_warnings: 0,
            announce_retry: false,
            newest_conflict: 0,
            list,
            list_count,
            edited_root: None,
            projection: HashMap::new(),
            projecting: HashSet::new(),
            layouts: HashMap::new(),
            slash: None,
            slash_dismissed: None,
            placeholder: (!read_only).then(|| "Start writing...".into()),
            label: None,
            title: None,
            title_date: None,
            mention: None,
            mention_results: MentionResults::default(),
            mention_enabled: false,
            external_mention_provider: false,
            mention_cancel: None,
            focused: false,
            takes_remote_when_blank: false,
            caret,
            read_only,
            read_only_locks: {
                let mut locks = EditorReadOnlyLocks::empty();
                locks.set(EditorReadOnlyReason::SharedReadOnly, read_only);
                locks
            },
            dragging: false,
            drag_mode: EditorDragMode::Character,
            drag_position: None,
            drag_scroll: None,
            bottom_inset: px(0.),
            full_width: true,
            compose_key: false,
            wrap_end: false,
            preferred_x: None,
            ime_caret: None,
            viewport: None,
            title_below_first_line: false,
            pending_reveal: None,
            rows_changed: false,
            clipboard_generation: 0,
            clipboard_edits: Rc::default(),
            external_generation: 0,
            in_flight_external_reload: None,
            watch_cancel: CancellationToken::new(),
            watch_resume: Arc::default(),
            watch_stopped: false,
            link_input: None,
            link_entered: None,
            toolbar: Default::default(),
            attachment_service: None,
            attachment_epoch: 0,
            attachment_cancel: CancellationToken::new(),
            first_block: None,
            footer: None,
            attachment_previews: HashMap::new(),
            attachment_loading: HashSet::new(),
            attachment_backup_pending: HashSet::new(),
            attachment_backup_focuses: HashMap::new(),
            rendered_attachment_backup_controls: Rc::new(RefCell::new(HashSet::new())),
            pending_attachment_backup_focus: None,
            device_cloud_sync_enabled: Some(false),
            attachment_import: AttachmentImportState::default(),
            #[cfg(test)]
            attachment_tasks_pending: 0,
            find: None,
            changes: None,
            find_center: None,
            drop_cursor: None,
            drop_block_mode: false,
            drop_declined: false,
            block_drag: None,
            first_block_top: None,
            hovered_image: None,
            selected_image: None,
            image_widths: HashMap::new(),
            image_container_widths: HashMap::new(),
            image_bounds: HashMap::new(),
            resize: None,
            spell_checker: crate::platform::spellcheck::shared(),
            spell_cache: HashMap::new(),
            spell_pending: HashMap::new(),
            spell_generation: 0,
            spell_menu: None,
            text_menu: None,
            a11y_layouts: Rc::new(RefCell::new(HashMap::new())),
            a11y_scale: Rc::new(Cell::new(1.0)),
            a11y_map: Rc::new(RefCell::new(super::accessibility::A11yEditorMap::default())),
            comment_anchors: Vec::new(),
            comment_root: None,
            comment_history: CommentAnchorHistory::default(),
            active_comment_id: None,
            can_comment: false,
        }
    }

    fn create(
        context: LaneContext,
        init: EditorInit,
        title: Option<SharedString>,
        title_below_first_line: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let read_only = NoteHolds::held(cx, &init.session_id);
        cx.observe_global::<NoteHolds>(|this, cx| this.apply_read_only(cx))
            .detach();
        cx.observe_global::<crate::product::account::Account>(|_, cx| cx.notify())
            .detach();
        cx.observe_global::<crate::product::cloud::attachments::CloudSyncPreference>(|this, cx| {
            this.device_cloud_sync_enabled =
                Some(crate::product::cloud::attachments::cloud_sync_enabled(cx));
            cx.notify();
        })
        .detach();
        cx.observe_global::<crate::product::cloud::attachments::AttachmentsSynced>(|this, cx| {
            let generation = cx
                .try_global::<crate::product::cloud::attachments::AttachmentsSynced>()
                .map_or(0, |synced| synced.0);
            super::AttachmentService::notify_synced(generation);
            if let Some(service) = this.attachment_service.take() {
                this.attachment_service = Some(service.with_generation(generation));
            }
            cx.notify();
        })
        .detach();
        let device_cloud_sync_enabled = cx
            .try_global::<crate::product::cloud::attachments::CloudSyncPreference>()
            .map(|pref| pref.0);
        if device_cloud_sync_enabled.is_none() {
            let runtime = context.runtime.clone();
            let check = cx
                .background_executor()
                .spawn(async move { read_cloud_sync_enabled(&runtime).await });
            cx.spawn(async move |entity, cx| {
                if let Ok(enabled) = check.await {
                    let _ = entity.update(cx, |this, cx| {
                        if this.device_cloud_sync_enabled.is_none() {
                            this.device_cloud_sync_enabled = Some(enabled);
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        let focus = cx.focus_handle().tab_stop(true);
        cx.on_focus(&focus, window, |this, _, _| this.focused = true)
            .detach();
        cx.on_blur(&focus, window, |this, _, cx| {
            this.focused = false;
            this.compose_key = false;
            this.ime_caret = None;
            this.resize = None;
            this.dragging = false;
            this.drag_scroll = None;
            this.close_text_menu();
            this.slash = None;
            this.dismiss_mention();
            this.maybe_load_deferred_external(cx);
            cx.notify();
        })
        .detach();
        focus.focus(window, cx);
        let caret = Caret::new(&focus, window, cx);
        let watch_cancel = CancellationToken::new();
        let watch_resume = Arc::<tokio::sync::Notify>::default();
        let (sender, mut receiver) = futures::channel::mpsc::channel(1);
        cx.background_executor()
            .spawn(super::services::watch(
                context.runtime.clone(),
                init.document.id.clone(),
                watch_cancel.clone(),
                watch_resume.clone(),
                cx.background_executor().clone(),
                sender,
            ))
            .detach();
        cx.spawn_in(window, async move |entity, cx| {
            let mut stopped = false;
            while let Some(result) = receiver.next().await {
                let resumed = stopped && result.is_ok();
                stopped = result.is_err();
                if entity
                    .update_in(cx, |this, window, cx| {
                        if resumed {
                            this.clear_watch_stopped();
                        }
                        this.handle_watch_result(result, window, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let runtime = context.runtime.clone();
        let snapshot = init.document.clone();
        let display_title = title.clone();
        let load = cx.background_executor().spawn(async move {
            let (snapshot, latest_on_load) =
                if snapshot.observed_seq.is_none() && !snapshot.is_unsaved() {
                    match runtime
                        .load_document(
                            snapshot.id.clone(),
                            Some(snapshot.session_id.clone()),
                            CancellationToken::new(),
                        )
                        .ok()
                    {
                        Some(reply) => match reply.receive().await {
                            Ok(Some(live)) if live.same_revision_content(&snapshot) => (live, None),
                            Ok(Some(live)) => {
                                let mut base = snapshot;
                                base.observed_seq = Some(0);
                                (base, Some(live))
                            }
                            _ => (snapshot, None),
                        },
                        None => (snapshot, None),
                    }
                } else {
                    (snapshot, None)
                };
            let body: Arc<str> = match snapshot.body_format.as_ref() {
                "prosemirror_json" => normalize_stored_prosemirror(snapshot.body.clone()),
                "markdown" => anlg_tiptap::md_to_tiptap_json(&snapshot.body)?
                    .to_string()
                    .into(),
                format => {
                    return Err(format!(
                        "Unsupported stored format: {format}. Original bytes retained read-only."
                    ));
                }
            };
            let display_title = Self::title_above(display_title, title_below_first_line, &body);
            let below = title_below_first_line && display_title.is_none();
            let mut document = Document::parse_titled(body, display_title.as_deref())?;
            document.ensure_image_trailing_paragraphs();
            let (journal, events) = SaveJournal::start(runtime, snapshot.clone())
                .await
                .map_err(|error| error.to_string())?;
            Ok((document, below, snapshot, latest_on_load, journal, events))
        });
        cx.spawn_in(window, async move |entity, cx| {
            let loaded = load.await;
            let mut events = None;
            let _ = entity.update_in(cx, |this, window, cx| {
                let (pending_watch, watch_error) = match &mut this.lifecycle {
                    DocumentLifecycle::Loading {
                        pending_watch,
                        watch_error,
                    } => (pending_watch.take(), watch_error.take()),
                    _ => (None, None),
                };
                match loaded {
                    Ok((document, below, loaded_snapshot, latest_on_load, journal, receiver)) => {
                        this.title_below_first_line = below;
                        if this.init.document.same_revision_content(&loaded_snapshot)
                            && this.init.document.observed_seq.is_none()
                        {
                            this.init.document.observed_seq = loaded_snapshot.observed_seq;
                        }
                        let pending_watch = match (pending_watch, latest_on_load) {
                            (
                                Some(PendingWatchUpdate::Deleted {
                                    observed_seq: del_seq,
                                }),
                                Some(live),
                            ) => {
                                if is_snapshot_newer_than_deletion(
                                    &live,
                                    del_seq,
                                    &this.init.document,
                                ) {
                                    Some(PendingWatchUpdate::Revision(live))
                                } else {
                                    Some(PendingWatchUpdate::Deleted {
                                        observed_seq: del_seq,
                                    })
                                }
                            }
                            (
                                Some(PendingWatchUpdate::Deleted {
                                    observed_seq: del_seq,
                                }),
                                None,
                            ) => {
                                if del_seq.is_some_and(|del| {
                                    this.init
                                        .document
                                        .observed_seq
                                        .is_some_and(|base| del <= base)
                                }) {
                                    None
                                } else {
                                    Some(PendingWatchUpdate::Deleted {
                                        observed_seq: del_seq,
                                    })
                                }
                            }
                            (Some(PendingWatchUpdate::Revision(pending)), Some(live)) => {
                                let chosen = if live.is_newer_than(&pending) {
                                    live
                                } else {
                                    pending
                                };
                                Some(PendingWatchUpdate::Revision(chosen))
                            }
                            (Some(PendingWatchUpdate::Revision(pending)), None) => {
                                Some(PendingWatchUpdate::Revision(pending))
                            }
                            (None, Some(live)) => Some(PendingWatchUpdate::Revision(live)),
                            (None, None) => None,
                        };
                        this.list_count = document.root.children.render_blocks();
                        let mut model = EditorModel::new(document);
                        this.journal = Some(journal);
                        events = Some(receiver);
                        match pending_watch {
                            Some(PendingWatchUpdate::Deleted { observed_seq }) => {
                                this.enter(SyncState::RemotelyDeleted {
                                    dirty: false,
                                    observed_seq,
                                });
                                this.read_only_locks
                                    .insert(EditorReadOnlyReason::RemotelyDeleted);
                                this.read_only = true;
                                model.read_only = true;
                                this.model = Some(model);
                                this.reset_list(cx);
                                this.warn(REMOTELY_DELETED_MESSAGE);
                                this.apply_read_only(cx);
                            }
                            Some(PendingWatchUpdate::Revision(snapshot)) => {
                                this.enter(SyncState::Clean);
                                this.model = Some(model);
                                this.apply_read_only(cx);
                                this.reset_list(cx);
                                if let Some(error) = watch_error {
                                    this.warn_watch_stopped(&error);
                                } else {
                                    this.message.clear();
                                }
                                this.apply_external_revision(snapshot, window, cx);
                            }
                            None => {
                                this.enter(SyncState::Clean);
                                this.model = Some(model);
                                this.apply_read_only(cx);
                                this.reset_list(cx);
                                if let Some(error) = watch_error {
                                    this.warn_watch_stopped(&error);
                                } else {
                                    this.message.clear();
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let too_large = error == super::document::TOO_LARGE;
                        tracing::debug!(too_large, "note text could not be loaded");
                        this.lifecycle
                            .advance(DocumentLifecycle::LoadFailed { too_large });
                        this.list_count = 1;
                        this.reset_list(cx);
                    }
                }
                cx.notify();
            });
            if let Some(mut events) = events {
                while let Some(event) = events.next().await {
                    if entity
                        .update_in(cx, |this, window, cx| {
                            this.focused = this.focus.is_focused(window);
                            this.handle_save_event(event, cx);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
        .detach();
        let tracks_share_revisions = title.is_some();
        let first_store = if init.document.awaits_first_store() {
            FirstStore::Missing
        } else {
            FirstStore::Settled
        };
        Self {
            context,
            init,
            backend: EditorBackend::LocalJournal,
            tracks_share_revisions,
            external_emitted_revision: 0,
            pending_composition_publish: false,
            focus,
            model: None,
            brief_preview_base_model: None,
            journal: None,
            lifecycle: DocumentLifecycle::Loading {
                pending_watch: None,
                watch_error: None,
            },
            first_store,
            message: String::new(),
            save_warning: None,
            unsaved_warning: None,
            save_warnings: 0,
            announce_retry: false,
            newest_conflict: 0,
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            list_count: 0,
            edited_root: None,
            projection: HashMap::new(),
            projecting: HashSet::new(),
            layouts: HashMap::new(),
            slash: None,
            slash_dismissed: None,
            placeholder: Some("Start writing...".into()),
            label: None,
            title,
            title_below_first_line,
            title_date: None,
            mention: None,
            mention_results: MentionResults::default(),
            mention_enabled: true,
            external_mention_provider: false,
            mention_cancel: None,
            focused: true,
            takes_remote_when_blank: false,
            caret,
            read_only,
            read_only_locks: EditorReadOnlyLocks::empty(),
            dragging: false,
            drag_mode: EditorDragMode::Character,
            drag_position: None,
            drag_scroll: None,
            bottom_inset: px(0.),
            full_width: true,
            compose_key: false,
            wrap_end: false,
            preferred_x: None,
            ime_caret: None,
            viewport: None,
            pending_reveal: None,
            rows_changed: false,
            clipboard_generation: 0,
            clipboard_edits: Rc::default(),
            external_generation: 0,
            in_flight_external_reload: None,
            watch_cancel,
            watch_resume,
            watch_stopped: false,
            link_input: None,
            link_entered: None,
            toolbar: Default::default(),
            attachment_service: None,
            attachment_epoch: 0,
            attachment_cancel: CancellationToken::new(),
            first_block: None,
            footer: None,
            attachment_previews: HashMap::new(),
            attachment_loading: HashSet::new(),
            attachment_backup_pending: HashSet::new(),
            attachment_backup_focuses: HashMap::new(),
            rendered_attachment_backup_controls: Rc::new(RefCell::new(HashSet::new())),
            pending_attachment_backup_focus: None,
            device_cloud_sync_enabled,
            attachment_import: AttachmentImportState::default(),
            #[cfg(test)]
            attachment_tasks_pending: 0,
            find: None,
            changes: None,
            find_center: None,
            drop_cursor: None,
            drop_block_mode: false,
            drop_declined: false,
            block_drag: None,
            first_block_top: None,
            hovered_image: None,
            selected_image: None,
            image_widths: HashMap::new(),
            image_container_widths: HashMap::new(),
            image_bounds: HashMap::new(),
            resize: None,
            spell_checker: crate::platform::spellcheck::shared(),
            spell_cache: HashMap::new(),
            spell_pending: HashMap::new(),
            spell_generation: 0,
            spell_menu: None,
            text_menu: None,
            a11y_layouts: Rc::new(RefCell::new(HashMap::new())),
            a11y_scale: Rc::new(Cell::new(1.0)),
            a11y_map: Rc::new(RefCell::new(super::accessibility::A11yEditorMap::default())),
            comment_anchors: Vec::new(),
            comment_root: None,
            comment_history: CommentAnchorHistory::default(),
            active_comment_id: None,
            can_comment: false,
        }
    }

    #[cfg(test)]
    pub fn set_spell_checker(&mut self, checker: Arc<dyn SpellChecker>, cx: &mut Context<Self>) {
        self.spell_checker = checker;
        self.invalidate_spellcheck();
        cx.notify();
    }

    pub(super) fn record_row_layout(&mut self, layout: VisibleLayout, scale: f32) {
        let id = layout.row.id;
        self.a11y_scale.set(scale);
        self.a11y_layouts.borrow_mut().insert(id, layout.clone());
        self.layouts.insert(id, layout);
    }

    pub(super) fn layout_for(&self, position: usize) -> Option<&VisibleLayout> {
        self.layouts.values().find(|layout| {
            let row_start = layout.block_start + layout.row.start;
            let row_end = layout.block_start + layout.row.position(layout.row.text.len());
            (row_start..=row_end).contains(&position)
        })
    }

    pub fn focus_at_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(model) = &mut self.model {
            let start = model.document.first_caret();
            model.select(Selection::caret(start));
            self.wrap_end = false;
            self.preferred_x = None;
        }
        self.selected_image = None;
        self.focus.focus(window, cx);
        Caret::reset_entity(&self.caret, cx);
        self.reveal_caret();
        cx.notify();
    }

    pub fn focus_at_pixel_width(
        &mut self,
        pixel_width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(first) = self
            .model
            .as_ref()
            .map(|model| model.document.first_caret())
        {
            let (target, wrap_end) = self
                .layout_for(first)
                .map(|layout| {
                    let b = layout.layout.bounds();
                    let lh = layout.layout.line_height();
                    layout.position_with_affinity(gpui::point(
                        b.left() + pixel_width.max(px(0.)),
                        b.top() + lh / 2.,
                    ))
                })
                .unwrap_or((first, false));
            if let Some(model) = &mut self.model {
                model.select(Selection::caret(target));
            }
            self.wrap_end = wrap_end;
            self.preferred_x = None;
        }
        self.selected_image = None;
        self.focus.focus(window, cx);
        Caret::reset_entity(&self.caret, cx);
        self.reveal_caret();
        cx.notify();
    }

    pub fn transfer_from_title(
        &mut self,
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.accept_title_transfer(content, cx) {
            return false;
        }
        self.focus_at_start(window, cx);
        true
    }

    fn accept_title_transfer(&mut self, content: &str, cx: &mut Context<Self>) -> bool {
        if self.read_only {
            return false;
        }
        let Some(model) = &mut self.model else {
            return false;
        };
        if content.is_empty() {
            return true;
        }
        let before = model.revision;
        let result = model.insert_text_at_start(content);
        let ok = result.is_ok();
        self.edited(before, result, cx);
        ok
    }

    fn invalidate_spellcheck(&mut self) {
        self.spell_generation = self.spell_generation.wrapping_add(1);
        self.spell_cache.clear();
        self.spell_pending.clear();
    }

    fn schedule_spellcheck(&mut self, row: &Arc<surface::Row>, cx: &mut Context<Self>) {
        if self.read_only || self.spell_checker.is_noop() {
            return;
        }
        let Some(key) = spell_row_key(row) else {
            return;
        };
        if self
            .spell_cache
            .get(&row.id)
            .is_some_and(|(cached, _)| *cached == key)
        {
            return;
        }
        if self
            .spell_pending
            .get(&row.id)
            .is_some_and(|pending| *pending == key)
            || (!self.spell_pending.contains_key(&row.id) && self.spell_pending.len() >= 8)
        {
            return;
        }
        self.spell_pending.insert(row.id, key.clone());
        let id = row.id;
        let text = key.text.clone();
        let excluded = key.excluded.clone();
        let checker = self.spell_checker.clone();
        let generation = self.spell_generation;
        let job = cx.background_executor().spawn(async move {
            checker
                .check(&text)
                .into_iter()
                .map(|m| m.range)
                .filter(|range| {
                    !excluded
                        .iter()
                        .any(|ex| range.start < ex.end && ex.start < range.end)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |entity, cx| {
            let misspellings = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.spell_generation != generation {
                    return;
                }
                if this.spell_pending.get(&id) != Some(&key) {
                    return;
                }
                this.spell_pending.remove(&id);
                if this.spell_cache.len() >= 256 {
                    this.spell_cache.clear();
                }
                this.spell_cache.insert(id, (key, misspellings));
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn row_misspellings(&self, row_id: u64) -> Vec<Range<usize>> {
        if self.read_only {
            return Vec::new();
        }
        let Some((cached_key, ranges)) = self.spell_cache.get(&row_id) else {
            return Vec::new();
        };
        let Some(layout) = self.layouts.get(&row_id) else {
            return Vec::new();
        };
        let Some(current_key) = spell_row_key(&layout.row) else {
            return Vec::new();
        };
        if *cached_key != current_key {
            return Vec::new();
        }
        let marked_bytes = self
            .model
            .as_ref()
            .and_then(EditorModel::marked_range)
            .and_then(|marked| {
                let row_start = layout.block_start + layout.row.start;
                let row_end = layout.block_start + layout.row.position(layout.row.text.len());
                if marked.end <= row_start || marked.start >= row_end {
                    return None;
                }
                let a = layout
                    .row
                    .byte(marked.start.max(row_start) - layout.block_start)?;
                let b = layout
                    .row
                    .byte(marked.end.min(row_end) - layout.block_start)?;
                (a < b).then_some(a..b)
            });
        ranges
            .iter()
            .filter(|r| {
                r.end <= layout.row.text.len()
                    && !marked_bytes
                        .as_ref()
                        .is_some_and(|m| r.start < m.end && m.start < r.end)
            })
            .cloned()
            .collect()
    }

    fn misspelling_at(&self, layout: &VisibleLayout, byte: usize) -> Option<SpellMenu> {
        let word_bytes = self
            .row_misspellings(layout.row.id)
            .into_iter()
            .find(|range| range.start <= byte && byte <= range.end)?;
        let word = layout.row.text.get(word_bytes.clone())?.to_owned();
        let doc_start = layout.block_start + layout.row.position(word_bytes.start);
        let doc_end = layout.block_start + layout.row.position(word_bytes.end);
        Some(SpellMenu {
            doc_range: doc_start..doc_end,
            revision: self.model.as_ref()?.revision,
            suggestions: self.spell_checker.suggestions(&word),
            word,
            selected: 0,
        })
    }

    fn open_text_menu(
        &mut self,
        click: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.model.as_ref().is_none_or(EditorModel::composing) {
            return false;
        }
        self.close_link_editor(window, cx);
        let misspelling = self
            .layouts
            .values()
            .find(|layout| layout.layout.bounds().contains(&click))
            .and_then(|layout| self.misspelling_at(layout, layout.byte_at_point(click)?));
        if let Some((position, wrap_end)) = self.hit_with_affinity(click)
            && let Some(model) = &mut self.model
        {
            let selected = model.selection.range();
            if selected.is_empty() || position < selected.start || position > selected.end {
                model.select(Selection::caret(position));
                self.wrap_end = wrap_end;
                self.preferred_x = None;
            }
        }
        self.selected_image = None;
        self.focus.focus(window, cx);
        Caret::reset_entity(&self.caret, cx);
        let preselect = misspelling.is_some();
        self.show_text_menu(click, misspelling, preselect, window, cx);
        true
    }

    pub(super) fn open_text_menu_at_caret(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(model) = &self.model else {
            return;
        };
        let head = model.normalize_endpoint(model.selection.head, true);
        let layout = self.layout_for(head);
        let misspelling = layout.and_then(|layout| {
            self.misspelling_at(layout, layout.row.byte(head - layout.block_start)?)
        });
        let position = layout
            .and_then(|layout| layout.caret_bounds(head, self.wrap_end))
            .or(self.viewport)
            .map_or_else(Point::default, |bounds| bounds.bottom_left());
        self.show_text_menu(position, misspelling, true, window, cx);
    }

    fn show_text_menu(
        &mut self,
        position: Point<Pixels>,
        misspelling: Option<SpellMenu>,
        preselect: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.model.as_ref().map(|model| MenuTarget {
            root: model.document.root.clone(),
            revision: model.revision,
            selection: model.selection,
        }) else {
            return;
        };
        self.dragging = false;
        self.drag_scroll = None;
        self.slash = None;
        self.dismiss_mention();
        let items = self.text_menu_items(misspelling.as_ref(), cx);
        let native_target = target.clone();
        let native_misspelling = misspelling.clone();
        if native_context_menu(
            position,
            &items,
            window,
            cx,
            move |this, index, window, cx| {
                this.spell_menu = native_misspelling;
                this.choose_from_text_menu(&native_target, index, window, cx)
            },
        ) {
            self.close_text_menu();
        } else {
            self.spell_menu = misspelling;
            self.text_menu = Some(TextMenu {
                target,
                selected: preselect
                    .then(|| items.iter().position(|item| !item.disabled))
                    .flatten(),
                scroll: gpui::ScrollHandle::new(),
                position,
            });
        }
        cx.notify();
    }

    pub(super) fn close_text_menu(&mut self) {
        self.spell_menu = None;
        self.text_menu = None;
    }

    pub(super) fn text_menu_items(
        &self,
        misspelling: Option<&SpellMenu>,
        cx: &App,
    ) -> Vec<MenuItem> {
        let editable = self.can_mutate_document();
        let mut items = Vec::new();
        if let Some(menu) = misspelling {
            items.extend(
                menu.suggestions
                    .iter()
                    .map(|word| MenuItem::new(word.clone()).disabled(!editable)),
            );
            if items.is_empty() {
                items.push(MenuItem::new("No suggestions").disabled(true));
            }
            items.push(
                MenuItem::new("Ignore Spelling")
                    .after_separator()
                    .disabled(!editable),
            );
            items.push(MenuItem::new("Add to Dictionary").disabled(!editable));
        }
        let selected = self
            .model
            .as_ref()
            .is_some_and(|model| !model.selection.is_empty());
        let [cut, copy, paste, select_all] =
            TEXT_ACTIONS.map(|(label, _)| MenuItem::new(crate::i18n::t(label, cx)));
        let cut = cut.disabled(!editable || !selected);
        items.extend([
            if misspelling.is_some() {
                cut.after_separator()
            } else {
                cut
            },
            copy.disabled(!selected),
            paste.disabled(!editable),
            select_all,
        ]);
        items
    }

    pub(super) fn choose_from_text_menu(
        &mut self,
        target: &MenuTarget,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text_menu = None;
        cx.notify();
        let misspelling = self.spell_menu.take();
        let items = self.text_menu_items(misspelling.as_ref(), cx);
        let unchanged = self.focus.is_rendered(window)
            && self.menu_is_current(&target.root, cx)
            && self.model.as_ref().is_some_and(|model| {
                model.revision == target.revision && model.selection == target.selection
            });
        if items.get(index).is_none_or(|item| item.disabled) || !unchanged {
            return;
        }
        let spelling_rows = misspelling.as_ref().map_or(0, SpellMenu::row_count);
        if let Some(menu) = misspelling
            && index < spelling_rows
        {
            self.choose_native_spelling(menu, &target.root, index, window, cx);
            return;
        }
        let (_, key) = TEXT_ACTIONS[index - spelling_rows];
        self.focus.focus(window, cx);
        self.key(
            &gpui::KeyDownEvent {
                keystroke: gpui::Keystroke {
                    modifiers: gpui::Modifiers::secondary_key(cx),
                    key: key.into(),
                    key_char: None,
                },
                is_held: false,
                prefer_character_input: false,
            },
            window,
            cx,
        );
    }

    fn menu_is_current(&self, root: &super::document::NodeRef, cx: &App) -> bool {
        use crate::application::lock;

        lock::note_access(&self.init.session_id, cx) == lock::NoteAccess::Open
            && self
                .model
                .as_ref()
                .is_some_and(|model| Arc::ptr_eq(&model.document.root, root))
    }

    pub(super) fn choose_native_spelling(
        &mut self,
        menu: SpellMenu,
        root: &super::document::NodeRef,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.menu_is_current(root, cx) {
            return;
        }
        let placeholder = usize::from(menu.suggestions.is_empty());
        self.spell_menu = Some(SpellMenu {
            selected: index.saturating_sub(placeholder),
            ..menu
        });
        self.activate_spell_menu_selection(window, cx);
    }

    pub(super) fn activate_spell_menu_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.spell_menu.as_ref() else {
            return;
        };
        let selected = menu.selected;
        let count = menu.suggestions.len();
        if selected < count {
            let replacement = menu.suggestions[selected].clone();
            self.apply_spell_suggestion(&replacement, window, cx);
        } else if selected == count {
            self.ignore_spelling(window, cx);
        } else {
            self.learn_spelling(window, cx);
        }
    }

    pub(super) fn apply_spell_suggestion(
        &mut self,
        replacement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.spell_menu.take() else {
            return;
        };
        if let Some(model) = &mut self.model
            && model.revision == menu.revision
        {
            let before = model.revision;
            let result = model.replace(menu.doc_range, replacement);
            self.edited(before, result, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn ignore_spelling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.spell_menu.take() else {
            return;
        };
        self.spell_checker.ignore(&menu.word);
        self.invalidate_spellcheck();
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn learn_spelling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.spell_menu.take() else {
            return;
        };
        self.spell_checker.learn(&menu.word);
        self.invalidate_spellcheck();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn drag_over(
        &mut self,
        position: Point<Pixels>,
        bounds: gpui::Bounds<Pixels>,
        declined: bool,
        block_mode: bool,
        cx: &mut Context<Self>,
    ) {
        let cursor = (bounds.contains(&position) && !declined && !self.read_only)
            .then(|| self.drop_hit(position, block_mode))
            .flatten();
        if self.drop_cursor != cursor
            || self.drop_declined != declined
            || self.drop_block_mode != block_mode
        {
            self.drop_cursor = cursor;
            self.drop_declined = declined;
            self.drop_block_mode = block_mode;
            cx.notify();
        }
    }

    pub(super) fn first_movable(&self) -> usize {
        usize::from(self.title.is_some())
    }

    fn block_drag(&self, start: usize, id: u64, label: SharedString) -> Option<BlockDrag> {
        let model = self.model.as_ref()?;
        let path = model.atom_path(start, id)?;
        (self.can_mutate_document() && path.len() == 1 && path[0] >= self.first_movable()).then(
            || BlockDrag {
                start,
                id,
                label,
                root: model.document.root.clone(),
            },
        )
    }

    pub(super) fn start_block_drag(
        cx: &Context<Self>,
    ) -> impl Fn(&BlockDrag, Point<Pixels>, &mut Window, &mut App) -> Entity<BlockDrag> + use<>
    {
        let editor = cx.weak_entity();
        move |drag, _, window, cx| {
            let _ = editor.update(cx, |this, cx| {
                this.block_drag = Some((drag.clone(), window.mouse_position()));
                if std::mem::take(&mut this.dragging)
                    && let Some(model) = &mut this.model
                {
                    model.select(Selection::caret(model.selection.anchor));
                }
                this.drag_scroll = None;
                this.focus.focus(window, cx);
                cx.notify();
            });
            cx.new(|_| drag.clone())
        }
    }

    pub(super) fn press_block_grip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_text_menu();
        self.selected_image = None;
        if let Some(model) = &mut self.model
            && !model.composing()
            && let (Ok(anchor), Ok(head)) = (
                model.document.resolve(model.selection.anchor),
                model.document.resolve(model.selection.head),
            )
            && anchor.node.id != head.node.id
        {
            model.select(Selection::caret(model.selection.head));
        }
        self.focus.focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn unobscured(&self) -> Option<gpui::Bounds<Pixels>> {
        let mut viewport = self.viewport?;
        viewport.size.height -= self.bottom_inset;
        Some(viewport)
    }

    pub(super) fn block_drop(&self) -> Option<(usize, Pixels)> {
        let (drag, position) = self.block_drag.as_ref()?;
        let model = self.model.as_ref()?;
        let viewport = self.unobscured()?;
        if !self.can_mutate_document()
            || model.composing()
            || !Arc::ptr_eq(&drag.root, &model.document.root)
            || !viewport.contains(position)
        {
            return None;
        }
        let blocks = &model.document.root.children;
        let from = *model.atom_path(drag.start, drag.id)?.first()?;
        let shift = viewport.top() - self.list.viewport_bounds().top();
        let edge = |index: usize| {
            if index == 0 && self.first_block_top.is_some() {
                return self.first_block_top;
            }
            let item = blocks.render_prefix(index);
            let edge = if index < blocks.len() {
                self.list.bounds_for_item(item)?.top()
            } else {
                self.list.bounds_for_item(item.checked_sub(1)?)?.bottom()
            };
            Some(edge + shift)
        };
        let (top, _, _) = blocks.locate_render(self.list.logical_scroll_top().item_ix)?;
        let (index, y) = (top.max(self.first_movable())..=blocks.len())
            .map(|index| (index, edge(index)))
            .skip_while(|(index, y)| y.map_or(*index == top, |y| y < viewport.top() - px(1.)))
            .map_while(|(index, y)| Some((index, y.filter(|y| *y <= viewport.bottom())?)))
            .min_by(|(_, a), (_, b)| {
                interval_distance(position.y, *a, *a)
                    .total_cmp(&interval_distance(position.y, *b, *b))
            })?;
        (index != from && index != from + 1).then(|| (blocks.prefix(index), y))
    }

    fn drop_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, position)) = &mut self.block_drag {
            *position = window.mouse_position();
        }
        let target = self.block_drop();
        let Some((drag, _)) = self.block_drag.take() else {
            return;
        };
        if let Some((target, _)) = target {
            self.reorder(
                Some(drag.id),
                |model| model.move_block(drag.start, drag.id, target),
                cx,
            );
            self.pending_reveal = None;
        }
        self.drag_scroll = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn reorder(
        &mut self,
        moved: Option<u64>,
        action: impl FnOnce(&mut EditorModel) -> EditResult<()>,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let mut top = self.list.logical_scroll_top();
        let top_block =
            surface::block_layout(&model.document, top.item_ix).map(|(node, _, _)| node.id);
        let result = action(model);
        if model.revision == before {
            self.edited(before, result, cx);
            return;
        }
        let old = top.item_ix;
        if old > 0 {
            let same = (old - 1..old + 3).find(|item| {
                surface::block_layout(&model.document, *item).map(|(node, _, _)| node.id)
                    == top_block
            });
            top = ListOffset {
                item_ix: same.unwrap_or(old),
                offset_in_item: same.map_or(px(0.), |_| top.offset_in_item),
            };
        }
        let shown = moved
            .and_then(|id| model.document.position_at_id(id))
            .map_or(model.selection.head, |start| start + 1);
        if let Some(item) = surface::block_index(&model.document, shown) {
            let slot = (item + old).saturating_sub(top.item_ix);
            match self.list.bounds_for_item(slot) {
                None => {
                    top = ListOffset {
                        item_ix: item,
                        offset_in_item: px(0.),
                    }
                }
                Some(bounds)
                    if self
                        .unobscured()
                        .is_some_and(|viewport| bounds.bottom() > viewport.bottom()) =>
                {
                    self.list.scroll_to_reveal_item(slot);
                    let revealed = self.list.logical_scroll_top();
                    top = ListOffset {
                        item_ix: (revealed.item_ix + top.item_ix).saturating_sub(old),
                        ..revealed
                    };
                }
                Some(_) => {}
            }
        }
        self.edited(before, result, cx);
        self.reset_list(cx);
        self.list.scroll_to(top);
    }

    fn drop_session(
        &mut self,
        drag: &super::drop::SessionDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let position = self
            .drop_cursor
            .take()
            .and_then(|target| match target {
                DropTarget::Caret(position) => Some(position),
                DropTarget::BlockBoundary(_) => None,
            })
            .or_else(|| self.hit(window.mouse_position()));
        self.drop_block_mode = false;
        let Some(model) = &mut self.model else {
            return;
        };
        let attrs = serde_json::Map::from_iter([
            ("id".into(), serde_json::json!(drag.id.0.as_ref())),
            ("type".into(), serde_json::json!("session")),
            ("label".into(), serde_json::json!(drag.title.as_ref())),
        ]);
        let before = model.revision;
        let result = model.transaction(|model| {
            if let Some(position) =
                position.filter(|position| model.document.resolve(*position).is_ok())
            {
                model.select(Selection::caret(position));
            }
            model.insert_inline_atom("mention-@", attrs)?;
            let head = model.selection.head;
            model.replace(head..head, " ")
        });
        self.edited(before, result, cx);
        self.focus.focus(window, cx);
    }

    pub(super) fn drop_files(
        &mut self,
        paths: &[std::path::PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_mutate_document() {
            return;
        }
        let target = self
            .drop_cursor
            .take()
            .or_else(|| self.drop_hit(window.mouse_position(), true));
        self.drop_block_mode = false;
        let (audio, files) = super::drop::split_dropped_files(paths);
        if let Some(audio) = audio.filter(|_| self.backend == EditorBackend::LocalJournal) {
            let (runtime, session) = (self.context.runtime.clone(), self.init.session_id.clone());
            crate::meeting::upload::Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.drop_audio(&runtime, session, audio, cx)
            });
        }
        if files.is_empty() {
            return;
        }
        let Some(service) = self.attachment_service.clone() else {
            self.message = "Configure the active vault before importing attachments.".into();
            cx.notify();
            return;
        };
        if self.is_attachment_importing() {
            self.message =
                "Wait for the current attachment import before adding another file.".into();
            cx.notify();
            return;
        }
        let Some(model) = &self.model else {
            return;
        };
        let drop_ctx = DropImportContext {
            epoch: self.attachment_epoch,
            document_id: self.init.document.id.clone(),
            revision: model.revision,
            source: model.document.original.clone(),
            target,
        };
        self.begin_attachment_import(drop_ctx.epoch);
        let session = self.init.session_id.clone();
        let job = cx.background_executor().spawn(async move {
            let mut imported = Vec::with_capacity(files.len());
            for file in files {
                imported.push(service.import(session.clone(), file).await);
            }
            imported
        });
        cx.spawn(async move |entity, cx| {
            let imported = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.attachment_epoch != drop_ctx.epoch
                    || this.init.document.id != drop_ctx.document_id
                {
                    return;
                }
                this.finish_attachment_import(drop_ctx.epoch);
                let mut error = None;
                let previews: Vec<_> = imported
                    .into_iter()
                    .filter_map(|result| result.map_err(|failure| error = Some(failure)).ok())
                    .collect();
                if this.is_remotely_deleted() {
                    this.attachment_import.pending_insert = None;
                    cx.notify();
                    return;
                }
                if !this.can_mutate_document() {
                    this.retain_pending_attachments(drop_ctx.epoch, previews);
                    if let Some(error) = error {
                        this.message = error;
                    }
                    cx.notify();
                    return;
                }
                let unchanged = this.model.as_ref().is_some_and(|model| {
                    model.revision == drop_ctx.revision
                        && Arc::ptr_eq(&model.document.original, &drop_ctx.source)
                        && !model.composing()
                });
                if !unchanged {
                    let had_previews = !previews.is_empty();
                    this.retain_pending_attachments(drop_ctx.epoch, previews);
                    if let Some(error) = error {
                        this.message = error;
                    } else if had_previews {
                        this.message = "Document changed while importing attachments; insert them at the cursor instead.".into();
                    }
                    cx.notify();
                    return;
                }
                this.insert_attachments(previews, drop_ctx.target, cx);
                if let Some(error) = error {
                    this.message = error;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn insert_attachments(
        &mut self,
        previews: Vec<super::AttachmentPreview>,
        target: Option<DropTarget>,
        cx: &mut Context<Self>,
    ) {
        if previews.is_empty() || !self.can_mutate_document() {
            return;
        }
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = model.transaction(|model| match target {
            Some(DropTarget::BlockBoundary(mut boundary)) => {
                for preview in &previews {
                    let (kind, attrs) = attachment_node(preview);
                    boundary = model.insert_block_atom_at_boundary(boundary, kind, attrs)?;
                }
                Ok(())
            }
            Some(DropTarget::Caret(position)) => {
                if model.document.resolve(position).is_err() {
                    return Err("Drop target is no longer valid".into());
                }
                model.select(Selection::caret(position));
                previews.iter().try_for_each(|preview| {
                    let (kind, attrs) = attachment_node(preview);
                    model.insert_block_atom(kind, attrs)
                })
            }
            None => previews.iter().try_for_each(|preview| {
                let (kind, attrs) = attachment_node(preview);
                model.insert_block_atom(kind, attrs)
            }),
        });
        let generation = self.attachment_generation();
        for preview in &previews {
            self.cache_attachment_preview(preview.id.clone(), generation, Ok(preview.clone()));
        }
        if result.is_ok() {
            self.back_up_new_attachments(&previews, cx);
        } else if !self.is_remotely_deleted() {
            self.retain_pending_attachments(self.attachment_epoch, previews);
        }
        self.edited(before, result, cx);
    }

    fn paint_drop_cursor(&self, window: &mut Window) {
        let Some(target) = self.drop_cursor else {
            return;
        };
        let position = target.position();
        let colors = theme(window);
        if self.drop_block_mode {
            let resolved_boundary = self.model.as_ref().map(|model| {
                let idx = model.document.top_level_drop_index(position);
                model.document.root.children.prefix(idx)
            });
            let line = match target {
                DropTarget::BlockBoundary(boundary) => {
                    self.image_bounds.values().find_map(|(start, bounds)| {
                        if boundary == *start {
                            Some((bounds.left(), bounds.top(), bounds.size.width))
                        } else if boundary == *start + 1 {
                            Some((bounds.left(), bounds.bottom(), bounds.size.width))
                        } else {
                            None
                        }
                    })
                }
                DropTarget::Caret(_) => self.layouts.values().find_map(|layout| {
                    let row_start = layout.block_start + layout.row.start;
                    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
                    if (row_start..=row_end).contains(&position) {
                        let b = layout.layout.bounds();
                        let before = resolved_boundary
                            .map_or(position <= row_start, |boundary| boundary <= row_start);
                        let y = if before { b.top() } else { b.bottom() };
                        Some((b.left(), y, b.size.width))
                    } else {
                        None
                    }
                }),
            };
            if let Some((left, y, width)) = line {
                window.paint_quad(gpui::fill(
                    gpui::Bounds::new(gpui::point(left, y), gpui::size(width.max(px(24.)), px(2.))),
                    colors.primary,
                ));
                return;
            }
        }
        if let Some(bounds) = self
            .layouts
            .values()
            .find_map(|layout| layout.bounds_for(position..position))
        {
            window.paint_quad(gpui::fill(
                gpui::Bounds::new(bounds.origin, gpui::size(px(2.), bounds.size.height)),
                colors.primary,
            ));
        }
    }

    pub(super) fn resize_move(&mut self, x: Pixels, cx: &mut Context<Self>) {
        if let Some(resize) = &mut self.resize {
            if let Some(container) = self.image_container_widths.get(&resize.id).copied()
                && container > px(0.)
            {
                resize.max = resize.max.min(container);
            }
            let min = px(120.).min(resize.max);
            let delta = (x - resize.origin) * if resize.left { -1. } else { 1. };
            resize.width = (resize.initial + delta).clamp(min, resize.max);
            cx.notify();
        }
    }

    pub(super) fn resize_commit(&mut self, cx: &mut Context<Self>) {
        let (Some(resize), Some(model)) = (self.resize.take(), &mut self.model) else {
            return;
        };
        let max = self
            .image_container_widths
            .get(&resize.id)
            .copied()
            .filter(|width| *width > px(0.))
            .unwrap_or(resize.max);
        let width = resize.width.min(max);
        let max = f32::from(max).max(1.0);
        let percent = (f64::from(f32::from(width) / max) * 100.)
            .round()
            .clamp(MIN_IMAGE_WIDTH, MAX_IMAGE_WIDTH);
        let before = model.revision;
        let result = model
            .atom_path(resize.start, resize.id)
            .ok_or_else(|| "Image moved; resize again".to_owned())
            .and_then(|path| {
                model.update_node_attrs(
                    &path,
                    serde_json::Map::from_iter([(
                        "editorWidth".into(),
                        serde_json::json!(percent),
                    )]),
                )
            });
        self.edited(before, result, cx);
    }

    pub fn find(&mut self, query: &str, options: FindOptions, cx: &mut Context<Self>) {
        self.find = (!query.trim().is_empty()).then(|| Found {
            query: query.into(),
            options,
            active: 0,
            matches: Vec::new(),
            root: 0,
        });
        self.refresh_find();
        self.reveal_found();
        cx.notify();
    }

    pub fn find_status(&mut self) -> (usize, usize) {
        self.refresh_find();
        self.find
            .as_ref()
            .map_or((0, 0), |find| (find.active, find.matches.len()))
    }

    pub fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.refresh_find();
        if let Some(find) = &mut self.find
            && !find.matches.is_empty()
        {
            let len = find.matches.len();
            find.active = (find.active + if forward { 1 } else { len - 1 }) % len;
            self.reveal_found();
            cx.notify();
        }
    }

    pub fn replace_found(&mut self, replacement: &str, all: bool, cx: &mut Context<Self>) {
        self.refresh_find();
        self.doubt_comments_from_another_document();
        let (Some(find), Some(model)) = (&self.find, &mut self.model) else {
            return;
        };
        let Some(current) = find.matches.get(find.active).cloned() else {
            return;
        };
        let ranges = if all {
            find.matches.clone()
        } else {
            vec![current.clone()]
        };
        let before = model.revision;
        let document = model.document.clone();
        let mut mappings = Vec::new();
        let result = model.transaction(|model| {
            ranges.iter().rev().try_for_each(|range| {
                model.replace(range.clone(), replacement)?;
                mappings.extend(model.last_mapping.take());
                Ok(())
            })
        });
        if result.is_ok() && self.comment_root.is_some() {
            self.comment_anchors = remap_anchors_through_replacements(
                &self.comment_anchors,
                &document,
                &mappings,
                replacement,
            );
            self.comment_root = Some(model.document.root.clone());
        }
        self.edited(before, result, cx);
        self.refresh_find();
        let resume = current.start + replacement.encode_utf16().count();
        if let Some(find) = &mut self.find {
            find.active = if all {
                0
            } else {
                find.matches
                    .iter()
                    .position(|range| range.start >= resume)
                    .unwrap_or(0)
            };
        }
        if !all {
            self.reveal_found();
        }
        cx.notify();
    }

    fn refresh_find(&mut self) {
        let (Some(find), Some(model)) = (&mut self.find, &self.model) else {
            return;
        };
        let root = Arc::as_ptr(&model.document.root) as usize;
        if find.root != root {
            find.root = root;
            find.matches =
                super::find::document_matches(&model.document, &find.query, find.options);
            find.active = find.active.min(find.matches.len().saturating_sub(1));
        }
    }

    fn reveal_found(&mut self) {
        let Some(position) = self
            .find
            .as_ref()
            .and_then(|find| find.matches.get(find.active))
            .map(|range| range.start)
        else {
            return;
        };
        self.center_on(position);
    }

    fn center_on(&mut self, position: usize) {
        self.find_center = Some(position);
        if !self
            .layouts
            .values()
            .any(|layout| layout.bounds_for(position..position).is_some())
            && let Some(model) = &self.model
            && let Some(index) = surface::block_index(&model.document, position)
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
    }

    fn finish_find_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(position), Some(viewport)) = (self.find_center, self.viewport) else {
            return;
        };
        let Some(bounds) = self
            .layouts
            .values()
            .find_map(|layout| layout.bounds_for(position..position))
        else {
            return;
        };
        self.find_center = None;
        let distance = bounds.center().y - viewport.center().y;
        if distance.abs() > px(1.) {
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.list.scroll_by(distance);
                    cx.notify();
                });
            });
        }
    }

    pub fn set_placeholder(&mut self, placeholder: Option<SharedString>) {
        self.placeholder = placeholder;
    }

    pub fn set_label(&mut self, label: impl Into<SharedString>) {
        self.label = Some(label.into());
    }

    pub fn is_dirty(&self) -> bool {
        matches!(
            self.lifecycle,
            DocumentLifecycle::Loaded(
                SyncState::Dirty { .. }
                    | SyncState::SaveError { .. }
                    | SyncState::SaveConflict { .. }
                    | SyncState::RemotelyDeleted { dirty: true, .. }
            )
        )
    }

    pub(crate) fn is_remotely_deleted(&self) -> bool {
        matches!(
            self.lifecycle,
            DocumentLifecycle::Loading {
                pending_watch: Some(PendingWatchUpdate::Deleted { .. }),
                ..
            } | DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { .. })
        )
    }

    pub(super) fn can_mutate_document(&self) -> bool {
        !self.read_only
            && !self.is_remotely_deleted()
            && matches!(self.lifecycle, DocumentLifecycle::Loaded(_))
            && self.model.as_ref().is_some_and(|model| !model.read_only)
    }

    pub(super) fn current_external(&self) -> Option<&ExternalRevision> {
        match &self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) => Some(ext),
            DocumentLifecycle::Loaded(
                SyncState::Dirty { external } | SyncState::SaveError { external },
            ) => external.as_ref(),
            DocumentLifecycle::Loaded(SyncState::SaveConflict {
                remote: ConflictRemote::Ready(ext),
                ..
            }) => Some(ext),
            _ => None,
        }
    }

    pub(super) fn conflict_external(&self) -> Option<&ExternalRevision> {
        match &self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::SaveConflict {
                remote: ConflictRemote::Ready(ext),
                ..
            }) => Some(ext),
            _ => None,
        }
    }

    fn mergeable_external(&self) -> Option<&ExternalRevision> {
        match &self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) => Some(ext),
            DocumentLifecycle::Loaded(
                SyncState::Dirty { external } | SyncState::SaveError { external },
            ) => external.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn shows_retry_save(&self) -> bool {
        matches!(
            self.lifecycle,
            DocumentLifecycle::Loaded(
                SyncState::SaveError { .. }
                    | SyncState::SaveConflict {
                        remote: ConflictRemote::LoadFailed,
                        ..
                    }
            )
        )
    }

    pub(super) fn shows_merge_external(&self) -> bool {
        self.mergeable_external().is_some()
    }

    #[cfg(test)]
    pub(super) fn has_external(&self) -> bool {
        self.current_external().is_some()
    }

    pub(super) fn emit_external_change(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.backend == EditorBackend::External
            && !self.read_only
            && revision != self.external_emitted_revision
        {
            self.external_emitted_revision = revision;
            cx.emit(EditorExternalEvent::Changed { revision });
        }
    }

    fn journal_saved_before(&self, observed_seq: Option<u64>) -> bool {
        let Some((_, saved)) = self.journal.as_ref().and_then(SaveJournal::saved) else {
            return false;
        };
        match (observed_seq, saved.observed_seq) {
            (Some(abs_seq), Some(saved_seq)) => abs_seq > saved_seq,
            (None, _) => true,
            (Some(_), None) => true,
        }
    }

    fn is_absent_observation_stale(&self, observed_seq: Option<u64>) -> bool {
        let Some(abs_seq) = observed_seq else {
            return false;
        };
        if self
            .init
            .document
            .observed_seq
            .is_some_and(|base_seq| abs_seq <= base_seq)
        {
            return true;
        }
        if self
            .journal
            .as_ref()
            .and_then(SaveJournal::saved)
            .and_then(|(_, snapshot)| snapshot.observed_seq)
            .is_some_and(|saved_seq| abs_seq <= saved_seq)
        {
            return true;
        }
        if self
            .current_external()
            .and_then(|ext| ext.snapshot.observed_seq)
            .is_some_and(|ext_seq| abs_seq <= ext_seq)
        {
            return true;
        }
        if self
            .active_clean_reload()
            .and_then(|active| active.snapshot.observed_seq)
            .is_some_and(|active_seq| abs_seq <= active_seq)
        {
            return true;
        }
        match &self.lifecycle {
            DocumentLifecycle::Loading {
                pending_watch: Some(PendingWatchUpdate::Revision(pending)),
                ..
            } => pending
                .observed_seq
                .is_some_and(|pending_seq| abs_seq <= pending_seq),
            DocumentLifecycle::Loading {
                pending_watch:
                    Some(PendingWatchUpdate::Deleted {
                        observed_seq: Some(prev_seq),
                    }),
                ..
            } => abs_seq <= *prev_seq,
            DocumentLifecycle::Loaded(SyncState::RemotelyDeleted {
                observed_seq: Some(prev_seq),
                ..
            }) => abs_seq <= *prev_seq,
            _ => false,
        }
    }

    pub(super) fn handle_watch_result(
        &mut self,
        result: Result<DocumentWatchEvent, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.backend != EditorBackend::LocalJournal {
            return;
        }
        match result {
            Ok(DocumentWatchEvent::Present(snapshot)) => {
                let resend = match self.first_store {
                    FirstStore::Missing => {
                        self.first_store = FirstStore::Seen;
                        true
                    }
                    FirstStore::Seen => matches!(
                        self.lifecycle,
                        DocumentLifecycle::Loaded(SyncState::SaveConflict {
                            remote: ConflictRemote::Loading | ConflictRemote::LoadFailed,
                            ..
                        })
                    ),
                    FirstStore::Settled => false,
                };
                if resend {
                    self.resend_first_draft(&snapshot, cx);
                }
                self.apply_external_revision(snapshot, window, cx)
            }
            Ok(DocumentWatchEvent::Absent { observed_seq })
                if (self.init.document.is_unsaved() || self.first_store == FirstStore::Missing)
                    && !self.journal_saved_before(observed_seq) => {}
            Ok(DocumentWatchEvent::Absent { observed_seq }) => {
                self.mark_remotely_deleted(observed_seq, cx)
            }
            Err(error) => {
                self.watch_stopped = true;
                match &mut self.lifecycle {
                    DocumentLifecycle::Loading {
                        pending_watch,
                        watch_error,
                    } => {
                        if !matches!(pending_watch, Some(PendingWatchUpdate::Deleted { .. })) {
                            *watch_error = Some(error.clone());
                            self.warn_watch_stopped(&error);
                        }
                    }
                    DocumentLifecycle::LoadFailed { .. }
                    | DocumentLifecycle::Loaded(
                        SyncState::RemotelyDeleted { .. }
                        | SyncState::SaveError { .. }
                        | SyncState::SaveConflict {
                            remote: ConflictRemote::LoadFailed,
                            ..
                        },
                    ) => {}
                    _ => {
                        self.warn_watch_stopped(&error);
                    }
                }
            }
        }
    }

    fn resend_first_draft(&mut self, stored: &DocumentSnapshot, cx: &mut Context<Self>) -> bool {
        let settled = match self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::SaveError { .. }) => self.has_failed_save(),
            DocumentLifecycle::Loaded(SyncState::SaveConflict { .. })
                if stored.same_revision_content(&self.init.document)
                    && self
                        .journal
                        .as_ref()
                        .is_some_and(SaveJournal::reopen_conflict_for_retry) =>
            {
                self.next_external_generation();
                self.enter(SyncState::SaveError { external: None });
                true
            }
            _ => return false,
        };
        if settled {
            self.first_store = FirstStore::Settled;
        }
        self.retry_save(cx);
        true
    }

    fn mark_remotely_deleted(&mut self, observed_seq: Option<u64>, cx: &mut Context<Self>) {
        if self.backend != EditorBackend::LocalJournal
            || self.is_absent_observation_stale(observed_seq)
        {
            return;
        }
        let dirty = self.is_dirty();
        let merge_seq = |existing: Option<u64>| match (existing, observed_seq) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        };
        match &mut self.lifecycle {
            DocumentLifecycle::Loading {
                pending_watch,
                watch_error,
            } => {
                let existing = match pending_watch {
                    Some(PendingWatchUpdate::Deleted { observed_seq }) => *observed_seq,
                    _ => None,
                };
                *pending_watch = Some(PendingWatchUpdate::Deleted {
                    observed_seq: merge_seq(existing),
                });
                *watch_error = None;
            }
            DocumentLifecycle::LoadFailed { too_large } => *too_large = false,
            DocumentLifecycle::Loaded(sync) => {
                let existing = match sync {
                    SyncState::RemotelyDeleted { observed_seq, .. } => *observed_seq,
                    _ => None,
                };
                self.enter(SyncState::RemotelyDeleted {
                    dirty,
                    observed_seq: merge_seq(existing),
                });
            }
        }
        self.in_flight_external_reload = None;
        self.attachment_import.pending_insert = None;
        self.warn(REMOTELY_DELETED_MESSAGE);
        self.apply_read_only(cx);
    }

    pub(super) fn handle_save_event(&mut self, event: SaveEvent, cx: &mut Context<Self>) {
        match event {
            SaveEvent::Saved { revision, snapshot } => {
                self.resume_watch();
                self.first_store = FirstStore::Settled;
                let newer_same_content = self
                    .current_external()
                    .filter(|ext| {
                        ext.snapshot.id == snapshot.id
                            && ext.snapshot.is_newer_than(&snapshot)
                            && ext.snapshot.same_revision_content(&snapshot)
                    })
                    .map(|ext| ext.snapshot.clone());
                let effective_snapshot = if let Some(observed) = newer_same_content {
                    if let Some(journal) = &self.journal {
                        journal.advance_base_observation(&observed);
                    }
                    observed
                } else {
                    snapshot
                };
                if self.init.document.id != effective_snapshot.id
                    || effective_snapshot.is_newer_than(&self.init.document)
                {
                    self.adopt_document_snapshot(effective_snapshot.clone());
                }
                let current_base = self.init.document.clone();
                if let Some(model) = &mut self.model
                    && current_base.same_revision_content(&effective_snapshot)
                {
                    model.document.first_line_unsaved = false;
                }
                if self
                    .in_flight_external_reload
                    .as_ref()
                    .is_some_and(|active| {
                        active.snapshot.id == current_base.id
                            && (!active.snapshot.is_newer_than(&current_base)
                                || active.snapshot.same_revision_content(&current_base))
                    })
                {
                    self.in_flight_external_reload = None;
                }
                let is_current_clean = self
                    .model
                    .as_ref()
                    .is_some_and(|model| model.revision == revision && !model.composing());
                if is_current_clean {
                    self.pending_composition_publish = false;
                }
                let was_dirty = self.is_dirty();
                let next_deferred = match &self.lifecycle {
                    DocumentLifecycle::Loaded(
                        SyncState::Dirty { external } | SyncState::SaveError { external },
                    ) => external.clone().filter(|ext| {
                        ext.snapshot.id == current_base.id
                            && ext.snapshot.is_newer_than(&current_base)
                            && !ext.snapshot.same_revision_content(&current_base)
                    }),
                    DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) => {
                        Some(ext.clone()).filter(|ext| {
                            ext.snapshot.id == current_base.id
                                && ext.snapshot.is_newer_than(&current_base)
                                && !ext.snapshot.same_revision_content(&current_base)
                        })
                    }
                    _ => None,
                };
                let mut reload_deferred = None;
                let mut cleared_stale_deletion = false;
                match &mut self.lifecycle {
                    DocumentLifecycle::Loaded(SyncState::RemotelyDeleted {
                        dirty,
                        observed_seq: del_seq,
                    }) => {
                        let save_postdates_deletion = match (current_base.observed_seq, *del_seq) {
                            (Some(saved_seq), Some(deleted_seq)) => saved_seq > deleted_seq,
                            _ => false,
                        };
                        if save_postdates_deletion {
                            self.enter(if is_current_clean {
                                SyncState::Clean
                            } else {
                                SyncState::Dirty { external: None }
                            });
                            cleared_stale_deletion = true;
                        } else if is_current_clean {
                            *dirty = false;
                        }
                    }
                    DocumentLifecycle::Loaded(_) => {
                        self.enter(if is_current_clean {
                            match next_deferred {
                                Some(ext) => {
                                    reload_deferred = Some(ext.snapshot.clone());
                                    SyncState::ExternalUpdateDeferred(ext)
                                }
                                None => SyncState::Clean,
                            }
                        } else {
                            SyncState::Dirty {
                                external: next_deferred,
                            }
                        });
                    }
                    _ => {}
                }
                if cleared_stale_deletion {
                    self.apply_read_only(cx);
                }
                if was_dirty && !self.is_dirty() {
                    cx.emit(EditorEvent::Dirty {
                        session_id: self.init.session_id.clone(),
                        dirty: false,
                    });
                }
                if !self.is_remotely_deleted() {
                    if let Some(deferred) = reload_deferred {
                        if !self.defers_external_revision() {
                            self.load_clean_revision(deferred, cx);
                        } else {
                            self.set_external_available_message();
                        }
                    } else if self.current_external().is_none()
                        && !self.is_nested_too_deeply_message()
                    {
                        self.restore_message();
                    }
                }
                cx.emit(EditorEvent::Saved(effective_snapshot));
            }
            SaveEvent::Failed(error) => {
                let existing_external = self.mergeable_external().cloned();
                if !self.is_remotely_deleted()
                    && matches!(self.lifecycle, DocumentLifecycle::Loaded(_))
                {
                    if matches!(error, ServiceError::Conflict) {
                        let generation = self.next_external_generation();
                        self.enter(SyncState::SaveConflict {
                            generation,
                            remote: ConflictRemote::Loading,
                        });
                        self.message.clear();
                        self.fetch_conflict(generation, cx);
                    } else {
                        self.enter(SyncState::SaveError {
                            external: existing_external,
                        });
                        self.warn_not_saved(&error, cx);
                    }
                }
                cx.emit(EditorEvent::SaveFailed {
                    session_id: self.init.session_id.clone(),
                    error,
                });
            }
        }
    }

    pub(crate) fn has_failed_save(&self) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.status() == JournalStatus::Failed)
    }

    pub(crate) fn flush_error(&self, error: ServiceError, cx: &gpui::App) -> ServiceError {
        if (self.first_store == FirstStore::Missing || !matches!(error, ServiceError::Conflict))
            && !self.model.as_ref().is_some_and(|model| model.composing())
        {
            ServiceError::Failed(crate::i18n::unsaved_text_error(&error, cx).0.into())
        } else {
            error
        }
    }

    pub fn is_pristine(&self) -> bool {
        self.model
            .as_ref()
            .is_some_and(|model| super::title::is_pristine(&model.document.root.children))
    }

    pub fn is_edited(&self) -> bool {
        self.is_dirty() || self.model.as_ref().is_some_and(EditorModel::has_history)
    }

    pub fn document_body(&self) -> Option<String> {
        self.model
            .as_ref()
            .and_then(|model| model.document.serialize().ok())
            .map(|body| body.to_string())
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = Some(title.to_owned().into());
        self.title_below_first_line = false;
    }

    pub fn has_title_below_first_line(&self) -> bool {
        self.title_below_first_line
    }

    pub fn saved_first_line(&self) -> Option<String> {
        self.model
            .as_ref()
            .filter(|_| self.title_below_first_line && !self.is_dirty())
            .and_then(|model| model.document.root.children.get(0))
            .map(super::title::line_text)
    }

    fn title_above(title: Option<SharedString>, below: bool, body: &str) -> Option<SharedString> {
        title.filter(|title| !below || !super::title::is_below_first_line(body, title))
    }

    pub fn keep_first_line(&mut self, first: &str, title: &str) -> bool {
        let dirty = self.is_dirty();
        let Some(model) = self
            .model
            .as_mut()
            .filter(|model| !dirty && model.has_saved_title_below(first, title.trim()))
        else {
            return false;
        };
        model.document.added_title = None;
        self.set_title(title);
        self.title_below_first_line = true;
        true
    }

    pub fn replaced_title(&self) -> Option<String> {
        self.model
            .as_ref()?
            .replaced_title()
            .map(super::title::line_text)
    }

    pub fn forget_replaced_titles(&mut self) {
        if let Some(model) = &mut self.model {
            model.forget_replaced_titles();
        }
    }

    pub fn has_title(&self, title: &str) -> bool {
        self.title.as_deref() == Some(title)
    }

    pub fn follow_title(&mut self, title: &str, cx: &mut Context<Self>) -> bool {
        let title = title.trim();
        if title.is_empty()
            || self
                .title
                .as_ref()
                .is_none_or(|added| added.trim() == title)
            || self.read_only
            || self.save_conflict()
            || self
                .model
                .as_ref()
                .is_none_or(|model| !model.document.has_added_title_above(title))
            || super::title::first_line_title(&self.init.document.body).as_deref() != Some(title)
            || self
                .journal
                .as_ref()
                .is_some_and(|journal| !journal.remove_added_title(title))
        {
            return false;
        }
        let dirty = self.is_dirty();
        let adds_link = self.link_field_has_its_text();
        let mut top = self.list.logical_scroll_top();
        let Some(mut model) = self.model.take() else {
            return false;
        };
        let Some(removed) = model.remove_added_title(title) else {
            self.model = Some(model);
            return false;
        };
        let menus = [
            self.slash.as_mut().map(|menu| &mut menu.start),
            self.slash_dismissed.as_mut(),
            self.mention.as_mut().map(|menu| &mut menu.start),
            self.selected_image.as_mut().map(|(start, _)| start),
            self.resize.as_mut().map(|resize| &mut resize.start),
            self.pending_reveal.as_mut(),
            self.find_center.as_mut(),
        ];
        let first = model.document.first_caret();
        for start in menus.into_iter().flatten() {
            *start = start.saturating_sub(removed).max(first);
        }
        if let EditorDragMode::Word(origin) | EditorDragMode::Block(origin) = &mut self.drag_mode {
            *origin = origin.start.saturating_sub(removed).max(first)
                ..origin.end.saturating_sub(removed).max(first);
        }
        self.drop_cursor = None;
        let comments = model
            .last_mapping
            .take()
            .filter(|_| self.comment_root.is_some())
            .map(|mapping| remap_anchors_through_mapping(&self.comment_anchors, &mapping));
        let before = model.revision;
        model.revision += u64::from(dirty);
        model.document.original = self.init.document.body.clone();
        self.set_title(title);
        self.install_displayed_model_clean(model, cx);
        if let Some(comments) = comments {
            self.set_comment_anchors(comments, cx);
        }
        let reveal = self.pending_reveal;
        if dirty {
            self.apply_edit(before, Ok(()), cx);
        }
        if top.item_ix == 0 {
            top.offset_in_item = px(0.);
        }
        top.item_ix = top.item_ix.saturating_sub(1);
        self.list.scroll_to(top);
        self.pending_reveal = reveal;
        if reveal.is_some() {
            self.reveal_caret();
        }
        if let Some(position) = self.find_center {
            self.center_on(position);
        }
        let target = self.link_target();
        if let Some(link) = self.link_input.as_mut().filter(|_| adds_link) {
            link.target = target;
        }
        true
    }

    pub fn saved_snapshot(&self) -> Option<(u64, DocumentSnapshot)> {
        self.journal.as_ref().and_then(SaveJournal::saved)
    }

    pub fn apply_template(&mut self, sections: &[&str], cx: &mut Context<Self>) {
        let Some(body) = super::title::template_body(sections) else {
            return;
        };
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = Document::parse(body.to_string().into())
            .and_then(|fragment| model.replace_all(fragment));
        self.edited(before, result, cx);
    }

    pub fn replace_content(&mut self, body: &str, cx: &mut Context<Self>) {
        if self
            .read_only_locks()
            .has_any_except(EditorReadOnlyReason::BriefGenerating)
        {
            return;
        }
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let read_only = std::mem::replace(&mut model.read_only, false);
        model.select(Selection {
            anchor: 0,
            head: model.document.units(),
        });
        let result = Document::parse(body.to_owned().into())
            .and_then(|fragment| model.insert_slice(fragment, false));
        model.read_only = read_only;
        self.edited(before, result, cx);
    }

    fn install_displayed_model_clean(&mut self, mut model: EditorModel, cx: &mut Context<Self>) {
        model.read_only = self.read_only;
        self.model = Some(model);
        self.close_text_menu();
        self.invalidate_spellcheck();
        self.projection.clear();
        self.list_count = self
            .model
            .as_ref()
            .map_or(0, |model| model.document.root.children.render_blocks());
        self.reset_list(cx);
        cx.notify();
    }

    fn replace_displayed_document_clean(
        &mut self,
        mut document: Document,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(model) = &self.model else {
            return false;
        };
        document.ensure_image_trailing_paragraphs();
        let mut next = EditorModel::new(document);
        next.revision = model.revision;
        next.allow_underline = model.allow_underline;
        self.install_displayed_model_clean(next, cx);
        true
    }

    pub fn set_brief_preview(
        &mut self,
        expected_preview: Option<&str>,
        body: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if self
            .read_only_locks()
            .has_any_except(EditorReadOnlyReason::BriefGenerating)
            || !matches!(self.lifecycle, DocumentLifecycle::Loaded(SyncState::Clean))
        {
            return None;
        }
        let current = self.document_body()?;
        let unchanged = match expected_preview {
            Some(previous) => current == previous || self.is_pristine(),
            None => self.is_pristine(),
        };
        if !unchanged {
            return None;
        }
        let mut document = Document::parse(body.to_owned().into()).ok()?;
        document.ensure_image_trailing_paragraphs();
        let (revision, allow_underline) = if self.brief_preview_base_model.is_none() {
            let base = self.model.take()?;
            let meta = (base.revision, base.allow_underline);
            self.brief_preview_base_model = Some(base);
            meta
        } else {
            let model = self.model.as_ref()?;
            (model.revision, model.allow_underline)
        };
        let mut next = EditorModel::new(document);
        next.revision = revision;
        next.allow_underline = allow_underline;
        self.install_displayed_model_clean(next, cx);
        self.document_body()
    }

    pub fn clear_brief_preview(
        &mut self,
        expected_preview: &str,
        restore_body: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.is_dirty() || self.document_body().as_deref() != Some(expected_preview) {
            self.brief_preview_base_model = None;
            return false;
        }
        if let Some(base) = self.brief_preview_base_model.take() {
            self.install_displayed_model_clean(base, cx);
            return true;
        }
        let Ok(document) = Document::parse(restore_body.to_owned().into()) else {
            return false;
        };
        self.replace_displayed_document_clean(document, cx)
    }

    pub fn commit_brief_content(
        &mut self,
        expected_preview: Option<&str>,
        restore_body: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .read_only_locks()
            .has_any_except(EditorReadOnlyReason::BriefGenerating)
            || !matches!(self.lifecycle, DocumentLifecycle::Loaded(SyncState::Clean))
        {
            return false;
        }
        let Some(current) = self.document_body() else {
            return false;
        };
        let unchanged = match expected_preview {
            Some(previous) => current == previous || self.is_pristine(),
            None => self.is_pristine(),
        };
        if !unchanged || Document::parse(body.to_owned().into()).is_err() {
            return false;
        }
        if let Some(base) = self.brief_preview_base_model.take() {
            self.install_displayed_model_clean(base, cx);
        } else if expected_preview.is_some()
            && !self.is_pristine()
            && let Ok(base_doc) = Document::parse(restore_body.to_owned().into())
        {
            self.replace_displayed_document_clean(base_doc, cx);
        }
        self.replace_content(body, cx);
        true
    }

    #[cfg(test)]
    pub(crate) fn append_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        let end = self.model.as_ref().unwrap().document.units() - 1;
        assert!(self.replace_text(Some(end..end), text, cx));
    }

    #[cfg(test)]
    pub(crate) fn drop_file_for_test(
        &mut self,
        file: std::path::PathBuf,
        boundary: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let end = self.model.as_ref().unwrap().document.units();
        self.drop_cursor = Some(DropTarget::BlockBoundary(boundary.unwrap_or(end)));
        self.drop_files(&[file], window, cx);
    }

    #[cfg(test)]
    pub(crate) fn replace_for_test(
        &mut self,
        range: Range<usize>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        assert!(self.replace_text(Some(range), text, cx));
    }

    #[cfg(test)]
    pub(crate) fn redo_for_test(&mut self, cx: &mut Context<Self>) {
        let model = self.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.redo();
        self.edited(before, result, cx);
    }

    #[cfg(test)]
    pub(crate) fn undo_for_test(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(model) = &mut self.model else {
            return false;
        };
        let before = model.revision;
        let result = model.undo();
        let ok = result.is_ok();
        self.edited(before, result, cx);
        ok
    }

    pub fn backend(&self) -> EditorBackend {
        self.backend
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(super) fn supports_mark(&self, kind: &str) -> bool {
        self.backend != EditorBackend::External || kind != "underline"
    }

    pub fn set_external_attachment_previews(
        &mut self,
        previews: HashMap<String, super::AttachmentPreview>,
        cx: &mut Context<Self>,
    ) {
        if self.backend != EditorBackend::External {
            return;
        }
        let generation = self.attachment_generation();
        let next: HashMap<String, CachedAttachmentPreview> = previews
            .into_iter()
            .map(|(id, preview)| {
                (
                    id,
                    CachedAttachmentPreview {
                        generation,
                        result: Ok(preview),
                    },
                )
            })
            .collect();
        if self.attachment_previews.len() == next.len()
            && next.iter().all(|(id, next_val)| {
                matches!(
                    (
                        self.attachment_previews.get(id).map(|cur| &cur.result),
                        &next_val.result
                    ),
                    (Some(Ok(cur)), Ok(nxt))
                        if cur.id == nxt.id
                            && cur.name == nxt.name
                            && cur.mime == nxt.mime
                            && cur.size == nxt.size
                            && cur.path == nxt.path
                )
            })
        {
            return;
        }
        self.attachment_previews = next;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn attachment_preview_path(&self, id: &str) -> Option<&std::path::Path> {
        self.attachment_previews
            .get(id)
            .and_then(|cached| cached.result.as_ref().ok())
            .map(|preview| preview.path.as_ref().as_path())
    }

    pub fn document_value(&self) -> Option<serde_json::Value> {
        self.model.as_ref().map(|model| model.document.root.value())
    }

    pub fn document(&self) -> Option<&Document> {
        self.model.as_ref().map(|model| &model.document)
    }

    pub fn model_revision(&self) -> Option<u64> {
        self.model.as_ref().map(|model| model.revision)
    }

    pub fn replace_external_document(
        &mut self,
        mut document: Document,
        read_only: bool,
        cx: &mut Context<Self>,
    ) {
        document.ensure_image_trailing_paragraphs();
        let list_count = document.root.children.render_blocks();
        let mut model = EditorModel::new(document);
        model.allow_underline = false;
        self.list_count = list_count;
        self.list.reset(self.list_rows());
        self.model = Some(model);
        self.brief_preview_base_model = None;
        self.read_only_locks
            .set(EditorReadOnlyReason::SharedReadOnly, read_only);
        self.enter(SyncState::Clean);
        self.external_emitted_revision = 0;
        self.pending_composition_publish = false;
        self.projection.clear();
        self.layouts.clear();
        self.close_text_menu();
        self.invalidate_spellcheck();
        self.apply_read_only(cx);
    }

    pub fn mark_external_clean(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.backend == EditorBackend::External
            && self
                .model
                .as_ref()
                .is_some_and(|model| model.revision == revision && !model.composing())
        {
            self.enter(SyncState::Clean);
            cx.notify();
        }
    }

    fn shown_version(&self, body: &str, format: &str) -> Option<super::document::Document> {
        let body = conflict::stored_prosemirror(body.into(), format).ok()?;
        let title = Self::title_above(self.title.clone(), self.title_below_first_line, &body);
        let mut document = super::document::Document::parse_titled(body, title.as_deref()).ok()?;
        document.ensure_image_trailing_paragraphs();
        Some(document)
    }

    pub fn shows_version(&self, body: &str, format: &str) -> bool {
        self.model.as_ref().is_some_and(|model| {
            self.shown_version(body, format)
                .is_some_and(|version| super::find::same_text(&model.document, &version))
        })
    }

    pub fn show_changes(
        &mut self,
        id: Arc<str>,
        before: (&str, &str),
        after: (&str, &str),
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let before = self.shown_version(before.0, before.1)?;
        let after = self.shown_version(after.0, after.1)?;
        let model = self.model.as_ref()?;
        if !super::find::same_text(&model.document, &after) {
            return None;
        }
        let (changed, removed) = super::find::block_changes(&before, &after);
        let blocks = super::find::textblock_ranges(&model.document);
        let (ranges, emptied): (Vec<_>, Vec<_>) = changed
            .into_iter()
            .filter_map(|index| blocks.get(index).cloned())
            .partition(|range| !range.is_empty());
        let removed = removed
            .into_iter()
            .filter_map(|index| match blocks.get(index) {
                Some(range) => Some((range.start, false)),
                None => blocks.last().map(|range| (range.end, true)),
            })
            .chain(emptied.into_iter().map(|range| (range.start, false)))
            .collect::<Vec<_>>();
        let Some(first) = ranges
            .iter()
            .map(|range| range.start)
            .chain(removed.iter().map(|(position, _)| *position))
            .min()
        else {
            self.hide_changes(cx);
            return Some(false);
        };
        let (root, revision) = (model.document.root.clone(), model.revision);
        let index = surface::block_index(&model.document, first);
        self.changes = Some(ChangeMarks {
            id,
            root,
            revision,
            ranges,
            removed,
        });
        self.find_center = Some(first);
        if !self
            .layouts
            .values()
            .any(|layout| layout.bounds_for(first..first).is_some())
            && let Some(index) = index
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
        cx.notify();
        Some(true)
    }

    #[cfg(test)]
    pub(crate) fn changes_for_test(&self) -> (usize, usize) {
        self.changes.as_ref().map_or((0, 0), |changes| {
            (changes.ranges.len(), changes.removed.len())
        })
    }

    pub fn hide_changes(&mut self, cx: &mut Context<Self>) {
        if self.changes.take().is_some() {
            cx.notify();
        }
    }

    pub fn showing_changes(&self) -> Option<&Arc<str>> {
        let model = self.model.as_ref()?;
        self.changes
            .as_ref()
            .filter(|changes| changes.current(model))
            .map(|changes| &changes.id)
    }

    pub fn set_comments(&mut self, ids: impl Iterator<Item = Arc<str>>) {
        self.comment_history.set_comments(ids);
    }

    pub fn set_comment_anchors(
        &mut self,
        anchors: Vec<ResolvedCommentAnchor>,
        cx: &mut Context<Self>,
    ) {
        if !self.follows_comments() {
            self.comment_history.forget_split_comments();
        }
        self.comment_root = self.model.as_ref().map(|model| model.document.root.clone());
        if let Some(root) = &self.comment_root {
            self.comment_history.remember(root, &anchors);
        }
        if self.comment_anchors != anchors {
            self.comment_anchors = anchors;
            cx.notify();
        }
    }

    pub fn comment_anchors(&self) -> &[ResolvedCommentAnchor] {
        &self.comment_anchors
    }

    fn follows_comments(&self) -> bool {
        self.comment_root
            .as_ref()
            .zip(self.model.as_ref())
            .is_some_and(|(root, model)| Arc::ptr_eq(root, &model.document.root))
    }

    pub fn tracked_comment_anchors(&self) -> &[ResolvedCommentAnchor] {
        if self.follows_comments() {
            &self.comment_anchors
        } else {
            &[]
        }
    }

    pub fn split_comments(&self) -> HashSet<Arc<str>> {
        if self.follows_comments() {
            self.comment_history.split_comments()
        } else {
            HashSet::new()
        }
    }

    fn doubt_comments_from_another_document(&mut self) {
        if let (Some(root), Some(model)) = (&self.comment_root, &self.model)
            && root.id != model.document.root.id
        {
            for anchor in &mut self.comment_anchors {
                anchor.added = None;
            }
            self.comment_history.forget_split_comments();
        }
    }

    pub fn set_active_comment_id(&mut self, id: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.active_comment_id != id {
            self.active_comment_id = id;
            cx.notify();
        }
    }

    pub fn active_comment_id(&self) -> Option<&Arc<str>> {
        self.active_comment_id.as_ref()
    }

    pub fn set_can_comment(&mut self, can_comment: bool, cx: &mut Context<Self>) {
        if self.can_comment != can_comment {
            self.can_comment = can_comment;
            cx.notify();
        }
    }

    pub fn can_comment(&self) -> bool {
        self.can_comment
    }

    pub fn capture_selection_comment_anchor(&self) -> Option<CommentAnchor> {
        let model = self.model.as_ref()?;
        if model.selection.is_empty() || model.composing() {
            return None;
        }
        let range = model.selection.range();
        capture_comment_anchor(&model.document, range.start, range.end)
    }

    pub fn request_comment_on_selection(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.can_comment {
            return false;
        }
        let Some(anchor) = self.capture_selection_comment_anchor() else {
            return false;
        };
        cx.emit(EditorCommentEvent::CommentSelectionRequested(anchor));
        true
    }

    pub fn set_bottom_inset(&mut self, inset: Pixels, cx: &mut Context<Self>) {
        if self.bottom_inset != inset {
            self.bottom_inset = inset;
            cx.notify();
        }
    }

    pub fn set_full_width(&mut self, full_width: bool, cx: &mut Context<Self>) {
        if self.full_width != full_width {
            self.full_width = full_width;
            self.list.remeasure();
            cx.notify();
        }
    }

    pub fn set_title_date(&mut self, title_date: Option<TitleDate>, cx: &mut Context<Self>) {
        if self.title_date != title_date {
            self.title_date = title_date;
            self.list.remeasure();
            cx.notify();
        }
    }

    pub fn scroll_to_comment(&mut self, comment_id: &str, cx: &mut Context<Self>) -> bool {
        let Some(anchor) = self
            .comment_anchors
            .iter()
            .find(|anchor| anchor.comment_id.as_ref() == comment_id)
            .cloned()
        else {
            return false;
        };
        self.active_comment_id = Some(anchor.comment_id);
        self.find_center = Some(anchor.from);
        if !self
            .layouts
            .values()
            .any(|layout| layout.bounds_for(anchor.from..anchor.from).is_some())
            && let Some(model) = &self.model
            && let Some(index) = surface::block_index(&model.document, anchor.from)
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
        cx.notify();
        true
    }

    fn comment_anchors_at_point(&self, point: Point<Pixels>) -> Vec<Arc<str>> {
        if self.comment_anchors.is_empty() {
            return Vec::new();
        }
        let mut ids = Vec::new();
        for layout in self.layouts.values() {
            if !layout.layout.bounds().contains(&point) {
                continue;
            }
            let row_start = layout.block_start + layout.row.start;
            let row_end = layout.block_start + layout.row.position(layout.row.text.len());
            for anchor in &self.comment_anchors {
                if anchor.to <= row_start || anchor.from >= row_end {
                    continue;
                }
                if layout
                    .line_rects(anchor.from.max(row_start), anchor.to.min(row_end))
                    .into_iter()
                    .any(|rect| rect.contains(&point))
                    && !ids.iter().any(|seen| seen == &anchor.comment_id)
                {
                    ids.push(anchor.comment_id.clone());
                }
            }
        }
        ids
    }

    pub fn lock_read_only(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        self.set_read_only_reason(reason, true, cx);
    }

    pub fn unlock_read_only(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        self.set_read_only_reason(reason, false, cx);
    }

    pub fn set_read_only_reason(
        &mut self,
        reason: EditorReadOnlyReason,
        locked: bool,
        cx: &mut Context<Self>,
    ) {
        self.read_only_locks.set(reason, locked);
        self.apply_read_only(cx);
    }

    pub fn read_only_locks(&self) -> EditorReadOnlyLocks {
        let mut locks = self.read_only_locks;
        locks.set(
            EditorReadOnlyReason::RemotelyDeleted,
            self.is_remotely_deleted(),
        );
        locks
    }

    pub fn has_read_only_reason(&self, reason: EditorReadOnlyReason) -> bool {
        self.read_only_locks().contains(reason)
    }

    pub fn is_locked_by_other_than(&self, allowed: EditorReadOnlyReason, cx: &gpui::App) -> bool {
        self.read_only_locks().has_any_except(allowed)
            || (self.backend == EditorBackend::LocalJournal
                && NoteHolds::held(cx, &self.init.session_id))
    }

    pub(crate) fn is_loaded(&self) -> bool {
        match self.backend {
            EditorBackend::LocalJournal => self.model.is_some() && self.journal.is_some(),
            EditorBackend::External => self.model.is_some(),
        }
    }

    pub(crate) fn is_loading(&self) -> bool {
        matches!(self.lifecycle, DocumentLifecycle::Loading { .. })
    }

    pub(crate) fn load_failed(&self) -> bool {
        matches!(self.lifecycle, DocumentLifecycle::LoadFailed { .. })
    }

    fn load_failed_reason(&self, too_large: bool, window: &Window, cx: &App) -> gpui::AnyElement {
        let colors = theme(window);
        let (title, detail) = if too_large {
            (TOO_LARGE_TITLE, TOO_LARGE_DETAIL)
        } else {
            (NOT_LOADED_TITLE, NOT_LOADED_DETAIL)
        };
        let title = crate::i18n::t_resolved(title, cx);
        let detail = crate::i18n::t_resolved(detail, cx);
        div()
            .id("editor-load-failed")
            .a11y_group(gpui::Role::Region, title.text)
            .a11y_language(title.locale)
            .track_focus(&self.focus)
            .font_family(crate::ui::theme::system_font(cx))
            .child(
                div()
                    .id("editor-load-failed-reason")
                    .a11y_status_language(
                        format!("{} {}", title.text, detail.text),
                        false,
                        detail.locale,
                    )
                    .px_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_sm()
                    .line_height(px(20.))
                    .child(
                        div()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(title.text),
                    )
                    .child(div().text_color(colors.muted_foreground).child(detail.text)),
            )
            .into_any_element()
    }

    pub(crate) fn never_loaded(&self) -> bool {
        self.load_failed() && self.model.is_none()
    }

    fn publish_pending_composition(&mut self, cx: &mut Context<Self>) {
        if !self.pending_composition_publish || self.read_only || self.is_remotely_deleted() {
            return;
        }
        self.pending_composition_publish = false;
        if self.is_dirty()
            && let Some(model) = &self.model
            && !model.composing()
        {
            let revision = model.revision;
            let document = model.document.clone();
            match self.backend {
                EditorBackend::LocalJournal => {
                    if let Some(journal) = &self.journal {
                        self.record_share_source_edit(cx);
                        journal.publish(revision, document);
                    }
                }
                EditorBackend::External => {
                    self.emit_external_change(revision, cx);
                }
            }
        }
    }

    fn apply_read_only(&mut self, cx: &mut Context<Self>) {
        self.read_only_locks.set(
            EditorReadOnlyReason::RemotelyDeleted,
            self.is_remotely_deleted(),
        );
        self.read_only = match self.backend {
            EditorBackend::LocalJournal => {
                !self.read_only_locks.is_empty() || NoteHolds::held(cx, &self.init.session_id)
            }
            EditorBackend::External => !self.read_only_locks.is_empty(),
        };
        if let Some(model) = &mut self.model {
            model.read_only = self.read_only;
        }
        if self.backend == EditorBackend::External {
            self.placeholder = (!self.read_only).then(|| "Start writing...".into());
        }
        if self.read_only {
            self.close_text_menu();
        } else {
            self.publish_pending_composition(cx);
        }
        cx.notify();
    }

    pub fn flush(&mut self) -> Flush {
        if let (Some(model), Some(journal)) = (&self.model, &self.journal)
            && !model.composing()
        {
            if self.is_remotely_deleted() {
                if self.is_dirty() || self.pending_composition_publish {
                    let (sender, receiver) = oneshot::channel();
                    let _ = sender.send(Err(ServiceError::Conflict));
                    return receiver;
                }
                return journal.flush(model.revision);
            }
            if self.pending_composition_publish {
                self.pending_composition_publish = false;
                journal.publish(model.revision, model.document.clone());
            }
            return journal.flush(model.revision);
        }
        let (sender, receiver) = oneshot::channel();
        let _ = sender.send(Err(ServiceError::Failed(FLUSH_NOT_READY.into())));
        receiver
    }

    pub fn retry_save(&mut self, cx: &mut Context<Self>) {
        match &mut self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::SaveError { external }) => {
                let external = external.take();
                self.enter(SyncState::Dirty { external });
                self.restore_message();
                self.publish_pending_composition(cx);
                if let Some(journal) = &self.journal {
                    journal.retry();
                }
            }
            DocumentLifecycle::Loaded(SyncState::SaveConflict {
                remote: ConflictRemote::LoadFailed,
                ..
            }) => {
                let generation = self.next_external_generation();
                self.enter(SyncState::SaveConflict {
                    generation,
                    remote: ConflictRemote::Loading,
                });
                self.message.clear();
                self.fetch_conflict(generation, cx);
            }
            DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { .. }) => {}
            _ => {
                self.publish_pending_composition(cx);
                if let Some(journal) = &self.journal {
                    journal.retry();
                }
            }
        }
        cx.notify();
    }

    fn press_retry_save(&mut self, cx: &mut Context<Self>) {
        self.announce_retry = true;
        self.retry_save(cx);
    }

    pub(super) fn record_share_source_edit(&self, cx: &mut Context<Self>) {
        if self.tracks_share_revisions {
            EditorRevisions::record_summary_edit(&self.init.session_id, cx);
        }
    }

    pub(super) fn edited(&mut self, before: u64, result: EditResult<()>, cx: &mut Context<Self>) {
        if self.apply_edit(before, result, cx) && self.backend == EditorBackend::LocalJournal {
            cx.emit(EditorEvent::Dirty {
                session_id: self.init.session_id.clone(),
                dirty: true,
            });
        }
    }

    fn apply_edit(&mut self, before: u64, result: EditResult<()>, cx: &mut Context<Self>) -> bool {
        Caret::reset_entity(&self.caret, cx);
        if let Err(error) = result {
            if !self.is_remotely_deleted() {
                if error == crate::i18n::NESTED_TOO_DEEPLY {
                    self.warn_nested_too_deeply(cx);
                } else {
                    self.message = error;
                }
            }
        } else if !self.is_remotely_deleted() {
            self.restore_message();
        }
        self.doubt_comments_from_another_document();
        let Some(model) = &mut self.model else {
            return false;
        };
        let changed = model.revision != before;
        if changed {
            self.brief_preview_base_model = None;
            self.spell_menu = None;
            self.text_menu = None;
            if let Some((start, id)) = &mut self.selected_image
                && let Some(position) = model.document.position_at_id(*id)
            {
                *start = position;
            }
            model.ensure_image_trailing_paragraphs();
            let mapping = model.last_mapping.take();
            if let Some(root) = &mut self.comment_root {
                let new = &model.document.root;
                let complete = |mapping: &Mapping| {
                    model.revision == before + 1
                        && root.children.units() + mapping.inserted
                            == new.children.units() + mapping.old.len()
                };
                let recalled = self.comment_history.recall(new, &self.comment_anchors);
                let mut returned = false;
                let mut anchors = if let Some(mapping) = mapping.filter(complete) {
                    remap_anchors_through_mapping(&self.comment_anchors, new, &mapping)
                } else if let Some(mut recalled) = recalled {
                    returned = true;
                    let mut inserted = 0..0;
                    if recalled.has_new_comments || !recalled.moving.is_empty() {
                        let caret = model.selection.range().end;
                        let (moved, added) =
                            remap_anchors_through_change(&recalled.moving, root, new, caret);
                        recalled.add_moved(moved, root, new);
                        if recalled.has_new_comments {
                            inserted = added;
                        }
                    }
                    cx.emit(EditorCommentEvent::AnchorsRecalled(inserted));
                    recalled.anchors
                } else {
                    let caret = model.selection.range().end;
                    let (anchors, inserted) =
                        remap_anchors_through_change(&self.comment_anchors, root, new, caret);
                    if !inserted.is_empty() {
                        cx.emit(EditorCommentEvent::TextInserted(inserted));
                    }
                    anchors
                };
                let split_changed = self.comment_history.follow_split_comments(
                    root,
                    new,
                    &self.comment_anchors,
                    &mut anchors,
                    returned,
                );
                if split_changed && !returned {
                    cx.emit(EditorCommentEvent::AnchorsRecalled(0..0));
                }
                self.comment_history.sort(&mut anchors);
                self.comment_history.remember(new, &anchors);
                self.comment_anchors = anchors;
                *root = new.clone();
            }
            match &mut self.lifecycle {
                DocumentLifecycle::Loaded(SyncState::Clean) => {
                    self.lifecycle
                        .advance(DocumentLifecycle::Loaded(SyncState::Dirty {
                            external: None,
                        }));
                }
                DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) => {
                    let external = Some(ext.clone());
                    self.lifecycle
                        .advance(DocumentLifecycle::Loaded(SyncState::Dirty { external }));
                }
                DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { dirty, .. }) => {
                    *dirty = true
                }
                _ => {}
            }
            match self.backend {
                EditorBackend::LocalJournal => {
                    if self.tracks_share_revisions {
                        EditorRevisions::record_summary_edit(&self.init.session_id, cx);
                    }
                    if model.composing() {
                        if let Some(journal) = &self.journal {
                            journal.compose();
                        }
                    } else {
                        self.pending_composition_publish = false;
                        if let Some(journal) = &self.journal {
                            journal.publish(model.revision, model.document.clone());
                        }
                    }
                }
                EditorBackend::External => {
                    if !model.composing() && !self.read_only {
                        self.pending_composition_publish = false;
                        if model.revision != self.external_emitted_revision {
                            self.external_emitted_revision = model.revision;
                            cx.emit(EditorExternalEvent::Changed {
                                revision: model.revision,
                            });
                        }
                    }
                }
            }
            let count = model.document.root.children.render_blocks();
            let caret_block = surface::block_index(&model.document, model.selection.head);
            let root = model.document.root.clone();
            let changed = self
                .edited_root
                .as_ref()
                .map_or(0..count, |old| surface::changed_blocks(old, &root));
            self.edited_root = Some(root);
            if count != self.list_count {
                self.list_count = count;
                let top = self.list.logical_scroll_top();
                self.reset_list(cx);
                self.list.scroll_to(top);
                self.rows_changed = true;
            } else {
                if let Some(index) = caret_block {
                    self.splice_list_block(index, cx);
                }
                self.list
                    .remeasure_items(changed.start..(changed.end + 1).min(count));
            }
            self.reveal_caret();
        }
        cx.notify();
        changed
    }

    pub fn command(&mut self, command: BlockCommand, cx: &mut Context<Self>) {
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = Self::apply_command(model, command);
        self.edited(before, result, cx);
    }

    fn apply_command(model: &mut EditorModel, command: BlockCommand) -> EditResult<()> {
        match command {
            BlockCommand::Paragraph => model.set_text(),
            BlockCommand::Heading(level) => model.set_block("heading", Some(level)),
            BlockCommand::BulletList => model.set_list("bulletList"),
            BlockCommand::OrderedList => model.set_list("orderedList"),
            BlockCommand::TaskList => model.set_list("taskList"),
            BlockCommand::Table => model.insert_table(),
            BlockCommand::Quote => model.wrap_block("blockquote"),
            BlockCommand::Code => model.set_block("codeBlock", None),
            BlockCommand::Divider => {
                model.insert_block_atom("horizontalRule", serde_json::Map::new())
            }
        }
    }

    pub(super) fn slash_commit(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.slash.take() else {
            return;
        };
        cx.notify();
        if self
            .find_slash()
            .is_none_or(|current| current.start != menu.start || current.query != menu.query)
        {
            return;
        }
        let Some(end) = self.slash_end() else {
            return;
        };
        let Some((command, _)) = menu
            .items(crate::i18n::current_locale(cx))
            .get(menu.selected)
            .copied()
        else {
            return;
        };
        if let Some(model) = &mut self.model
            && model.selection != Selection::caret(end)
        {
            model.select(Selection::caret(end));
        }
        self.finish_composition(cx);
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = model.transaction(|model| {
            model.replace(menu.start..end, "")?;
            Self::apply_command(model, command)
        });
        self.edited(before, result, cx);
    }

    pub(super) fn update_slash(&mut self) {
        self.slash = self.find_slash();
        if self.slash.is_none() {
            self.slash_dismissed = None;
        } else if self.slash.as_ref().map(|menu| menu.start) == self.slash_dismissed {
            self.slash = None;
        }
    }

    fn slash_end(&self) -> Option<usize> {
        let model = self.model.as_ref()?;
        let selected = model.selection.range();
        model
            .marked_range()
            .filter(|marked| marked.start <= selected.start && selected.end <= marked.end)
            .or_else(|| selected.is_empty().then_some(selected))
            .map(|query| query.end)
    }

    fn find_slash(&self) -> Option<SlashMenu> {
        let model = self.model.as_ref()?;
        let end = self.slash_end()?;
        if model.read_only {
            return None;
        }
        let resolved = model.document.resolve(end).ok()?;
        if resolved.node.kind() == "codeBlock" {
            return None;
        }
        let text = clipboard::text_for_range(&model.document, resolved.start..end).ok()?;
        let (slash, query) = super::menu::slash_query(&text)?;
        let start = resolved.start + text[..slash].encode_utf16().count();
        let (selected, scroll) = self
            .slash
            .as_ref()
            .filter(|menu| menu.query == query && menu.start == start)
            .map(|menu| (menu.selected, menu.scroll.clone()))
            .unwrap_or_default();
        Some(SlashMenu {
            start,
            query: query.into(),
            selected,
            scroll,
        })
    }

    pub(super) fn slash_shortcut(
        &self,
        start: usize,
        command: BlockCommand,
    ) -> Option<&'static str> {
        let document = &self.model.as_ref()?.document;
        let line = document.resolve(start).ok()?;
        let (_, parent) = line.path.split_last()?;
        let in_list = document
            .node(parent)
            .is_some_and(|parent| matches!(parent.kind(), "listItem" | "taskItem"));
        let is_list = matches!(
            command,
            BlockCommand::BulletList | BlockCommand::OrderedList | BlockCommand::TaskList
        );
        let in_code = line
            .node
            .children
            .locate(0)
            .is_some_and(|(_, _, text)| text.marks().iter().any(|mark| mark["type"] == "code"));
        if line.node.kind() != "paragraph" || line.offset != 0 || in_code || (in_list && is_list) {
            return None;
        }
        command.shortcut()
    }

    pub fn enable_mentions(&mut self, enabled: bool) {
        self.mention_enabled = enabled;
    }

    pub fn use_external_mention_provider(&mut self, enabled: bool) {
        self.external_mention_provider = enabled;
    }

    pub(super) fn update_mention(&mut self, cx: &mut Context<Self>) {
        if !self.mention_enabled {
            return;
        }
        let Some(model) = &self.model else {
            return;
        };
        let query = (|| {
            if !model.selection.is_empty() || model.composing() {
                return None;
            }
            let resolved = model.document.resolve(model.selection.head).ok()?;
            if resolved.node.kind() == "codeBlock" {
                return None;
            }
            let start = resolved.start.max(model.selection.head.saturating_sub(256));
            let text =
                clipboard::text_for_range(&model.document, start..model.selection.head).ok()?;
            let (prefix, query) = text.rsplit_once('@')?;
            if prefix.chars().last().is_some_and(|c| !c.is_whitespace())
                || query.chars().any(char::is_whitespace)
            {
                return None;
            }
            Some((start + prefix.encode_utf16().count(), query.to_owned()))
        })();
        let Some((start, query)) = query else {
            self.dismiss_mention();
            return;
        };
        if self
            .mention
            .as_ref()
            .is_some_and(|menu| menu.query == query && menu.start == start)
        {
            return;
        }
        self.dismiss_mention();
        let generation = self.mention_results.begin();
        let results = std::mem::take(&mut self.mention_results);
        self.mention = Some(MentionMenu {
            start,
            query: query.clone(),
            selected: 0,
            results,
        });
        if self.external_mention_provider {
            cx.emit(EditorRequest::MentionSearch { query, generation });
        } else {
            let cancel = CancellationToken::new();
            self.mention_cancel = Some(cancel.clone());
            let job = cx.background_executor().spawn(super::services::mentions(
                self.context.runtime.clone(),
                query,
                cancel,
            ));
            cx.spawn(async move |entity, cx| {
                let result = job.await;
                let _ = entity.update(cx, |this, cx| this.resolve_mentions(generation, result, cx));
            })
            .detach();
        }
    }

    pub(super) fn dismiss_mention(&mut self) {
        if let Some(cancel) = self.mention_cancel.take() {
            cancel.cancel();
        }
        if let Some(mut menu) = self.mention.take() {
            menu.results.dismiss();
            self.mention_results = menu.results;
        }
    }

    pub fn resolve_mentions(
        &mut self,
        generation: u64,
        result: Result<Vec<MentionCandidate>, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(menu) = &mut self.mention
            && menu.results.resolve(generation, result)
        {
            cx.notify();
        }
    }

    pub(super) fn commit_mention(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = &self.mention else {
            return;
        };
        let Some(candidate) = menu.results.candidates.get(menu.selected).cloned() else {
            return;
        };
        let start = menu.start;
        self.dismiss_mention();
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let (kind, id) = match candidate.target {
            MentionTarget::Human(id) => ("human", id),
            MentionTarget::Session(id) => ("session", id),
            MentionTarget::Organization(id) => ("organization", id),
        };
        let mention = Selection {
            anchor: start,
            head: model.selection.head,
        };
        let result = model.edit_at(mention, |model| {
            model.insert_inline_atom(
                "mention-@",
                serde_json::Map::from_iter([
                    ("id".into(), serde_json::json!(id)),
                    ("type".into(), serde_json::json!(kind)),
                    ("label".into(), serde_json::json!(candidate.label)),
                ]),
            )
        });
        self.edited(before, result, cx);
    }

    pub fn insert_attachment(
        &mut self,
        id: AttachmentId,
        name: String,
        image: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let attrs = serde_json::Map::from_iter([
            ("attachmentId".into(), serde_json::json!(id.0.as_ref())),
            (
                if image { "alt" } else { "name" }.into(),
                serde_json::json!(name),
            ),
        ]);
        let result = model.insert_block_atom(if image { "image" } else { "fileAttachment" }, attrs);
        self.edited(before, result, cx);
    }

    pub(crate) fn set_first_block(
        &mut self,
        render: impl Fn(gpui::AnyElement, &mut Window, &mut App) -> gpui::AnyElement + 'static,
    ) {
        self.first_block = Some(Rc::new(render));
    }

    pub fn set_footer(&mut self, footer: Option<gpui::AnyView>, cx: &mut Context<Self>) {
        self.footer = footer;
        self.reset_list(cx);
        cx.notify();
    }

    fn list_rows(&self) -> usize {
        self.list_count + usize::from(self.footer.is_some())
    }

    fn attachment_backup_focus(&mut self, node_id: u64, cx: &mut Context<Self>) -> FocusHandle {
        self.attachment_backup_focuses
            .entry(node_id)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn block_attachment_focus(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<FocusHandle> {
        let node_id = {
            let model = self.model.as_ref()?;
            let (node, _, _) = surface::block_layout(&model.document, index)?;
            matches!(node.kind(), "image" | "fileAttachment").then_some(node.id)?
        };
        Some(self.attachment_backup_focus(node_id, cx))
    }

    pub(super) fn reset_list(&mut self, cx: &mut Context<Self>) {
        self.layouts.clear();
        let rows = self.list_rows();
        let handles: Vec<Option<FocusHandle>> = (0..rows)
            .map(|index| {
                if index < self.list_count {
                    self.block_attachment_focus(index, cx)
                } else {
                    None
                }
            })
            .collect();
        self.list.reset(0);
        self.list.splice_focusable(0..0, handles);
    }

    fn splice_list_block(&mut self, index: usize, cx: &mut Context<Self>) {
        let handle = self.block_attachment_focus(index, cx);
        self.list.splice_focusable(index..index + 1, [handle]);
    }

    pub(super) fn reveal_focused_attachment_backup(&mut self, window: &Window) {
        let Some(focused_node_id) = self
            .attachment_backup_focuses
            .iter()
            .find_map(|(&node_id, handle)| handle.is_focused(window).then_some(node_id))
        else {
            return;
        };
        self.pending_reveal = None;
        let Some(model) = &self.model else {
            return;
        };
        if let Some(target) = collect_document_attachments(&model.document)
            .into_iter()
            .find(|target| target.node_id == focused_node_id)
        {
            self.list.scroll_to_reveal_item(target.row_index);
        }
    }

    fn attachment_backup_target_eligibility(
        &self,
        target: &AttachmentBackupTarget,
        cx: &App,
    ) -> Option<bool> {
        if !self.can_disable_cloud_backup(cx) || self.attachment_service.is_none() {
            return Some(false);
        }
        match self.attachment_previews.get(&target.doc_id) {
            Some(cached) => match &cached.result {
                Ok(preview) => Some(
                    preview
                        .backup
                        .as_ref()
                        .is_some_and(|backup| self.can_toggle_cloud_backup_for(backup, cx)),
                ),
                Err(error) => Some(error.backup.as_ref().is_some_and(|backup| {
                    (backup.enabled || backup.backed_up)
                        && self.can_toggle_cloud_backup_for(backup, cx)
                })),
            },
            None => None,
        }
    }

    fn next_attachment_backup_target(
        &self,
        targets: &[AttachmentBackupTarget],
        after_node_id: Option<u64>,
        forward: bool,
        cx: &App,
    ) -> Option<AttachmentBackupTarget> {
        let mut candidates: Vec<&AttachmentBackupTarget> = match after_node_id {
            Some(current_node_id) => {
                let pos = targets
                    .iter()
                    .position(|target| target.node_id == current_node_id)?;
                if forward {
                    targets[pos + 1..].iter().collect()
                } else {
                    targets[..pos].iter().rev().collect()
                }
            }
            None => {
                if forward {
                    targets.iter().collect()
                } else {
                    targets.iter().rev().collect()
                }
            }
        };
        candidates
            .drain(..)
            .find(|target| self.attachment_backup_target_eligibility(target, cx) != Some(false))
            .cloned()
    }

    fn focus_attachment_backup_target(
        &mut self,
        target: AttachmentBackupTarget,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_reveal = None;
        self.list.scroll_to_reveal_item(target.row_index);
        match self.attachment_backup_target_eligibility(&target, cx) {
            Some(true) => {
                let focus = self.attachment_backup_focus(target.node_id, cx);
                focus.focus(window, cx);
                if self
                    .rendered_attachment_backup_controls
                    .borrow()
                    .contains(&target.node_id)
                {
                    self.pending_attachment_backup_focus = None;
                } else {
                    self.pending_attachment_backup_focus = Some(PendingAttachmentBackupFocus {
                        node_id: target.node_id,
                        forward,
                        remaining_frames: 8,
                    });
                }
            }
            None => {
                self.pending_attachment_backup_focus = Some(PendingAttachmentBackupFocus {
                    node_id: target.node_id,
                    forward,
                    remaining_frames: 8,
                });
                self.request_attachment_preview(target.doc_id, true, cx);
            }
            Some(false) => {
                self.pending_attachment_backup_focus = None;
            }
        }
        cx.notify();
    }

    pub(super) fn focus_entry_attachment_backup(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_disable_cloud_backup(cx) || self.attachment_service.is_none() {
            return false;
        }
        let Some(model) = &self.model else {
            return false;
        };
        let targets = collect_document_attachments(&model.document);
        let Some(target) = self.next_attachment_backup_target(&targets, None, forward, cx) else {
            return false;
        };
        self.focus_attachment_backup_target(target, forward, window, cx);
        true
    }

    fn focus_adjacent_attachment_backup(
        &mut self,
        current_node_id: u64,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_disable_cloud_backup(cx) || self.attachment_service.is_none() {
            return false;
        }
        let Some(model) = &self.model else {
            return false;
        };
        let targets = collect_document_attachments(&model.document);
        let Some(target) =
            self.next_attachment_backup_target(&targets, Some(current_node_id), forward, cx)
        else {
            return false;
        };
        self.focus_attachment_backup_target(target, forward, window, cx);
        true
    }

    fn finish_pending_attachment_backup_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_attachment_backup_focus.clone() else {
            return;
        };
        let Some(model) = &self.model else {
            self.pending_attachment_backup_focus = None;
            return;
        };
        let targets = collect_document_attachments(&model.document);
        let Some(target) = targets
            .iter()
            .find(|target| target.node_id == pending.node_id)
            .cloned()
        else {
            self.pending_attachment_backup_focus = None;
            return;
        };
        match self.attachment_backup_target_eligibility(&target, cx) {
            Some(true) => {
                let focus = self.attachment_backup_focus(target.node_id, cx);
                if self
                    .rendered_attachment_backup_controls
                    .borrow()
                    .contains(&target.node_id)
                {
                    focus.focus(window, cx);
                    self.pending_attachment_backup_focus = None;
                    let entity = cx.weak_entity();
                    window.on_next_frame(move |_, cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                } else if pending.remaining_frames > 0 {
                    self.list.scroll_to_reveal_item(target.row_index);
                    focus.focus(window, cx);
                    self.pending_attachment_backup_focus = Some(PendingAttachmentBackupFocus {
                        remaining_frames: pending.remaining_frames - 1,
                        ..pending
                    });
                    let entity = cx.weak_entity();
                    window.on_next_frame(move |_, cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                } else {
                    self.pending_attachment_backup_focus = None;
                }
            }
            None => {
                self.list.scroll_to_reveal_item(target.row_index);
                self.request_attachment_preview(target.doc_id, true, cx);
            }
            Some(false) => {
                if let Some(next) = self.next_attachment_backup_target(
                    &targets,
                    Some(target.node_id),
                    pending.forward,
                    cx,
                ) {
                    self.focus_attachment_backup_target(next, pending.forward, window, cx);
                    let entity = cx.weak_entity();
                    window.on_next_frame(move |_, cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                } else {
                    self.pending_attachment_backup_focus = None;
                }
            }
        }
    }

    pub fn take_remote_revisions_when_blank(&mut self) {
        self.takes_remote_when_blank = true;
    }

    pub fn configure_attachments(&mut self, vault: std::path::PathBuf, cx: &mut Context<Self>) {
        let service = super::AttachmentService::new(self.context.runtime.clone(), vault);
        self.set_attachment_service(service, cx);
    }

    pub fn attachment_service(&self) -> Option<super::AttachmentService> {
        self.attachment_service.clone()
    }

    pub fn set_attachment_service(
        &mut self,
        service: super::AttachmentService,
        cx: &mut Context<Self>,
    ) {
        let same_vault = self
            .attachment_service
            .as_ref()
            .is_some_and(|current| current.vault() == service.vault());
        self.attachment_service = Some(service);
        if !same_vault {
            self.attachment_epoch = self.attachment_epoch.wrapping_add(1);
            self.attachment_cancel.cancel();
            self.attachment_cancel = CancellationToken::new();
            self.attachment_import.clear();
            self.attachment_previews.clear();
            self.attachment_loading.clear();
            self.attachment_backup_pending.clear();
            self.attachment_backup_focuses.clear();
            self.rendered_attachment_backup_controls
                .borrow_mut()
                .clear();
            self.pending_attachment_backup_focus = None;
        }
        cx.notify();
    }

    pub(super) fn adopt_document_snapshot(&mut self, snapshot: DocumentSnapshot) {
        let id_changed = self.init.document.id != snapshot.id;
        self.init.document = snapshot;
        if id_changed {
            self.reset_document_attachment_state();
        }
    }

    fn reset_document_attachment_state(&mut self) {
        self.attachment_epoch = self.attachment_epoch.wrapping_add(1);
        self.attachment_cancel.cancel();
        self.attachment_cancel = CancellationToken::new();
        self.attachment_import.clear();
        self.attachment_loading.clear();
        self.attachment_backup_pending.clear();
    }

    pub(super) fn begin_attachment_import(&mut self, epoch: u64) {
        self.attachment_import.importing_epoch = Some(epoch);
    }

    fn finish_attachment_import(&mut self, epoch: u64) {
        if self.attachment_import.importing_epoch == Some(epoch) {
            self.attachment_import.importing_epoch = None;
        }
    }

    pub(crate) fn is_attachment_importing(&self) -> bool {
        self.attachment_import.importing_epoch == Some(self.attachment_epoch)
    }

    pub(super) fn pending_attachment_previews(&self) -> &[super::AttachmentPreview] {
        match &self.attachment_import.pending_insert {
            Some((epoch, previews)) if *epoch == self.attachment_epoch => previews.as_slice(),
            _ => &[],
        }
    }

    pub(crate) fn awaits_attachment(&self) -> bool {
        self.is_attachment_importing() || !self.pending_attachment_previews().is_empty()
    }

    #[cfg(test)]
    pub(super) fn pending_attachment_preview(&self) -> Option<&super::AttachmentPreview> {
        self.pending_attachment_previews().first()
    }

    fn retain_pending_attachments(&mut self, epoch: u64, previews: Vec<super::AttachmentPreview>) {
        if self.is_remotely_deleted() {
            self.attachment_import.pending_insert = None;
            return;
        }
        if previews.is_empty() {
            return;
        }
        let generation = self.attachment_generation();
        for preview in &previews {
            self.cache_attachment_preview(preview.id.clone(), generation, Ok(preview.clone()));
        }
        match &mut self.attachment_import.pending_insert {
            Some((existing_epoch, existing)) if *existing_epoch == epoch => {
                existing.extend(previews);
            }
            slot => {
                *slot = Some((epoch, previews));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending_attachment_tasks(&self) -> bool {
        self.attachment_tasks_pending > 0
    }

    fn attachment_generation(&self) -> u64 {
        self.attachment_service
            .as_ref()
            .map_or(0, super::AttachmentService::generation)
    }

    pub(super) fn request_attachment_preview(
        &mut self,
        id: String,
        priority: bool,
        cx: &mut Context<Self>,
    ) {
        if (!priority && self.attachment_loading.len() >= 4)
            || self.attachment_loading.contains(&id)
        {
            return;
        }
        let Some(service) = self.attachment_service.clone() else {
            return;
        };
        self.attachment_loading.insert(id.clone());
        let session = self.init.session_id.clone();
        let document_id = self.init.document.id.clone();
        let epoch = self.attachment_epoch;
        let request_id = id.clone();
        let cancel = self.attachment_cancel.clone();
        let resolve_generation = service.generation();
        let job = cx
            .background_executor()
            .spawn(async move { service.resolve_preview(session, request_id, cancel).await });
        #[cfg(test)]
        {
            self.attachment_tasks_pending += 1;
        }
        cx.spawn(async move |entity, cx| {
            let preview = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.attachment_epoch == epoch && this.init.document.id == document_id {
                    this.attachment_loading.remove(&id);
                    this.cache_attachment_preview(id, resolve_generation, preview);
                    cx.notify();
                }
                #[cfg(test)]
                {
                    this.attachment_tasks_pending = this.attachment_tasks_pending.saturating_sub(1);
                }
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn attachment_backup_state(
        &self,
        id: &str,
    ) -> Option<&super::AttachmentCloudBackup> {
        self.attachment_previews
            .get(id)
            .and_then(CachedAttachmentPreview::backup)
    }

    #[cfg(test)]
    pub(crate) fn attachment_backup_pending(&self, id: &str) -> bool {
        self.attachment_backup_pending.contains(id)
    }

    #[cfg(test)]
    pub(crate) fn rendered_attachment_backup_focus_handles(&self) -> Vec<FocusHandle> {
        let rendered = self.rendered_attachment_backup_controls.borrow();
        let mut ids: Vec<u64> = rendered.iter().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| self.attachment_backup_focuses.get(&id).cloned())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn document_attachment_node_ids(&self) -> Vec<u64> {
        self.model
            .as_ref()
            .map(|model| {
                collect_document_attachments(&model.document)
                    .into_iter()
                    .map(|target| target.node_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn attachment_backup_focus_handle(&self, node_id: u64) -> Option<FocusHandle> {
        self.attachment_backup_focuses.get(&node_id).cloned()
    }

    pub(super) fn is_attachment_backup_focused(&self, window: &Window) -> bool {
        self.pending_attachment_backup_focus.is_some()
            || self
                .attachment_backup_focuses
                .values()
                .any(|handle| handle.is_focused(window))
    }

    fn is_cloud_sync_enabled(&self, cx: &App) -> bool {
        self.device_cloud_sync_enabled
            .unwrap_or_else(|| crate::product::cloud::attachments::cloud_sync_enabled(cx))
    }

    fn can_manage_cloud_backup_base(&self, cx: &App) -> bool {
        !self.read_only
            && self.backend != EditorBackend::External
            && crate::product::account::current(cx).signed_in()
    }

    pub(crate) fn can_enable_cloud_backup(&self, cx: &App) -> bool {
        self.can_manage_cloud_backup_base(cx)
            && crate::product::account::is_pro(cx)
            && self.is_cloud_sync_enabled(cx)
    }

    pub(crate) fn can_disable_cloud_backup(&self, cx: &App) -> bool {
        self.can_manage_cloud_backup_base(cx)
    }

    pub(crate) fn can_toggle_cloud_backup_for(
        &self,
        backup: &super::AttachmentCloudBackup,
        cx: &App,
    ) -> bool {
        if backup.enabled || backup.removal_failed() {
            self.can_disable_cloud_backup(cx)
        } else {
            self.can_enable_cloud_backup(cx)
        }
    }

    fn show_cloud_backup_status(&self, backup: &super::AttachmentCloudBackup, cx: &App) -> bool {
        self.can_enable_cloud_backup(cx)
            || (self.can_disable_cloud_backup(cx) && (backup.enabled || backup.backed_up))
    }

    fn back_up_new_attachments(
        &mut self,
        previews: &[super::AttachmentPreview],
        cx: &mut Context<Self>,
    ) {
        for preview in previews {
            if let Some(backup) = preview.backup.as_ref().filter(|backup| !backup.enabled) {
                self.set_attachment_cloud_backup(
                    preview.id.clone(),
                    backup.catalog_id.clone(),
                    true,
                    true,
                    cx,
                );
            }
        }
    }

    pub(crate) fn toggle_attachment_cloud_backup(
        &mut self,
        doc_id: String,
        catalog_id: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.set_attachment_cloud_backup(doc_id, catalog_id, enabled, false, cx);
    }

    fn set_attachment_cloud_backup(
        &mut self,
        doc_id: String,
        catalog_id: String,
        enabled: bool,
        automatic: bool,
        cx: &mut Context<Self>,
    ) {
        let allowed = if enabled {
            self.can_enable_cloud_backup(cx)
        } else {
            self.can_disable_cloud_backup(cx)
        };
        if !allowed || self.attachment_backup_pending.contains(&doc_id) {
            return;
        }
        let Some(service) = self.attachment_service.clone() else {
            return;
        };
        self.attachment_backup_pending.insert(doc_id.clone());
        cx.notify();
        let runtime = self.context.runtime.clone();
        let session = self.init.session_id.clone();
        let document_id = self.init.document.id.clone();
        let epoch = self.attachment_epoch;
        let job = cx.background_executor().spawn(async move {
            if enabled && matches!(read_cloud_sync_enabled(&runtime).await, Ok(false)) {
                return Ok(None);
            }
            if automatic {
                return service
                    .back_up_new_attachment(session, catalog_id)
                    .await
                    .map(Some);
            }
            let updated = service
                .set_cloud_sync_enabled(session, catalog_id, enabled)
                .await?;
            if !updated {
                return Err("Attachment is unavailable".to_string());
            }
            Ok(Some(true))
        });
        #[cfg(test)]
        {
            self.attachment_tasks_pending += 1;
        }
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let synced = matches!(result, Ok(Some(true))).then(|| {
                cx.update(crate::product::cloud::attachments::notify_attachment_sync_changed)
            });
            let _ = entity.update(cx, |this, cx| {
                if this.attachment_epoch == epoch && this.init.document.id == document_id {
                    this.attachment_backup_pending.remove(&doc_id);
                    match result {
                        Ok(None) => {
                            this.device_cloud_sync_enabled = Some(false);
                            crate::product::cloud::attachments::set_cloud_sync_enabled(false, cx);
                        }
                        Ok(Some(false)) => {}
                        Ok(Some(true)) => {
                            if let Some(synced) = synced
                                && let Some(service) = this.attachment_service.take()
                            {
                                this.attachment_service = Some(service.with_generation(synced));
                            }
                            if let Some(cached) = this.attachment_previews.get_mut(&doc_id) {
                                cached.generation = 0;
                            }
                            this.request_attachment_preview(doc_id, true, cx);
                        }
                        Err(error) => {
                            this.message = error;
                        }
                    }
                    cx.notify();
                }
                #[cfg(test)]
                {
                    this.attachment_tasks_pending = this.attachment_tasks_pending.saturating_sub(1);
                }
            });
        })
        .detach();
    }

    pub fn open_attachment(&mut self, id: AttachmentId, cx: &mut Context<Self>) {
        let Some(service) = self.attachment_service.clone() else {
            cx.emit(EditorEvent::OpenAttachment(id));
            return;
        };
        let session = self.init.session_id.clone();
        let document_id = self.init.document.id.clone();
        let epoch = self.attachment_epoch;
        let cancel = self.attachment_cancel.clone();
        let job = cx.background_executor().spawn(async move {
            let preview = service.resolve(session, id.0.to_string(), cancel).await?;
            crate::platform::os::open(preview.path.as_ref()).map_err(|error| error.to_string())
        });
        cx.spawn(async move |entity, cx| {
            if let Err(error) = job.await {
                let _ = entity.update(cx, |this, cx| {
                    if this.attachment_epoch != epoch || this.init.document.id != document_id {
                        return;
                    }
                    this.message = error;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn choose_attachment(&mut self, cx: &mut Context<Self>) {
        if self.is_attachment_importing() || !self.can_mutate_document() {
            return;
        }
        let Some(service) = self.attachment_service.clone() else {
            return;
        };
        let epoch = self.attachment_epoch;
        let document_id = self.init.document.id.clone();
        self.begin_attachment_import(epoch);
        let session = self.init.session_id.clone();
        let job = cx.background_executor().spawn(async move {
            let Some(file) =
                crate::platform::os::dialog(|| rfd::AsyncFileDialog::new().pick_file()).await
            else {
                return Ok(None);
            };
            service
                .import(session, file.path().to_owned())
                .await
                .map(Some)
        });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |this, cx| {
                this.finish_picker_attachment_import(epoch, &document_id, result, cx);
            });
        })
        .detach();
    }

    pub(super) fn finish_picker_attachment_import(
        &mut self,
        epoch: u64,
        document_id: &DocumentId,
        result: Result<Option<super::AttachmentPreview>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.attachment_epoch != epoch || self.init.document.id != *document_id {
            return;
        }
        self.finish_attachment_import(epoch);
        if self.is_remotely_deleted() {
            self.attachment_import.pending_insert = None;
            cx.notify();
            return;
        }
        match result {
            Ok(Some(preview)) => {
                if self.can_mutate_document() {
                    self.insert_attachments(vec![preview], None, cx);
                } else {
                    self.retain_pending_attachments(epoch, vec![preview]);
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.message = error;
            }
        }
        cx.notify();
    }

    pub(super) fn paste_image(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        if !self.can_mutate_document() {
            return;
        }
        if self.is_attachment_importing() {
            self.message =
                "Wait for the current attachment import before pasting another image.".into();
            return;
        }
        let Some(service) = self.attachment_service.clone() else {
            self.message = "Configure the active vault before importing attachments.".into();
            return;
        };
        let epoch = self.attachment_epoch;
        let document_id = self.init.document.id.clone();
        self.begin_attachment_import(epoch);
        let session = self.init.session_id.clone();
        let job = cx.background_executor().spawn(async move {
            let extension = image
                .format
                .mime_type()
                .split('/')
                .nth(1)
                .unwrap_or("png")
                .replace("+xml", "");
            service
                .import_bytes(session, format!("pasted-image.{extension}"), image.bytes)
                .await
        });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.attachment_epoch != epoch || this.init.document.id != document_id {
                    return;
                }
                this.finish_attachment_import(epoch);
                if this.is_remotely_deleted() {
                    this.attachment_import.pending_insert = None;
                    cx.notify();
                    return;
                }
                match result {
                    Ok(preview) => {
                        if this.can_mutate_document() {
                            this.insert_attachments(vec![preview], None, cx);
                        } else {
                            this.retain_pending_attachments(epoch, vec![preview]);
                        }
                    }
                    Err(error) => {
                        this.message = error;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cache_attachment_preview(
        &mut self,
        id: String,
        generation: u64,
        result: Result<super::AttachmentPreview, super::AttachmentPreviewError>,
    ) {
        if self
            .attachment_previews
            .get(&id)
            .is_some_and(|existing| existing.generation > generation)
        {
            return;
        }
        if self.attachment_previews.len() >= 128 {
            self.attachment_previews.clear();
        }
        self.attachment_previews
            .insert(id, CachedAttachmentPreview { generation, result });
    }

    pub(crate) fn insert_pending_attachment(&mut self, cx: &mut Context<Self>) {
        if !self.can_mutate_document() {
            return;
        }
        let previews = self.pending_attachment_previews().to_vec();
        if previews.is_empty() {
            return;
        }
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = model.transaction(|model| {
            previews.iter().try_for_each(|preview| {
                let (kind, attrs) = attachment_node(preview);
                model.insert_block_atom(kind, attrs)
            })
        });
        if result.is_ok() {
            self.attachment_import.pending_insert = None;
            self.back_up_new_attachments(&previews, cx);
        }
        self.edited(before, result, cx);
    }

    fn open_attachment_file(&mut self, path: Arc<std::path::PathBuf>, cx: &mut Context<Self>) {
        let job = cx.background_executor().spawn(async move {
            crate::platform::os::open(path.as_ref()).map_err(|error| error.to_string())
        });
        cx.spawn(async move |entity, cx| {
            if let Err(error) = job.await {
                let _ = entity.update(cx, |this, cx| {
                    this.message = error;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn attachment_cloud_backup_control(
        &mut self,
        doc_id: String,
        node_id: u64,
        backup: &super::AttachmentCloudBackup,
        colors: crate::ui::theme::Theme,
        overlay: bool,
        interactive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let pending = self.attachment_backup_pending.contains(&doc_id);
        let status = match backup.status() {
            super::AttachmentBackupStatus::LocalOnly if pending => {
                super::AttachmentBackupStatus::Syncing
            }
            status => status,
        };
        let retry_upload = backup.enabled
            && status == super::AttachmentBackupStatus::Failed
            && self.can_enable_cloud_backup(cx);
        let show_label = status != super::AttachmentBackupStatus::BackedUp;
        let (icon_path, icon_color, status_label) = match status {
            super::AttachmentBackupStatus::BackedUp => (
                "catalog/CloudIcon.svg",
                colors.muted_foreground,
                crate::i18n::t("Synced", cx),
            ),
            super::AttachmentBackupStatus::Syncing => (
                "product/RefreshIcon.svg",
                gpui::Hsla::from(gpui::rgb(0x3b82f6)),
                crate::i18n::t("Syncing...", cx),
            ),
            super::AttachmentBackupStatus::Removing => (
                "product/RefreshIcon.svg",
                colors.muted_foreground,
                crate::i18n::t("Removing…", cx),
            ),
            super::AttachmentBackupStatus::Failed => (
                "product/AlertCircleIcon.svg",
                colors.alert_foreground,
                if backup.removal_failed() {
                    crate::i18n::t("Removal failed", cx)
                } else {
                    crate::i18n::t("Backup failed", cx)
                },
            ),
            super::AttachmentBackupStatus::LocalOnly => (
                "product/CloudOffIcon.svg",
                colors.muted_foreground,
                crate::i18n::t("Local only", cx),
            ),
        };
        if !interactive {
            return div()
                .id(("attachment-cloud-backup", node_id))
                .a11y_text(status_label)
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .px(px(if show_label { 10. } else { 6. }))
                .py(px(3.))
                .rounded(crate::ui::theme::radius::FULL)
                .border_1()
                .border_color(colors.border)
                .bg(if overlay {
                    colors.card.opacity(0.95)
                } else {
                    colors.card
                })
                .when(overlay, |view| view.shadow_sm())
                .text_xs()
                .text_color(colors.muted_foreground)
                .child(
                    gpui::svg()
                        .path(icon_path)
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(icon_color),
                )
                .when(show_label, |view| view.child(status_label))
                .into_any_element();
        }
        let focus = self.attachment_backup_focus(node_id, cx);
        self.rendered_attachment_backup_controls
            .borrow_mut()
            .insert(node_id);
        let focused = focus.is_focused(window);
        let retrying_removal = backup.removal_failed();
        let action_label = if retry_upload {
            crate::i18n::t("Retry", cx)
        } else if backup.enabled || retrying_removal {
            crate::i18n::t("Remove attachment from cloud backup", cx)
        } else {
            crate::i18n::t("Back up attachment to cloud", cx)
        };
        let next_enabled = retry_upload || !(backup.enabled || retrying_removal);
        let catalog_id = backup.catalog_id.clone();
        let doc_id_press = doc_id.clone();
        let catalog_id_press = catalog_id.clone();
        let doc_id_key = doc_id.clone();
        let catalog_id_key = catalog_id.clone();
        let click_focus = focus.clone();
        let tooltip_text: SharedString = action_label.into();

        div()
            .id(("attachment-cloud-backup", node_id))
            .track_focus(&focus)
            .when_else(
                retrying_removal || retry_upload,
                |view| view.a11y_button(action_label),
                |view| view.a11y_switch(action_label, backup.enabled),
            )
            .a11y_disabled(pending)
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px(px(if show_label { 10. } else { 6. }))
            .py(px(3.))
            .rounded(crate::ui::theme::radius::FULL)
            .border_1()
            .border_color(if focused { colors.ring } else { colors.border })
            .bg(if focused {
                colors.accent
            } else if overlay {
                colors.card.opacity(0.95)
            } else {
                colors.card
            })
            .when(overlay, |view| view.shadow_sm())
            .text_xs()
            .text_color(if backup.enabled {
                colors.foreground
            } else {
                colors.muted_foreground
            })
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    let modifiers = event.keystroke.modifiers;
                    if matches!(key, "space" | "enter")
                        && !modifiers.control
                        && !modifiers.alt
                        && !modifiers.platform
                    {
                        cx.stop_propagation();
                        if !pending {
                            this.toggle_attachment_cloud_backup(
                                doc_id_key.clone(),
                                catalog_id_key.clone(),
                                next_enabled,
                                cx,
                            );
                        }
                    } else if key == "tab"
                        && !modifiers.control
                        && !modifiers.alt
                        && !modifiers.platform
                    {
                        if !this.focus_adjacent_attachment_backup(
                            node_id,
                            !modifiers.shift,
                            window,
                            cx,
                        ) {
                            if modifiers.shift {
                                window.focus_prev(cx);
                            } else {
                                window.focus_next(cx);
                            }
                            this.reveal_focused_attachment_backup(window);
                        }
                        cx.stop_propagation();
                    } else if key == "escape" {
                        this.pending_attachment_backup_focus = None;
                        this.focus.focus(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .when_else(
                pending,
                |view| view.opacity(0.5),
                |view| {
                    view.cursor_pointer()
                        .hover(move |style| style.bg(colors.accent))
                        .a11y_press(cx, move |this, _, cx| {
                            this.toggle_attachment_cloud_backup(
                                doc_id_press.clone(),
                                catalog_id_press.clone(),
                                next_enabled,
                                cx,
                            );
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                click_focus.focus(window, cx);
                                this.dragging = false;
                                cx.stop_propagation();
                                this.toggle_attachment_cloud_backup(
                                    doc_id.clone(),
                                    catalog_id.clone(),
                                    next_enabled,
                                    cx,
                                );
                            }),
                        )
                },
            )
            .tooltip(move |window, cx| {
                let colors = theme(window);
                let label = tooltip_text.clone();
                cx.new(move |_| AttachmentTooltip { label, colors }).into()
            })
            .child(
                gpui::svg()
                    .path(icon_path)
                    .size(px(13.))
                    .flex_shrink_0()
                    .text_color(icon_color),
            )
            .when(show_label, |view| view.child(status_label))
            .into_any_element()
    }

    fn attachment_remove_control(
        &self,
        start: usize,
        id: u64,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(("remove-attachment", id))
            .text_sm()
            .cursor_pointer()
            .when(!self.read_only, |view| {
                view.child("Remove")
                    .a11y_button("Remove attachment")
                    .a11y_press(cx, move |this, _, cx| {
                        if let Some(model) = &mut this.model {
                            let before = model.revision;
                            let result = model.remove_block_atom(start, id);
                            this.edited(before, result, cx);
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(model) = &mut this.model {
                                let before = model.revision;
                                let result = model.remove_block_atom(start, id);
                                this.edited(before, result, cx);
                            }
                            this.dragging = false;
                            cx.stop_propagation();
                        }),
                    )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_image(
        &mut self,
        node: &super::document::NodeRef,
        start: usize,
        style: &BlockStyle,
        place: RowPlace,
        source: gpui::ImageSource,
        backup: Option<(String, super::AttachmentCloudBackup)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = theme(window);
        let id = node.id;
        let hovered = self.hovered_image == Some(id);
        let selected = self
            .selected_image
            .is_some_and(|(_, selected)| selected == id);
        let container_max = self.image_container_widths.get(&id).copied();
        let draft =
            self.resize.as_ref().filter(|resize| resize.id == id).map(
                |resize| match container_max {
                    Some(max) if max > px(0.) => resize.width.min(max),
                    _ => resize.width,
                },
            );
        let controls = !self.read_only
            && self.backend != EditorBackend::External
            && (hovered || selected || draft.is_some());
        let backup_overlay = backup.and_then(|(doc_id, backup)| {
            self.show_cloud_backup_status(&backup, cx).then(|| {
                let interactive = self.can_toggle_cloud_backup_for(&backup, cx);
                self.attachment_cloud_backup_control(
                    doc_id,
                    id,
                    &backup,
                    colors,
                    true,
                    interactive,
                    window,
                    cx,
                )
            })
        });
        let percent = parse_image_metadata(node).editor_width;
        let natural = match &source {
            gpui::ImageSource::Resource(resource) => {
                window.use_asset::<gpui::ImgResourceLoader>(resource, cx)
            }
            _ => None,
        }
        .and_then(Result::ok)
        .map(|image| image.size(0))
        .filter(|size| size.width.0 > 0 && size.height.0 > 0);
        let aspect_ratio = natural.map(|size| size.width.0 as f32 / size.height.0 as f32);
        let a11y_label = image_accessible_label(node);
        let drag = self
            .block_drag(start, id, a11y_label.clone().into())
            .filter(|_| self.resize.is_none());
        let inset = place.inset();
        let indent = style.indent() as f32;
        let entity = cx.entity();
        let container_entity = entity.clone();
        let handle = |left: bool, cx: &mut Context<Self>| {
            div()
                .id(("image-resize", id * 2 + u64::from(left)))
                .a11y_button(if left {
                    "Resize image from left"
                } else {
                    "Resize image from right"
                })
                .absolute()
                .top(gpui::relative(0.5))
                .mt(px(-28.))
                .when(left, |view| view.left(px(4.)))
                .when(!left, |view| view.right(px(4.)))
                .h(px(56.))
                .w(px(16.))
                .rounded(crate::ui::theme::radius::FULL)
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(colors.border)
                .bg(colors.card.opacity(0.95))
                .shadow_sm()
                .cursor(gpui::CursorStyle::ResizeLeftRight)
                .child(
                    div()
                        .h(px(32.))
                        .w(px(4.))
                        .rounded(crate::ui::theme::radius::FULL)
                        .bg(colors.muted_foreground),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                        let max = this
                            .image_container_widths
                            .get(&id)
                            .copied()
                            .filter(|w| *w > px(0.))
                            .or_else(|| {
                                this.viewport.map(|viewport| {
                                    (viewport.size.width - px(inset * 2. + indent)).max(px(1.))
                                })
                            })
                            .unwrap_or(px(400.));
                        let initial = this
                            .image_widths
                            .get(&id)
                            .copied()
                            .unwrap_or(px(120.))
                            .min(max);
                        this.resize = Some(ImageResize {
                            id,
                            start,
                            left,
                            origin: event.position.x,
                            initial,
                            max,
                            width: initial,
                        });
                        this.dragging = false;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
        };
        div()
            .relative()
            .w_full()
            .min_w_0()
            .pl(px(inset + indent))
            .pr(px(inset))
            .py_1()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        container_entity.update(cx, |this, _| {
                            let inner_width =
                                (bounds.size.width - px(inset * 2. + indent)).max(px(1.));
                            this.image_container_widths.insert(id, inner_width);
                            this.image_bounds.insert(id, (start, bounds));
                        })
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full()
                .top_0()
                .left_0(),
            )
            .child(
                div()
                    .id(("image", id))
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .role(gpui::Role::Image)
                    .aria_label(a11y_label)
                    .aria_selected(selected)
                    .relative()
                    .max_w_full()
                    .map(|view| match (draft, percent, natural) {
                        (Some(width), _, _) => view.w(width),
                        (None, Some(percent), _) => view.w(gpui::relative((percent / 100.) as f32)),
                        (None, None, Some(size)) => view.w(px(size.width.0 as f32)),
                        (None, None, None) => view.w_full(),
                    })
                    .when_some(aspect_ratio, |view, ratio| view.aspect_ratio(ratio))
                    .when_some(drag, |view, drag| {
                        view.on_drag(drag, Self::start_block_drag(cx))
                    })
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered {
                            Some(id)
                        } else {
                            this.hovered_image.filter(|current| *current != id)
                        };
                        if this.hovered_image != next {
                            this.hovered_image = next;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.selected_image = Some((start, id));
                            this.close_link_editor(window, cx);
                            this.focus.focus(window, cx);
                            this.dragging = false;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(
                        gpui::img(source)
                            .size_full()
                            .rounded(crate::ui::theme::radius::MD)
                            .corner_smoothing(0.)
                            .bg(colors.card)
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .when(hovered || selected, |view| {
                        view.child(
                            div()
                                .absolute()
                                .top(px(-3.))
                                .left(px(-3.))
                                .right(px(-3.))
                                .bottom(px(-3.))
                                .rounded(crate::ui::theme::radius::LG)
                                .border_1()
                                .border_color(if selected {
                                    colors.foreground.opacity(0.55)
                                } else {
                                    colors.border
                                }),
                        )
                    })
                    .when(controls, |view| {
                        view.child(handle(true, cx)).child(handle(false, cx))
                    })
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                entity.update(cx, |this, _| {
                                    this.image_widths.insert(id, bounds.size.width);
                                })
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when_some(backup_overlay, |view, control| {
                        view.child(div().absolute().top(px(8.)).right(px(8.)).child(control))
                    }),
            )
            .into_any_element()
    }

    fn render_attachment(
        &mut self,
        node: &super::document::NodeRef,
        start: usize,
        style: &BlockStyle,
        place: RowPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !matches!(node.kind(), "image" | "fileAttachment") {
            return None;
        }
        let local_attachment_id = node
            .attr("attachmentId")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty());
        let shared_attachment_id = node
            .attr("sharedAttachmentId")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty());
        let has_attachment_id = local_attachment_id.is_some() || shared_attachment_id.is_some();
        if node.kind() == "image"
            && !has_attachment_id
            && let Some(src) = node
                .attr("src")
                .and_then(serde_json::Value::as_str)
                .filter(|src| clipboard::openable_link(src))
        {
            let source = gpui::ImageSource::from(src.to_owned());
            return Some(self.render_image(node, start, style, place, source, None, window, cx));
        }
        let is_local_owner = local_attachment_id.is_some() && shared_attachment_id.is_none();
        let id = shared_attachment_id.or(local_attachment_id)?.to_owned();
        let current_generation = self.attachment_generation();
        let needs_resolve = match self.attachment_previews.get(&id) {
            Some(cached) => cached.generation < current_generation,
            None => true,
        };
        if needs_resolve {
            self.request_attachment_preview(id.clone(), false, cx);
        }
        match self
            .attachment_previews
            .get(&id)
            .map(|cached| &cached.result)
        {
            Some(Ok(preview)) if node.kind() == "image" && preview.mime.starts_with("image/") => {
                let source = gpui::ImageSource::from(preview.path.as_ref().clone());
                let backup = is_local_owner
                    .then(|| preview.backup.clone().map(|backup| (id.clone(), backup)))
                    .flatten();
                Some(self.render_image(node, start, style, place, source, backup, window, cx))
            }
            Some(Ok(preview)) => {
                let colors = theme(window);
                let path = preview.path.clone();
                let image = preview.mime.starts_with("image/");
                let name = preview.name.clone();
                let size = preview.size;
                let backup = is_local_owner.then(|| preview.backup.clone()).flatten();
                let drag = self.block_drag(start, node.id, name.clone().into());
                let backup_control = backup
                    .filter(|backup| self.show_cloud_backup_status(backup, cx))
                    .map(|backup| {
                        let interactive = self.can_toggle_cloud_backup_for(&backup, cx);
                        self.attachment_cloud_backup_control(
                            id.clone(),
                            node.id,
                            &backup,
                            colors,
                            false,
                            interactive,
                            window,
                            cx,
                        )
                    });
                let image_path = path.as_ref().clone();
                Some(
                    div()
                        .id(("attachment", node.id))
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .my_1()
                        .rounded(crate::ui::theme::radius::LG)
                        .border_1()
                        .px_3()
                        .py(px(10.))
                        .flex()
                        .items_center()
                        .gap_3()
                        .cursor_pointer()
                        .when_some(drag, |view, drag| {
                            view.on_drag(drag, Self::start_block_drag(cx))
                        })
                        .a11y_button(format!("{}, {:.1} KB", name, size as f64 / 1024.))
                        .a11y_press(cx, {
                            let path = path.clone();
                            move |this, _, cx| this.open_attachment_file(path.clone(), cx)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_attachment_file(path.clone(), cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.dragging = false;
                                cx.stop_propagation();
                            }),
                        )
                        .when(image, |view| {
                            view.child(
                                gpui::img(image_path)
                                    .w(px(40.))
                                    .h(px(40.))
                                    .rounded(crate::ui::theme::radius::SM)
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                        })
                        .child(
                            div().min_w_0().flex_1().text_sm().child(name).child(
                                div()
                                    .text_xs()
                                    .child(format!("{:.1} KB", size as f64 / 1024.)),
                            ),
                        )
                        .when_some(backup_control, |view, control| view.child(control))
                        .child(self.attachment_remove_control(start, node.id, cx))
                        .into_any_element(),
                )
            }
            Some(Err(error)) => {
                let colors = theme(window);
                let message = error.message.clone();
                let backup = is_local_owner
                    .then(|| error.backup.clone())
                    .flatten()
                    .filter(|backup| backup.enabled || backup.backed_up);
                let backup_control = backup
                    .filter(|backup| self.show_cloud_backup_status(backup, cx))
                    .map(|backup| {
                        let interactive = self.can_toggle_cloud_backup_for(&backup, cx);
                        self.attachment_cloud_backup_control(
                            id.clone(),
                            node.id,
                            &backup,
                            colors,
                            false,
                            interactive,
                            window,
                            cx,
                        )
                    });
                Some(
                    div()
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .my_1()
                        .rounded(crate::ui::theme::radius::LG)
                        .border_1()
                        .px_3()
                        .py(px(10.))
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().min_w_0().flex_1().text_sm().child(message))
                        .when_some(backup_control, |view, control| view.child(control))
                        .child(self.attachment_remove_control(start, node.id, cx))
                        .into_any_element(),
                )
            }
            None => None,
        }
    }

    pub(super) fn copy(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(model) = &self.model else {
            return;
        };
        let document = model.document.clone();
        let selection = model.selection;
        let revision = model.revision;
        let source = self.init.document.id.0.clone();
        self.clipboard_generation += 1;
        let generation = self.clipboard_generation;
        let edit = cut.then(|| self.clipboard_edits.clone());
        let job = cx
            .background_executor()
            .spawn(async move { clipboard::copy(&document, selection, &source) });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |this, cx| {
                if generation != this.clipboard_generation {
                    return;
                }
                match result {
                    Ok(payload) => {
                        if cut {
                            if let Some(model) = &mut this.model {
                                if model.revision != revision || model.selection != selection {
                                    this.message =
                                        "Selection changed while copying; content was not cut."
                                            .into();
                                } else {
                                    let result = model.replace(selection.range(), "");
                                    let deleted = result.is_ok();
                                    this.edited(revision, result, cx);
                                    this.typed(Some(revision), cx);
                                    if deleted {
                                        cx.write_to_clipboard(
                                            ClipboardItem::new_string_with_metadata(
                                                payload.text,
                                                payload.metadata,
                                            ),
                                        );
                                    }
                                }
                            }
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string_with_metadata(
                                payload.text,
                                payload.metadata,
                            ));
                        }
                    }
                    Err(error) => this.message = error,
                }
                cx.notify();
            });
            drop(edit);
        })
        .detach();
    }

    pub(super) fn paste(
        &mut self,
        text: String,
        metadata: Option<String>,
        rich: bool,
        cx: &mut Context<Self>,
    ) {
        enum Prepared {
            Code(String),
            Slice(Document, bool),
            Link(String),
        }
        let Some(model) = &self.model else {
            return;
        };
        let revision = model.revision;
        let selection = model.selection;
        let source = model.document.original.clone();
        self.clipboard_generation += 1;
        let generation = self.clipboard_generation;
        let edit = self.clipboard_edits.clone();
        let code = model
            .document
            .resolve(selection.head)
            .is_ok_and(|resolved| resolved.node.kind() == "codeBlock");
        let snapshot = (rich && metadata.is_none() && !model.read_only && !model.composing())
            .then(|| model.document.clone());
        let destination = self.init.document.id.0.clone();
        let job = cx.background_executor().spawn(async move {
            if code {
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                if text.len() > 1024 * 1024 { return Err("Paste exceeds the 1 MiB transaction limit".into()); }
                return Ok(Prepared::Code(text));
            }
            let address = snapshot.and_then(|document| {
                let address = clipboard::web_address(&text)?;
                clipboard::label_selected(&document, selection.range()).then_some(address)
            });
            let mut mail_links = false;
            let slice = || {
                if let Some(metadata) = metadata { return clipboard::parse_slice(&metadata, &destination); }
                if rich
                    && let Ok(mut clipboard) = arboard::Clipboard::new()
                    && clipboard.get_text().is_ok_and(|current| current == text)
                    && let Ok(html) = clipboard.get().html()
                {
                    let (document, mail) = super::html::parse_with_mail_links(&html)?;
                    mail_links = mail;
                    return Ok((document, true));
                }
                if text.len() > 1024 * 1024 { return Err("Paste exceeds the 1 MiB transaction limit".into()); }
                let content: Vec<_> = text.split('\n').map(|line| serde_json::json!({
                    "type": "paragraph", "content": if line.is_empty() { Vec::new() }
                    else { vec![serde_json::json!({"type": "text", "text": line.trim_end_matches('\r')})] }
                })).collect();
                Document::parse(serde_json::json!({"type":"doc","content":content}).to_string().into()).map(|document| (document, true))
            };
            slice().map(|(fragment, open)| match address {
                Some(address) if !mail_links && clipboard::shows_only_address(&fragment, &address) => Prepared::Link(address),
                _ => Prepared::Slice(fragment, open),
            })
        });
        cx.spawn(async move |entity, cx| {
            let prepared = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.clipboard_generation != generation { return; }
                let Some(model) = &mut this.model else { return; };
                if model.revision != revision || model.selection != selection || !Arc::ptr_eq(&model.document.original, &source) {
                    this.message = "Selection changed while preparing paste. Paste again at the desired position.".into();
                    cx.notify(); return;
                }
                let result = prepared.and_then(|prepared| match prepared {
                    Prepared::Code(text) => model.replace(selection.range(), &text),
                    Prepared::Slice(fragment, open) => model.insert_slice(fragment, open),
                    Prepared::Link(address) => model.transaction(|model| model.set_link(&address)),
                });
                this.edited(revision, result, cx);
                this.typed(Some(revision), cx);
            });
            drop(edit);
        }).detach();
    }

    fn fetch_conflict(&mut self, generation: u64, cx: &mut Context<Self>) {
        let load =
            super::services::stored(self.context.runtime.clone(), self.init.document.clone());
        cx.spawn(async move |entity, cx| {
            let result = load.await;
            let _ = entity.update(cx, |this, cx| {
                if this.external_generation != generation {
                    return;
                }
                if !matches!(
                    this.lifecycle,
                    DocumentLifecycle::Loaded(SyncState::SaveConflict {
                        generation: current,
                        ..
                    }) if current == generation
                ) {
                    return;
                }
                match result {
                    Ok(DocumentWatchEvent::Present(snapshot))
                        if this.first_store != FirstStore::Settled
                            && this.resend_first_draft(&snapshot, cx) => {}
                    Ok(DocumentWatchEvent::Present(snapshot)) => {
                        this.enter(SyncState::SaveConflict {
                            generation,
                            remote: ConflictRemote::Ready(ExternalRevision {
                                generation,
                                snapshot,
                            }),
                        });
                        this.message.clear();
                    }
                    Ok(DocumentWatchEvent::Absent { .. })
                        if this.first_store == FirstStore::Missing
                            && this
                                .journal
                                .as_ref()
                                .is_some_and(SaveJournal::reopen_conflict_for_retry) =>
                    {
                        this.enter(SyncState::SaveError { external: None });
                        this.warn_not_saved(&ServiceError::Conflict, cx);
                    }
                    Ok(DocumentWatchEvent::Absent { observed_seq }) => {
                        if this.init.document.is_unsaved()
                            && !this.journal_saved_before(observed_seq)
                            && this
                                .journal
                                .as_ref()
                                .is_some_and(SaveJournal::reopen_unsaved_conflict_for_retry)
                        {
                            this.enter(SyncState::SaveError { external: None });
                            this.warn(
                                "Unsaved changes: Competing note was removed. Draft retained; retry save to create this note.",
                            );
                        } else {
                            this.mark_remotely_deleted(observed_seq, cx);
                        }
                    }
                    Err(_) => {
                        tracing::warn!("the conflicting version was not read");
                        this.enter(SyncState::SaveConflict {
                            generation,
                            remote: ConflictRemote::LoadFailed,
                        });
                        this.warn("Draft retained. Cannot load the conflicting revision.");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn merge_external(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(journal), Some(external)) = (
            &self.model,
            &self.journal,
            self.mergeable_external().cloned(),
        ) else {
            return;
        };
        if model.composing() || model.read_only || self.read_only {
            self.warn("Finish composition and enable editing before merging");
            cx.notify();
            return;
        }
        let revision = model.revision;
        let selection = model.selection;
        let generation = external.generation;
        let remote = external.snapshot;
        let local = model.document.clone();
        let original = local.original.clone();
        let ancestor = journal.base();
        let base = if ancestor.body_format.as_ref() == "prosemirror_json" {
            normalize_stored_prosemirror(ancestor.body.clone())
        } else {
            ancestor.body.clone()
        };
        let remote_body = if remote.body_format.as_ref() == "prosemirror_json" {
            normalize_stored_prosemirror(remote.body.clone())
        } else {
            remote.body.clone()
        };
        let job = cx.background_executor().spawn(async move {
            let base: serde_json::Value = serde_json::from_str(&base).map_err(|error| error.to_string())?;
            let remote: serde_json::Value = serde_json::from_str(&remote_body).map_err(|error| error.to_string())?;
            let local = local.root.value();
            for value in [&base, &remote, &local] {
                if value["content"].as_array().is_none_or(|blocks| blocks.len() > 2000) {
                    return Err("Automatic merge is limited to 2000 blocks. Draft and remote revision retained.".into());
                }
            }
            let outcome = anlg_tiptap::merge::merge_documents(&base, &local, &remote, anlg_tiptap::merge::MergeSide::Local).ok_or("Cannot merge this document shape")?;
            if !outcome.conflicts.is_empty() {
                return Err(format!("{} overlapping block conflicts require manual resolution. Both revisions retained.", outcome.conflicts.len()));
            }
            let mut document = Document::parse(outcome.doc.to_string().into())?;
            document.ensure_image_trailing_paragraphs();
            Ok(document)
        });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.external_generation != generation
                    || this
                        .mergeable_external()
                        .is_none_or(|current| current.generation != generation)
                {
                    return;
                }
                if this.read_only
                    || this.is_remotely_deleted()
                    || this
                        .model
                        .as_ref()
                        .is_none_or(|model| {
                            model.revision != revision
                                || !Arc::ptr_eq(&model.document.original, &original)
                                || model.composing()
                                || model.read_only
                        })
                {
                    this.warn("Draft changed during merge. Retry merge when typing has stopped.");
                    cx.notify();
                    return;
                }
                match result {
                    Ok(document) => {
                        let next = revision + 1;
                        match this.journal.as_ref().map(|journal| {
                            journal.apply_merge(
                                &ancestor,
                                remote.clone(),
                                revision,
                                next,
                                document.clone(),
                            )
                        }) {
                            Some(ApplyMergeOutcome::Applied) => {
                                let was_dirty = this.is_dirty();
                                let mut model = EditorModel::new(document);
                                model.revision = next;
                                model.read_only = this.read_only;
                                if model.document.resolve(selection.head).is_ok()
                                    && model.document.resolve(selection.anchor).is_ok()
                                {
                                    model.select(selection);
                                }
                                this.list_count = model.document.root.children.render_blocks();
                                this.model = Some(model);
                                this.slash = None;
                                this.brief_preview_base_model = None;
                                this.reset_list(cx);
                                this.adopt_document_snapshot(remote);
                                this.pending_composition_publish = false;
                                this.enter(SyncState::Dirty { external: None });
                                this.projection.clear();
                                this.invalidate_spellcheck();
                                this.record_share_source_edit(cx);
                                this.warn("Nonoverlapping changes merged; saving. Undo history reset after merge.");
                                if !was_dirty {
                                    cx.emit(EditorEvent::Dirty {
                                        session_id: this.init.session_id.clone(),
                                        dirty: true,
                                    });
                                }
                            }
                            Some(ApplyMergeOutcome::Busy) => {
                                this.warn(ServiceError::Busy.to_string());
                            }
                            Some(ApplyMergeOutcome::StaleBase) => {
                                this.warn(
                                    "The saved base changed during merge. Both drafts retained; retry merge.",
                                );
                            }
                            None => {
                                this.warn(ServiceError::Closed.to_string());
                            }
                        }
                    }
                    Err(error) => this.message = error,
                }
                cx.notify();
            });
        }).detach();
    }

    fn enter(&mut self, next: SyncState) {
        let conflicts = matches!(next, SyncState::SaveConflict { .. });
        if matches!(
            next,
            SyncState::SaveConflict {
                remote: ConflictRemote::Ready(_),
                ..
            }
        ) {
            self.first_store = FirstStore::Settled;
        }
        let previous = self.lifecycle.advance(DocumentLifecycle::Loaded(next));
        if conflicts
            && !matches!(
                previous,
                DocumentLifecycle::Loaded(SyncState::SaveConflict { .. })
            )
        {
            self.newest_conflict = SAVE_CONFLICTS.fetch_add(1, Ordering::Relaxed);
        }
        if !matches!(
            self.lifecycle,
            DocumentLifecycle::Loaded(SyncState::SaveError { .. })
        ) && let Some(warning) = self.unsaved_warning.take()
        {
            self.clear_banner(&warning.shown);
        }
        let retired = match (previous, &self.lifecycle) {
            (
                DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { .. }),
                DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { .. }),
            ) => return,
            (DocumentLifecycle::Loaded(SyncState::RemotelyDeleted { .. }), _) => {
                REMOTELY_DELETED_MESSAGE
            }
            (
                DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(_)),
                DocumentLifecycle::Loaded(SyncState::Clean),
            ) => EXTERNAL_AVAILABLE_MESSAGE,
            _ => return,
        };
        self.clear_banner(retired);
    }

    pub(super) fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.warn_as(message.clone(), message);
    }

    fn warn_as(&mut self, shown: String, spoken: impl Into<SharedString>) {
        self.show_warning(SaveWarning {
            shown,
            spoken: spoken.into(),
            locale: crate::i18n::SOURCE_LOCALE,
            announce: true,
        });
    }

    fn show_warning(&mut self, warning: SaveWarning) {
        if self.message != warning.shown {
            self.save_warnings += 1;
            self.message = warning.shown.clone();
        }
        self.save_warning = Some(warning);
    }

    fn restore_message(&mut self) {
        if let Some(warning) = self.unsaved_warning.clone() {
            self.show_warning(warning);
        } else if !self.watch_stopped {
            self.message.clear();
        } else if !self.is_watch_stopped_message() {
            self.warn_watch_stopped("");
        }
    }

    fn warn_watch_stopped(&mut self, error: &str) {
        self.warn_as(
            format!("{WATCH_STOPPED_PREFIX} {error}"),
            WATCH_STOPPED_MESSAGE,
        );
    }

    fn warn_not_saved(&mut self, error: &ServiceError, cx: &App) {
        let (message, locale) = crate::i18n::unsaved_text_error(error, cx);
        let retried = std::mem::take(&mut self.announce_retry);
        let announce = retried || self.first_store != FirstStore::Missing;
        let warning = SaveWarning {
            spoken: message.clone().into(),
            shown: message,
            locale,
            announce,
        };
        self.unsaved_warning = Some(warning.clone());
        self.show_warning(warning);
    }

    fn warn_nested_too_deeply(&mut self, cx: &App) {
        let refusal = crate::i18n::t_resolved(crate::i18n::NESTED_TOO_DEEPLY, cx);
        self.message.clear();
        self.show_warning(SaveWarning {
            shown: refusal.text.into(),
            spoken: refusal.text.into(),
            locale: refusal.locale,
            announce: true,
        });
    }

    fn is_nested_too_deeply_message(&self) -> bool {
        self.save_warning.as_ref().is_some_and(|warning| {
            warning.shown == self.message
                && warning.shown
                    == crate::i18n::t_for(warning.locale, crate::i18n::NESTED_TOO_DEEPLY)
        })
    }

    fn clear_banner(&mut self, banner: &str) {
        if self.message == banner {
            self.message.clear();
        }
    }

    pub(crate) fn resume_watch(&self) {
        self.watch_resume.notify_one();
    }

    fn clear_watch_stopped(&mut self) {
        if let DocumentLifecycle::Loading { watch_error, .. } = &mut self.lifecycle {
            *watch_error = None;
        }
        self.watch_stopped = false;
        if self.is_watch_stopped_message() {
            self.message.clear();
            if self.mergeable_external().is_some() {
                self.set_external_available_message();
            }
        }
    }

    pub(crate) fn is_watch_stopped_message(&self) -> bool {
        self.message.starts_with(WATCH_STOPPED_PREFIX)
    }

    pub(crate) fn may_hold_only_copy(&self) -> bool {
        self.is_dirty()
            || self.model.is_some() && (self.watch_stopped || self.is_remotely_deleted())
    }

    fn shows_message(&self) -> bool {
        !self.message.is_empty() && (self.model.is_some() || !self.is_watch_stopped_message())
    }

    fn set_external_available_message(&mut self) {
        if !self.is_watch_stopped_message() {
            self.warn(EXTERNAL_AVAILABLE_MESSAGE);
        }
    }

    fn next_external_generation(&mut self) -> u64 {
        self.in_flight_external_reload = None;
        self.external_generation += 1;
        self.external_generation
    }

    fn active_clean_reload(&self) -> Option<&ExternalRevision> {
        self.in_flight_external_reload
            .as_ref()
            .filter(|active| active.generation == self.external_generation)
    }

    fn defers_external_revision(&self) -> bool {
        (self.focused
            && !(self.takes_remote_when_blank
                && self.is_pristine()
                && self
                    .model
                    .as_ref()
                    .is_some_and(|model| !model.has_history())))
            || self.is_dirty()
            || self.link_input.is_some()
            || self.model.as_ref().is_some_and(EditorModel::composing)
    }

    fn can_append_move(&self, snapshot: &DocumentSnapshot, cx: &App) -> bool {
        !self.is_dirty()
            && self.brief_preview_base_model.is_none()
            && self.link_input.is_none()
            && self.text_menu.is_none()
            && !NativeMenu::active(cx)
            && Rc::strong_count(&self.clipboard_edits) == 1
            && self.model.as_ref().is_some_and(|model| !model.composing())
            && self
                .journal
                .as_ref()
                .is_some_and(|journal| journal.wrote_move(snapshot))
    }

    fn append_move(
        &mut self,
        document: &Document,
        snapshot: &DocumentSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(model), Some(journal)) = (&mut self.model, &self.journal) else {
            return false;
        };
        let Some(blocks) = model.blocks_appended_in(document) else {
            return false;
        };
        if !journal.adopt_move(snapshot.clone(), model.revision) {
            return false;
        }
        model.append_to_every_version(&blocks);
        let rows = self.list_count;
        self.list_count = model.document.root.children.render_blocks();
        let handles: Vec<_> = (rows..self.list_count)
            .map(|index| self.block_attachment_focus(index, cx))
            .collect();
        self.list.splice_focusable(rows..rows, handles);
        self.init.document = snapshot.clone();
        self.pending_composition_publish = false;
        self.enter(SyncState::Clean);
        cx.notify();
        true
    }

    fn set_deferred_external(&mut self, external: ExternalRevision) {
        match &mut self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::Clean | SyncState::ExternalUpdateDeferred(_)) => {
                self.enter(SyncState::ExternalUpdateDeferred(external));
            }
            DocumentLifecycle::Loaded(
                SyncState::Dirty { external: slot } | SyncState::SaveError { external: slot },
            ) => *slot = Some(external),
            _ => {}
        }
    }

    fn maybe_load_deferred_external(&mut self, cx: &mut Context<Self>) {
        if self.defers_external_revision() {
            return;
        }
        let snapshot = match &self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) => {
                ext.snapshot.clone()
            }
            _ => return,
        };
        self.load_clean_revision(snapshot, cx);
    }

    pub fn apply_external_revision(
        &mut self,
        snapshot: DocumentSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focused = self.focus.is_focused(window);
        self.remote_revision(snapshot, cx);
    }

    fn supersede_same_content_observation(
        &mut self,
        snapshot: DocumentSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        let updated = match &self.journal {
            Some(journal) => match journal.advance_base_observation(&snapshot) {
                Some(updated) => updated,
                None => return false,
            },
            None => snapshot.clone(),
        };
        self.next_external_generation();
        self.init.document = updated;
        let superseded = |ext: &ExternalRevision| {
            ext.snapshot.id == snapshot.id && !ext.snapshot.is_newer_than(&snapshot)
        };
        match &mut self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext))
                if superseded(ext) =>
            {
                self.enter(SyncState::Clean);
            }
            DocumentLifecycle::Loaded(SyncState::Dirty { external })
                if external.as_ref().is_some_and(superseded) =>
            {
                *external = None;
                self.clear_banner(EXTERNAL_AVAILABLE_MESSAGE);
            }
            DocumentLifecycle::Loaded(SyncState::SaveError { external })
                if external.as_ref().is_some_and(superseded) =>
            {
                *external = None;
            }
            _ => {}
        }
        cx.notify();
        true
    }

    pub fn remote_revision(&mut self, snapshot: DocumentSnapshot, cx: &mut Context<Self>) {
        if self.backend != EditorBackend::LocalJournal
            || snapshot.id != self.init.document.id
            || snapshot.session_id != self.init.session_id
        {
            return;
        }
        match &mut self.lifecycle {
            DocumentLifecycle::Loading { pending_watch, .. } => {
                match pending_watch {
                    Some(PendingWatchUpdate::Deleted {
                        observed_seq: del_seq,
                    }) => {
                        if !is_snapshot_newer_than_deletion(
                            &snapshot,
                            *del_seq,
                            &self.init.document,
                        ) || (self.init.document.observed_seq.is_some()
                            && !snapshot.is_newer_than(&self.init.document))
                        {
                            return;
                        }
                        *pending_watch = Some(PendingWatchUpdate::Revision(snapshot));
                        self.clear_banner(REMOTELY_DELETED_MESSAGE);
                        self.apply_read_only(cx);
                    }
                    Some(PendingWatchUpdate::Revision(existing)) => {
                        if !snapshot.is_newer_than(&self.init.document)
                            || !snapshot.is_newer_than(existing)
                        {
                            return;
                        }
                        *pending_watch = Some(PendingWatchUpdate::Revision(snapshot));
                    }
                    None => {
                        if !snapshot.is_newer_than(&self.init.document) {
                            return;
                        }
                        *pending_watch = Some(PendingWatchUpdate::Revision(snapshot));
                    }
                }
                return;
            }
            DocumentLifecycle::LoadFailed { .. } => return,
            DocumentLifecycle::Loaded(SyncState::RemotelyDeleted {
                dirty,
                observed_seq: del_seq,
            }) => {
                let dirty = *dirty;
                let del_seq = *del_seq;
                if !is_snapshot_newer_than_deletion(&snapshot, del_seq, &self.init.document)
                    || (self.init.document.observed_seq.is_some()
                        && !snapshot.is_newer_than(&self.init.document))
                {
                    return;
                }
                if !dirty {
                    self.enter(SyncState::Clean);
                    self.apply_read_only(cx);
                } else {
                    match self.journal.as_ref().map(SaveJournal::status) {
                        Some(JournalStatus::Conflicted) => {
                            let generation = self.next_external_generation();
                            self.enter(SyncState::SaveConflict {
                                generation,
                                remote: ConflictRemote::Ready(ExternalRevision {
                                    generation,
                                    snapshot,
                                }),
                            });
                            self.message.clear();
                            self.apply_read_only(cx);
                            return;
                        }
                        Some(JournalStatus::Failed) => {
                            self.enter(SyncState::SaveError { external: None });
                            self.warn_not_saved(&ServiceError::Conflict, cx);
                            self.apply_read_only(cx);
                        }
                        Some(JournalStatus::Clean { acknowledged }) => {
                            self.enter(SyncState::Dirty { external: None });
                            let handled_same = snapshot.same_revision_content(&self.init.document)
                                && self.supersede_same_content_observation(snapshot.clone(), cx);
                            if !handled_same {
                                let generation = self.next_external_generation();
                                self.enter(SyncState::Dirty {
                                    external: Some(ExternalRevision {
                                        generation,
                                        snapshot,
                                    }),
                                });
                                self.set_external_available_message();
                            }
                            if let Some(model) = &self.model
                                && model.revision > acknowledged
                                && !model.composing()
                            {
                                self.pending_composition_publish = true;
                            }
                            self.apply_read_only(cx);
                            return;
                        }
                        Some(JournalStatus::PendingOrSaving) | None => {
                            self.enter(SyncState::Dirty { external: None });
                            self.apply_read_only(cx);
                        }
                    }
                }
            }
            DocumentLifecycle::Loaded(_) => {
                if !snapshot.is_newer_than(&self.init.document) {
                    return;
                }
            }
        }
        if self.current_external().is_some_and(|existing| {
            existing.snapshot.id == snapshot.id && !snapshot.is_newer_than(&existing.snapshot)
        }) || self.active_clean_reload().is_some_and(|active| {
            active.snapshot.id == snapshot.id && !snapshot.is_newer_than(&active.snapshot)
        }) {
            return;
        }
        if !matches!(
            self.lifecycle,
            DocumentLifecycle::Loaded(SyncState::SaveConflict { .. })
        ) && snapshot.same_revision_content(&self.init.document)
        {
            if self.supersede_same_content_observation(snapshot.clone(), cx) {
                return;
            }
            if matches!(
                self.lifecycle,
                DocumentLifecycle::Loaded(SyncState::Clean | SyncState::ExternalUpdateDeferred(_))
            ) {
                let generation = self.next_external_generation();
                self.enter(SyncState::ExternalUpdateDeferred(ExternalRevision {
                    generation,
                    snapshot,
                }));
                self.set_external_available_message();
                cx.notify();
                return;
            }
        }
        match &mut self.lifecycle {
            DocumentLifecycle::Loaded(SyncState::SaveConflict { .. }) => {
                let generation = self.next_external_generation();
                self.enter(SyncState::SaveConflict {
                    generation,
                    remote: ConflictRemote::Ready(ExternalRevision {
                        generation,
                        snapshot,
                    }),
                });
                self.message.clear();
                cx.notify();
                return;
            }
            DocumentLifecycle::Loaded(
                sync @ (SyncState::SaveError { .. } | SyncState::Dirty { .. }),
            ) => {
                let dirty = matches!(sync, SyncState::Dirty { .. });
                let generation = self.next_external_generation();
                self.set_deferred_external(ExternalRevision {
                    generation,
                    snapshot,
                });
                if dirty {
                    self.set_external_available_message();
                }
                cx.notify();
                return;
            }
            DocumentLifecycle::Loaded(SyncState::Clean | SyncState::ExternalUpdateDeferred(_)) => {
                if self.defers_external_revision() && !self.can_append_move(&snapshot, cx) {
                    let generation = self.next_external_generation();
                    self.enter(SyncState::ExternalUpdateDeferred(ExternalRevision {
                        generation,
                        snapshot,
                    }));
                    self.set_external_available_message();
                    cx.notify();
                    return;
                }
            }
            _ => return,
        }
        self.load_clean_revision(snapshot, cx);
    }

    fn load_clean_revision(&mut self, snapshot: DocumentSnapshot, cx: &mut Context<Self>) {
        if snapshot.id != self.init.document.id || !snapshot.is_newer_than(&self.init.document) {
            if matches!(
                &self.lifecycle,
                DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext))
                    if ext.snapshot.id == self.init.document.id
                        && !ext.snapshot.is_newer_than(&self.init.document)
            ) {
                self.enter(SyncState::Clean);
                cx.notify();
            }
            return;
        }
        if self.active_clean_reload().is_some_and(|active| {
            active.snapshot.id == snapshot.id && !snapshot.is_newer_than(&active.snapshot)
        }) {
            return;
        }
        if snapshot.same_revision_content(&self.init.document) {
            if !self.supersede_same_content_observation(snapshot.clone(), cx) {
                let generation = self.next_external_generation();
                self.set_deferred_external(ExternalRevision {
                    generation,
                    snapshot,
                });
                cx.notify();
            }
            return;
        }
        let generation = self.next_external_generation();
        if snapshot.body_format.as_ref() != "prosemirror_json" {
            self.warn("Unsupported remote format retained; local document unchanged");
            self.set_deferred_external(ExternalRevision {
                generation,
                snapshot,
            });
            cx.notify();
            return;
        }
        let in_flight = ExternalRevision {
            generation,
            snapshot: snapshot.clone(),
        };
        self.in_flight_external_reload = Some(in_flight.clone());
        if let DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext)) =
            &mut self.lifecycle
            && (snapshot.is_newer_than(&ext.snapshot)
                || (ext.snapshot.same_revision_content(&snapshot)
                    && !ext.snapshot.is_newer_than(&snapshot)))
        {
            *ext = in_flight;
        }
        let body = normalize_stored_prosemirror(snapshot.body.clone());
        let (title, below) = (self.title.clone(), self.title_below_first_line);
        let job = cx.background_executor().spawn(async move {
            let title = Self::title_above(title, below, &body);
            let mut document = Document::parse_titled(body, title.as_deref())?;
            document.ensure_image_trailing_paragraphs();
            Ok(document)
        });
        cx.spawn(async move |entity, cx| {
            let parsed = job.await;
            let _ = entity.update(cx, |this, cx| {
                if this.external_generation != generation {
                    return;
                }
                this.in_flight_external_reload = None;
                if matches!(
                    this.lifecycle,
                    DocumentLifecycle::Loading { .. }
                        | DocumentLifecycle::LoadFailed { .. }
                        | DocumentLifecycle::Loaded(
                            SyncState::RemotelyDeleted { .. } | SyncState::SaveConflict { .. }
                        )
                ) {
                    return;
                }
                if snapshot.id != this.init.document.id
                    || !snapshot.is_newer_than(&this.init.document)
                {
                    if matches!(
                        &this.lifecycle,
                        DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext))
                            if ext.snapshot.id == this.init.document.id
                                && (!ext.snapshot.is_newer_than(&this.init.document)
                                    || ext.snapshot.same_revision_content(&this.init.document))
                    ) {
                        this.enter(SyncState::Clean);
                        cx.notify();
                    }
                    return;
                }
                if snapshot.same_revision_content(&this.init.document) {
                    if !this.supersede_same_content_observation(snapshot.clone(), cx) {
                        this.set_deferred_external(ExternalRevision {
                            generation,
                            snapshot,
                        });
                        cx.notify();
                    }
                    return;
                }
                if this.defers_external_revision() {
                    if this.can_append_move(&snapshot, cx)
                        && let Ok(document) = &parsed
                        && this.append_move(document, &snapshot, cx)
                    {
                        return;
                    }
                    this.set_deferred_external(ExternalRevision {
                        generation,
                        snapshot,
                    });
                    if matches!(
                        this.lifecycle,
                        DocumentLifecycle::Loaded(
                            SyncState::ExternalUpdateDeferred(_) | SyncState::Dirty { .. }
                        )
                    ) {
                        this.set_external_available_message();
                    }
                    cx.notify();
                    return;
                }
                match parsed {
                    Ok(document) => match this
                        .journal
                        .as_ref()
                        .map(|journal| journal.rebase_if_clean(snapshot.clone()))
                    {
                        Some(RebaseOutcome::Rebased) => {
                            this.close_text_menu();
                            this.invalidate_spellcheck();
                            this.list_count = document.root.children.render_blocks();
                            let mut model = EditorModel::new(document);
                            model.read_only = this.read_only;
                            this.model = Some(model);
                            this.brief_preview_base_model = None;
                            this.reset_list(cx);
                            this.init.document = snapshot;
                            this.pending_composition_publish = false;
                            this.projection.clear();
                            this.enter(SyncState::Clean);
                            this.restore_message();
                        }
                        Some(RebaseOutcome::Stale) => {
                            if matches!(
                                &this.lifecycle,
                                DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(ext))
                                    if ext.snapshot.id == snapshot.id
                                        && !ext.snapshot.is_newer_than(&snapshot)
                            ) {
                                this.enter(SyncState::Clean);
                            }
                        }
                        Some(RebaseOutcome::Dirty) | None => {
                            this.set_deferred_external(ExternalRevision {
                                generation,
                                snapshot,
                            });
                        }
                    },
                    Err(error) => {
                        this.message = error;
                        this.set_deferred_external(ExternalRevision {
                            generation,
                            snapshot,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn prune_projection(&mut self) {
        if self.projection.len() >= 128 && !self.layouts.is_empty() {
            let visible: HashSet<_> = self.layouts.keys().copied().collect();
            self.projection.retain(|_, block| {
                block.grid.is_some() || block.rows.iter().any(|row| visible.contains(&row.id))
            });
        }
    }

    fn cache_projection(&mut self, id: u64, projected: Arc<ProjectedBlock>) {
        if self.projection.len() >= 128 && !self.projection.contains_key(&id) {
            self.prune_projection();
            if self.projection.len() >= 256 {
                if !self.layouts.is_empty() {
                    let visible: HashSet<_> = self.layouts.keys().copied().collect();
                    self.projection
                        .retain(|_, block| block.rows.iter().any(|row| visible.contains(&row.id)));
                }
                if self.projection.len() >= 256 {
                    self.projection.retain(|_, block| block.grid.is_some());
                    if self.projection.len() >= 256 {
                        self.projection.clear();
                    }
                }
            }
        }
        self.projection.insert(id, projected);
    }

    fn block_layout(
        &self,
        model: &EditorModel,
        index: usize,
    ) -> Option<(super::document::NodeRef, usize, BlockStyle)> {
        let (node, start, mut style) = surface::block_layout(&model.document, index)?;
        if index == 1
            && self.title.is_some()
            && model.document.root.children.get(0).is_some_and(|first| {
                first.kind() == "heading" && surface::heading_level(first) == 1
            })
        {
            style.space = 0;
        }
        Some((node, start, style))
    }

    fn render_block(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if index >= self.list_count
            && let Some(footer) = &self.footer
        {
            return div()
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .child(footer.clone())
                .into_any_element();
        }
        if let DocumentLifecycle::LoadFailed { too_large } = self.lifecycle {
            return self.load_failed_reason(too_large, window, cx);
        }
        let Some((node, start, style, selection)) = self.model.as_ref().and_then(|model| {
            let (node, start, style) = self.block_layout(model, index)?;
            Some((node, start, style, model.selection))
        }) else {
            return div().into_any_element();
        };
        if let Some(preview) =
            self.render_attachment(&node, start, &style, RowPlace::Body, window, cx)
        {
            return preview;
        }
        let cached = self.projection.get(&node.id).cloned();
        let mut current = cached
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(&cached.source, &node) && cached.style == style);
        let selection_in_block = {
            let block_end = start + node.units();
            (start..block_end).contains(&selection.head)
                || (start..block_end).contains(&selection.anchor)
        };
        let sync_project = if selection_in_block {
            node.units() <= ACTIVE_SYNC_PROJECTION_MAX_UNITS
        } else {
            node.kind() != "table" && node.units() <= SYNC_PROJECTION_MAX_UNITS
        };
        let cached = if !current && sync_project {
            let projected = Arc::new(ProjectedBlock::with_layout(node.clone(), style.clone()));
            self.cache_projection(node.id, projected.clone());
            self.projecting.remove(&node.id);
            current = true;
            Some(projected)
        } else {
            if !current && self.projecting.len() < 8 && self.projecting.insert(node.id) {
                let id = node.id;
                let expected_source = node.clone();
                let expected_style = style.clone();
                let job = cx
                    .background_executor()
                    .spawn(async move { Arc::new(ProjectedBlock::with_layout(node, style)) });
                cx.spawn(async move |entity, cx| {
                    let projected = job.await;
                    let _ = entity.update(cx, |this, cx| {
                        this.projecting.remove(&id);
                        let still_matches = this
                            .model
                            .as_ref()
                            .and_then(|model| this.block_layout(model, index))
                            .is_some_and(|(current_node, _, current_style)| {
                                current_node.id == id
                                    && Arc::ptr_eq(&current_node, &expected_source)
                                    && current_style == expected_style
                            });
                        if still_matches {
                            this.cache_projection(id, projected);
                            if index < this.list_count {
                                this.list.remeasure_items(index..index + 1);
                            }
                            if this.pending_reveal.is_some() {
                                this.reveal_caret();
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            cached
        };
        let anchor = self.model.as_ref().map(|model| model.selection.anchor);
        let marked = self.model.as_ref().and_then(EditorModel::marked_range);
        let placeholder_text = self.placeholder.clone();
        let first_row = cached
            .as_ref()
            .and_then(|block| block.rows.first())
            .map(|row| row.id);
        let titled = self.title.is_some() && index == 0;
        let is_title = |row: &surface::Row| {
            titled && Some(row.id) == first_row && row.kind == "heading" && row.level == 1
        };
        let placeholder = |row: &surface::Row| {
            (row.text.is_empty() && anchor == Some(start + row.start))
                .then(|| placeholder_text.clone())
                .flatten()
        };
        if let Some(block) = &cached {
            super::app_link::load_states(&block.rows, &self.context.runtime, cx);
            if current {
                for row in &block.rows {
                    self.schedule_spellcheck(row, cx);
                }
            }
        }
        let grip = cached
            .as_ref()
            .filter(|block| {
                current
                    && !cx.has_active_drag()
                    && matches!(block.source.kind(), "paragraph" | "heading")
            })
            .and_then(|block| block.rows.first())
            .filter(|row| !row.text.trim().is_empty())
            .and_then(|row| self.block_drag(start, row.id, row.text.clone()))
            .filter(|drag| drag.root.children.len() > self.first_movable() + 1)
            .map(|drag| (drag, if self.full_width { 0. } else { 10. }));
        match cached {
            Some(block) if block.grid.is_some() => {
                let grid = block.grid.as_ref().expect("grid");
                let colors = theme(window);
                let table_id = block.source.id;
                let max_row = grid
                    .cells
                    .iter()
                    .map(|cell| cell.row + cell.rowspan as i16 - 1)
                    .max()
                    .unwrap_or(0);
                let table = div()
                    .id(("editor-table", table_id))
                    .role(gpui::Role::Table)
                    .aria_column_count(usize::from(grid.columns))
                    .grid()
                    .grid_cols(grid.columns)
                    .w_full()
                    .overflow_hidden()
                    .rounded(crate::ui::theme::radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .children(grid.cells.iter().enumerate().map(|(cell_ix, cell)| {
                        let last_col = cell.column + cell.colspan as i16 > grid.columns as i16;
                        let last_row = cell.row + cell.rowspan as i16 > max_row;
                        div()
                            .id(("editor-cell", table_id.wrapping_mul(10007) + cell_ix as u64))
                            .role(if cell.header {
                                gpui::Role::ColumnHeader
                            } else {
                                gpui::Role::Cell
                            })
                            .aria_row_index(cell.row.max(1) as usize)
                            .aria_column_index(cell.column.max(1) as usize)
                            .col_span(cell.colspan)
                            .col_start(cell.column)
                            .row_span(cell.rowspan)
                            .row_start(cell.row)
                            .min_w_0()
                            .when(!last_col, |view| view.border_r_1())
                            .when(!last_row, |view| view.border_b_1())
                            .border_color(colors.border)
                            .py(px(2.))
                            .px_2()
                            .when(cell.header, |view| {
                                view.bg(colors.muted)
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                            })
                            .children(block.rows[cell.rows.clone()].iter().map(|row| {
                                if let Some(preview) = row.spans.first().and_then(|span| {
                                    self.render_attachment(
                                        &span.node,
                                        start + row.start + span.position,
                                        &row.style,
                                        RowPlace::Cell {
                                            header: cell.header,
                                        },
                                        window,
                                        cx,
                                    )
                                }) {
                                    preview
                                } else {
                                    surface::render_row(
                                        row.clone(),
                                        start,
                                        current,
                                        RowPlace::Cell {
                                            header: cell.header,
                                        },
                                        placeholder(row),
                                        None,
                                        marked.clone(),
                                        None,
                                        window,
                                        cx,
                                    )
                                }
                            }))
                    }));
                div()
                    .w_full()
                    .py_4()
                    .px(px(RowPlace::Body.inset()))
                    .child(table)
                    .into_any_element()
            }
            Some(block) => div()
                .w_full()
                .min_w_0()
                .when(
                    self.block_drag
                        .as_ref()
                        .is_some_and(|(drag, _)| drag.id == block.source.id),
                    |view| view.opacity(0.4),
                )
                .children(block.rows.iter().map(|row| {
                    if let Some(preview) = row.spans.first().and_then(|span| {
                        self.render_attachment(
                            &span.node,
                            start + row.start + span.position,
                            &row.style,
                            RowPlace::Body,
                            window,
                            cx,
                        )
                    }) {
                        preview
                    } else {
                        surface::render_row(
                            row.clone(),
                            start,
                            current,
                            if is_title(row) {
                                RowPlace::Title
                            } else {
                                RowPlace::Body
                            },
                            placeholder(row).or_else(|| {
                                (is_title(row) && row.text.is_empty()).then(|| "Untitled".into())
                            }),
                            self.title_date
                                .as_ref()
                                .filter(|_| is_title(row))
                                .and_then(|dated| dated.suffix(&row.text)),
                            marked.clone(),
                            grip.clone(),
                            window,
                            cx,
                        )
                    }
                }))
                .into_any_element(),
            None => div().h(px(28.)).into_any_element(),
        }
    }

    pub(super) fn hit_with_affinity(&self, position: Point<Pixels>) -> Option<(usize, bool)> {
        if let Some(layout) = self
            .layouts
            .values()
            .find(|layout| layout.layout.bounds().contains(&position))
        {
            return Some(layout.position_with_affinity(position));
        }
        self.layouts
            .values()
            .min_by(|a, b| {
                let ab = a.layout.bounds();
                let bb = b.layout.bounds();
                let dy_a = interval_distance(position.y, ab.top(), ab.bottom());
                let dy_b = interval_distance(position.y, bb.top(), bb.bottom());
                dy_a.total_cmp(&dy_b).then_with(|| {
                    let dx_a = interval_distance(position.x, ab.left(), ab.right());
                    let dx_b = interval_distance(position.x, bb.left(), bb.right());
                    dx_a.total_cmp(&dx_b)
                })
            })
            .map(|layout| layout.position_with_affinity(position))
    }

    pub(super) fn hit(&self, position: Point<Pixels>) -> Option<usize> {
        self.hit_with_affinity(position).map(|(pos, _)| pos)
    }

    fn glyph_hit(&self, position: Point<Pixels>) -> Option<usize> {
        self.layouts
            .values()
            .find(|layout| layout.layout.bounds().contains(&position))
            .and_then(|layout| layout.glyph_position_at(position))
    }

    pub(super) fn drop_hit(&self, position: Point<Pixels>, block_mode: bool) -> Option<DropTarget> {
        if block_mode
            && let Some((start, bounds)) = self
                .image_bounds
                .values()
                .find(|(_, bounds)| bounds.contains(&position))
        {
            return Some(DropTarget::BlockBoundary(
                if position.y < bounds.center().y {
                    *start
                } else {
                    start + 1
                },
            ));
        }
        if let Some(pos) = self.hit(position) {
            return Some(DropTarget::Caret(pos));
        }
        self.model.as_ref().map(|model| {
            let caret = model.document.edge_caret(true);
            if model.document.resolve(caret).is_ok() {
                DropTarget::Caret(caret)
            } else {
                DropTarget::BlockBoundary(model.document.units())
            }
        })
    }

    fn apply_drag_selection(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((hit_pos, wrap_end)) = self.hit_with_affinity(position) else {
            return;
        };
        let Some(model) = &mut self.model else {
            return;
        };
        match &self.drag_mode {
            EditorDragMode::Character => {
                model.select(Selection {
                    anchor: model.selection.anchor,
                    head: hit_pos,
                });
                self.wrap_end = wrap_end;
            }
            EditorDragMode::Word(origin) => {
                if let Ok(target) = model.word_range_at(hit_pos) {
                    let (anchor, head) = if target.start < origin.start {
                        (origin.end, target.start)
                    } else {
                        (origin.start, target.end)
                    };
                    model.select(Selection { anchor, head });
                    self.wrap_end = false;
                }
            }
            EditorDragMode::Block(origin) => {
                if let Ok(target) = model.block_range_at(hit_pos) {
                    let (anchor, head) = if target.start < origin.start {
                        (origin.end, target.start)
                    } else {
                        (origin.start, target.end)
                    };
                    model.select(Selection { anchor, head });
                    self.wrap_end = false;
                }
            }
        }
        self.preferred_x = None;
        cx.notify();
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) {
        self.drag_scroll = None;
        if std::mem::take(&mut self.dragging) {
            cx.notify();
        }
    }

    fn handle_drag_move(&mut self, event: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        if !event
            .pressed_button
            .is_some_and(|button| button == MouseButton::Left)
        {
            self.finish_drag(cx);
            return;
        }
        if !self.dragging {
            return;
        }
        self.apply_drag_selection(event.position, cx);
        self.drag_position = Some(event.position);
        self.start_drag_scroll(cx);
    }

    pub(super) fn apply_a11y_selection(
        &mut self,
        selection: accesskit::TextSelection,
        cx: &mut Context<Self>,
    ) {
        let map = self.a11y_map.borrow();
        let Some((anchor, _)) = map.resolve_with_affinity(selection.anchor) else {
            return;
        };
        let Some((raw_head, focus_wrap_end)) = map.resolve_with_affinity(selection.focus) else {
            return;
        };
        drop(map);
        if let Some(model) = &mut self.model {
            let anchor = model.normalize_endpoint(anchor, false);
            let head = model.normalize_endpoint(raw_head, false);
            model.select(Selection { anchor, head });
            self.wrap_end = focus_wrap_end && head == raw_head;
            self.preferred_x = None;
            self.reveal_caret();
            Caret::reset_entity(&self.caret, cx);
            cx.notify();
        }
    }

    pub(super) fn reveal_caret(&mut self) {
        if let Some(model) = &self.model
            && let Some(index) = surface::block_index(&model.document, model.selection.head)
        {
            let head = model.selection.head;
            self.pending_reveal = Some(head);
            if self.rows_changed {
                return;
            }
            let block_rendered =
                surface::block_layout(&model.document, index).is_some_and(|(node, _, _)| {
                    self.layouts.contains_key(&node.id)
                        || self.projection.get(&node.id).is_some_and(|block| {
                            block
                                .rows
                                .iter()
                                .any(|row| self.layouts.contains_key(&row.id))
                        })
                });
            if !block_rendered
                && !self
                    .layouts
                    .values()
                    .any(|layout| layout.bounds_for(head..head).is_some())
            {
                self.list.scroll_to(ListOffset {
                    item_ix: index,
                    offset_in_item: px(0.),
                });
            }
        }
    }

    fn reveal_caret_row(
        &mut self,
        viewport: gpui::Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .model
            .as_ref()
            .and_then(|model| surface::block_index(&model.document, model.selection.head))
        else {
            return;
        };
        if let Some(row) = self.list.bounds_for_item(index) {
            let line = row.top() + row.size.height.min(window.line_height());
            let distance =
                (line - (viewport.bottom() - self.bottom_inset)).min(row.top() - viewport.top());
            if distance <= px(0.) {
                if self.projecting.is_empty() {
                    self.pending_reveal = None;
                    self.rows_changed = false;
                }
                return;
            }
            self.list.scroll_by(distance);
        } else {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
        let entity = cx.weak_entity();
        window.on_next_frame(move |_, cx| {
            let _ = entity.update(cx, |_, cx| cx.notify());
        });
    }

    fn finish_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_attachment_backup_focused(window) {
            self.pending_reveal = None;
            return;
        }
        let Some(head) = self.pending_reveal.filter(|head| {
            self.model
                .as_ref()
                .is_some_and(|model| model.selection.head == *head)
        }) else {
            self.pending_reveal = None;
            self.rows_changed = false;
            return;
        };
        let Some(viewport) = self.viewport else {
            return;
        };
        let Some(caret) = self
            .layouts
            .values()
            .find_map(|layout| layout.caret_bounds(head, self.wrap_end))
        else {
            if self.rows_changed {
                self.reveal_caret_row(viewport, window, cx);
            }
            return;
        };
        let bottom =
            (viewport.bottom() - self.bottom_inset).max(viewport.top() + caret.size.height);
        let distance = if caret.top() < viewport.top() {
            caret.top() - viewport.top()
        } else if caret.bottom() > bottom {
            caret.bottom() - bottom
        } else {
            px(0.)
        };
        if distance.abs() < px(0.5) {
            if self.projecting.is_empty() {
                self.pending_reveal = None;
                self.rows_changed = false;
            }
        } else {
            self.list.scroll_by(distance);
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = entity.update(cx, |_, cx| cx.notify());
            });
        }
    }

    pub(super) fn open_link_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self
            .model
            .as_ref()
            .and_then(EditorModel::active_link_href)
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut field = TextInput::new("https://…", cx)
                .label("Link URL")
                .text_size(px(13.));
            if !existing.is_empty() {
                field.set_text(existing, cx);
                field.select_all(cx);
            }
            field
        });
        let focus_handle = input.focus_handle(cx);
        let sub_input = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::Submitted) {
                this.commit_link(window, cx);
                this.link_entered = this
                    .link_input
                    .is_none()
                    .then(|| (cx.background_executor().now(), KEY_REPEAT_DELAY));
            }
        });
        let sub_blur = cx.on_blur(&focus_handle, window, |this, window, cx| {
            if this.link_input.take().is_some() {
                this.focused = this.focus.is_focused(window);
                this.maybe_load_deferred_external(cx);
                cx.notify();
            }
        });
        self.link_input = Some(LinkEditor {
            input,
            target: self.link_target(),
            _subscriptions: vec![sub_input, sub_blur],
        });
        focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn still_entering_link(
        &mut self,
        event: &gpui::KeyDownEvent,
        cx: &Context<Self>,
    ) -> bool {
        let now = cx.background_executor().now();
        self.link_entered = self
            .link_entered
            .filter(|(seen, repeats_within)| {
                event.keystroke.key == "enter"
                    && (event.is_held || now.duration_since(*seen) < *repeats_within)
            })
            .map(|_| (now, KEY_REPEAT_DELAY));
        self.link_entered.is_some()
    }

    fn link_target(&self) -> Option<(super::document::NodeRef, u64, super::model::Selection)> {
        self.model
            .as_ref()
            .filter(|_| !self.read_only)
            .map(|model| (model.document.root.clone(), model.revision, model.selection))
    }

    fn link_field_has_its_text(&self) -> bool {
        let opened_for = self
            .link_input
            .as_ref()
            .and_then(|editor| editor.target.as_ref());
        opened_for.zip(self.link_target().as_ref()).is_some_and(
            |((root, revision, selection), (now, now_revision, now_selection))| {
                Arc::ptr_eq(root, now) && revision == now_revision && selection == now_selection
            },
        )
    }

    pub(super) fn close_link_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.link_input.take().is_some() {
            self.focus.focus(window, cx);
            self.focused = self.focus.is_focused(window);
            self.maybe_load_deferred_external(cx);
            cx.notify();
        }
    }

    pub(super) fn commit_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link_field_has_its_text() {
            return self.close_link_editor(window, cx);
        }
        let Some(href) = self
            .link_input
            .as_ref()
            .map(|editor| editor.input.read(cx).buffer.text.trim().to_owned())
        else {
            return;
        };
        if let Some(model) = &mut self.model {
            let before = model.revision;
            let result = model.set_link(&toolbar::web_address(&href));
            if result.is_ok() {
                self.link_input = None;
                self.focus.focus(window, cx);
                self.focused = self.focus.is_focused(window);
            }
            self.edited(before, result, cx);
            if self.link_input.is_none() {
                self.maybe_load_deferred_external(cx);
            }
        }
    }

    pub(super) fn remove_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link_field_has_its_text() {
            return self.close_link_editor(window, cx);
        }
        if let Some(model) = &mut self.model {
            let before = model.revision;
            let result = model.set_link("");
            if result.is_ok() {
                self.link_input = None;
                self.focus.focus(window, cx);
                self.focused = self.focus.is_focused(window);
            }
            self.edited(before, result, cx);
            if self.link_input.is_none() {
                self.maybe_load_deferred_external(cx);
            }
        }
    }

    fn start_drag_scroll(&mut self, cx: &mut Context<Self>) {
        if self.drag_scroll.is_some() {
            return;
        }
        self.drag_scroll = Some(cx.spawn(async move |entity, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(30))
                    .await;
                let keep_running = entity
                    .update(cx, |this, cx| {
                        if !this.dragging {
                            return this.scroll_block_drag(cx);
                        }
                        if let (Some(point), Some(bounds)) = (this.drag_position, this.viewport) {
                            let delta = drag_scroll_delta(point.y, bounds);
                            if delta != px(0.) {
                                this.list.scroll_by(delta);
                                this.apply_drag_selection(point, cx);
                            }
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }

    fn scroll_block_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some((_, position)), Some(viewport), Some(unobscured)) =
            (&self.block_drag, self.viewport, self.unobscured())
        else {
            return false;
        };
        if viewport.contains(position) {
            let top = self.list.logical_scroll_top();
            self.list
                .scroll_by(drag_scroll_delta(position.y, unobscured));
            let scrolled = self.list.logical_scroll_top();
            if (top.item_ix, top.offset_in_item) != (scrolled.item_ix, scrolled.offset_in_item) {
                cx.notify();
            }
        }
        cx.has_active_drag()
    }

    fn activate_at(&mut self, position: usize, cx: &mut Context<Self>) {
        for layout in self.layouts.values() {
            for span in &layout.row.spans {
                let start = layout.block_start + layout.row.start + span.position;
                if !(start..start + span.units).contains(&position) {
                    continue;
                }
                if let Some(id) = span
                    .node
                    .attr("attachmentId")
                    .and_then(serde_json::Value::as_str)
                {
                    self.open_attachment(AttachmentId(id.into()), cx);
                    return;
                }
                if span.node.kind() == "appLink" {
                    let resources = self.model.as_ref().map(|model| {
                        crate::workspace::task::sibling_resources(
                            &model.document,
                            start,
                            &span.node.value(),
                        )
                    });
                    match resources.filter(|resources| !resources.is_empty()) {
                        Some(resources) => cx.emit(EditorRequest::OpenTask(
                            crate::workspace::task::route(&resources),
                        )),
                        None => {
                            if let Some(url) =
                                span.node.attr("url").and_then(serde_json::Value::as_str)
                                && clipboard::openable_link(url)
                            {
                                cx.emit(EditorEvent::OpenLink(url.into()));
                            }
                        }
                    }
                    return;
                }
                if span.node.kind() == "mention-@"
                    && span.node.attr("type").and_then(serde_json::Value::as_str) == Some("human")
                {
                    if let Some(id) = span.node.attr("id").and_then(serde_json::Value::as_str) {
                        cx.emit(EditorEvent::MentionHuman(HumanId(id.into())));
                    }
                    return;
                }
                if span.node.kind() == "mention-@"
                    && let Some(id) = span.node.attr("id").and_then(serde_json::Value::as_str)
                {
                    match span.node.attr("type").and_then(serde_json::Value::as_str) {
                        Some("session") => cx.emit(EditorRequest::OpenSession(id.into())),
                        Some("organization") => cx.emit(EditorRequest::OpenOrganization(id.into())),
                        _ => {}
                    }
                    return;
                }
                for mark in &span.marks {
                    if mark["type"] == "link"
                        && let Some(href) = mark["attrs"]["href"].as_str()
                        && clipboard::openable_link(href)
                    {
                        cx.emit(EditorEvent::OpenLink(href.into()));
                        return;
                    }
                }
            }
        }
    }
}

impl EventEmitter<EditorEvent> for EditorPane {}
impl EventEmitter<EditorRequest> for EditorPane {}
impl EventEmitter<EditorCommentEvent> for EditorPane {}
impl EventEmitter<EditorExternalEvent> for EditorPane {}
impl Focusable for EditorPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for EditorPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bridge_entity = cx.weak_entity();
        crate::ui::input::register_editor_bridge(
            window,
            cx.entity_id(),
            Rc::new(move |action, window, cx| {
                bridge_entity
                    .update(cx, |this, cx| match action {
                        TitleToEditorAction::FocusStart => {
                            this.focus_at_start(window, cx);
                            true
                        }
                        TitleToEditorAction::FocusPixelWidth(width) => {
                            this.focus_at_pixel_width(width, window, cx);
                            true
                        }
                        TitleToEditorAction::TransferContent(content) => {
                            this.accept_title_transfer(&content, cx)
                        }
                    })
                    .unwrap_or(false)
            }),
            cx,
        );
        self.rendered_attachment_backup_controls
            .borrow_mut()
            .clear();
        if !self.can_disable_cloud_backup(cx) {
            self.attachment_backup_focuses.clear();
            self.pending_attachment_backup_focus = None;
        }
        self.refresh_find();
        if let Some(start) = self.slash.as_ref().map(|menu| menu.start) {
            self.update_slash();
            self.slash.take_if(|menu| menu.start != start);
        }
        if self.backend == EditorBackend::External
            && !self.read_only
            && let Some(model) = &self.model
            && !model.composing()
        {
            let revision = model.revision;
            self.emit_external_change(revision, cx);
        }
        if !cx.has_active_drag() {
            self.drop_cursor = None;
            self.drop_block_mode = false;
            self.drop_declined = false;
            if self.block_drag.take().is_some() {
                self.drag_scroll = None;
            }
        }
        self.caret.update(cx, |caret, cx| {
            caret.set_enabled(
                !self.read_only
                    && self
                        .model
                        .as_ref()
                        .is_some_and(|model| model.selection.is_empty())
                    && self.link_input.is_none(),
                window,
                cx,
            );
        });
        if self.load_failed() {
            let entity = cx.entity();
            let full_width = self.full_width;
            return div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme(window).card)
                .child(
                    list(self.list.clone(), move |index, window, cx| {
                        let block =
                            entity.update(cx, |this, cx| this.render_block(index, window, cx));
                        let block = match entity.read(cx).first_block.clone() {
                            Some(render) if index == 0 => render(block, window, cx),
                            _ => block,
                        };
                        crate::chat::note_width(block, full_width)
                    })
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .pt_2()
                    .pb(self.bottom_inset),
                )
                .into_any_element();
        }
        let caret = self.model.as_ref().and_then(|model| {
            self.layouts
                .values()
                .find_map(|layout| layout.caret_bounds(model.selection.head, self.wrap_end))
        });
        let anchor_at = |position: usize| {
            self.layouts
                .values()
                .find_map(|layout| layout.bounds_for(position..position))
        };
        let popup_position =
            |anchor: Option<gpui::Bounds<Pixels>>, width: f32, height: f32, gap: f32| {
                if let (Some(anchor), Some(viewport)) = (anchor, self.viewport) {
                    let left = (anchor.left() - viewport.left())
                        .max(px(8.))
                        .min((viewport.size.width - px(width + 8.)).max(px(8.)));
                    let under = anchor.bottom() - viewport.top() + px(gap);
                    let above = anchor.top() - viewport.top() - px(height + gap);
                    let top = if under + px(height) < viewport.size.height {
                        under
                    } else if above >= px(8.) {
                        above
                    } else {
                        under
                    };
                    gpui::point(left, top)
                } else {
                    gpui::point(px(12.), px(40.))
                }
            };
        let mention_start = self.mention.as_ref().map(|menu| menu.start);
        let menu_position =
            popup_position(mention_start.and_then(anchor_at).or(caret), 280., 256., 4.);
        self.prune_projection();
        self.layouts.clear();
        self.a11y_layouts.borrow_mut().clear();
        self.image_bounds.clear();
        self.first_block_top = None;
        let format_toolbar = self.format_toolbar(window, cx);
        let colors = theme(window);
        let entity = cx.entity();
        let handler = entity.clone();
        let viewport_entity = entity.clone();
        let line_entity = entity.clone();
        let full_width = self.full_width;
        let top = self.list.logical_scroll_top();
        let title_room = if self.first_block.is_some()
            && top.item_ix == 0
            && !self.shows_retry_save()
            && !self.shows_merge_external()
        {
            (px(10.) - top.offset_in_item).clamp(px(0.), px(10.))
        } else {
            px(0.)
        };
        let menu =
            self.slash
                .as_ref()
                .map(|menu| (menu, menu.items(crate::i18n::current_locale(cx))))
                .filter(|(_, items)| !items.is_empty())
                .map(|(menu, items)| {
                    let popup = div()
                        .id("slash-menu")
                        .a11y_group(gpui::Role::ListBox, "Commands")
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .occlude()
                        .min_w(px(224.))
                        .max_w(px(320.))
                        .overflow_y_scroll()
                        .track_scroll(&menu.scroll)
                        .p(crate::ui::theme::inset::MENU)
                        .rounded(crate::ui::theme::radius::FLOATING)
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.popover)
                        .text_color(colors.popover_foreground)
                        .shadow_lg()
                        .children(items.into_iter().enumerate().map(
                            |(index, (command, label))| {
                                let label = crate::i18n::t(label, cx);
                                div()
                                    .id(("slash-option", index))
                                    .a11y_option(label, index == menu.selected)
                                    .a11y_press(cx, move |this, _, cx| {
                                        if let Some(menu) = &mut this.slash {
                                            menu.selected = index;
                                        }
                                        this.slash_commit(cx);
                                    })
                                    .h(px(32.))
                                    .px_3()
                                    .rounded(crate::ui::theme::radius::FULL)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .cursor_pointer()
                                    .when(index == menu.selected, |view| view.bg(colors.muted))
                                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                        if let Some(menu) = &mut this.slash
                                            && menu.selected != index
                                        {
                                            menu.selected = index;
                                            cx.notify();
                                        }
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            if let Some(menu) = &mut this.slash {
                                                menu.selected = index;
                                            }
                                            this.slash_commit(cx);
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        gpui::svg()
                                            .path(command.icon())
                                            .size(px(16.))
                                            .flex_shrink_0()
                                            .text_color(colors.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_sm()
                                            .line_height(px(32.))
                                            .child(label),
                                    )
                                    .children(self.slash_shortcut(menu.start, command).map(
                                        |shortcut| {
                                            div()
                                                .flex_shrink_0()
                                                .pl_2()
                                                .font_family(crate::ui::theme::monospace_font(cx))
                                                .text_xs()
                                                .line_height(px(32.))
                                                .text_color(colors.muted_foreground)
                                                .child(shortcut)
                                        },
                                    ))
                            },
                        ));
                    let start = menu.start;
                    let entity = cx.entity();
                    canvas(
                        move |_, window, cx| {
                            let pane = entity.read(cx);
                            let viewport = pane.viewport.unwrap_or_default();
                            let Some(trigger) = pane
                                .layouts
                                .values()
                                .find_map(|layout| layout.bounds_for(start..start))
                                .filter(|line| {
                                    line.bottom() > viewport.top() && line.top() < viewport.bottom()
                                })
                            else {
                                let revealing = pane.pending_reveal.is_some_and(|head| {
                                    !pane.layouts.values().any(|layout| {
                                        layout.caret_bounds(head, pane.wrap_end).is_some_and(
                                            |caret| {
                                                caret.bottom() > viewport.top()
                                                    && caret.top() < viewport.bottom()
                                            },
                                        )
                                    })
                                });
                                entity.update(cx, |pane, _| {
                                    if !revealing {
                                        pane.slash = None;
                                    } else if let Some(menu) = &mut pane.slash {
                                        menu.scroll = Default::default();
                                    }
                                });
                                return None;
                            };
                            let above = trigger.top() - viewport.top();
                            let below = viewport.bottom() - trigger.bottom();
                            let all = px(32.) * BlockCommand::ALL.len() as f32 + px(22.);
                            let (corner, anchor, gap, room) = if below >= all.min(above) {
                                (gpui::Anchor::BottomLeft, gpui::Anchor::TopLeft, 4., below)
                            } else {
                                (gpui::Anchor::TopLeft, gpui::Anchor::BottomLeft, -4., above)
                            };
                            let mut popup = gpui::anchored()
                                .attach(trigger, corner)
                                .anchor(anchor)
                                .offset(gpui::point(px(0.), px(gap)))
                                .snap_to_window_with_margin(px(8.))
                                .child(popup.max_h((room - px(12.)).max(px(64.))))
                                .into_any_element();
                            popup.prepaint_as_root(
                                Point::default(),
                                gpui::size(
                                    gpui::AvailableSpace::MaxContent,
                                    gpui::AvailableSpace::MaxContent,
                                ),
                                window,
                                cx,
                            );
                            Some(popup)
                        },
                        |_, popup, window, cx| {
                            if let Some(mut popup) = popup {
                                popup.paint(window, cx);
                            }
                        },
                    )
                    .absolute()
                    .size_0()
                });
        let mentions = self
            .mention
            .as_ref()
            .filter(|menu| !menu.results.candidates.is_empty() || menu.results.error.is_some())
            .map(|menu| {
                div()
                    .id("mention-menu")
                    .a11y_group(gpui::Role::ListBox, "Mentions")
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .absolute()
                    .left(menu_position.x)
                    .top(menu_position.y)
                    .max_w(px(280.))
                    .min_w(px(160.))
                    .p_1()
                    .rounded(crate::ui::theme::radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.popover)
                    .text_color(colors.popover_foreground)
                    .shadow_lg()
                    .children(menu.results.candidates.iter().enumerate().map(
                        |(index, candidate)| {
                            let icon = match candidate.target {
                                MentionTarget::Human(_) => "editor/UserIcon.svg",
                                MentionTarget::Session(_) => "editor/NoteIcon.svg",
                                MentionTarget::Organization(_) => "editor/Building03Icon.svg",
                            };
                            div()
                                .id(("mention-option", index))
                                .a11y_option(candidate.label.clone(), index == menu.selected)
                                .a11y_press(cx, move |this, _, cx| {
                                    if let Some(menu) = &mut this.mention {
                                        menu.selected = index;
                                    }
                                    this.commit_mention(cx);
                                })
                                .h(px(32.))
                                .px_3()
                                .rounded(crate::ui::theme::radius::FULL)
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .cursor_pointer()
                                .when(index == menu.selected, |view| view.bg(colors.muted))
                                .hover(|view| view.bg(colors.muted))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        if let Some(menu) = &mut this.mention {
                                            menu.selected = index;
                                        }
                                        this.commit_mention(cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(
                                    gpui::svg()
                                        .path(icon)
                                        .size(px(16.))
                                        .flex_shrink_0()
                                        .text_color(colors.muted_foreground),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .line_height(px(32.))
                                        .child(candidate.label.clone()),
                                )
                        },
                    ))
                    .children(menu.results.error.clone().map(|error| {
                        div()
                            .id("mention-error")
                            .a11y_status(error.clone(), false)
                            .px_2()
                            .py_1()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(error)
                    }))
            });
        let text_menu = self.text_menu.as_ref().map(|menu| {
            let target = menu.target.clone();
            drawn_menu(
                div()
                    .id("note-text-menu")
                    .max_h(window.viewport_size().height - px(16.))
                    .overflow_y_scroll()
                    .track_scroll(&menu.scroll)
                    .on_mouse_down_out(cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                        this.close_text_menu();
                        if event.button == MouseButton::Left {
                            cx.stop_propagation();
                        }
                        cx.notify();
                    })),
                menu.position,
                self.text_menu_items(self.spell_menu.as_ref(), cx),
                menu.selected,
                colors,
                cx.listener(move |this, index: &usize, window, cx| {
                    this.choose_from_text_menu(&target, *index, window, cx)
                }),
                |_, _, _| {},
            )
        });
        let weak_focus = cx.weak_entity();
        let weak_select = cx.weak_entity();
        let weak_replace = cx.weak_entity();
        let weak_set_value = cx.weak_entity();
        let read_only = self.read_only || crate::ui::a11y::is_window_input_blocked(window, cx);
        let container = || {
            div()
                .id("native-note-editor")
                .size_full()
                .flex()
                .flex_col()
                .pt_2()
                .relative()
                .bg(colors.card)
                .font_family(crate::ui::theme::system_font(cx))
                .text_color(colors.foreground)
        };
        let separate_title = self.first_block.is_some() && self.title.is_none();
        let document_input = if separate_title {
            div().id("memo-document-input").absolute().inset_0()
        } else {
            container()
        };
        let document_input = document_input
            .track_focus(&self.focus)
            .on_action(cx.listener(
                |this, action: &crate::ui::input::TypeDictation, window, cx| {
                    if !this.can_mutate_document()
                        || !crate::ui::input::TypeDictation::takes(&this.focus, window, cx)
                    {
                        return;
                    }
                    if let Some(text) = &action.text
                        && !this.replace_text(None, text, cx)
                    {
                        return;
                    }
                    action
                        .taken
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                },
            ))
            .role(gpui::Role::MultilineTextInput)
            .when_some(self.label.clone(), |view, label| view.aria_label(label))
            .when_some(self.placeholder.clone(), |view, placeholder| {
                view.aria_placeholder(placeholder)
            })
            .on_a11y_action(accesskit::Action::Focus, move |_, window, cx| {
                if crate::ui::a11y::is_window_input_blocked(window, cx) {
                    return;
                }
                let _ = weak_focus.update(cx, |this, cx| {
                    this.focus.focus(window, cx);
                    Caret::reset_entity(&this.caret, cx);
                    cx.notify();
                });
            })
            .on_a11y_action(
                accesskit::Action::SetTextSelection,
                move |data, window, cx| {
                    if crate::ui::a11y::is_window_input_blocked(window, cx) {
                        return;
                    }
                    if let Some(accesskit::ActionData::SetTextSelection(selection)) = data {
                        let selection = *selection;
                        let _ = weak_select.update(cx, |this, cx| {
                            this.apply_a11y_selection(selection, cx);
                        });
                    }
                },
            )
            .when(!read_only, |view| {
                view.on_a11y_action(
                    accesskit::Action::ReplaceSelectedText,
                    move |data, window, cx| {
                        if crate::ui::a11y::is_window_input_blocked(window, cx) {
                            return;
                        }
                        if let Some(accesskit::ActionData::Value(text)) = data {
                            let text = text.to_string();
                            let _ = weak_replace.update(cx, |this, cx| {
                                if !this.read_only
                                    && let Some(model) = &mut this.model
                                {
                                    let before = model.revision;
                                    let result = model.replace(model.selection.range(), &text);
                                    this.edited(before, result, cx);
                                }
                            });
                        }
                    },
                )
                .on_a11y_action(
                    accesskit::Action::SetValue,
                    move |data, window, cx| {
                        if crate::ui::a11y::is_window_input_blocked(window, cx) {
                            return;
                        }
                        if let Some(accesskit::ActionData::Value(text)) = data {
                            let text = text.to_string();
                            let _ = weak_set_value.update(cx, |this, cx| {
                                if !this.read_only
                                    && let Some(model) = &mut this.model
                                {
                                    let before = model.revision;
                                    let result = model.replace_all_plain_text(&text);
                                    let replaced = result.is_ok();
                                    this.edited(before, result, cx);
                                    if replaced {
                                        this.slash = None;
                                    }
                                }
                            });
                        }
                    },
                )
            })
            .when(window.is_a11y_active(), |view| {
                let (text, doc_and_sel) = self
                    .model
                    .as_ref()
                    .map(|model| {
                        let (text, _) =
                            super::accessibility::plain_text(&model.document, model.selection);
                        (text, Some((model.document.clone(), model.selection)))
                    })
                    .unwrap_or_else(|| (String::new(), None));
                let a11y_layouts = self.a11y_layouts.clone();
                let a11y_scale = self.a11y_scale.clone();
                let a11y_map = self.a11y_map.clone();
                let focus_wrap_end = self.wrap_end;
                view.aria_value(text)
                    .a11y_synthetic_children(move |builder| {
                        if let Some((document, selection)) = doc_and_sel {
                            let map = super::accessibility::emit_editor_a11y_with_affinity(
                                builder,
                                &document,
                                selection,
                                focus_wrap_end,
                                &a11y_layouts.borrow(),
                                a11y_scale.get(),
                                read_only,
                            );
                            *a11y_map.borrow_mut() = map;
                        } else if read_only {
                            builder.parent_node().set_read_only();
                        }
                    })
            })
            .on_key_down(cx.listener(Self::key))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                if event.keystroke.key == "enter"
                    && let Some(entered) = &mut this.link_entered
                {
                    *entered = (cx.background_executor().now(), KEY_REPEAT_GAP);
                }
            }));
        let editor = if separate_title {
            container().child(document_input)
        } else {
            document_input
        };
        editor
            .capture_any_mouse_down(cx.listener(|this, event, _, cx| {
                this.ignore_repeat_of_refold(event, cx);
            }))
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<super::drop::SessionDrag>, _, cx| {
                    this.drag_over(event.event.position, event.bounds, false, false, cx)
                },
            ))
            .on_drag_move(
                cx.listener(|this, event: &gpui::DragMoveEvent<BlockDrag>, _, cx| {
                    if let Some((_, position)) = &mut this.block_drag {
                        *position = event.event.position;
                        this.start_drag_scroll(cx);
                        cx.notify();
                    }
                }),
            )
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _, cx| {
                    let declined = super::drop::note_audio_drop(event.drag(cx).paths());
                    this.drag_over(event.event.position, event.bounds, declined, true, cx)
                },
            ))
            .when(!self.read_only, |view| {
                view.on_drop(
                    cx.listener(|this, drag: &super::drop::SessionDrag, window, cx| {
                        this.drop_session(drag, window, cx)
                    }),
                )
                .on_drop(cx.listener(|this, _: &BlockDrag, window, cx| this.drop_block(window, cx)))
            })
            .when(!self.read_only && !self.drop_declined, |view| {
                view.on_drop(
                    cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| {
                        this.drop_files(paths.paths(), window, cx)
                    }),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.link_input.is_some() {
                        this.close_link_editor(window, cx);
                    }
                    if let Some(position) =
                        super::app_link::chip_at(this.layouts.values(), event.position)
                    {
                        this.activate_at(position, cx);
                        cx.stop_propagation();
                        return;
                    }
                    this.selected_image = None;
                    this.preferred_x = None;
                    this.focus.focus(window, cx);
                    Caret::reset_entity(&this.caret, cx);
                    if event.modifiers.secondary(cx) {
                        if let Some(position) = this.glyph_hit(event.position) {
                            this.activate_at(position, cx);
                        }
                        return;
                    }
                    if let Some((position, wrap_end)) = this.hit_with_affinity(event.position)
                        && let Some(model) = &mut this.model
                    {
                        match event.click_count {
                            2 => {
                                if let Ok(word) = model.word_range_at(position) {
                                    model.select(Selection {
                                        anchor: word.start,
                                        head: word.end,
                                    });
                                    this.wrap_end = false;
                                    this.drag_mode = EditorDragMode::Word(word);
                                    this.dragging = true;
                                    this.drag_position = Some(event.position);
                                }
                            }
                            3.. => {
                                if let Ok(block) = model.block_range_at(position) {
                                    model.select(Selection {
                                        anchor: block.start,
                                        head: block.end,
                                    });
                                    this.wrap_end = false;
                                    this.drag_mode = EditorDragMode::Block(block);
                                    this.dragging = true;
                                    this.drag_position = Some(event.position);
                                }
                            }
                            _ => {
                                let anchor = if event.modifiers.shift {
                                    model.selection.anchor
                                } else {
                                    position
                                };
                                model.select(Selection {
                                    anchor,
                                    head: position,
                                });
                                this.wrap_end = wrap_end;
                                this.drag_mode = EditorDragMode::Character;
                                this.dragging = true;
                                this.drag_position = Some(event.position);
                                if !event.modifiers.shift {
                                    let clicked = this.comment_anchors_at_point(event.position);
                                    if !clicked.is_empty() {
                                        this.active_comment_id = clicked.first().cloned();
                                        cx.emit(EditorCommentEvent::AnchorClicked {
                                            comment_ids: clicked,
                                            position,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                this.handle_drag_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_drag(cx)),
            )
            .when(self.shows_message(), |container| {
                let warning = self
                    .save_warning
                    .as_ref()
                    .filter(|warning| warning.shown == self.message);
                let stopped = self
                    .is_watch_stopped_message()
                    .then(|| crate::i18n::t_resolved(WATCH_STOPPED_MESSAGE, cx));
                container.child(crate::chat::note_width(
                    div()
                        .id(("editor-message", self.save_warnings))
                        .when_some(warning, |view, warning| {
                            let (spoken, locale) = stopped.map_or_else(
                                || (warning.spoken.clone(), warning.locale),
                                |stopped| (stopped.text.into(), stopped.locale),
                            );
                            if warning.announce {
                                view.a11y_status_language(spoken, false, locale)
                            } else {
                                view.role(gpui::Role::Status)
                                    .aria_label(spoken)
                                    .a11y_language(locale)
                            }
                        })
                        .p_2()
                        .text_sm()
                        .child(stopped.map_or_else(
                            || self.message.clone().into(),
                            |stopped| SharedString::from(stopped.text),
                        )),
                    self.full_width,
                ))
            })
            .when(
                !self.pending_attachment_previews().is_empty() && self.can_mutate_document(),
                |view| {
                    let label = if self.pending_attachment_previews().len() == 1 {
                        "Insert uploaded attachment at cursor"
                    } else {
                        "Insert uploaded attachments at cursor"
                    };
                    view.child(crate::chat::note_width(
                        div()
                            .id("insert-upload")
                            .px_3()
                            .py_1()
                            .text_sm()
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|this, _, _, cx| this.insert_pending_attachment(cx)),
                            )
                            .child(label),
                        self.full_width,
                    ))
                },
            )
            .when(self.shows_retry_save(), |container| {
                container.child(crate::chat::note_width(
                    div().flex().child(
                        div()
                            .id("retry-editor-save")
                            .relative()
                            .a11y_button("Unsaved · Retry save")
                            .a11y_run_when_uncovered(cx, |this, _, cx| this.press_retry_save(cx))
                            .text_sm()
                            .px_2()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.press_retry_save(cx)))
                            .child("Unsaved · Retry save")
                            .child(crate::application::toasts::keep_clickable_behind_chat()),
                    ),
                    self.full_width,
                ))
            })
            .when(self.shows_merge_external(), |container| {
                container.child(crate::chat::note_width(
                    div()
                        .id("merge-editor-remote")
                        .a11y_button("Merge nonoverlapping remote changes")
                        .a11y_run_when_uncovered(cx, |this, _, cx| this.merge_external(cx))
                        .text_sm()
                        .px_2()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.merge_external(cx)))
                        .child("Merge nonoverlapping remote changes"),
                    self.full_width,
                ))
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                            if this.open_text_menu(event.position, window, cx) {
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .child(
                        list(self.list.clone(), move |index, window, cx| {
                            let block =
                                entity.update(cx, |this, cx| this.render_block(index, window, cx));
                            let block = match entity.read(cx).first_block.clone() {
                                Some(render) if index == 0 => {
                                    let editor = entity.downgrade();
                                    let block = div()
                                        .relative()
                                        .child(
                                            canvas(
                                                move |bounds, _, cx| {
                                                    let _ = editor.update(cx, |this, _| {
                                                        this.first_block_top = Some(bounds.top())
                                                    });
                                                },
                                                |_, (), _, _| {},
                                            )
                                            .absolute()
                                            .size_full(),
                                        )
                                        .child(block)
                                        .into_any_element();
                                    render(block, window, cx)
                                }
                                _ => block,
                            };
                            crate::chat::note_width(block, full_width)
                        })
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .mt(-title_room)
                        .pt(title_room)
                        .pb(self.bottom_inset),
                    )
                    .child(
                        canvas(
                            move |_, _, _| (),
                            move |bounds, (), window, cx| {
                                let resize_entity = viewport_entity.clone();
                                viewport_entity.update(cx, |this, cx| {
                                    this.viewport = Some(bounds);
                                    this.finish_pending_attachment_backup_focus(window, cx);
                                    this.finish_reveal(window, cx);
                                    this.finish_find_reveal(window, cx);
                                    this.paint_drop_cursor(window);
                                    if this.resize.is_some() {
                                        let moved = resize_entity.clone();
                                        let finished = resize_entity.clone();
                                        window.on_mouse_event(
                                            move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                                                if phase == DispatchPhase::Bubble {
                                                    moved.update(cx, |this, cx| {
                                                        this.resize_move(event.position.x, cx)
                                                    });
                                                }
                                            },
                                        );
                                        window.on_mouse_event(
                                            move |_: &gpui::MouseUpEvent, phase, _, cx| {
                                                if phase == DispatchPhase::Bubble {
                                                    finished.update(cx, |this, cx| {
                                                        this.resize_commit(cx)
                                                    });
                                                }
                                            },
                                        );
                                    }
                                    if this.dragging {
                                        let drag_moved = resize_entity.clone();
                                        let drag_up = resize_entity.clone();
                                        window.on_mouse_event(
                                            move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                                                if phase == DispatchPhase::Bubble {
                                                    drag_moved.update(cx, |this, cx| {
                                                        this.handle_drag_move(event, cx)
                                                    });
                                                }
                                            },
                                        );
                                        window.on_mouse_event(
                                            move |_: &gpui::MouseUpEvent, phase, _, cx| {
                                                if phase == DispatchPhase::Bubble {
                                                    drag_up.update(cx, |this, cx| {
                                                        this.finish_drag(cx)
                                                    });
                                                }
                                            },
                                        );
                                    }
                                });
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                let (_, y) = line_entity.read(cx).block_drop()?;
                                let mut line = crate::chat::note_width(
                                    div().px_3().child(div().h(px(2.)).bg(colors.primary)),
                                    full_width,
                                );
                                line.prepaint_as_root(
                                    gpui::point(bounds.left(), y - px(1.)),
                                    gpui::size(bounds.size.width, px(2.)).into(),
                                    window,
                                    cx,
                                );
                                Some(line)
                            },
                            |_, line: Option<gpui::AnyElement>, window, cx| {
                                if let Some(mut line) = line {
                                    line.paint(window, cx);
                                }
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .children(format_toolbar),
            )
            .children(menu.map(gpui::deferred))
            .children(mentions.map(gpui::deferred))
            .children(text_menu)
            .child(
                canvas(
                    move |_, _, _| (),
                    move |bounds, (), window, cx| {
                        let focus = handler.read(cx).focus.clone();
                        window.handle_input(
                            &focus,
                            crate::zoom::ZoomedInput(ElementInputHandler::new(
                                bounds,
                                handler.clone(),
                            )),
                            cx,
                        );
                        let focused = focus.is_focused(window) && window.is_window_active();
                        let scale = window.scale_factor();
                        handler.update(cx, |this, _| {
                            let caret = this
                                .model
                                .as_ref()
                                .filter(|_| focused)
                                .map(|model| model.selection.head)
                                .and_then(|head| {
                                    this.layouts
                                        .values()
                                        .find_map(|layout| layout.caret_bounds(head, this.wrap_end))
                                })
                                .filter(|caret| {
                                    this.viewport
                                        .is_some_and(|viewport| viewport.intersects(caret))
                                })
                                .map(|bounds| (bounds, scale));
                            if this.ime_caret != caret {
                                this.ime_caret = caret;
                                if caret.is_some() {
                                    window.invalidate_character_coordinates();
                                }
                            }
                        });
                    },
                )
                .absolute()
                .size_full()
                .top_0()
                .left_0(),
            )
            .into_any_element()
    }
}

impl Drop for EditorPane {
    fn drop(&mut self) {
        self.watch_cancel.cancel();
        self.attachment_cancel.cancel();
        if let Some(cancel) = &self.mention_cancel {
            cancel.cancel();
        }
    }
}

fn collect_document_attachments(document: &Document) -> Vec<AttachmentBackupTarget> {
    fn walk(
        node: &super::document::NodeRef,
        containing_row: Option<usize>,
        next_row_index: &mut usize,
        out: &mut Vec<AttachmentBackupTarget>,
    ) {
        if node.projects_children() {
            node.children.visit(&mut |child| {
                walk(child, containing_row, next_row_index, out);
            });
            return;
        }
        let row_index = match containing_row {
            Some(row) => row,
            None => {
                let row = *next_row_index;
                *next_row_index += 1;
                row
            }
        };
        if matches!(node.kind(), "image" | "fileAttachment") {
            let local_id = node
                .attr("attachmentId")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty());
            let shared_id = node
                .attr("sharedAttachmentId")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty());
            if let Some(doc_id) = local_id
                && shared_id.is_none()
            {
                out.push(AttachmentBackupTarget {
                    row_index,
                    node_id: node.id,
                    doc_id: doc_id.to_owned(),
                });
            }
            return;
        }
        if node.children.len() > 0 {
            node.children.visit(&mut |child| {
                walk(child, Some(row_index), next_row_index, out);
            });
        }
    }

    let mut out = Vec::new();
    let mut next_row_index = 0;
    walk(&document.root, None, &mut next_row_index, &mut out);
    out
}

fn attachment_node(
    preview: &super::AttachmentPreview,
) -> (&'static str, serde_json::Map<String, serde_json::Value>) {
    let attrs = serde_json::json!({
        "attachmentId": preview.id, "name": preview.name, "alt": preview.name,
        "mimeType": preview.mime, "size": preview.size
    })
    .as_object()
    .expect("attrs")
    .clone();
    let kind = if preview.mime.starts_with("image/") {
        "image"
    } else {
        "fileAttachment"
    };
    (kind, attrs)
}

fn is_snapshot_newer_than_deletion(
    snapshot: &DocumentSnapshot,
    deleted_seq: Option<u64>,
    base: &DocumentSnapshot,
) -> bool {
    match (snapshot.observed_seq, deleted_seq) {
        (Some(snap_seq), Some(del_seq)) => snap_seq > del_seq,
        (Some(_), None) | (None, None) => snapshot.is_newer_than(base),
        (None, Some(_)) => false,
    }
}

const EMPTY_PROSEMIRROR_DOC: &str = r#"{"type":"doc","content":[{"type":"paragraph"}]}"#;

pub(super) fn normalize_stored_prosemirror(body: Arc<str>) -> Arc<str> {
    if body.trim().is_empty() {
        EMPTY_PROSEMIRROR_DOC.into()
    } else {
        body
    }
}

fn interval_distance(value: Pixels, low: Pixels, high: Pixels) -> f32 {
    if value < low {
        f32::from(low - value)
    } else if value > high {
        f32::from(value - high)
    } else {
        0.0
    }
}

pub(crate) fn drag_scroll_delta(pointer_y: Pixels, viewport: gpui::Bounds<Pixels>) -> Pixels {
    if pointer_y < viewport.top() + px(32.) {
        px(-16.)
    } else if pointer_y > viewport.bottom() - px(32.) {
        px(16.)
    } else {
        px(0.)
    }
}

async fn read_cloud_sync_enabled(runtime: &desktop_runtime::RuntimeHandle) -> Result<bool, String> {
    runtime
        .submit(|services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT id, value_json, 0 AS oversized, 0 AS source_rank FROM app_settings \
                     WHERE id IN ('cloud_sync_enabled', 'legacy_settings_document', 'legacy_main_values_document') \
                     UNION ALL SELECT id, value_json, 0, 1 FROM synced_preferences WHERE id = 'cloud_sync_enabled'"
                        .into(),
                    vec![],
                )
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            let decoded = crate::product::settings::decode(&rows)?;
            Ok(decoded
                .get("cloud_sync_enabled")
                .filter(|setting| setting.source != "Default")
                .and_then(|setting| setting.value.as_bool())
                .unwrap_or(true))
        })
        .map_err(|error| error.to_string())?
        .receive()
        .await
        .map_err(|error| error.to_string())
}
