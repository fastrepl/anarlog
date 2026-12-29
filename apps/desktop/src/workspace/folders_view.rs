use std::{cell::Cell, rc::Rc, sync::Arc};

use desktop_runtime::{CancellationToken, Reply, RuntimeHandle, ServiceError};
use gpui::{
    Anchor, AnyElement, AnyView, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, PathPromptOptions, Pixels, Point, Render, SharedString,
    Subscription, Window, div, prelude::*, px, svg,
};

use super::{
    folders::{self, FolderNotes, Library, Material, MaterialCommand, OutlineRow, Update},
    icon_picker::{IconPicker, IconPickerEvent},
    navigation::Route,
    resource_list::{self as list, Glyph, MenuOwner, dropdown, ghost_icon_button, icon, menu_item},
};
use crate::ui::a11y::Accessible;
use crate::{
    meeting::capture::CaptureService,
    product::{
        cloud::resources::ResourceKind,
        sharing::{
            resource_dialog::{ResourceDialogEvent, ResourceShareDialog},
            shared_library::SharedLibrary,
        },
    },
    ui::{
        components::floating,
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
        wrapped_text::wrapped_text,
    },
};

pub enum FoldersEvent {
    Back,
    SignIn,
    Navigate(crate::workspace::navigation::Route),
    OpenNote(desktop_runtime::SessionId),
    NewNote(Arc<str>),
}

impl EventEmitter<FoldersEvent> for FoldersView {}

fn step_focus(event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
    if event.keystroke.key == "tab" {
        if event.keystroke.modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.stop_propagation();
    }
}

fn row_focus(id: gpui::ElementId, window: &mut Window, cx: &mut App) -> FocusHandle {
    window
        .use_keyed_state(id, cx, |_, cx| cx.focus_handle().tab_stop(true))
        .read(cx)
        .clone()
}

fn note_row_id(id: &desktop_runtime::SessionId) -> SharedString {
    format!("nav-folder-note-{}", id.0).into()
}

fn capture(cx: &App) -> Option<CaptureService> {
    cx.try_global::<crate::meeting::MeetingServices>()
        .map(|services| services.capture.clone())
}

enum Dialog {
    Create {
        input: Entity<TextInput>,
        error: Option<&'static str>,
    },
    Delete(Arc<str>),
}

#[derive(Clone, PartialEq)]
enum Action {
    List,
    Watch,
    Open,
    Notes,
    LoadContext,
    LoadMaterials,
    SaveContext,
    Rename,
    Icon,
    AddFile,
    RemoveFile { id: Arc<str>, name: Arc<str> },
    Delete,
}

impl Action {
    fn is_loading(&self) -> bool {
        matches!(self, Self::LoadContext | Self::LoadMaterials)
    }

    fn can_retry(&self) -> bool {
        self.is_loading() || *self == Self::SaveContext
    }

    fn is_attempt(&self) -> bool {
        matches!(
            self,
            Self::Open
                | Self::Rename
                | Self::Icon
                | Self::AddFile
                | Self::RemoveFile { .. }
                | Self::Delete
        )
    }

    fn label(&self, locale: &str) -> String {
        let label = match self {
            Self::List | Self::Watch | Self::Open => "Folders",
            Self::Notes => "Notes",
            Self::LoadContext | Self::SaveContext => "Context",
            Self::LoadMaterials => "Materials",
            Self::Rename => "Folder name",
            Self::Icon => "Choose folder icon",
            Self::AddFile => "Add file",
            Self::RemoveFile { name, .. } => {
                return crate::i18n::tf_for(locale, "Remove {0}", &[("0", name)]);
            }
            Self::Delete => "Delete folder",
        };
        crate::i18n::t_static(locale, label).to_owned()
    }
}

fn new_claim() -> Arc<str> {
    uuid::Uuid::new_v4().to_string().into()
}

#[derive(Clone)]
struct Place {
    id: Arc<str>,
    path: Arc<str>,
    listed: bool,
    detached: bool,
}

impl Place {
    fn follow(&mut self, library: &Library) -> bool {
        if let Some(path) = library.path(&self.id) {
            self.path = path;
            self.listed = true;
            self.detached = false;
            return true;
        }
        !self.listed && (self.detached || library.paths.contains(&self.path))
    }

    fn replaced(&self, library: &Library, claims: &folders::Claims, moving: Option<&Move>) -> bool {
        if self.detached {
            return true;
        }
        if moving.is_some_and(|moving| self.listed || moving.covers(self)) {
            return false;
        }
        match library.ids.get(&self.path) {
            Some(id) => *id != self.id,
            None => !self.listed && claims.get(&self.path).is_some_and(|id| *id != self.id),
        }
    }
}

impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

struct Move {
    attempt: usize,
    folder: Place,
    renamed: Option<Arc<str>>,
    skipped_list: bool,
}

impl Move {
    fn covers(&self, folder: &Place) -> bool {
        let path = self.renamed.as_ref().unwrap_or(&self.folder.path);
        !folder.listed && folders::is_in_folder(&folder.path, path)
    }

    fn awaits(&self, library: &Library) -> bool {
        let old = &self.folder.path;
        self.renamed.is_some()
            && library.paths.contains(old)
            && library.ids.get(old).is_none_or(|id| *id == self.folder.id)
            && library
                .path(&self.folder.id)
                .is_none_or(|path| path == *old)
    }
}

struct IconChoice {
    folder: Place,
    icon: Glyph,
    attempt: usize,
    saved: bool,
}

struct Problem {
    id: usize,
    folder: Option<Place>,
    action: Action,
    error: ServiceError,
    seen: bool,
}

impl Problem {
    fn reason(&self, replaced: bool, cx: &App) -> (String, &'static str) {
        let fallback = match self.action {
            Action::SaveContext if replaced => {
                return crate::i18n::detached_text_error(&self.error, cx);
            }
            Action::SaveContext => return crate::i18n::unsaved_text_error(&self.error, cx),
            Action::Rename | Action::Icon => "Could not save the folder.",
            Action::List | Action::Watch | Action::Notes => {
                "Something went wrong. Restart Anarlog to try again."
            }
            _ => "Something went wrong. Try again.",
        };
        crate::i18n::action_error_or(&self.error, fallback, cx)
    }
}

struct Editor {
    path: Arc<str>,
    generation: u64,
    id: Option<Arc<str>>,
    claim: Arc<str>,
    name: Entity<TextInput>,
    instructions: Entity<TextInput>,
    saved_instructions: Arc<str>,
    blur: Option<[Subscription; 2]>,
    materials: Vec<Material>,
    _subscriptions: Vec<Subscription>,
}

impl Editor {
    fn place(&self) -> Place {
        Place {
            id: self.id.as_ref().unwrap_or(&self.claim).clone(),
            path: self.path.clone(),
            listed: self.id.is_some(),
            detached: false,
        }
    }
}

#[derive(Default)]
struct OutlineFocus {
    row: Option<FocusHandle>,
    by_keyboard: bool,
    seen_at: Rc<Cell<Option<Pixels>>>,
}

struct ShowMore {
    folder: Arc<str>,
    button: FocusHandle,
    shown: FolderNotes,
}

pub struct FoldersView {
    runtime: RuntimeHandle,
    library: Arc<Library>,
    claims: folders::Claims,
    moving: Option<Move>,
    notes: std::collections::HashMap<Arc<str>, FolderNotes>,
    note_limits: std::collections::HashMap<Arc<str>, usize>,
    stale_notes: std::collections::HashSet<Arc<str>>,
    reading_notes: bool,
    showing_more: Option<ShowMore>,
    outline_focus: OutlineFocus,
    expanded: std::collections::HashSet<Arc<str>>,
    folder_menu: Option<(Point<Pixels>, Arc<str>)>,
    menu_index: Option<usize>,
    menu_focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    selected: Option<Arc<str>>,
    route: Option<Arc<str>>,
    title_bar: Option<AnyView>,
    search: Entity<TextInput>,
    create_focus: FocusHandle,
    list_scroll: gpui::ScrollHandle,
    reveal: Option<FocusHandle>,
    editor: Option<Editor>,
    editor_generation: u64,
    dialog: Option<Dialog>,
    picker: Option<(Entity<IconPicker>, Subscription)>,
    icon_choices: Vec<IconChoice>,
    attempts: usize,
    materials_read: usize,
    icon_focus: FocusHandle,
    actions_open: bool,
    actions_index: Option<usize>,
    actions_focus: FocusHandle,
    more_focus: FocusHandle,
    add_file_focus: FocusHandle,
    body_scroll: gpui::ScrollHandle,
    signed_in: bool,
    sharing: Option<(Entity<ResourceShareDialog>, Subscription)>,
    shared_library: Entity<SharedLibrary>,
    busy: bool,
    problems: Vec<Problem>,
    problem_count: usize,
    unsaved_context: Vec<(Place, Arc<str>)>,
    cancel: CancellationToken,
    focus: FocusHandle,
    dialog_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _locale_subscription: Subscription,
}

impl FoldersView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let placeholder = crate::i18n::t("Search folders...", cx);
        let search = cx.new(|cx| list::sidebar_input(placeholder, cx).label(placeholder));
        search.focus_handle(cx).tab_stop(true);
        let subscription = cx.subscribe(&search, |_, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                cx.notify();
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let search_placeholder = crate::i18n::t("Search folders...", cx);
            this.search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder);
                input.set_label(search_placeholder);
                cx.notify();
            });
            if let Some(Dialog::Create { input, .. }) = &this.dialog {
                let name_label = crate::i18n::t("Folder name", cx);
                input.update(cx, |input, _| input.set_label(name_label));
            }
            if let Some(editor) = &this.editor {
                let name_placeholder = crate::i18n::t("Folder name", cx);
                let instructions_label = crate::i18n::t("Context", cx);
                let instructions_placeholder = crate::i18n::t("Add context for this folder", cx);
                editor.name.update(cx, |input, cx| {
                    input.set_placeholder(name_placeholder);
                    input.set_label(name_placeholder);
                    cx.notify();
                });
                editor.instructions.update(cx, |input, cx| {
                    input.set_placeholder(instructions_placeholder);
                    input.set_label(instructions_label);
                    cx.notify();
                });
            }
            cx.notify();
        });
        let list_scroll = gpui::ScrollHandle::new();
        let shared_library = cx.new(|cx| {
            SharedLibrary::new(
                runtime.clone(),
                ResourceKind::Folder,
                search.clone(),
                list_scroll.clone(),
                cx,
            )
        });
        Self {
            runtime,
            library: Arc::default(),
            claims: Default::default(),
            moving: None,
            notes: Default::default(),
            note_limits: Default::default(),
            stale_notes: Default::default(),
            reading_notes: false,
            showing_more: None,
            outline_focus: Default::default(),
            expanded: std::collections::HashSet::new(),
            folder_menu: None,
            menu_index: None,
            menu_focus: cx.focus_handle(),
            return_focus: None,
            selected: None,
            route: None,
            title_bar: None,
            search,
            create_focus: cx.focus_handle().tab_stop(true),
            list_scroll,
            reveal: None,
            editor: None,
            editor_generation: 0,
            dialog: None,
            picker: None,
            icon_choices: Vec::new(),
            attempts: 0,
            materials_read: 0,
            icon_focus: cx.focus_handle().tab_stop(true),
            actions_open: false,
            actions_index: None,
            actions_focus: cx.focus_handle(),
            more_focus: cx.focus_handle().tab_stop(true),
            add_file_focus: cx.focus_handle().tab_stop(true),
            body_scroll: gpui::ScrollHandle::new(),
            signed_in: false,
            sharing: None,
            shared_library,
            busy: false,
            problems: Vec::new(),
            problem_count: 0,
            unsaved_context: Vec::new(),
            cancel: CancellationToken::new(),
            focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),
            _subscriptions: vec![subscription],
            _locale_subscription: locale_subscription,
        }
    }

    pub(super) fn tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let focused = |input: &Entity<TextInput>| input.focus_handle(cx).is_focused(window);
        let editor = self.editor.as_ref();
        let leaving_context = editor.is_some_and(|editor| focused(&editor.instructions));
        let naming = editor.is_some_and(|editor| focused(&editor.name));
        let composing = editor
            .into_iter()
            .flat_map(|editor| [&editor.name, &editor.instructions])
            .chain([&self.search])
            .any(|input| focused(input) && input.read(cx).buffer.marked.is_some())
            || self
                .picker
                .as_ref()
                .is_some_and(|(picker, _)| picker.read(cx).composing(window, cx));
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.dialog.is_some()
            || self.sharing.is_some()
            || composing
        {
            return;
        }
        step_focus(event, window, cx);
        if leaving_context {
            self.commit_instructions(cx);
        }
        if naming {
            self.commit_name(cx);
        }
        if let Some((picker, _)) = &self.picker
            && !picker.focus_handle(cx).contains_focused(window, cx)
        {
            self.close_picker(window, cx);
        }
        self.reveal = window.focused(cx);
        self.shared_library
            .update(cx, |library, cx| library.reveal_focused(window, cx));
        cx.notify();
    }

    fn revealed(
        &self,
        focus: &FocusHandle,
        scroll: &gpui::ScrollHandle,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        self.reveal.as_ref().filter(|reveal| *reveal == focus)?;
        let view = cx.weak_entity();
        let scroll = list::scroll_into_view(scroll.clone(), move |cx| {
            let _ = view.update(cx, |this, cx| {
                this.reveal = None;
                cx.notify();
            });
        });
        Some(div().absolute().inset(px(-5.)).child(scroll))
    }

    fn share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.editor.as_ref().map(|editor| editor.path.clone()) else {
            return;
        };
        let title = folders::display_name(&path).into();
        let runtime = self.runtime.clone();
        let dialog = cx.new(|cx| {
            ResourceShareDialog::new(runtime, ResourceKind::Folder, path, title, window, cx)
        });
        let subscription = cx.subscribe(&dialog, |this, _, event, cx| {
            this.sharing = None;
            if let ResourceDialogEvent::Navigate(route) = event {
                cx.emit(FoldersEvent::Navigate(route.clone()));
            }
            cx.notify();
        });
        self.sharing = Some((dialog, subscription));
        cx.notify();
    }

    fn toggle_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.actions_open {
            self.close_actions(window, cx);
            return;
        }
        self.actions_open = true;
        self.actions_index = None;
        self.actions_focus = cx.focus_handle();
        self.actions_focus.focus(window, cx);
        cx.notify();
    }

    fn close_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.actions_open = false;
        self.more_focus.focus(window, cx);
        cx.notify();
    }

    fn choose_action(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_actions(window, cx);
        let Some(path) = self.editor.as_ref().map(|editor| editor.path.clone()) else {
            return;
        };
        if index == 0 {
            cx.emit(FoldersEvent::NewNote(path));
        } else {
            self.dialog = Some(Dialog::Delete(path));
            self.focus_dialog(window, cx);
        }
    }

    fn actions_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "tab" => {
                self.close_actions(window, cx);
                return;
            }
            _ if event.keystroke.modifiers.modified() => return,
            "escape" => self.close_actions(window, cx),
            key @ ("up" | "down") => {
                self.actions_index = list::step_menu(self.actions_index, &[0, 1], key == "down");
            }
            "enter" => {
                if let Some(index) = self.actions_index {
                    self.choose_action(index, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn set_title_bar(&mut self, leading: AnyView) {
        self.title_bar = Some(leading);
    }

    pub(super) fn in_title_bar(&self) -> bool {
        self.title_bar.is_some() && self.route.is_some()
    }

    pub fn set_signed_in(&mut self, signed_in: bool, cx: &mut Context<Self>) {
        self.signed_in = signed_in;
        cx.notify();
    }

    pub fn watch(&mut self, cx: &mut Context<Self>) {
        list::watch(
            &self.runtime,
            folders::LIBRARY_SQL,
            self.cancel.clone(),
            cx,
            |this, rows, cx| {
                let rows = rows.map_err(super::mutations::failure);
                if let Some(rows) = this.settle(None, Action::List, rows) {
                    this.apply_library(folders::decode_library(&rows), cx);
                }
                cx.notify();
            },
        );
        list::watch_changes(
            &self.runtime,
            folders::NOTES_CHANGES_SQL,
            self.cancel.clone(),
            cx,
            |this, changed, cx| {
                let changed = changed.map_err(super::mutations::failure);
                if this.settle(None, Action::Watch, changed).is_none() {
                    cx.notify();
                    return;
                }
                let open = this.note_limits.keys().cloned().collect::<Vec<_>>();
                this.refresh_notes(open, cx);
            },
        );
    }

    fn refresh_notes(&mut self, paths: impl IntoIterator<Item = Arc<str>>, cx: &mut Context<Self>) {
        const READ_RETRY: std::time::Duration = std::time::Duration::from_millis(500);
        const READ_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30);

        self.stale_notes.extend(paths);
        if self.reading_notes || self.stale_notes.is_empty() {
            return;
        }
        self.reading_notes = true;
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let mut retry: Option<std::time::Duration> = None;
            loop {
                let Ok(Some((path, limit))) = this.update(cx, |this, _| {
                    this.stale_notes
                        .retain(|path| this.note_limits.contains_key(path));
                    let next = this.stale_notes.iter().next().cloned();
                    match next {
                        Some(path) => {
                            this.stale_notes.remove(&path);
                            let limit = this.note_limits[&path];
                            Some((path, limit))
                        }
                        None => {
                            this.reading_notes = false;
                            None
                        }
                    }
                }) else {
                    break;
                };
                let rows = async {
                    runtime
                        .read_display_rows(
                            CancellationToken::new(),
                            folders::FOLDER_NOTES_SQL.into(),
                            vec![path.to_string().into(), (limit + 1).into()],
                            "title",
                        )?
                        .receive()
                        .await
                }
                .await;
                let failed = this.update(cx, |this, cx| match rows {
                    Ok(rows) => {
                        this.settle(Some(this.place(&path)), Action::Notes, Ok(()));
                        if this.note_limits.get(&path) == Some(&limit) {
                            this.notes.insert(path, folders::decode_notes(&rows, limit));
                            cx.notify();
                        }
                        None
                    }
                    Err(desktop_runtime::ServiceError::Busy) => {
                        this.stale_notes.insert(path);
                        Some(desktop_runtime::ServiceError::Busy)
                    }
                    Err(desktop_runtime::ServiceError::Closed) => {
                        Some(desktop_runtime::ServiceError::Closed)
                    }
                    Err(error) => {
                        if this.note_limits.contains_key(&path) {
                            this.settle::<()>(Some(this.place(&path)), Action::Notes, Err(error));
                        }
                        cx.notify();
                        None
                    }
                });
                match failed {
                    Ok(None) => retry = None,
                    Ok(Some(desktop_runtime::ServiceError::Closed)) | Err(_) => break,
                    Ok(Some(error)) => {
                        let delay =
                            retry.map_or(READ_RETRY, |delay| (delay * 2).min(READ_RETRY_MAX));
                        retry = Some(delay);
                        tracing::warn!(%error, ?delay, "folder notes could not be read");
                        cx.background_executor().timer(delay).await;
                    }
                }
            }
        })
        .detach();
    }

    fn sync_note_watches(&mut self, cx: &mut Context<Self>) {
        let open = self
            .expanded
            .iter()
            .filter(|path| self.library.paths.contains(*path))
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        self.note_limits.retain(|path, _| open.contains(path));
        self.notes.retain(|path, _| open.contains(path));
        self.problems.retain(|problem| {
            problem.action != Action::Notes
                || problem
                    .folder
                    .as_ref()
                    .is_some_and(|folder| open.contains(&folder.path))
        });
        let opened = open
            .into_iter()
            .filter(|path| !self.note_limits.contains_key(path))
            .collect::<Vec<_>>();
        for path in &opened {
            self.note_limits.insert(path.clone(), folders::NOTE_PAGE);
        }
        self.refresh_notes(opened, cx);
    }

    fn show_more_notes(
        &mut self,
        path: Arc<str>,
        event: &gpui::ClickEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.outline_focus = OutlineFocus::default();
        self.showing_more = window
            .focused(cx)
            .filter(|_| event.is_keyboard())
            .zip(self.notes.get(&path).cloned())
            .map(|(button, shown)| ShowMore {
                folder: path.clone(),
                button,
                shown,
            });
        if let Some(limit) = self.note_limits.get_mut(&path) {
            *limit += folders::NOTE_PAGE;
            self.refresh_notes([path], cx);
        }
    }

    fn focus_shown_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(more) = self
            .showing_more
            .take_if(|more| self.notes.get(&more.folder) != Some(&more.shown))
        else {
            return;
        };
        let Some(notes) = self
            .notes
            .get(&more.folder)
            .map(|page| &page.notes)
            .filter(|notes| !notes.is_empty() && more.button.is_focused(window))
        else {
            return;
        };
        let next = notes
            .iter()
            .rposition(|(id, _)| more.shown.notes.iter().any(|(shown, _)| shown == id))
            .map_or(0, |last| (last + 1).min(notes.len() - 1));
        row_focus(note_row_id(&notes[next].0).into(), window, cx).focus(window, cx);
    }

    fn apply_library(&mut self, library: Library, cx: &mut Context<Self>) {
        if let Some(moving) = &mut self.moving
            && moving.awaits(&library)
        {
            moving.skipped_list = true;
            return;
        }
        self.moving.take_if(|moving| moving.renamed.is_some());
        self.library = Arc::new(library);
        let library = &self.library;
        self.claims = library
            .paths
            .iter()
            .filter(|path| !library.ids.contains_key(*path))
            .map(|path| {
                let claim = self.claims.remove(path).unwrap_or_else(new_claim);
                (path.clone(), claim)
            })
            .collect();
        self.forget_missing_folders();
        let library = &self.library;
        if let Some(editor) = self.editor.as_mut().filter(|editor| editor.id.is_none()) {
            editor.id = library
                .path(&editor.claim)
                .is_some()
                .then(|| editor.claim.clone());
        }
        self.sync_note_watches(cx);
        self.follow_route(cx);
        if self.editor.as_ref().is_some_and(|editor| {
            !self.library.paths.contains(&editor.path)
                || editor.place().replaced(&self.library, &self.claims, None)
                || (editor.id.is_some() && !self.library.ids.contains_key(&editor.path))
        }) {
            if self.editor.as_ref().is_some_and(|editor| {
                editor.id.is_some() || self.library.paths.contains(&editor.path)
            }) {
                self.commit_instructions(cx);
            }
            self.editor = None;
        }
        self.sync_editor(cx);
    }

    fn list_renamed(&mut self, attempt: usize, cx: &mut Context<Self>) {
        let reply = folders::library(&self.runtime);
        self.run(
            reply,
            move |this, library, cx| {
                let Some(moving) = this.moving.take_if(|moving| moving.attempt == attempt) else {
                    return;
                };
                if moving.skipped_list && library.is_ok() {
                    this.moving = Some(Move {
                        skipped_list: false,
                        ..moving
                    });
                    this.list_renamed(attempt, cx);
                    return;
                }
                match library {
                    Ok(library) => this.apply_library(library, cx),
                    Err(error) => tracing::warn!(%error, "renamed folder was not listed"),
                }
            },
            cx,
        );
    }

    fn forget_missing_folders(&mut self) {
        let (library, claims, moving) = (&self.library, &self.claims, self.moving.as_ref());
        let replaced = |folder: &Place| folder.replaced(library, claims, moving);
        let keep = |folder: &mut Place| {
            let kept = folder.follow(library) || moving.is_some_and(|moving| moving.covers(folder));
            folder.detached = replaced(folder);
            kept
        };
        self.icon_choices.retain_mut(|choice| {
            keep(&mut choice.folder)
                && !replaced(&choice.folder)
                && (!choice.saved || library.icon(&choice.folder.path) != choice.icon)
        });
        self.problems.retain_mut(|problem| {
            let Some(folder) = &mut problem.folder else {
                return true;
            };
            keep(folder) && (problem.action == Action::SaveContext || !replaced(folder))
        });
        self.unsaved_context.retain_mut(|(folder, _)| keep(folder));
    }

    fn is_known(&self, folder: &mut Place) -> bool {
        folder.follow(&self.library)
            || self
                .moving
                .as_ref()
                .is_some_and(|moving| moving.covers(folder))
    }

    fn is_replaced(&self, folder: &Place) -> bool {
        folder.replaced(&self.library, &self.claims, self.moving.as_ref())
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.actions_open = false;
        self.folder_menu = None;
        self.picker = None;
        self.commit_instructions(cx);
        self.forget_attempts();
    }

    pub fn set_route(&mut self, id: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.editor.as_ref().is_some_and(|editor| editor.id != id) {
            self.commit_name(cx);
        }
        self.route = id.clone();
        let Some(id) = id else { return };
        self.problems
            .retain(|problem| problem.action != Action::Open);
        let shown = id.clone();
        let reply = self
            .runtime
            .read(CancellationToken::new(), move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT path FROM folders WHERE id=? AND deleted_at IS NULL".into(),
                        vec![serde_json::json!(id)],
                    )
                    .await
                    .map_err(super::mutations::failure)?;
                Ok(rows
                    .first()
                    .and_then(|row| row["path"].as_str())
                    .map(Arc::<str>::from))
            });
        self.run(
            reply,
            move |this, path, cx| {
                if this.route.as_ref() != Some(&shown) {
                    return;
                }
                let Some(path) = this.settle(None, Action::Open, path) else {
                    return;
                };
                match path {
                    Some(_) if this.library.ids.values().any(|id| *id == shown) => {
                        this.follow_route(cx);
                        this.sync_editor(cx);
                    }
                    Some(path) => this.select(path, cx),
                    None => this.leave_route(cx),
                }
            },
            cx,
        );
    }

    fn follow_route(&mut self, cx: &mut Context<Self>) {
        let Some(id) = &self.route else { return };
        let Some(path) = self.library.path(id) else {
            self.leave_route(cx);
            return;
        };
        self.selected = Some(path.clone());
        if self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.id.as_ref() == Some(id) && editor.path != path)
        {
            self.move_editor(path, cx);
        }
    }

    fn move_editor(&mut self, path: Arc<str>, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        self.editor_generation += 1;
        let generation = self.editor_generation;
        editor.generation = generation;
        editor.path = path.clone();
        self.picker = None;
        let name = folders::display_name(&path);
        editor.name.update(cx, |input, cx| {
            if input.buffer.text != name {
                input.set_text(name.into(), cx)
            }
        });
        self.load_instructions(path.clone(), generation, cx);
        self.refresh_materials(path, generation, cx);
    }

    fn leave_route(&mut self, cx: &mut Context<Self>) {
        self.route = None;
        cx.emit(FoldersEvent::Navigate(
            crate::workspace::navigation::Route::Folders,
        ));
    }

    pub(super) fn library(&self) -> &Library {
        &self.library
    }

    pub(super) fn icon(&self, path: &str) -> Glyph {
        let folder = self.place(path);
        self.icon_choices
            .iter()
            .find(|choice| choice.folder == folder)
            .map(|choice| choice.icon.clone())
            .unwrap_or_else(|| self.library.icon(path))
    }

    fn place(&self, path: &str) -> Place {
        self.editor
            .as_ref()
            .filter(|editor| &*editor.path == path)
            .map(Editor::place)
            .unwrap_or_else(|| {
                let id = self.library.ids.get(path);
                Place {
                    id: id
                        .or_else(|| self.claims.get(path))
                        .cloned()
                        .unwrap_or_else(new_claim),
                    path: path.into(),
                    listed: id.is_some(),
                    detached: false,
                }
            })
    }

    fn target(&self, folder: &Place) -> folders::Target {
        folders::Target {
            path: folder.path.clone(),
            claim: (!folder.listed).then(|| folder.id.clone()),
            claims: self.claims.clone(),
        }
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.icon_focus.focus(window, cx);
        cx.notify();
    }

    fn icon_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && self.picker.is_some() {
            self.close_picker(window, cx);
            cx.stop_propagation();
        } else {
            self.tab(event, window, cx);
        }
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.picker.is_some() {
            self.close_picker(window, cx);
            return;
        }
        if self.busy || self.dialog.is_some() || self.sharing.is_some() {
            return;
        }
        let generation = editor.generation;
        let picker = cx.new(|cx| IconPicker::new(self.icon(&editor.path), cx));
        let subscription = cx.subscribe_in(&picker, window, move |this, _, event, window, cx| {
            let IconPickerEvent::Changed { icon, close } = event;
            let Some(folder) = this.editor_at(generation).map(|editor| editor.place()) else {
                this.close_picker(window, cx);
                return;
            };
            this.attempts += 1;
            let attempt = this.attempts;
            this.icon_choices.retain(|choice| choice.folder != folder);
            this.icon_choices.push(IconChoice {
                folder: folder.clone(),
                icon: icon.clone(),
                attempt,
                saved: false,
            });
            let reply = folders::update(
                &this.runtime,
                this.target(&folder),
                Update::Icon(icon.clone()),
            );
            this.run(
                reply,
                move |this, saved, _| {
                    let Some(index) = this
                        .icon_choices
                        .iter()
                        .position(|choice| choice.attempt == attempt)
                    else {
                        return;
                    };
                    let folder = this.icon_choices[index].folder.clone();
                    let choice = &mut this.icon_choices[index];
                    choice.saved = true;
                    let shown = this.library.icon(&folder.path) == choice.icon;
                    if this.settle(Some(folder), Action::Icon, saved).is_none() || shown {
                        this.icon_choices.remove(index);
                    }
                },
                cx,
            );
            if *close {
                this.close_picker(window, cx);
            }
            cx.notify();
        });
        picker.update(cx, |picker, cx| picker.focus_search(window, cx));
        self.picker = Some((picker, subscription));
        cx.notify();
    }

    fn active(&self) -> Option<Arc<str>> {
        self.selected
            .clone()
            .filter(|path| self.library.paths.contains(path))
    }

    pub(super) fn select(&mut self, path: Arc<str>, cx: &mut Context<Self>) {
        self.selected = Some(path);
        self.actions_open = false;
        self.sync_editor(cx);
        cx.notify();
    }

    fn sync_editor(&mut self, cx: &mut Context<Self>) {
        let active = self.active();
        if self.editor.as_ref().map(|editor| &editor.path) == active.as_ref() {
            return;
        }
        self.commit_instructions(cx);
        self.forget_attempts();
        self.problems.retain(|problem| !problem.action.is_loading());
        self.picker = None;
        self.editor = active.map(|path| self.build_editor(path, cx));
    }

    fn build_editor(&mut self, path: Arc<str>, cx: &mut Context<Self>) -> Editor {
        let name_placeholder = crate::i18n::t("Folder name", cx);
        let name = cx.new(|cx| {
            let mut input = TextInput::new(name_placeholder, cx)
                .inline()
                .label(name_placeholder);
            input.set_text(folders::display_name(&path).into(), cx);
            input
        });
        name.focus_handle(cx).tab_stop(true);
        let instructions_label = crate::i18n::t("Context", cx);
        let instructions_placeholder = crate::i18n::t("Add context for this folder", cx);
        let folder = self.place(&path);
        let unsaved = self.unsaved(&folder).unwrap_or_default();
        let instructions = cx.new(|cx| {
            let mut input = TextInput::new(instructions_placeholder, cx)
                .inline()
                .label(instructions_label)
                .multiline()
                .rows(4, Some(4));
            input.set_text(unsaved.to_string(), cx);
            input
        });
        instructions.focus_handle(cx).tab_stop(true);
        let subscriptions = vec![cx.subscribe(&name, |this, _, event, cx| {
            if matches!(event, InputEvent::Submitted) {
                this.commit_name(cx);
            }
        })];
        self.editor_generation += 1;
        let generation = self.editor_generation;
        let editor = Editor {
            path: path.clone(),
            generation,
            id: folder.listed.then(|| folder.id.clone()),
            claim: folder.id,
            name,
            instructions,
            saved_instructions: unsaved,
            blur: None,
            materials: Vec::new(),
            _subscriptions: subscriptions,
        };
        self.load_instructions(path.clone(), generation, cx);
        self.refresh_materials(path, generation, cx);
        editor
    }

    fn editor_at(&mut self, generation: u64) -> Option<&mut Editor> {
        self.editor
            .as_mut()
            .filter(|editor| editor.generation == generation)
    }

    fn load_instructions(&mut self, path: Arc<str>, generation: u64, cx: &mut Context<Self>) {
        let reply = folders::context(&self.runtime, path.clone());
        self.run(
            reply,
            move |this, stored, cx| {
                let Some(folder) = this.editor_at(generation).map(|editor| editor.place()) else {
                    return;
                };
                let stored = this.settle(Some(folder.clone()), Action::LoadContext, stored);
                if this.unsaved(&folder).is_some() {
                    return;
                }
                let unlisted = this.moving.is_none() && !this.library.paths.contains(&path);
                if let Some((editor, stored)) = this.editor_at(generation).zip(stored) {
                    let text = stored.text;
                    let typed = editor.instructions.read(cx).buffer.text.as_str();
                    let untouched = typed.is_empty() && editor.saved_instructions.is_empty();
                    if untouched {
                        editor.saved_instructions = text.clone();
                        editor
                            .instructions
                            .update(cx, |input, cx| input.set_text(text.to_string(), cx));
                    } else if typed != editor.saved_instructions.as_ref() {
                        editor.saved_instructions = text;
                    }
                    if let Some(id) = stored
                        .id
                        .filter(|_| (untouched || unlisted) && editor.id.is_none())
                    {
                        editor.claim = id.clone();
                        this.claims.insert(path, id);
                    }
                }
            },
            cx,
        );
    }

    fn refresh_materials(&mut self, path: Arc<str>, generation: u64, cx: &mut Context<Self>) {
        self.attempts += 1;
        let read = self.attempts;
        self.materials_read = read;
        let reply = folders::materials(&self.runtime, path);
        self.run(
            reply,
            move |this, materials, cx| {
                if this.materials_read != read {
                    return;
                }
                let Some(folder) = this.editor_at(generation).map(|editor| editor.place()) else {
                    return;
                };
                let listed = this.settle(Some(folder), Action::LoadMaterials, materials);
                if let Some((editor, materials)) = this.editor_at(generation).zip(listed) {
                    editor.materials = materials;
                    this.forget_removed(cx);
                }
            },
            cx,
        );
    }

    fn forget_removed(&mut self, cx: &mut Context<Self>) {
        let failed = self
            .problems
            .iter()
            .filter_map(|problem| match &problem.action {
                Action::RemoveFile { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if failed.is_empty() {
            return;
        }
        let reply = folders::live_materials(&self.runtime, failed.clone());
        self.run(
            reply,
            move |this, live, _| {
                let Ok(live) = live else { return };
                this.problems.retain(|problem| match &problem.action {
                    Action::RemoveFile { id, .. } => !failed.contains(id) || live.contains(id),
                    _ => true,
                });
            },
            cx,
        );
    }

    fn run<T: 'static>(
        &mut self,
        reply: desktop_runtime::Result<Reply<T>>,
        then: impl FnOnce(&mut Self, desktop_runtime::Result<T>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                then(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn settle<T>(
        &mut self,
        mut folder: Option<Place>,
        action: Action,
        result: desktop_runtime::Result<T>,
    ) -> Option<T> {
        let listed = folder.as_mut().is_none_or(|folder| self.is_known(folder));
        self.problems
            .retain(|problem| problem.folder != folder || problem.action != action);
        let error = match result {
            Ok(value) => return Some(value),
            Err(error) => error,
        };
        if action == Action::SaveContext {
            tracing::error!(%error, "folder context was not saved");
        } else {
            tracing::warn!(%error, "folder action failed");
        }
        if !listed {
            return None;
        }
        self.problem_count += 1;
        self.problems.push(Problem {
            id: self.problem_count,
            folder,
            action,
            error,
            seen: false,
        });
        None
    }

    fn forget_attempts(&mut self) {
        self.problems
            .retain(|problem| !problem.seen || !problem.action.is_attempt());
    }

    fn unsaved(&self, folder: &Place) -> Option<Arc<str>> {
        self.unsaved_context
            .iter()
            .find(|(other, _)| other == folder)
            .map(|(_, text)| text.clone())
    }

    fn retry(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(problem) = self.problems.iter().find(|problem| problem.id == id) else {
            return;
        };
        let Some(folder) = problem.folder.clone() else {
            return;
        };
        let action = problem.action.clone();
        let text = self.unsaved(&folder);
        if action == Action::SaveContext && self.is_replaced(&folder) {
            if let Some(text) = text {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string()));
            }
            return;
        }
        if let Some(editor) = &self.editor {
            let focus = match action {
                Action::LoadMaterials => self.add_file_focus.clone(),
                _ => editor.instructions.focus_handle(cx),
            };
            focus.focus(window, cx);
        }
        let open = self
            .editor
            .as_ref()
            .filter(|editor| editor.place() == folder)
            .map(|editor| (editor.path.clone(), editor.generation));
        match (action, open, text) {
            (Action::LoadContext, Some((path, generation)), _) => {
                self.load_instructions(path, generation, cx)
            }
            (Action::LoadMaterials, Some((path, generation)), _) => {
                self.refresh_materials(path, generation, cx)
            }
            (Action::SaveContext, Some(_), _) => self.commit_instructions(cx),
            (Action::SaveContext, None, Some(text)) => self.save_context(folder, text, cx),
            _ => {}
        }
        cx.notify();
    }

    fn commit_name(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.busy || self.moving.is_some() {
            return;
        }
        let folder = editor.place();
        let path = folder.path.clone();
        let generation = editor.generation;
        let current = folders::display_name(&path).to_owned();
        let draft = editor.name.read(cx).buffer.text.trim().to_owned();
        let parent = path.rsplit_once('/').map(|(parent, _)| parent);
        let renamed = match parent {
            Some(parent) => format!("{parent}/{draft}"),
            None => draft.clone(),
        };
        if draft.is_empty()
            || draft.contains('/')
            || draft == "."
            || draft == ".."
            || renamed == *path
        {
            let name = editor.name.clone();
            name.update(cx, |input, cx| input.set_text(current, cx));
            return;
        }
        self.commit_instructions(cx);
        self.busy = true;
        self.attempts += 1;
        let attempt = self.attempts;
        self.moving = Some(Move {
            attempt,
            folder: folder.clone(),
            renamed: None,
            skipped_list: false,
        });
        let reply = folders::rename(
            &self.runtime,
            self.target(&folder),
            renamed.into(),
            capture(cx),
        );
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match this.settle(Some(folder.clone()), Action::Rename, result) {
                    Some(renamed) => {
                        let moved = this
                            .expanded
                            .iter()
                            .filter(|open| folders::is_in_folder(open, &path))
                            .cloned()
                            .collect::<Vec<_>>();
                        for open in moved {
                            this.expanded.remove(&open);
                            this.expanded
                                .insert(format!("{renamed}{}", &open[path.len()..]).into());
                        }
                        let places = this
                            .problems
                            .iter_mut()
                            .filter_map(|problem| problem.folder.as_mut())
                            .chain(this.unsaved_context.iter_mut().map(|(place, _)| place))
                            .chain(
                                this.icon_choices
                                    .iter_mut()
                                    .map(|choice| &mut choice.folder),
                            );
                        for place in places.filter(|place| {
                            !place.listed
                                && !place.detached
                                && folders::is_in_folder(&place.path, &path)
                        }) {
                            place.path = format!("{renamed}{}", &place.path[path.len()..]).into();
                            this.claims.insert(place.path.clone(), place.id.clone());
                        }
                        this.moving = Some(Move {
                            attempt,
                            folder,
                            renamed: Some(renamed.clone()),
                            skipped_list: false,
                        })
                        .filter(|moving| moving.awaits(&this.library));
                        if this.moving.is_some() {
                            this.list_renamed(attempt, cx);
                        }
                        this.forget_missing_folders();
                        this.sync_note_watches(cx);
                        if this.editor_at(generation).is_some() {
                            this.selected = Some(renamed.clone());
                            this.move_editor(renamed, cx);
                        }
                    }
                    None => {
                        this.moving = None;
                        this.forget_missing_folders();
                        if let Some(editor) = this.editor_at(generation) {
                            editor
                                .name
                                .update(cx, |input, cx| input.set_text(current, cx));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn name_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            self.tab(event, window, cx);
            return;
        }
        let Some(editor) = &self.editor else { return };
        let name = folders::display_name(&editor.path);
        let edited = editor.name.read(cx).buffer.text != name;
        if edited {
            editor
                .name
                .update(cx, |input, cx| input.set_text(name.to_owned(), cx));
        } else {
            self.focus.focus(window, cx);
        }
        cx.stop_propagation();
    }

    fn commit_instructions(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        let text: Arc<str> = editor.instructions.read(cx).buffer.text.as_str().into();
        let folder = editor.place();
        let refused = self.problems.iter().any(|problem| {
            problem.action == Action::SaveContext && problem.folder.as_ref() == Some(&folder)
        });
        if text == editor.saved_instructions && !refused {
            return;
        }
        let Some(editor) = &mut self.editor else {
            return;
        };
        editor.saved_instructions = text.clone();
        self.save_context(folder, text, cx);
    }

    fn save_context(&mut self, mut folder: Place, text: Arc<str>, cx: &mut Context<Self>) {
        folder.detached = self.is_replaced(&folder);
        if self.is_known(&mut folder) {
            self.unsaved_context.retain(|(other, _)| *other != folder);
            self.unsaved_context.push((folder.clone(), text.clone()));
        }
        if folder.detached && !folder.listed {
            self.settle::<()>(
                Some(folder),
                Action::SaveContext,
                Err(ServiceError::Conflict),
            );
            cx.notify();
            return;
        }
        let reply = if folder.listed {
            folders::save_instructions(&self.runtime, folder.id, text.clone())
        } else {
            let target = self.target(&folder);
            folders::update(&self.runtime, target, Update::Instructions(text.clone()))
        };
        self.run(
            reply,
            move |this, result, _| {
                let Some(index) = this
                    .unsaved_context
                    .iter()
                    .position(|(_, newest)| Arc::ptr_eq(newest, &text))
                else {
                    return;
                };
                let folder = Some(this.unsaved_context[index].0.clone());
                if this
                    .settle(folder.clone(), Action::SaveContext, result)
                    .is_some()
                {
                    this.unsaved_context.remove(index);
                    this.settle(folder, Action::LoadContext, Ok(()));
                }
            },
            cx,
        );
    }

    fn end_composition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        for input in [&editor.name, &editor.instructions] {
            if !input.focus_handle(cx).is_focused(window) {
                input.update(cx, |input, cx| {
                    input.buffer.unmark();
                    cx.notify();
                });
            }
        }
    }

    fn add_material(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.busy {
            return;
        }
        let folder = editor.place();
        let path = folder.path.clone();
        let generation = editor.generation;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::i18n::t_shared("Add file", cx)),
        });
        let runtime = self.runtime.clone();
        self.busy = true;
        cx.spawn(async move |this, cx| {
            let result = async {
                let paths = picker
                    .await
                    .map_err(super::mutations::failure)?
                    .map_err(super::mutations::failure)?;
                let Some(file) = paths.and_then(|paths| paths.into_iter().next()) else {
                    return Ok(());
                };
                folders::material_command(&runtime, path.clone(), MaterialCommand::Import(file))?
                    .receive()
                    .await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.settle(Some(folder), Action::AddFile, result);
                if this.editor_at(generation).is_some() {
                    this.refresh_materials(path, generation, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_material(
        &mut self,
        Material { id, name }: Material,
        focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.editor else { return };
        if self.busy || self.dialog.is_some() || self.sharing.is_some() {
            return;
        }
        let folder = editor.place();
        let path = folder.path.clone();
        self.busy = true;
        let reply = folders::material_command(
            &self.runtime,
            path.clone(),
            MaterialCommand::Remove(id.clone()),
        );
        let runtime = self.runtime.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut result = async { reply?.receive().await }.await;
            if result.is_err() {
                let live = async {
                    folders::live_materials(&runtime, vec![id.clone()])?
                        .receive()
                        .await
                }
                .await;
                if live.is_ok_and(|live| live.is_empty()) {
                    result = Ok(());
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                let action = Action::RemoveFile {
                    id: id.clone(),
                    name,
                };
                let removed = this.settle(Some(folder), action, result).is_some();
                if removed && focus.is_focused(window) {
                    this.add_file_focus.focus(window, cx);
                }
                if let Some(editor) = &mut this.editor {
                    editor
                        .materials
                        .retain(|material| !removed || material.id != id);
                    let (path, generation) = (editor.path.clone(), editor.generation);
                    this.refresh_materials(path, generation, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let label = crate::i18n::t("Folder name", cx);
        let input = cx.new(|cx| TextInput::new("", cx).inline().label(label));
        input.focus_handle(cx).tab_stop(true);
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::Submitted => this.submit_create(window, cx),
                InputEvent::Changed => {
                    if let Some(Dialog::Create { error, .. }) = &mut this.dialog {
                        *error = None;
                    }
                    cx.notify();
                }
                InputEvent::Rejected => {}
            });
        input.focus_handle(cx).focus(window, cx);
        self._subscriptions.truncate(1);
        self._subscriptions.push(subscription);
        self.return_focus = Some(self.create_focus.clone());
        self.dialog_focus = cx.focus_handle();
        self.dialog = Some(Dialog::Create { input, error: None });
        cx.notify();
    }

    fn submit_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Create { input, error }) = &mut self.dialog else {
            return;
        };
        if self.busy {
            return;
        }
        let name = input.read(cx).buffer.text.trim().to_owned();
        if name.is_empty() || name.contains('/') || matches!(name.as_str(), "." | "..") {
            *error = Some("Enter a valid folder name.");
            cx.notify();
            return;
        }
        self.busy = true;
        let reply = folders::create(&self.runtime, name.into());
        cx.spawn_in(window, async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(path) => {
                        this.dismiss_dialog(window, cx);
                        this.select(path, cx);
                    }
                    Err(_) => {
                        if let Some(Dialog::Create { error, .. }) = &mut this.dialog {
                            *error = Some("Could not save the folder.");
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Delete(path)) = &self.dialog else {
            return;
        };
        if self.busy {
            return;
        }
        let path = path.clone();
        let folder = self.place(&path);
        let generation = self
            .editor
            .as_ref()
            .filter(|editor| editor.path == path)
            .map(|editor| editor.generation);
        self.busy = true;
        let reply = folders::delete(&self.runtime, self.target(&folder), capture(cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.dismiss_dialog(window, cx);
                if this.settle(Some(folder), Action::Delete, result).is_some() {
                    this.expanded
                        .retain(|open| !folders::is_in_folder(open, &path));
                    this.sync_note_watches(cx);
                    if this.selected.as_ref() == Some(&path) {
                        this.selected = None;
                    }
                    if generation.is_some_and(|generation| this.editor_at(generation).is_some()) {
                        this.editor = None;
                    }
                    this.sync_editor(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy {
            self.dismiss_dialog(window, cx);
            cx.notify();
        }
    }

    fn dialog_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        match (event.keystroke.key.as_str(), &self.dialog) {
            ("escape", _) => self.close_dialog(window, cx),
            ("tab", Some(dialog))
                if !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && !modifiers.function
                    && !matches!(dialog, Dialog::Create { input, .. } if input.read(cx).buffer.marked.is_some()) =>
            {
                loop {
                    step_focus(event, window, cx);
                    if self.dialog_focus.contains_focused(window, cx) {
                        break;
                    }
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn dismiss_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_focus.contains_focused(window, cx)
            && let Some(focus) = self.return_focus.take()
        {
            focus.focus(window, cx);
        }
        self.dialog = None;
    }

    fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.return_focus = window.focused(cx);
        self.dialog_focus = cx.focus_handle();
        self.dialog_focus.focus(window, cx);
    }

    fn set_expanded(&mut self, path: Arc<str>, expanded: bool, cx: &mut Context<Self>) {
        if expanded {
            self.expanded.insert(path);
        } else {
            self.expanded.remove(&path);
        }
        self.sync_note_watches(cx);
        cx.notify();
    }

    fn open_folder_menu(
        &mut self,
        path: Arc<str>,
        position: Point<Pixels>,
        in_nav: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_menu = None;
        let chosen = path.clone();
        if !list::native_context_menu(
            position,
            &folder_menu_items(cx),
            window,
            cx,
            move |this, index, window, cx| this.choose_from_menu(chosen, index, in_nav, window, cx),
        ) {
            self.folder_menu = Some((position, path));
            self.menu_index = None;
            self.return_focus = window.focused(cx);
            self.menu_focus = cx.focus_handle();
            self.menu_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn choose_from_menu(
        &mut self,
        path: Arc<str>,
        index: usize,
        in_nav: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_folder_menu(window, cx);
        self.choose_folder_action(path, index, in_nav, cx);
        if self.dialog.is_some() {
            self.focus_dialog(window, cx);
        }
    }

    fn menu_key(
        &mut self,
        event: &KeyDownEvent,
        in_nav: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "tab" => {
                self.dismiss_folder_menu(window, cx);
                return;
            }
            _ if event.keystroke.modifiers.modified() => return,
            "escape" => {
                self.dismiss_folder_menu(window, cx);
            }
            key @ ("up" | "down") => {
                let items = folder_menu_items(cx);
                let enabled = (0..items.len())
                    .filter(|index| !items[*index].disabled)
                    .collect::<Vec<_>>();
                self.menu_index = list::step_menu(self.menu_index, &enabled, key == "down");
            }
            "enter" => {
                if let Some(((_, path), index)) = self.folder_menu.clone().zip(self.menu_index) {
                    self.choose_from_menu(path, index, in_nav, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn choose_folder_action(
        &mut self,
        path: Arc<str>,
        index: usize,
        in_nav: bool,
        cx: &mut Context<Self>,
    ) {
        match (index, self.library.ids.get(&path).cloned()) {
            (0, Some(id)) if !in_nav => cx.emit(FoldersEvent::Navigate(Route::Folder(id))),
            (0, _) => {
                self.select(path, cx);
                if !in_nav {
                    cx.emit(FoldersEvent::Navigate(Route::Folders));
                }
            }
            _ if !self.busy => self.dialog = Some(Dialog::Delete(path)),
            _ => {}
        }
        cx.notify();
    }

    pub(super) fn render_outline(
        &mut self,
        query: &str,
        route: Option<&Route>,
        reveal: Option<&Arc<str>>,
        scroll: &gpui::ScrollHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<AnyElement>, Option<usize>) {
        let by_keyboard = window.last_input_was_keyboard();
        let moved = window.focused(cx) != self.outline_focus.row;
        if moved {
            self.outline_focus = OutlineFocus::default();
        }
        let stepped = moved && by_keyboard;
        self.focus_shown_note(window, cx);
        self.outline_focus.row = window.focused(cx);
        self.outline_focus.by_keyboard |= by_keyboard;
        let colors = theme(window);
        let in_nav = route.is_none();
        let query = query.trim().to_lowercase();
        let flat = !query.is_empty();
        let rows = if flat {
            let paths = self
                .library
                .paths
                .iter()
                .filter(|path| path.to_lowercase().contains(&query))
                .cloned()
                .collect::<Vec<_>>();
            folders::outline(&paths, &self.expanded, &self.notes, true)
        } else {
            folders::outline(&self.library.paths, &self.expanded, &self.notes, false)
        };
        let revealed = reveal.and_then(|reveal| {
            rows.iter()
                .position(|row| matches!(row, OutlineRow::Folder { path, .. } if path == reveal))
        });
        let open = self.active();
        let indent = |depth: usize| px(7. + FOLDER_INDENT * depth as f32);
        let mut tab_stop = |element: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>| {
            let focus = gpui::Element::id(&element).map(|id| row_focus(id, window, cx));
            element.relative().when_some(focus, |element, focus| {
                let kept = &self.outline_focus;
                let keep = kept.by_keyboard && kept.row.as_ref() == Some(&focus);
                let element = element.track_focus(&focus).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.outline_focus = OutlineFocus::default()),
                );
                element.when(keep, |element| {
                    element.child(div().absolute().inset(px(-1.)).child(list::keep_in_view(
                        scroll.clone(),
                        kept.seen_at.clone(),
                        stepped,
                        cx.entity_id(),
                    )))
                })
            })
        };
        let focus_ring = |row: gpui::Stateful<gpui::Div>| {
            row.border_1()
                .border_color(gpui::transparent_black())
                .focus_visible(|style| style.border_color(colors.ring))
                .when(!in_nav, |row| row.on_key_down(step_focus))
        };
        let mut elements = rows
            .into_iter()
            .map(|row| match row {
                OutlineRow::Folder {
                    path,
                    depth,
                    expanded,
                } => {
                    let active = match route {
                        Some(route) => self
                            .library
                            .ids
                            .get(&path)
                            .is_some_and(|id| *route == Route::Folder(id.clone())),
                        None => open.as_ref() == Some(&path),
                    };
                    let group = SharedString::from(format!("nav-folder:{path}"));
                    let name = SharedString::from(if flat {
                        path.to_string()
                    } else {
                        folders::display_name(&path).to_owned()
                    });
                    let menu_open = self
                        .folder_menu
                        .as_ref()
                        .is_some_and(|(_, open)| *open == path);
                    let glyph = self.icon(&path);
                    let folder_icon =
                        matches!(&glyph, Glyph::Icon { key, .. } if &**key == "folder");
                    let glyph = match glyph {
                        Glyph::Icon { color, .. } if folder_icon && expanded => svg()
                            .path("meeting/FolderOpenIcon.svg")
                            .size(px(16.))
                            .text_color(gpui::rgb(color))
                            .into_any_element(),
                        glyph if folder_icon => glyph.render(16.),
                        glyph => div()
                            .relative()
                            .size(px(16.))
                            .child(
                                div()
                                    .group_hover(group.clone(), |style| style.opacity(0.))
                                    .child(glyph.render(16.)),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .opacity(0.)
                                    .group_hover(group.clone(), |style| style.opacity(1.))
                                    .child(
                                        svg()
                                            .path("workspace/ArrowRight01Icon.svg")
                                            .size(px(14.))
                                            .text_color(colors.muted_foreground)
                                            .when(expanded, |icon| {
                                                icon.with_transformation(
                                                    gpui::Transformation::rotate(gpui::percentage(
                                                        0.25,
                                                    )),
                                                )
                                            }),
                                    ),
                            )
                            .into_any_element(),
                    };
                    let actions = crate::i18n::t_resolved("Folder actions", cx);
                    let toggle = path.clone();
                    let keyed = path.clone();
                    let context = path.clone();
                    focus_ring(super::nav_item(group.clone(), active, colors))
                        .map(|row| tab_stop(row, cx))
                        .group(group.clone())
                        .a11y_row(name.clone(), active)
                        .aria_level(depth + 1)
                        .aria_expanded(expanded)
                        .pl(indent(depth))
                        .pr(px(3.))
                        .child(div().flex_shrink_0().child(glyph))
                        .child(div().flex_1().min_w_0().truncate().child(name))
                        .child(
                            div()
                                .id(SharedString::from(format!("nav-folder-actions-{path}")))
                                .a11y_button(actions.text)
                                .a11y_language(actions.locale)
                                .map(|button| tab_stop(button, cx))
                                .size(px(20.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::FULL)
                                .cursor_pointer()
                                .hover(|style| style.bg(colors.sidebar_accent))
                                .when_else(
                                    menu_open,
                                    |button| button.bg(colors.sidebar_accent),
                                    |button| {
                                        button
                                            .opacity(0.)
                                            .group_hover(group.clone(), |style| style.opacity(1.))
                                            .focus_visible(|style| style.opacity(1.))
                                    },
                                )
                                .child(icon("MoreHorizontalIcon", 14., colors.muted_foreground))
                                .on_click(cx.listener(
                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.open_folder_menu(
                                            path.clone(),
                                            event.position(),
                                            in_nav,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_expanded(toggle.clone(), !expanded, cx)
                        }))
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                            let open = match event.keystroke.key.as_str() {
                                "right" => true,
                                "left" => false,
                                _ => return,
                            };
                            cx.stop_propagation();
                            this.set_expanded(keyed.clone(), open, cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.open_folder_menu(
                                    context.clone(),
                                    event.position,
                                    in_nav,
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .into_any_element()
                }
                OutlineRow::Note { id, title, depth } => {
                    let active = route.is_some_and(|route| *route == Route::Session(id.clone()));
                    let title = SharedString::from(if title.trim().is_empty() {
                        crate::i18n::t("Untitled", cx).to_owned()
                    } else {
                        title.to_string()
                    });
                    focus_ring(super::nav_item(note_row_id(&id), active, colors))
                        .map(|row| tab_stop(row, cx))
                        .a11y_row(title.clone(), active)
                        .aria_level(depth + 1)
                        .pl(indent(depth))
                        .child(
                            div()
                                .size(px(16.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon("FileTextIcon", 14., colors.muted_foreground)),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(title))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FoldersEvent::OpenNote(id.clone()))
                        }))
                        .into_any_element()
                }
                OutlineRow::More { folder, depth } => {
                    let label = SharedString::from(crate::i18n::t("Show more", cx));
                    focus_ring(super::nav_item(
                        SharedString::from(format!("nav-folder-more-{folder}")),
                        false,
                        colors,
                    ))
                    .map(|row| tab_stop(row, cx))
                    .a11y_button(label.clone())
                    .pl(indent(depth))
                    .text_color(colors.muted_foreground)
                    .child(div().size(px(16.)).flex_shrink_0())
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .on_click(cx.listener(move |this, event, window, cx| {
                        this.show_more_notes(folder.clone(), event, window, cx)
                    }))
                    .into_any_element()
                }
                OutlineRow::Empty { folder, depth } => {
                    let empty = crate::i18n::t("No notes", cx);
                    div()
                        .id(SharedString::from(format!("nav-folder-empty-{folder}")))
                        .a11y_text(empty)
                        .h(px(28.))
                        .flex_shrink_0()
                        .pl(indent(depth) + px(1.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground.opacity(0.7))
                        .child(div().size(px(16.)).flex_shrink_0())
                        .child(empty)
                        .into_any_element()
                }
            })
            .collect::<Vec<_>>();
        if let Some((position, path)) = self.folder_menu.clone() {
            let actions = crate::i18n::t_resolved("Folder actions", cx);
            elements.push(
                list::drawn_menu(
                    div()
                        .id(&self.menu_focus)
                        .aria_label(actions.text)
                        .a11y_language(actions.locale)
                        .track_focus(&self.menu_focus)
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                            this.menu_key(event, in_nav, window, cx)
                        }))
                        .when(!in_nav, |menu| menu.on_key_down(step_focus)),
                    position,
                    folder_menu_items(cx),
                    self.menu_index,
                    colors,
                    cx.listener(move |this, index: &usize, window, cx| {
                        this.choose_from_menu(path.clone(), *index, in_nav, window, cx)
                    }),
                    cx.listener(|this, _: &(), window, cx| {
                        this.dismiss_folder_menu(window, cx);
                    }),
                )
                .into_any_element(),
            );
        }
        (elements, revealed)
    }

    pub(super) fn dialog_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        Some(list::modal(window, self.render_dialog(dialog, window, cx)))
    }

    pub fn render_nav(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let search = self.search.read(cx).buffer.text.clone();
        let scroll = self.list_scroll.clone();
        let (rows, _) = self.render_outline(&search, None, None, &scroll, window, cx);
        let focused = self.search.focus_handle(cx).is_focused(window);
        let composing = self.search.read(cx).buffer.marked.is_some();
        let new_folder = crate::i18n::t_resolved("New folder", cx);
        div()
            .id("folders-nav")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && this.search.focus_handle(cx).is_focused(window)
                {
                    this.search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(Self::tab))
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .pb_2()
            .child(list::sidebar_header(
                "folders-back",
                colors,
                cx.listener(|_, _, _, cx| cx.emit(FoldersEvent::Back)),
                [ghost_icon_button("folders-new", "PlusIcon", colors)
                    .a11y_button(new_folder.text)
                    .a11y_language(new_folder.locale)
                    .a11y_press_when_uncovered()
                    .track_focus(&self.create_focus)
                    .focus_visible(move |style| style.bg(colors.accent))
                    .on_click(cx.listener(|this, _, window, cx| this.open_create(window, cx)))
                    .into_any_element()],
                cx,
            ))
            .child(crate::i18n::locale_scope(
                "folders-search-locale",
                crate::i18n::t_resolved("Search folders...", cx).locale,
                list::search_field(
                    &self.search,
                    focused,
                    !search.is_empty(),
                    colors,
                    cx.listener(|this, _, _, cx| {
                        this.search
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                    }),
                    cx,
                ),
            ))
            .child({
                let folders_label = crate::i18n::t_resolved("Folders", cx);
                div()
                    .id("folders-list")
                    .a11y_group(gpui::Role::List, folders_label.text)
                    .a11y_language(folders_label.locale)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .child(
                        list::list_rows()
                            .map(|view| {
                                if !rows.is_empty() {
                                    view.children(rows)
                                } else if search.is_empty() {
                                    view.when(
                                        super::library_not_opened(&self.runtime, cx).is_none(),
                                        |view| {
                                            view.child(list::empty_list(
                                                "Folder01Icon",
                                                crate::i18n::t("No folders yet", cx),
                                                colors,
                                            ))
                                        },
                                    )
                                } else if self.shared_library.read(cx).has_matches(cx) {
                                    view
                                } else {
                                    view.child(list::empty_results(
                                        "Folder01Icon",
                                        crate::i18n::t_resolved("No folders found", cx),
                                        !composing,
                                        colors,
                                    ))
                                }
                            })
                            .child(self.shared_library.clone()),
                    )
            })
            .into_any_element()
    }

    fn render_editor(
        &self,
        editor: &Editor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let path = editor.path.clone();
        let glyph = self.icon(&path);
        let name_focused = editor.name.focus_handle(cx).is_focused(window);
        let instructions_focused = editor.instructions.focus_handle(cx).is_focused(window);
        let title_bar = self.title_bar.as_ref().filter(|_| self.route.is_some());
        let share = crate::i18n::t_resolved("Share", cx);
        let more = crate::i18n::t_resolved("More", cx);
        let choose_icon = crate::i18n::t_resolved("Choose folder icon", cx);
        editor
            .name
            .update(cx, |input, cx| input.set_read_only(self.busy, cx));
        let name_width = {
            let font = crate::ui::theme::heading_font();
            let measure = |text: &str| {
                let run = gpui::TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: colors.foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(text.to_owned().into(), px(14.), &[run], None)
                    .width
            };
            let name = editor.name.read(cx).buffer.text.clone();
            measure(&name).max(measure(crate::i18n::t("Folder name", cx))) + px(2.)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child({
                let header = div()
                    .when_else(
                        title_bar.is_some(),
                        |header| header.flex_1().min_w_0().h_full(),
                        |header| header.h(list::header_height(cx)).flex_shrink_0().pl_3(),
                    )
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .pr(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("folder-icon")
                                    .a11y_button(choose_icon.text)
                                    .a11y_language(choose_icon.locale)
                                    .aria_expanded(self.picker.is_some())
                                    .track_focus(&self.icon_focus)
                                    .focus_visible(|style| style.bg(colors.accent))
                                    .on_key_down(cx.listener(Self::icon_key))
                                    .size(px(28.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_picker(window, cx)
                                    }))
                                    .child(glyph.render(16.))
                                    .when_some(self.picker.as_ref(), |trigger, (picker, _)| {
                                        trigger.child(
                                            div()
                                                .id(("folder-icon-picker", picker.entity_id()))
                                                .absolute()
                                                .inset_0()
                                                .child(list::popover(
                                                    picker.clone().into_any_element(),
                                                    cx,
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w(name_width)
                                    .min_w_0()
                                    .text_sm()
                                    .font(crate::ui::theme::heading_font())
                                    .when(self.busy, |view| view.opacity(0.5))
                                    .on_key_down(cx.listener(Self::name_key))
                                    .relative()
                                    .when(
                                        name_focused && window.last_input_was_keyboard(),
                                        |view| {
                                            view.child(
                                                div()
                                                    .absolute()
                                                    .left(px(-6.))
                                                    .right(px(-6.))
                                                    .top(px(-4.))
                                                    .bottom(px(-4.))
                                                    .rounded(radius::FULL)
                                                    .bg(colors.accent),
                                            )
                                        },
                                    )
                                    .when(name_focused, |view| {
                                        view.on_mouse_down_out(
                                            cx.listener(|this, _, _, cx| this.commit_name(cx)),
                                        )
                                    })
                                    .child(crate::i18n::locale_scope(
                                        "folder-title-locale",
                                        crate::i18n::t_resolved("Folder name", cx).locale,
                                        editor.name.clone(),
                                    )),
                            )
                            .child(crate::platform::windows::title_area()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(
                                ghost_icon_button("folder-share", "Share08Icon", colors)
                                    .a11y_button(share.text)
                                    .a11y_language(share.locale)
                                    .tab_index(0)
                                    .focus_visible(move |style| style.bg(colors.accent))
                                    .on_key_down(step_focus)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.share(window, cx);
                                    })),
                            )
                            .child(
                                ghost_icon_button("folder-actions", "MoreHorizontalIcon", colors)
                                    .a11y_button(more.text)
                                    .a11y_language(more.locale)
                                    .aria_expanded(self.actions_open)
                                    .track_focus(&self.more_focus)
                                    .focus_visible(move |style| style.bg(colors.accent))
                                    .on_key_down(cx.listener(Self::tab))
                                    .when(self.actions_open, |button| button.bg(colors.muted))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_actions(window, cx)
                                    }))
                                    .when(self.actions_open, |button| {
                                        let items = [
                                            (
                                                "new-note-in-folder",
                                                crate::i18n::t("New note", cx),
                                                false,
                                            ),
                                            ("delete-folder", crate::i18n::t("Delete", cx), true),
                                        ];
                                        button.child(crate::i18n::locale_scope(
                                            &self.actions_focus,
                                            more.locale,
                                            dropdown(
                                                Anchor::TopRight,
                                                (more.text.to_owned(), more.locale),
                                                floating::ring(colors)
                                                    .w(px(128.))
                                                    .track_focus(&self.actions_focus)
                                                    .on_key_down(cx.listener(Self::actions_key))
                                                    .child(floating::menu(colors).children(
                                                        items.into_iter().enumerate().map(
                                                            |(index, (id, label, destructive))| {
                                                                menu_item(
                                                                    id,
                                                                    label,
                                                                    destructive,
                                                                    false,
                                                                    colors,
                                                                )
                                                                .when(
                                                                    self.actions_index
                                                                        == Some(index),
                                                                    |item| {
                                                                        item.bg(if destructive {
                                                                            colors.alert
                                                                        } else {
                                                                            colors.accent
                                                                        })
                                                                        .aria_active_descendant()
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.choose_action(
                                                                            index, window, cx,
                                                                        )
                                                                    },
                                                                ))
                                                            },
                                                        ),
                                                    )),
                                                cx,
                                            ),
                                        ))
                                    }),
                            ),
                    );
                match title_bar {
                    Some(leading) => {
                        super::sidebar::title_bar(leading, header, cx).into_any_element()
                    }
                    None => header.into_any_element(),
                }
            })
            .child(
                div()
                    .id("folder-body")
                    .track_scroll(&self.body_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_3()
                    .pt_3()
                    .pb_6()
                    .child(
                        div()
                            .max_w(px(672.))
                            .flex()
                            .flex_col()
                            .gap_6()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(heading(crate::i18n::t("Context", cx)))
                                    .child(
                                        div()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.muted_foreground)
                                            .child(crate::i18n::t(
                                                "What these notes are usually about",
                                                cx,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .relative()
                                            .on_key_down(cx.listener(Self::tab))
                                            .children(self.revealed(
                                                &editor.instructions.focus_handle(cx),
                                                &self.body_scroll,
                                                cx,
                                            ))
                                            .w_full()
                                            .px_3()
                                            .py(px(10.))
                                            .line_height(px(20.))
                                            .rounded(radius::MD)
                                            .border_1()
                                            .border_color(if instructions_focused {
                                                colors.ring
                                            } else {
                                                colors.border.opacity(0.6)
                                            })
                                            .text_sm()
                                            .when(instructions_focused, |view| {
                                                view.on_mouse_down_out(cx.listener(
                                                    |this, _, _, cx| this.commit_instructions(cx),
                                                ))
                                            })
                                            .child(crate::i18n::locale_scope(
                                                "folder-context-locale",
                                                crate::i18n::t_resolved("Context", cx).locale,
                                                editor.instructions.clone(),
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(heading(crate::i18n::t("Materials", cx)))
                                    .child(self.render_materials(editor, colors, window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_materials(
        &self,
        editor: &Editor,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tile = || {
            div()
                .w_full()
                .aspect_ratio(4. / 3.)
                .min_w_0()
                .min_h(px(84.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
        };
        let add_file = crate::i18n::t_resolved("Add file", cx);
        div()
            .grid()
            .grid_cols(3)
            .gap_2()
            .child(
                tile()
                    .id("add-material")
                    .a11y_button(add_file.text)
                    .a11y_language(add_file.locale)
                    .relative()
                    .track_focus(&self.add_file_focus)
                    .focus_visible(move |style| style.border_color(colors.ring))
                    .on_key_down(cx.listener(Self::tab))
                    .children(self.revealed(&self.add_file_focus, &self.body_scroll, cx))
                    .border_dashed()
                    .corner_smoothing(0.)
                    .text_color(colors.muted_foreground)
                    .cursor_pointer()
                    .when(self.busy, |tile| tile.opacity(0.5))
                    .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
                    .on_click(cx.listener(|this, _, _, cx| this.add_material(cx)))
                    .debug_selector(|| "add-material".into())
                    .child(icon("PlusIcon", 24., colors.muted_foreground))
                    .child(
                        div()
                            .debug_selector(|| "add-material-label".into())
                            .text_center()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(wrapped_text(add_file.text)),
                    ),
            )
            .children(editor.materials.iter().map(|material| {
                let removed = material.clone();
                let key = SharedString::from(format!("remove-material-{}", material.id));
                let focus = window
                    .use_keyed_state(key.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
                    .read(cx)
                    .clone();
                let (remove, locale) =
                    crate::i18n::tf_resolved("Remove {0}", &[("0", &material.name)], cx);
                tile()
                    .relative()
                    .children(self.revealed(&focus, &self.body_scroll, cx))
                    .px_3()
                    .py_2()
                    .child(icon("File01Icon", 24., colors.muted_foreground))
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_center()
                            .text_xs()
                            .line_height(px(16.))
                            .child(SharedString::from(material.name.clone())),
                    )
                    .child(
                        div()
                            .id(key)
                            .a11y_button(remove)
                            .a11y_language(locale)
                            .track_focus(&focus)
                            .on_key_down(cx.listener(Self::tab))
                            .absolute()
                            .top(px(6.))
                            .right(px(6.))
                            .size(px(24.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .hover(|style| style.bg(colors.alert))
                            .focus_visible(|style| style.bg(colors.alert).border_color(colors.ring))
                            .when(self.picker.is_none() && !self.actions_open, |button| {
                                button.on_click(cx.listener(
                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                        if event.click_count() == 1 {
                                            this.remove_material(
                                                removed.clone(),
                                                focus.clone(),
                                                window,
                                                cx,
                                            )
                                        }
                                    },
                                ))
                            })
                            .child(icon("XIcon", 12., colors.alert_foreground)),
                    )
            }))
            .into_any_element()
    }

    fn render_problems(&self, colors: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.editor.as_ref().map(Editor::place);
        let mut shown = Vec::new();
        for problem in &self.problems {
            let replaced = problem
                .folder
                .as_ref()
                .is_some_and(|folder| self.is_replaced(folder));
            let (reason, locale) = problem.reason(replaced, cx);
            let folder = problem
                .folder
                .as_ref()
                .filter(|folder| open.as_ref() != Some(folder))
                .map(|folder| folder.path.to_string());
            let text = folder
                .into_iter()
                .chain([problem.action.label(locale), reason])
                .collect::<Vec<_>>()
                .join(" · ");
            if replaced || shown.iter().all(|(_, _, _, other)| *other != text) {
                shown.push((problem, replaced, locale, text));
            }
        }
        if shown.is_empty() {
            return None;
        }
        let problems = shown.into_iter().map(|(problem, replaced, locale, text)| {
            let id = problem.id;
            let retry = crate::i18n::t_resolved(if replaced { "Copy" } else { "Retry" }, cx);
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .id(("folder-problem", id))
                        .a11y_status_language(text.clone(), true, locale)
                        .min_w_0()
                        .py(px(2.))
                        .text_color(colors.alert_foreground)
                        .child(wrapped_text(text)),
                )
                .when(problem.action.can_retry(), |view| {
                    view.child(
                        div()
                            .id(("folder-problem-retry", id))
                            .a11y_button(retry.text)
                            .a11y_language(retry.locale)
                            .tab_index(0)
                            .on_key_down(cx.listener(Self::tab))
                            .flex_shrink_0()
                            .px_2()
                            .py(px(2.))
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.accent))
                            .focus_visible(|style| style.bg(colors.accent))
                            .child(retry.text)
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.retry(id, window, cx)),
                            ),
                    )
                })
        });
        Some(
            div()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .flex()
                .flex_col()
                .text_xs()
                .line_height(px(16.))
                .children(problems)
                .into_any_element(),
        )
    }

    pub(super) fn creating(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Create { .. }))
    }

    fn dismiss_folder_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_focus.is_focused(window)
            && let Some(focus) = self.return_focus.take()
        {
            focus.focus(window, cx);
        }
        self.close_folder_menu(cx);
    }

    pub(super) fn close_folder_menu(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.folder_menu.take().is_some();
        if open {
            cx.notify();
        }
        open
    }

    fn render_dialog(
        &self,
        dialog: &Dialog,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let warning = crate::i18n::t_resolved(
            "Notes stay in All notes. Materials in this folder will be deleted.",
            cx,
        );
        let (title, body, confirm) = match dialog {
            Dialog::Create { input, error } => (
                crate::i18n::t_resolved("New folder", cx),
                div()
                    .child(crate::i18n::locale_scope(
                        "folder-name-locale",
                        crate::i18n::t_resolved("Folder name", cx).locale,
                        div()
                            .h(px(36.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(if input.focus_handle(cx).is_focused(window) {
                                colors.ring
                            } else {
                                colors.input
                            })
                            .shadow_xs()
                            .text_sm()
                            .child(input.clone()),
                    ))
                    .when_some(*error, |view, error| {
                        view.child(
                            div()
                                .pt_2()
                                .text_center()
                                .text_xs()
                                .text_color(colors.alert_foreground)
                                .child(crate::i18n::t(error, cx)),
                        )
                    })
                    .into_any_element(),
                crate::i18n::t_resolved("Create", cx),
            ),
            Dialog::Delete(_) => (
                crate::i18n::t_resolved("Delete folder", cx),
                div()
                    .id("delete-folder-warning")
                    .a11y_text(warning.text)
                    .a11y_language(warning.locale)
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .line_height(px(17.7))
                    .child(warning.text)
                    .into_any_element(),
                crate::i18n::t_resolved("Delete folder", cx),
            ),
        };
        let cancel = crate::i18n::t_resolved("Cancel", cx);
        let destructive = matches!(dialog, Dialog::Delete(_));
        let mut body = Some(body);
        let view = list::glass_dialog(colors)
            .a11y_dialog(title.text)
            .track_focus(&self.dialog_focus)
            .on_key_down(cx.listener(Self::dialog_key))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_center()
                            .text_size(px(13.))
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(title.text),
                    )
                    .when(destructive, |header| header.children(body.take())),
            )
            .children(body)
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_2()
                    .child(
                        list::dialog_button("dialog-cancel", cancel.text, false, colors)
                            .a11y_language(cancel.locale)
                            .tab_index(0)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        list::dialog_button("dialog-confirm", confirm.text, destructive, colors)
                            .a11y_language(confirm.locale)
                            .tab_index(0)
                            .when(self.busy, |button| button.opacity(0.5))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if matches!(this.dialog, Some(Dialog::Create { .. })) {
                                    this.submit_create(window, cx)
                                } else {
                                    this.confirm_delete(window, cx)
                                }
                            })),
                    ),
            );
        crate::i18n::locale_scope(&self.dialog_focus, title.locale, view).into_any_element()
    }
}

const FOLDER_INDENT: f32 = 16.;

fn folder_menu_items(cx: &App) -> Vec<list::MenuItem> {
    vec![
        list::MenuItem::new(crate::i18n::t("Folder settings", cx)),
        list::MenuItem::new(crate::i18n::t("Delete folder", cx)).after_separator(),
    ]
}

fn heading(text: &'static str) -> gpui::Div {
    div()
        .text_sm()
        .line_height(px(20.))
        .font(crate::ui::theme::heading_font())
        .child(text)
}

impl MenuOwner for FoldersView {
    fn close_menu(&mut self) {
        self.actions_open = false;
        self.folder_menu = None;
        self.picker = None;
    }
}

impl Drop for FoldersView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for FoldersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = self.editor.as_mut().filter(|editor| editor.blur.is_none()) {
            editor.blur = Some([&editor.name, &editor.instructions].map(|input| {
                let focus = input.focus_handle(cx);
                cx.on_blur(&focus, window, Self::end_composition)
            }));
        }
        let colors = theme(window);
        let leaving = self.route.is_some()
            && self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.id != self.route);
        let stayed_since = self
            .problems
            .iter()
            .find(|problem| problem.action == Action::Open)
            .map(|problem| problem.id);
        for problem in &mut self.problems {
            problem.seen |= !leaving || stayed_since.is_some_and(|id| problem.id >= id);
        }
        let content = match &self.editor {
            Some(editor) => self.render_editor(editor, window, cx),
            None => div()
                .size_full()
                .px_6()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child({
                    let hint = div()
                        .debug_selector(|| "folders-hint".into())
                        .min_w_0()
                        .text_center();
                    match super::library_not_opened(&self.runtime, cx)
                        .filter(|_| self.library.paths.is_empty())
                    {
                        Some((message, locale)) => hint
                            .id("folders-library-unavailable")
                            .a11y_status_language(message.clone(), false, locale)
                            .child(wrapped_text(message))
                            .into_any_element(),
                        None => hint
                            .child(wrapped_text(if self.library.paths.is_empty() {
                                crate::i18n::t(
                                    "No folders yet. Create one to group notes and materials.",
                                    cx,
                                )
                            } else {
                                crate::i18n::t(
                                    "Choose Folder settings from a folder's menu to edit it.",
                                    cx,
                                )
                            }))
                            .into_any_element(),
                    }
                })
                .children(crate::platform::windows::title_bar_strip(cx))
                .into_any_element(),
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .when_some(
                self.title_bar
                    .as_ref()
                    .filter(|_| self.route.is_some() && self.editor.is_none()),
                |view, leading| {
                    view.child(super::sidebar::title_bar(
                        leading,
                        crate::platform::windows::title_area(),
                        cx,
                    ))
                },
            )
            .child(div().flex_1().min_h_0().child(content))
            .children(self.render_problems(colors, cx))
            .when_some(self.dialog.as_ref(), |view, dialog| {
                view.child(list::modal(window, self.render_dialog(dialog, window, cx)))
            })
            .when_some(self.sharing.as_ref(), |view, (dialog, _)| {
                view.child(list::modal(window, dialog.clone().into_any_element()))
            })
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;
    use futures::executor::block_on;

    use super::*;
    use crate::test_support::wait_until;

    #[gpui::test]
    fn instructions_typed_before_the_first_read_are_not_overwritten(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            folders::create(&runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let stored = Update::Instructions("Stored context".into());
        block_on(
            folders::update(&runtime, "Clients".into(), stored)
                .unwrap()
                .receive(),
        )
        .unwrap();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(|_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            let editor = view.build_editor("Clients".into(), cx);
            editor
                .instructions
                .update(cx, |input, cx| input.set_text("Typed context".into(), cx));
            view.editor = Some(editor);
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            let editor = view.editor.as_ref().unwrap();
            assert_eq!(
                editor.instructions.read(cx).buffer.text.as_str(),
                "Typed context"
            );
            view.commit_instructions(cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let saved = block_on(
            folders::instructions(&runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(saved.as_ref(), "Typed context");
        block_on(runtime.shutdown()).unwrap();
    }

    #[track_caller]
    fn settle(
        cx: &mut gpui::TestAppContext,
        runtime: &RuntimeHandle,
        view: &Entity<FoldersView>,
        condition: &str,
        done: impl Fn(&FoldersView) -> bool,
    ) {
        wait_until(cx.executor(), condition, || {
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
            view.read_with(cx, |view, _| done(view))
        });
    }

    #[gpui::test]
    fn an_unreadable_title_does_not_empty_or_freeze_an_open_folder(cx: &mut gpui::TestAppContext) {
        use crate::{test_support::wait_until, workspace::shell::tests::shortcut_workspace};

        let sql = |runtime: &RuntimeHandle, sql: &str| {
            block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
        };
        let shows = |workspace: &Entity<crate::workspace::WorkspaceView>,
                     expected: [&str; 2],
                     cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.folders.update(cx, |folders, cx| {
                    folders.set_expanded("Clients".into(), true, cx)
                })
            });
            wait_until(cx.executor(), "the titles", || {
                workspace.read_with(cx, |workspace, cx| {
                    workspace
                        .folders
                        .read(cx)
                        .notes
                        .get("Clients")
                        .is_some_and(|page| {
                            page.notes.iter().map(|(_, title)| &**title).eq(expected)
                        })
                })
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        sql(
            &runtime,
            "INSERT INTO sessions(id,title,folder_path,created_at) VALUES
             ('healthy','Budget','Clients','2026-01-02T00:00:00Z'),
             ('damaged','Planning','Clients','2026-01-01T00:00:00Z')",
        );
        block_on(
            folders::create(&runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        wait_until(window.executor(), "the folder", || {
            workspace.read_with(window, |workspace, cx| {
                !workspace.folders.read(cx).library.paths.is_empty()
            })
        });
        shows(&workspace, ["Budget", "Planning"], window);
        for statement in [
            "UPDATE sessions SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id='damaged'",
            "UPDATE sessions SET title='Budget 예산' WHERE id='healthy'",
        ] {
            sql(&runtime, statement);
        }
        let refreshed = ["Budget 예산", "Planning \u{fffd}"];
        shows(&workspace, refreshed, window);
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        wait_until(window.executor(), "the folder", || {
            workspace.read_with(window, |workspace, cx| {
                !workspace.folders.read(cx).library.paths.is_empty()
            })
        });
        shows(&workspace, refreshed, window);
        let stored = sql(
            &runtime,
            "SELECT hex(title) AS title FROM sessions WHERE id='damaged'",
        );
        assert_eq!(stored[0]["title"], "506C616E6E696E6720FF");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_open_folder_follows_a_rename_elsewhere_and_leaves_its_route_once_deleted(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::Cell, rc::Rc};

        use crate::workspace::navigation::Route;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        for name in ["Archive", "Clients"] {
            block_on(folders::create(&runtime, name.into()).unwrap().receive()).unwrap();
        }
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        let left = Rc::new(Cell::new(false));
        cx.update(|cx| {
            let left = left.clone();
            cx.subscribe(&view, move |_, event, _| {
                if matches!(event, FoldersEvent::Navigate(Route::Folders)) {
                    left.set(true);
                }
            })
            .detach();
        });
        view.update(cx, |view, cx| view.watch(cx));
        settle(cx, &runtime, &view, "Clients is listed", |view| {
            view.library.ids.contains_key("Clients")
        });
        let id = view.read_with(cx, |view, _| view.library.ids["Clients"].clone());
        view.update(cx, |view, cx| view.set_route(Some(id), cx));
        let editing = |view: &FoldersView| view.editor.as_ref().map(|editor| editor.path.clone());
        settle(cx, &runtime, &view, "the editor opens Clients", |view| {
            editing(view).as_deref() == Some("Clients")
        });

        block_on(
            folders::rename(&runtime, "Clients".into(), "Customers".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &runtime, &view, "Customers is listed", |view| {
            view.library.ids.contains_key("Customers")
        });
        view.read_with(cx, |view, _| {
            assert_eq!(editing(view).as_deref(), Some("Customers"));
        });
        assert!(!left.get());

        view.update(cx, |view, cx| {
            let editor = view.editor.as_ref().unwrap();
            editor
                .instructions
                .update(cx, |input, cx| input.set_text("Unsaved context".into(), cx));
        });
        block_on(
            folders::delete(&runtime, "Customers".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &runtime, &view, "the folder route is left", |_| {
            left.get()
        });
        assert!(left.get(), "a deleted folder leaves its route");
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let live = block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT id FROM folders WHERE path = 'Customers' AND deleted_at IS NULL"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(
            live.is_empty(),
            "unsaved context never recreates a deleted folder"
        );

        let archive = view.read_with(cx, |view, _| view.library.ids["Archive"].clone());
        view.update(cx, |view, cx| view.set_route(Some(archive.clone()), cx));
        settle(cx, &runtime, &view, "the editor opens Archive", |view| {
            editing(view).as_deref() == Some("Archive")
        });
        view.update(cx, |view, cx| {
            let editor = view.editor.as_ref().unwrap();
            editor
                .instructions
                .update(cx, |input, cx| input.set_text("Unsaved context".into(), cx));
        });
        block_on(
            runtime
                .submit(move |services| async move {
                    use super::super::mutations::{statement, transaction};
                    transaction(
                        &services.executor,
                        vec![
                            statement(
                                "UPDATE folders SET deleted_at = '2026-12-08T00:00:00Z' WHERE id = ?"
                                    .into(),
                                vec![serde_json::json!(archive.as_ref())],
                                Some(1),
                            ),
                            statement(
                                "INSERT INTO folders (id, path, instructions)
                                 VALUES ('replacement', 'Archive', 'Replacement context')"
                                    .into(),
                                vec![],
                                Some(1),
                            ),
                        ],
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &runtime, &view, "Archive is replaced", |view| {
            view.library
                .ids
                .get("Archive")
                .is_some_and(|id| &**id == "replacement")
        });
        view.update(cx, |view, cx| view.suspend(cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let replacement = block_on(
            folders::instructions(&runtime, "Archive".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(
            replacement.as_ref(),
            "Replacement context",
            "unsaved context never overwrites the folder that took its path"
        );
        settle(
            cx,
            &runtime,
            &view,
            "the replacement's context loads",
            |view| {
                view.editor
                    .as_ref()
                    .is_some_and(|editor| &*editor.saved_instructions == "Replacement context")
            },
        );
        view.read_with(cx, |view, cx| {
            let editor = view.editor.as_ref().unwrap();
            assert_eq!(
                editor.instructions.read(cx).buffer.text.to_string(),
                "Replacement context"
            );
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_rename_elsewhere_saves_the_open_folders_unsaved_context(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        assert!(view.read_with(cx, |view, _| {
            view.editor
                .as_ref()
                .is_some_and(|editor| editor.id.is_some())
        }));
        view.update(cx, |view, cx| {
            let editor = view.editor.as_ref().unwrap();
            editor
                .instructions
                .update(cx, |input, cx| input.set_text("Unsaved context".into(), cx));
        });

        block_on(
            folders::rename(&runtime, "Clients".into(), "Customers".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &runtime, &view, "Customers is listed", |view| {
            view.library.ids.contains_key("Customers")
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let saved = block_on(
            folders::instructions(&runtime, "Customers".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(saved.as_ref(), "Unsaved context");
        block_on(runtime.shutdown()).unwrap();
    }

    fn stored_context(runtime: &RuntimeHandle) -> String {
        block_on(
            folders::instructions(runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .to_string()
    }

    fn shown_context(view: &FoldersView, cx: &App) -> String {
        let editor = view.editor.as_ref().unwrap();
        editor.instructions.read(cx).buffer.text.to_string()
    }

    fn save_typed_context(view: &mut FoldersView, text: &str, cx: &mut Context<FoldersView>) {
        let instructions = view.editor.as_ref().unwrap().instructions.clone();
        instructions.update(cx, |input, cx| input.set_text(text.into(), cx));
        view.commit_instructions(cx);
    }

    fn open_clients(
        cx: &mut gpui::TestAppContext,
        directory: &tempfile::TempDir,
    ) -> (RuntimeHandle, Entity<FoldersView>) {
        cx.executor().allow_parking();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        for name in ["Archive", "Clients"] {
            block_on(folders::create(&runtime, name.into()).unwrap().receive()).unwrap();
        }
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| view.watch(cx));
        settle(cx, &runtime, &view, "both folders are listed", |view| {
            view.library.ids.len() == 2
        });
        view.update(cx, |view, cx| view.select("Clients".into(), cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        (runtime, view)
    }

    #[gpui::test]
    fn an_earlier_save_never_clears_newer_context_that_was_refused(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, |view, cx| save_typed_context(view, "First", cx));
        cx.run_until_parked();
        let waiting = fill_queue(&runtime);
        view.update(cx, |view, cx| save_typed_context(view, "Second", cx));
        cx.run_until_parked();
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for reply in waiting {
            block_on(reply.receive()).unwrap();
        }
        cx.run_until_parked();
        assert_eq!(stored_context(&runtime), "First");
        view.update(cx, |view, cx| {
            assert_eq!(
                view.unsaved(&view.place("Clients")).as_deref(),
                Some("Second")
            );
            view.select("Archive".into(), cx);
        });
        settle(cx, &runtime, &view, "the newer context is saved", |view| {
            view.unsaved(&view.place("Clients")).is_none()
        });
        assert_eq!(stored_context(&runtime), "Second");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_folder_reopened_while_its_context_saves_shows_the_newest_text(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        let execute = |sql: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        execute(
            "CREATE TRIGGER refuse BEFORE UPDATE OF instructions ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        );
        view.update(cx, |view, cx| save_typed_context(view, "First", cx));
        settle(cx, &runtime, &view, "the refusal", |view| {
            !view.problems.is_empty()
        });
        execute("DROP TRIGGER refuse");
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, |view, cx| {
            save_typed_context(view, "Second", cx);
            view.select("Archive".into(), cx);
            view.select("Clients".into(), cx);
            assert_eq!(shown_context(view, cx), "Second");
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        settle(cx, &runtime, &view, "the context is saved", |view| {
            view.problems.is_empty()
        });
        view.read_with(cx, |view, cx| assert_eq!(shown_context(view, cx), "Second"));
        assert_eq!(stored_context(&runtime), "Second");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_rename_during_the_first_read_still_shows_the_folders_context_and_materials(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            folders::create(&runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let stored = Update::Instructions("Stored context".into());
        block_on(
            folders::update(&runtime, "Clients".into(), stored)
                .unwrap()
                .receive(),
        )
        .unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO folder_attachments (id, folder_path, filename)
                             VALUES ('brief', 'Clients', 'Brief.pdf')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let library = || {
            let rows = block_on(
                runtime
                    .read(CancellationToken::new(), |services| async move {
                        services
                            .executor
                            .execute(folders::LIBRARY_SQL.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            folders::decode_library(&rows)
        };
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(library(), cx);
            let id = view.library.ids["Clients"].clone();
            view.set_route(Some(id), cx);
            view.select("Clients".into(), cx);
        });
        block_on(
            folders::rename(&runtime, "Clients".into(), "Customers".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| view.apply_library(library(), cx));
        settle(
            cx,
            &runtime,
            &view,
            "its context and materials load",
            |view| {
                view.editor.as_ref().is_some_and(|editor| {
                    !editor.saved_instructions.is_empty() && !editor.materials.is_empty()
                })
            },
        );
        let shown = view.read_with(cx, |view, cx| {
            view.editor.as_ref().map(|editor| {
                (
                    editor.path.to_string(),
                    editor.instructions.read(cx).buffer.text.to_string(),
                    editor
                        .materials
                        .iter()
                        .map(|material| material.name.to_string())
                        .collect::<Vec<_>>(),
                )
            })
        });
        assert_eq!(
            shown,
            Some((
                "Customers".into(),
                "Stored context".into(),
                vec!["Brief.pdf".into()]
            ))
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_replaced_folders_late_reply_never_fills_its_replacements_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            folders::create(&runtime, "Clients".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let stored = Update::Instructions("Old context".into());
        block_on(
            folders::update(&runtime, "Clients".into(), stored)
                .unwrap()
                .receive(),
        )
        .unwrap();
        let execute = |sql: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        execute(
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('old', 'Clients', 'Old.pdf')",
        );
        let library = || {
            let rows = block_on(
                runtime
                    .read(CancellationToken::new(), |services| async move {
                        services
                            .executor
                            .execute(folders::LIBRARY_SQL.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            folders::decode_library(&rows)
        };
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(library(), cx);
            view.select("Clients".into(), cx);
        });
        execute("UPDATE folders SET deleted_at = '2026-12-08T00:00:00Z' WHERE path = 'Clients'");
        execute("UPDATE folder_attachments SET deleted_at = '2026-12-08T00:00:00Z'");
        execute(
            "INSERT INTO folders (id, path, instructions)
             VALUES ('replacement', 'Clients', 'New context')",
        );
        execute(
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('new', 'Clients', 'New.pdf')",
        );
        let replaced = library();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(|_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        view.update(cx, |view, cx| view.apply_library(replaced, cx));
        cx.run_until_parked();
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        settle(
            cx,
            &runtime,
            &view,
            "the replacement's context and materials load",
            |view| {
                view.editor.as_ref().is_some_and(|editor| {
                    &*editor.saved_instructions == "New context" && !editor.materials.is_empty()
                })
            },
        );
        let shown = view.read_with(cx, |view, cx| {
            view.editor.as_ref().map(|editor| {
                (
                    editor.instructions.read(cx).buffer.text.to_string(),
                    editor
                        .materials
                        .iter()
                        .map(|material| material.name.to_string())
                        .collect::<Vec<_>>(),
                )
            })
        });
        assert_eq!(shown, Some(("New context".into(), vec!["New.pdf".into()])));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_inferred_folders_later_context_never_saves_into_its_replacement(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let execute = |sql: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        execute(
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('memo', 'Inbox', 'Memo.pdf')",
        );
        let library = || {
            let rows = block_on(
                runtime
                    .read(CancellationToken::new(), |services| async move {
                        services
                            .executor
                            .execute(folders::LIBRARY_SQL.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            folders::decode_library(&rows)
        };
        let type_context = |view: &mut FoldersView, text: &str, cx: &mut Context<FoldersView>| {
            let editor = view.editor.as_ref().unwrap();
            editor
                .instructions
                .update(cx, |input, cx| input.set_text(text.into(), cx));
        };
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(library(), cx);
            view.select("Inbox".into(), cx);
        });
        settle(cx, &runtime, &view, "Inbox's materials load", |view| {
            view.editor
                .as_ref()
                .is_some_and(|editor| editor.id.is_none() && !editor.materials.is_empty())
        });
        view.update(cx, |view, cx| {
            type_context(view, "First context", cx);
            view.commit_instructions(cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let saved = library();
        view.update(cx, |view, cx| {
            view.apply_library(saved, cx);
            type_context(view, "Later context", cx);
        });

        execute("UPDATE folders SET deleted_at = '2026-12-08T00:00:00Z' WHERE path = 'Inbox'");
        execute(
            "INSERT INTO folders (id, path, instructions)
             VALUES ('replacement', 'Inbox', 'Replacement context')",
        );
        let replaced = library();
        view.update(cx, |view, cx| {
            view.apply_library(replaced, cx);
            view.suspend(cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let replacement = block_on(
            folders::instructions(&runtime, "Inbox".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(replacement.as_ref(), "Replacement context");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn switching_folder_routes_opens_the_next_folder_instead_of_moving_the_open_one(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        for (name, context) in [
            ("Archive", "Archive context"),
            ("Clients", "Client context"),
        ] {
            block_on(folders::create(&runtime, name.into()).unwrap().receive()).unwrap();
            let update = Update::Instructions(context.into());
            block_on(
                folders::update(&runtime, name.into(), update)
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| view.watch(cx));
        settle(cx, &runtime, &view, "both folders are listed", |view| {
            view.library.ids.len() == 2
        });
        let (archive, clients) = view.read_with(cx, |view, _| {
            (
                view.library.ids["Archive"].clone(),
                view.library.ids["Clients"].clone(),
            )
        });
        let shown = |view: &FoldersView, cx: &gpui::App| {
            view.editor.as_ref().map(|editor| {
                (
                    editor.path.to_string(),
                    editor.instructions.read(cx).buffer.text.to_string(),
                )
            })
        };
        let showing = |cx: &mut gpui::TestAppContext, path: &str, context: &str| {
            let expected = Some((path.to_string(), context.to_string()));
            wait_until(cx.executor(), &format!("{path} show {context:?}"), || {
                block_on(runtime.flush().unwrap().receive()).unwrap();
                cx.run_until_parked();
                view.read_with(cx, |view, cx| shown(view, cx)) == expected
            });
        };
        view.update(cx, |view, cx| view.set_route(Some(archive), cx));
        showing(cx, "Archive", "Archive context");

        view.update(cx, |view, cx| {
            view.set_route(Some(clients), cx);
            let library = (*view.library).clone();
            view.apply_library(library, cx);
        });
        showing(cx, "Clients", "Client context");
        assert_eq!(
            view.read_with(cx, |view, cx| shown(view, cx)),
            Some(("Clients".into(), "Client context".into()))
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn narrow_folder_pages_keep_their_hint_and_add_file_label_in_view(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| FoldersView::new(runtime.clone(), cx));
        for rows in [
            vec![],
            vec![
                serde_json::json!({"id": "f-clients", "folder_path": "Clients", "icon_json": null}),
            ],
        ] {
            view.update(cx, |view, cx| {
                view.apply_library(folders::decode_library(&rows), cx)
            });
            cx.simulate_resize(gpui::size(px(295.), px(600.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let hint = cx.debug_bounds("folders-hint").unwrap();
            assert!(
                hint.left() >= px(24.) && hint.right() <= px(271.),
                "{hint:?}"
            );
        }
        cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new("de")));
        view.update(cx, |view, cx| {
            view.editor = Some(view.build_editor("Clients".into(), cx));
            cx.notify();
        });
        cx.simulate_resize(gpui::size(px(222.), px(600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let tile = cx.debug_bounds("add-material").unwrap();
        let label = cx.debug_bounds("add-material-label").unwrap();
        assert!(
            label.left() >= tile.left()
                && label.right() <= tile.right()
                && label.bottom() <= tile.bottom(),
            "{label:?} in {tile:?}"
        );
        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_name_refused_while_another_folder_opens_is_still_reported_there(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(runtime.shutdown()).unwrap();
        let library = || {
            folders::decode_library(&["Archive", "Clients"].map(
                |path| serde_json::json!({"id": path, "folder_path": path, "icon_json": null}),
            ))
        };
        let refused = |view: &FoldersView| {
            view.problems
                .iter()
                .filter(|problem| problem.action == Action::Rename)
                .filter_map(|problem| Some(problem.folder.as_ref()?.path.to_string()))
                .collect::<Vec<_>>()
        };
        let (view, cx) = cx.add_window_view(|_, cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(library(), cx);
            view.select("Clients".into(), cx);
            let name = view.editor.as_ref().unwrap().name.clone();
            name.update(cx, |input, cx| input.set_text("Archive".into(), cx));
            view.set_route(Some("Archive".into()), cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(&*view.editor.as_ref().unwrap().path, "Clients");
            assert_eq!(refused(view), ["Clients"]);
            view.apply_library(library(), cx);
            assert_eq!(&*view.editor.as_ref().unwrap().path, "Archive");
            assert_eq!(refused(view), ["Clients"]);
            cx.notify();
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.set_route(Some("Clients".into()), cx);
            view.apply_library(library(), cx);
            assert!(refused(view).is_empty());
        });
    }

    #[gpui::test]
    fn unsaved_context_stays_with_its_folder_when_names_are_reused(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(runtime.shutdown()).unwrap();
        let library = |names: [&str; 2]| {
            folders::decode_library(&[("one", names[0]), ("two", names[1])].map(
                |(id, path)| serde_json::json!({"id": id, "folder_path": path, "icon_json": null}),
            ))
        };
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(library(["Archive", "Clients"]), cx);
            view.select("Archive".into(), cx);
            save_typed_context(view, "Archive context", cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.set_route(Some("two".into()), cx);
            view.apply_library(library(["Archive", "Clients"]), cx);
            view.apply_library(library(["Clients", "Customers"]), cx);
            assert_eq!(&*view.editor.as_ref().unwrap().path, "Customers");
            assert_eq!(
                view.unsaved(&view.place("Clients")).as_deref(),
                Some("Archive context")
            );
            assert_eq!(view.unsaved(&view.place("Customers")), None);
        });
    }

    #[gpui::test]
    fn a_rename_answered_before_the_list_updates_keeps_unsaved_context_with_its_folder(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        let query = |sql: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(super::super::mutations::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        query(
            "CREATE TRIGGER refuse BEFORE UPDATE OF instructions ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        );
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        let listed = folders::decode_library(&query(folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            view.select("Clients".into(), cx);
            save_typed_context(view, "Clients context", cx);
        });
        block_on(
            folders::rename(&runtime, "Archive".into(), "Past".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| {
            let name = view.editor.as_ref().unwrap().name.clone();
            name.update(cx, |input, cx| input.set_text("Archive".into(), cx));
            view.commit_name(cx);
        });
        settle(cx, &runtime, &view, "the new name", |view| {
            &*view.editor.as_ref().unwrap().path == "Archive"
        });
        let listed = folders::decode_library(&query(folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            assert_eq!(
                view.unsaved(&view.place("Archive")).as_deref(),
                Some("Clients context")
            );
            assert_eq!(view.unsaved(&view.place("Past")), None);
        });
        block_on(runtime.shutdown()).unwrap();
    }

    fn run_sql(runtime: &RuntimeHandle, sql: &'static str) -> Vec<serde_json::Value> {
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn hold_queue(runtime: &RuntimeHandle) -> (futures::channel::oneshot::Sender<()>, Reply<()>) {
        let (start, started) = futures::channel::oneshot::channel::<()>();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(|_| async move {
                let _ = start.send(());
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        block_on(started).unwrap();
        (release, hold)
    }

    fn fill_queue(runtime: &RuntimeHandle) -> Vec<Reply<()>> {
        std::iter::from_fn(|| runtime.submit(|_| async { Ok(()) }).ok()).collect()
    }

    fn choose_icon(view: &FoldersView, emoji: &str, cx: &mut Context<FoldersView>) {
        let picker = view.picker.as_ref().unwrap().0.clone();
        let icon = Glyph::Emoji(emoji.into());
        picker.update(cx, |_, cx| {
            cx.emit(IconPickerEvent::Changed { icon, close: false })
        });
    }

    fn failures(view: &FoldersView) -> Vec<(String, String)> {
        view.problems
            .iter()
            .filter_map(|problem| {
                let folder = problem.folder.as_ref()?;
                Some((folder.path.to_string(), problem.action.label("en")))
            })
            .collect()
    }

    #[gpui::test]
    fn an_earlier_icon_never_hides_that_the_newer_one_was_refused(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        let window = cx.add_empty_window();
        window.update(|window, cx| view.update(cx, |view, cx| view.open_picker(window, cx)));
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, |view, cx| choose_icon(view, "📦", cx));
        cx.run_until_parked();
        let waiting = fill_queue(&runtime);
        view.update(cx, |view, cx| choose_icon(view, "🎯", cx));
        cx.run_until_parked();
        let refused = [("Clients".to_owned(), "Choose folder icon".to_owned())];
        assert_eq!(view.read_with(cx, |view, _| failures(view)), refused);
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for reply in waiting {
            block_on(reply.receive()).unwrap();
        }
        settle(cx, &runtime, &view, "the earlier icon", |view| {
            view.icon("Clients") == Glyph::Emoji("📦".into())
        });
        assert_eq!(view.read_with(cx, |view, _| failures(view)), refused);

        view.update(cx, |view, cx| choose_icon(view, "🎯", cx));
        settle(cx, &runtime, &view, "the newer icon", |view| {
            view.library.icon("Clients") == Glyph::Emoji("🎯".into())
        });
        assert!(view.read_with(cx, |view, _| failures(view)).is_empty());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_icon_chosen_again_is_kept_when_its_first_save_fails_late(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        run_sql(
            &runtime,
            "CREATE TRIGGER refuse BEFORE UPDATE OF icon_json ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        );
        let window = cx.add_empty_window();
        window.update(|window, cx| view.update(cx, |view, cx| view.open_picker(window, cx)));
        let (release_first, first) = hold_queue(&runtime);
        view.update(cx, |view, cx| choose_icon(view, "📦", cx));
        cx.run_until_parked();
        let (start, started) = futures::channel::oneshot::channel::<()>();
        let (release_rest, held) = futures::channel::oneshot::channel::<()>();
        let rest = runtime
            .submit(|services| async move {
                let _ = start.send(());
                let _ = held.await;
                services
                    .executor
                    .execute("DROP TRIGGER refuse".into(), vec![])
                    .await
                    .map_err(super::super::mutations::failure)
            })
            .unwrap();
        view.update(cx, |view, cx| {
            choose_icon(view, "🎯", cx);
            choose_icon(view, "📦", cx);
        });
        release_first.send(()).unwrap();
        block_on(first.receive()).unwrap();
        block_on(started).unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.icon("Clients"), Glyph::Emoji("📦".into()));
            assert!(failures(view).is_empty());
        });
        release_rest.send(()).unwrap();
        block_on(rest.receive()).unwrap();
        settle(cx, &runtime, &view, "the last icon", |view| {
            view.library.icon("Clients") == Glyph::Emoji("📦".into())
        });
        assert!(view.read_with(cx, |view, _| failures(view)).is_empty());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_earlier_file_list_never_hides_that_the_newer_one_did_not_load(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        let refresh = |view: &mut FoldersView, cx: &mut Context<FoldersView>| {
            let editor = view.editor.as_ref().unwrap();
            view.refresh_materials(editor.path.clone(), editor.generation, cx);
        };
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, refresh);
        cx.run_until_parked();
        let waiting = fill_queue(&runtime);
        view.update(cx, refresh);
        cx.run_until_parked();
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for reply in waiting {
            block_on(reply.receive()).unwrap();
        }
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| failures(view)),
            [("Clients".to_owned(), "Materials".to_owned())]
        );
        view.update(cx, refresh);
        settle(cx, &runtime, &view, "the files", |view| {
            view.problems.is_empty()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_late_failure_names_the_folder_it_belongs_to_after_names_are_reused(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        for sql in [
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('brief', 'Clients', 'Brief.pdf')",
            "CREATE TRIGGER refuse_file BEFORE UPDATE OF deleted_at ON folder_attachments
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            "CREATE TRIGGER refuse_folder BEFORE UPDATE OF icon_json, deleted_at ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        ] {
            run_sql(&runtime, sql);
        }
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let (archive, clients) = (listed.ids["Archive"].clone(), listed.ids["Clients"].clone());
        let renamed = |names: [&str; 2]| {
            folders::decode_library(&[(&archive, names[0]), (&clients, names[1])].map(
                |(id, path)| serde_json::json!({"id": id, "folder_path": path, "icon_json": null}),
            ))
        };
        let window = cx.add_empty_window();
        for label in [
            "Folder name",
            "Choose folder icon",
            "Remove Brief.pdf",
            "Delete folder",
        ] {
            let view = window.new(|cx| FoldersView::new(runtime.clone(), cx));
            view.update_in(window, |view, window, cx| {
                view.apply_library(listed.clone(), cx);
                view.select("Clients".into(), cx);
                view.open_picker(window, cx);
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            window.run_until_parked();
            view.update_in(window, |view, window, cx| match label {
                "Folder name" => {
                    let name = view.editor.as_ref().unwrap().name.clone();
                    name.update(cx, |input, cx| input.set_text("Archive".into(), cx));
                    view.commit_name(cx);
                }
                "Choose folder icon" => choose_icon(view, "📦", cx),
                "Remove Brief.pdf" => {
                    let brief = view.editor.as_ref().unwrap().materials[0].clone();
                    view.remove_material(brief, cx.focus_handle(), window, cx);
                }
                _ => {
                    view.dialog = Some(Dialog::Delete("Clients".into()));
                    view.confirm_delete(window, cx);
                }
            });
            view.update(window, |view, cx| {
                view.apply_library(renamed(["Clients", "Customers"]), cx)
            });
            wait_until(window.executor(), label, || {
                block_on(runtime.flush().unwrap().receive()).unwrap();
                window.run_until_parked();
                view.read_with(window, |view, _| !failures(view).is_empty())
            });
            let expected = |folder: &str| [(folder.to_owned(), label.to_owned())];
            assert_eq!(
                view.read_with(window, |view, _| failures(view)),
                expected("Customers")
            );
            view.update(window, |view, cx| {
                view.apply_library(renamed(["Clients", "Accounts"]), cx);
                assert_eq!(failures(view), expected("Accounts"));
                view.apply_library(renamed(["Accounts", "Clients"]), cx);
                assert_eq!(failures(view), expected("Clients"));
            });
        }
        block_on(runtime.shutdown()).unwrap();
    }

    fn rename_open_folder(view: &mut FoldersView, name: &str, cx: &mut Context<FoldersView>) {
        let input = view.editor.as_ref().unwrap().name.clone();
        input.update(cx, |input, cx| input.set_text(name.into(), cx));
        view.commit_name(cx);
    }

    fn open_unwatched(
        cx: &mut gpui::TestAppContext,
        runtime: &RuntimeHandle,
        path: &str,
    ) -> Entity<FoldersView> {
        let listed = folders::decode_library(&run_sql(runtime, folders::LIBRARY_SQL));
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            view.select(path.into(), cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        view
    }

    const INFERRED: &str = "INSERT INTO folder_attachments (id, folder_path, filename)
         VALUES ('memo', 'Inbox', 'Memo.pdf')";
    const REFUSE_CONTEXT: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF instructions ON folders
         BEGIN SELECT RAISE(ABORT, 'refused'); END";

    #[gpui::test]
    fn renaming_a_folder_known_only_from_its_files_keeps_unsaved_context(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        for listed_first in [false, true] {
            run_sql(&runtime, INFERRED);
            run_sql(&runtime, REFUSE_CONTEXT);
            let view = open_unwatched(cx, &runtime, "Inbox");
            view.update(cx, |view, cx| {
                assert!(view.editor.as_ref().unwrap().id.is_none());
                save_typed_context(view, "Inbox context", cx);
                rename_open_folder(view, "Mail", cx);
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            if !listed_first {
                cx.run_until_parked();
            }
            let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
            assert!(listed.ids.contains_key("Mail"));
            view.update(cx, |view, cx| view.apply_library(listed, cx));
            cx.run_until_parked();
            view.update(cx, |view, _| {
                assert_eq!(
                    view.unsaved(&view.place("Mail")).as_deref(),
                    Some("Inbox context"),
                    "listed first: {listed_first}"
                );
                assert_eq!(failures(view), [("Mail".to_owned(), "Context".to_owned())]);
            });
            for sql in [
                "DROP TRIGGER refuse",
                "DELETE FROM folder_attachments",
                "DELETE FROM folders WHERE path = 'Mail'",
            ] {
                run_sql(&runtime, sql);
            }
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_refused_before_a_new_name_is_listed_is_kept(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(&runtime, INFERRED);
        let view = open_unwatched(cx, &runtime, "Inbox");
        view.update(cx, |view, cx| rename_open_folder(view, "Mail", cx));
        settle(cx, &runtime, &view, "the new name", |view| {
            &*view.editor.as_ref().unwrap().path == "Mail"
        });
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let (release, hold) = hold_queue(&runtime);
        let waiting = fill_queue(&runtime);
        view.update(cx, |view, cx| save_typed_context(view, "Mail context", cx));
        cx.run_until_parked();
        let kept = |view: &FoldersView| {
            assert_eq!(
                view.unsaved(&view.place("Mail")).as_deref(),
                Some("Mail context")
            );
            assert_eq!(failures(view), [("Mail".to_owned(), "Context".to_owned())]);
        };
        view.update(cx, |view, cx| {
            kept(view);
            view.apply_library(listed, cx);
            kept(view);
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for reply in waiting {
            block_on(reply.receive()).unwrap();
        }
        view.update(cx, |view, cx| view.commit_instructions(cx));
        settle(cx, &runtime, &view, "the context is saved", |view| {
            view.problems.is_empty()
        });
        let saved = run_sql(
            &runtime,
            "SELECT instructions FROM folders WHERE path = 'Mail'",
        );
        assert_eq!(saved[0]["instructions"], "Mail context");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_of_a_folder_without_a_record_never_moves_to_one_that_reuses_its_name(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        let window = cx.add_empty_window();
        for stays_open in [false, true] {
            run_sql(&runtime, INFERRED);
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse BEFORE INSERT ON folders
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
            );
            let view = open_unwatched(window, &runtime, "Inbox");
            view.update(window, |view, cx| {
                save_typed_context(view, "Inbox context", cx)
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            window.run_until_parked();
            view.update(window, |view, cx| {
                assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
                if !stays_open {
                    view.select("Clients".into(), cx);
                }
            });
            for sql in [
                "DROP TRIGGER refuse",
                "DELETE FROM folder_attachments",
                "INSERT INTO folders (id, path, instructions)
                 VALUES ('replacement', 'Inbox', 'Replacement context')",
            ] {
                run_sql(&runtime, sql);
            }
            let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
            view.update(window, |view, cx| {
                view.apply_library(listed, cx);
                view.select("Inbox".into(), cx);
            });
            settle(window, &runtime, &view, "the replacement", |view| {
                &*view.editor.as_ref().unwrap().saved_instructions == "Replacement context"
            });
            window.update(|window, cx| {
                view.update(cx, |view, cx| {
                    assert_eq!(shown_context(view, cx), "Replacement context");
                    view.suspend(cx);
                    assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
                    for _ in 0..2 {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string("other".into()));
                        view.retry(view.problems[0].id, window, cx);
                        let copied = cx.read_from_clipboard().and_then(|item| item.text());
                        assert_eq!(copied.as_deref(), Some("Inbox context"));
                        assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
                    }
                    assert_eq!(shown_context(view, cx), "Replacement context");
                    view.suspend(cx);
                })
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            let stored = run_sql(
                &runtime,
                "SELECT instructions FROM folders WHERE id = 'replacement'",
            );
            assert_eq!(stored[0]["instructions"], "Replacement context");
            run_sql(&runtime, "DELETE FROM folders WHERE id = 'replacement'");
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_of_a_replaced_folder_is_never_saved_after_the_new_one_loses_its_record(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        let window = cx.add_empty_window();
        for sql in [
            "INSERT INTO folders (id, path) VALUES ('inbox', 'Inbox')",
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('memo', 'Inbox/Sub', 'Memo.pdf')",
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        ] {
            run_sql(&runtime, sql);
        }
        let view = open_unwatched(window, &runtime, "Inbox/Sub");
        view.update(window, |view, cx| {
            save_typed_context(view, "Old context", cx)
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        window.run_until_parked();
        for sql in [
            "DROP TRIGGER refuse",
            "INSERT INTO folders (id, path) VALUES ('replacement', 'Inbox/Sub')",
            "DELETE FROM folders WHERE id = 'replacement'",
        ] {
            run_sql(&runtime, sql);
            let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
            view.update(window, |view, cx| view.apply_library(listed, cx));
        }
        let copy = |window: &mut gpui::VisualTestContext, path: &str| {
            window.update(|window, cx| {
                view.update(cx, |view, cx| {
                    assert_eq!(shown_context(view, cx), "");
                    assert_eq!(failures(view), [(path.to_owned(), "Context".to_owned())]);
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string("other".into()));
                    view.retry(view.problems[0].id, window, cx);
                    let copied = cx.read_from_clipboard().and_then(|item| item.text());
                    assert_eq!(copied.as_deref(), Some("Old context"));
                })
            });
        };
        copy(window, "Inbox/Sub");
        view.update(window, |view, cx| {
            view.select("Inbox".into(), cx);
            rename_open_folder(view, "Mail", cx);
        });
        copy(window, "Inbox/Sub");
        let (release, hold) = hold_queue(&runtime);
        window.run_until_parked();
        assert!(view.read_with(window, |view, _| view.moving.is_some()));
        copy(window, "Inbox/Sub");
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(window, |view, cx| {
            view.apply_library(listed, cx);
            view.select("Mail/Sub".into(), cx);
        });
        copy(window, "Inbox/Sub");
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let saved = run_sql(
            &runtime,
            "SELECT path FROM folders WHERE instructions = 'Old context'",
        );
        assert!(saved.is_empty());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_is_kept_when_a_folder_is_renamed_again_before_the_list_updates(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        for sql in [
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('memo', 'Clients/Sub', 'Memo.pdf')",
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        ] {
            run_sql(&runtime, sql);
        }
        let view = open_unwatched(cx, &runtime, "Clients/Sub");
        view.update(cx, |view, cx| {
            save_typed_context(view, "Sub context", cx);
            view.select("Clients".into(), cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        run_sql(&runtime, "DROP TRIGGER refuse");
        let rename = |cx: &mut gpui::TestAppContext, name: &str| {
            view.update(cx, |view, cx| rename_open_folder(view, name, cx));
        };
        let kept = |view: &FoldersView, path: &str| {
            assert_eq!(failures(view), [(path.to_owned(), "Context".to_owned())]);
            assert_eq!(&*view.unsaved_context[0].1, "Sub context");
            assert!(!view.is_replaced(&view.unsaved_context[0].0));
        };
        rename(cx, "Customers");
        let (release, hold) = hold_queue(&runtime);
        cx.run_until_parked();
        rename(cx, "Archive");
        cx.run_until_parked();
        view.read_with(cx, |view, _| kept(view, "Customers/Sub"));
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for (name, sub) in [("Customers", "Customers/Sub"), ("Partners", "Partners/Sub")] {
            rename(cx, name);
            settle(cx, &runtime, &view, "the new name", |view| {
                view.library.ids.contains_key(name) && view.moving.is_none()
            });
            view.read_with(cx, |view, _| kept(view, sub));
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_of_a_replaced_folder_outlives_changes_to_the_new_one_elsewhere(
        cx: &mut gpui::TestAppContext,
    ) {
        for (change, renamed) in [
            (
                "UPDATE folders SET path = 'Mail' WHERE id = 'replacement'",
                true,
            ),
            (
                "UPDATE folders SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'replacement'",
                false,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, _) = open_clients(cx, &directory);
            let window = cx.add_empty_window();
            for sql in [
                INFERRED,
                REFUSE_CONTEXT,
                "CREATE TRIGGER refuse_new BEFORE INSERT ON folders
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
            ] {
                run_sql(&runtime, sql);
            }
            let view = open_unwatched(window, &runtime, "Inbox");
            let refused = |window: &mut gpui::VisualTestContext, text: &str| {
                view.update(window, |view, cx| {
                    save_typed_context(view, text, cx);
                    view.select("Clients".into(), cx);
                });
                block_on(runtime.flush().unwrap().receive()).unwrap();
                window.run_until_parked();
            };
            let listed = |window: &mut gpui::VisualTestContext| {
                let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
                view.update(window, |view, cx| view.apply_library(listed, cx));
            };
            let copy = |window: &mut gpui::VisualTestContext| {
                window.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        let old = view
                            .problems
                            .iter()
                            .find(|problem| view.is_replaced(problem.folder.as_ref().unwrap()))
                            .expect("the old context can still be copied");
                        assert_eq!(&*old.folder.as_ref().unwrap().path, "Inbox");
                        let id = old.id;
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string("other".into()));
                        view.retry(id, window, cx);
                        let copied = cx.read_from_clipboard().and_then(|item| item.text());
                        assert_eq!(copied.as_deref(), Some("Old context"));
                    })
                });
            };
            refused(window, "Old context");
            for sql in [
                "DROP TRIGGER refuse_new",
                "DELETE FROM folder_attachments",
                "INSERT INTO folders (id, path) VALUES ('replacement', 'Inbox')",
            ] {
                run_sql(&runtime, sql);
            }
            listed(window);
            view.update(window, |view, cx| view.select("Inbox".into(), cx));
            block_on(runtime.flush().unwrap().receive()).unwrap();
            window.run_until_parked();
            refused(window, "New context");
            copy(window);
            view.update(window, |view, cx| {
                view.select("Inbox".into(), cx);
                assert_eq!(shown_context(view, cx), "New context");
                view.select("Clients".into(), cx);
            });

            run_sql(&runtime, change);
            listed(window);
            copy(window);
            view.read_with(window, |view, _| {
                let new = view.unsaved(&view.place("Mail"));
                assert_eq!(new.as_deref(), renamed.then_some("New context"));
                assert_eq!(view.unsaved_context.len(), if renamed { 2 } else { 1 });
            });
            run_sql(
                &runtime,
                "INSERT INTO folders (id, path, instructions)
                 VALUES ('third', 'Inbox', 'Third context')",
            );
            run_sql(&runtime, "DROP TRIGGER refuse");
            listed(window);
            view.update(window, |view, cx| view.select("Inbox".into(), cx));
            block_on(runtime.flush().unwrap().receive()).unwrap();
            window.run_until_parked();
            window.update(|window, cx| {
                view.update(cx, |view, cx| {
                    assert_eq!(shown_context(view, cx), "Third context");
                    let own = view
                        .problems
                        .iter()
                        .find(|problem| !view.is_replaced(problem.folder.as_ref().unwrap()))
                        .map(|problem| problem.id);
                    assert_eq!(own.is_some(), renamed);
                    if let Some(id) = own {
                        view.retry(id, window, cx);
                    }
                    view.suspend(cx);
                })
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            window.run_until_parked();
            copy(window);
            let stored = run_sql(
                &runtime,
                "SELECT path || '=' || instructions AS saved FROM folders
                 WHERE instructions != '' AND deleted_at IS NULL ORDER BY path",
            );
            let stored = stored
                .iter()
                .map(|row| row["saved"].as_str().unwrap())
                .collect::<Vec<_>>();
            let mut expected = vec!["Inbox=Third context"];
            if renamed {
                expected.push("Mail=New context");
            }
            assert_eq!(stored, expected);
            block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn context_refused_after_the_new_folder_is_gone_can_still_be_copied(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(&runtime, INFERRED);
        let view = open_unwatched(cx, &runtime, "Inbox");
        run_sql(&runtime, "DELETE FROM folder_attachments");
        let gone = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        run_sql(
            &runtime,
            "INSERT INTO folders (id, path) VALUES ('replacement', 'Inbox')",
        );
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            let input = view.editor.as_ref().unwrap().instructions.clone();
            input.update(cx, |input, cx| input.set_text("Typed context".into(), cx));
            view.apply_library(listed, cx);
            view.apply_library(gone, cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
            assert_eq!(&*view.unsaved_context[0].1, "Typed context");
            assert!(view.is_replaced(&view.unsaved_context[0].0));
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_is_never_saved_when_the_new_folder_is_gone_before_the_list_updates(
        cx: &mut gpui::TestAppContext,
    ) {
        for change in [
            "UPDATE folders SET path = 'Mail' WHERE id = 'replacement'",
            "UPDATE folders SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'replacement'",
        ] {
            for third in ["DELETE FROM folder_attachments", INFERRED] {
                let directory = tempfile::tempdir().unwrap();
                let (runtime, _) = open_clients(cx, &directory);
                run_sql(&runtime, INFERRED);
                let view = open_unwatched(cx, &runtime, "Inbox");
                run_sql(&runtime, "DELETE FROM folder_attachments");
                run_sql(
                    &runtime,
                    "INSERT INTO folders (id, path) VALUES ('replacement', 'Inbox')",
                );
                let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
                run_sql(&runtime, change);
                run_sql(&runtime, third);
                view.update(cx, |view, cx| {
                    let input = view.editor.as_ref().unwrap().instructions.clone();
                    input.update(cx, |input, cx| input.set_text("Old context".into(), cx));
                    view.apply_library(listed, cx);
                });
                block_on(runtime.flush().unwrap().receive()).unwrap();
                cx.run_until_parked();
                let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
                view.update(cx, |view, cx| view.apply_library(listed, cx));
                let saved = run_sql(
                    &runtime,
                    "SELECT path FROM folders WHERE path = 'Inbox' AND deleted_at IS NULL",
                );
                assert!(saved.is_empty());
                view.read_with(cx, |view, _| {
                    assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
                    assert_eq!(&*view.unsaved_context[0].1, "Old context");
                    assert!(view.is_replaced(&view.unsaved_context[0].0));
                });
                block_on(runtime.shutdown()).unwrap();
            }
        }
    }

    #[gpui::test]
    fn context_follows_a_folder_without_a_record_through_its_parents_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(
            &runtime,
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('memo', 'Inbox/Sub', 'Memo.pdf')",
        );
        let view = open_unwatched(cx, &runtime, "Inbox");
        let (release, hold) = hold_queue(&runtime);
        let waiting = fill_queue(&runtime);
        view.update(cx, |view, cx| {
            save_typed_context(view, "Inbox context", cx);
            view.select("Inbox/Sub".into(), cx);
            save_typed_context(view, "Sub context", cx);
            view.select("Inbox".into(), cx);
        });
        cx.run_until_parked();
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        for reply in waiting {
            block_on(reply.receive()).unwrap();
        }
        view.update(cx, |view, cx| rename_open_folder(view, "Mail", cx));
        settle(cx, &runtime, &view, "the new name", |view| {
            &*view.editor.as_ref().unwrap().path == "Mail"
        });
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            view.select("Mail/Sub".into(), cx);
            assert_eq!(shown_context(view, cx), "Sub context");
            assert_eq!(
                failures(view),
                [("Mail/Sub".to_owned(), "Context".to_owned())]
            );
            view.commit_instructions(cx);
        });
        settle(cx, &runtime, &view, "both contexts are saved", |view| {
            view.problems.is_empty() && view.unsaved_context.is_empty()
        });
        let stored = run_sql(
            &runtime,
            "SELECT path, instructions FROM folders WHERE path LIKE 'Mail%' ORDER BY path",
        );
        assert_eq!(
            stored
                .iter()
                .map(|row| (row["path"].as_str(), row["instructions"].as_str()))
                .collect::<Vec<_>>(),
            [
                (Some("Mail"), Some("Inbox context")),
                (Some("Mail/Sub"), Some("Sub context"))
            ]
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_new_name_taken_over_from_another_folder_keeps_both_contexts_apart(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(&runtime, INFERRED);
        run_sql(&runtime, REFUSE_CONTEXT);
        let before = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let view = open_unwatched(cx, &runtime, "Archive");
        view.update(cx, |view, cx| {
            save_typed_context(view, "Archive context", cx);
            view.select("Inbox".into(), cx);
        });
        block_on(
            folders::rename(&runtime, "Archive".into(), "Past".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| rename_open_folder(view, "Archive", cx));
        let (release, hold) = hold_queue(&runtime);
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(&*view.editor.as_ref().unwrap().path, "Archive");
            view.apply_library(before, cx);
            assert_eq!(&*view.editor.as_ref().unwrap().path, "Archive");
            save_typed_context(view, "Inbox context", cx);
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            for (path, context) in [("Past", "Archive context"), ("Archive", "Inbox context")] {
                assert_eq!(view.unsaved(&view.place(path)).as_deref(), Some(context));
            }
            let mut failed = failures(view);
            failed.sort();
            assert_eq!(
                failed,
                ["Archive", "Past"].map(|path| (path.to_owned(), "Context".to_owned()))
            );
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_name_changed_back_elsewhere_never_stops_the_list_from_updating(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, view) = open_clients(cx, &directory);
        view.update(cx, |view, cx| rename_open_folder(view, "Customers", cx));
        block_on(
            folders::rename(&runtime, "Customers".into(), "Clients".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        block_on(folders::create(&runtime, "New".into()).unwrap().receive()).unwrap();
        settle(cx, &runtime, &view, "the later folders", |view| {
            view.library.paths.iter().any(|path| &**path == "New") && view.moving.is_none()
        });
        view.read_with(cx, |view, _| {
            assert!(view.library.ids.contains_key("Clients"));
            assert!(!view.library.ids.contains_key("Customers"));
        });

        let view = open_unwatched(cx, &runtime, "Clients");
        view.update(cx, |view, cx| rename_open_folder(view, "Customers", cx));
        let (release, hold) = hold_queue(&runtime);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.moving.is_some()));
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        for sql in [
            "UPDATE folders SET path = 'Clients' WHERE path = 'Customers'",
            "INSERT INTO folders (id, path) VALUES ('newest', 'Newest')",
        ] {
            run_sql(&runtime, sql);
        }
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            assert!(!view.library.ids.contains_key("Newest"));
        });
        settle(cx, &runtime, &view, "the newest folder", |view| {
            view.library.ids.contains_key("Newest") && view.moving.is_none()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn context_typed_before_a_folder_was_replaced_never_saves_into_the_replacement(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(&runtime, INFERRED);
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        run_sql(&runtime, "DELETE FROM folder_attachments");
        run_sql(
            &runtime,
            "INSERT INTO folders (id, path, instructions)
             VALUES ('replacement', 'Inbox', 'Replacement context')",
        );
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            view.select("Inbox".into(), cx);
            let input = view.editor.as_ref().unwrap().instructions.clone();
            input.update(cx, |input, cx| input.set_text("Typed context".into(), cx));
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| view.apply_library(listed, cx));
        settle(cx, &runtime, &view, "the replacement", |view| {
            &*view.editor.as_ref().unwrap().saved_instructions == "Replacement context"
        });
        view.update(cx, |view, cx| {
            view.suspend(cx);
            assert_eq!(shown_context(view, cx), "Replacement context");
            assert_eq!(failures(view), [("Inbox".to_owned(), "Context".to_owned())]);
            assert_eq!(&*view.unsaved_context[0].1, "Typed context");
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        let stored = run_sql(
            &runtime,
            "SELECT instructions FROM folders WHERE id = 'replacement'",
        );
        assert_eq!(stored[0]["instructions"], "Replacement context");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_deleted_folder_without_a_record_leaves_no_failures_behind(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(&runtime, INFERRED);
        run_sql(
            &runtime,
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        );
        let view = open_unwatched(cx, &runtime, "Inbox");
        view.update(cx, |view, cx| save_typed_context(view, "Inbox context", cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        run_sql(&runtime, "DELETE FROM folder_attachments");
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let deleted = listed.clone();
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, |view, cx| {
            assert_eq!(failures(view).len(), 1);
            save_typed_context(view, "Later context", cx);
            view.busy = true;
            view.apply_library(listed, cx);
            assert!(view.problems.is_empty() && view.unsaved_context.is_empty());
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.problems.is_empty() && view.unsaved_context.is_empty())
        });

        run_sql(&runtime, INFERRED);
        let view = open_unwatched(cx, &runtime, "Inbox");
        let (release, hold) = hold_queue(&runtime);
        view.update(cx, |view, cx| {
            rename_open_folder(view, "Mail", cx);
            view.apply_library(deleted, cx);
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        settle(cx, &runtime, &view, "the refused name", |view| !view.busy);
        view.read_with(cx, |view, _| assert!(view.problems.is_empty()));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_folder_that_could_not_be_opened_is_reported_until_the_page_is_left(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let (archive, clients) = (listed.ids["Archive"].clone(), listed.ids["Clients"].clone());
        block_on(runtime.shutdown()).unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.route = Some(clients);
            view.apply_library(listed, cx);
            view.problems.clear();
            view.set_route(Some(archive), cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            let opening = |view: &FoldersView| {
                view.problems
                    .iter()
                    .filter(|problem| problem.action == Action::Open)
                    .count()
            };
            assert_eq!(opening(view), 1);
            view.suspend(cx);
            assert_eq!(opening(view), 0);
        });
    }

    #[gpui::test]
    fn a_file_whose_folder_was_renamed_elsewhere_is_not_reported_as_removed(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _) = open_clients(cx, &directory);
        run_sql(
            &runtime,
            "INSERT INTO folder_attachments (id, folder_path, filename)
             VALUES ('brief', 'Clients', 'Brief.pdf')",
        );
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        let cx = cx.add_empty_window();
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply_library(listed, cx);
            view.select("Clients".into(), cx);
        });
        settle(cx, &runtime, &view, "the file", |view| {
            !view.editor.as_ref().unwrap().materials.is_empty()
        });
        block_on(
            folders::rename(&runtime, "Clients".into(), "Customers".into(), None)
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update_in(cx, |view, window, cx| {
            let brief = view.editor.as_ref().unwrap().materials[0].clone();
            view.remove_material(brief, cx.focus_handle(), window, cx);
        });
        settle(cx, &runtime, &view, "the removal is answered", |view| {
            !view.busy
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        let failed = |folder: &str| [(folder.to_owned(), "Remove Brief.pdf".to_owned())];
        assert_eq!(
            view.read_with(cx, |view, _| failures(view)),
            failed("Clients")
        );
        let listed = folders::decode_library(&run_sql(&runtime, folders::LIBRARY_SQL));
        view.update(cx, |view, cx| view.apply_library(listed, cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| failures(view)),
            failed("Customers")
        );

        run_sql(
            &runtime,
            "UPDATE folder_attachments SET deleted_at = '2026-12-08T00:00:00Z' WHERE id = 'brief'",
        );
        view.update(cx, |view, cx| {
            view.select("Customers".into(), cx);
            let editor = view.editor.as_ref().unwrap();
            view.refresh_materials(editor.path.clone(), editor.generation, cx);
        });
        settle(cx, &runtime, &view, "a removal elsewhere", |view| {
            view.problems.is_empty()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_icon_that_was_not_saved_gives_way_to_the_stored_one(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(runtime.shutdown()).unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| FoldersView::new(runtime.clone(), cx));
        view.update_in(cx, |view, window, cx| {
            let rows =
                [serde_json::json!({"id": "f", "folder_path": "Clients", "icon_json": null})];
            view.apply_library(folders::decode_library(&rows), cx);
            view.select("Clients".into(), cx);
            view.open_picker(window, cx);
        });
        let picker = view.read_with(cx, |view, _| view.picker.as_ref().unwrap().0.clone());
        picker.update(cx, |_, cx| {
            cx.emit(IconPickerEvent::Changed {
                icon: Glyph::Emoji("📦".into()),
                close: true,
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.icon("Clients"), Glyph::folder_default());
            let problem = view
                .problems
                .iter()
                .find(|problem| problem.action == Action::Icon)
                .unwrap();
            assert!(matches!(problem.error, ServiceError::Closed));
        });
    }

    #[gpui::test]
    fn tab_stays_in_the_folder_search_while_an_input_method_composes(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) =
            crate::workspace::shell::tests::shortcut_workspace(cx, directory.path());
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Folders, false, cx)
        });
        let search = workspace.read_with(cx, |workspace, cx| {
            workspace.folders.read(cx).search.clone()
        });
        search.update_in(cx, |search, window, cx| {
            search.focus_handle(cx).focus(window, cx);
            search.replace_and_mark_text_in_range(None, "ㅎ", None, window, cx);
        });
        let mut tab = || {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(
                    gpui::PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: gpui::Keystroke::parse("tab").unwrap(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
            });
            search.update_in(cx, |search, window, cx| {
                let composing = search.buffer.marked.is_some();
                search.unmark_text(window, cx);
                (composing, search.focus_handle(cx).is_focused(window))
            })
        };
        assert_eq!(tab(), (true, true));
        assert_eq!(tab(), (false, false));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_folder_menu_opens_settings_only_when_chosen_and_asks_before_deleting(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::RefCell, rc::Rc};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, _ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        let routes = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let routes = routes.clone();
            cx.subscribe(&view, move |_, event, _| {
                if let FoldersEvent::Navigate(route) = event {
                    routes.borrow_mut().push(route.clone());
                }
            })
            .detach();
        });
        view.update(cx, |view, cx| {
            let library = folders::decode_library(&[
                serde_json::json!({"id": "f-archive", "folder_path": "Archive", "icon_json": null}),
                serde_json::json!({"id": "f-clients", "folder_path": "Clients", "icon_json": null}),
            ]);
            view.apply_library(library, cx);
            view.set_expanded("Clients".into(), true, cx);
        });
        view.read_with(cx, |view, _| assert!(view.editor.is_none()));
        assert!(routes.borrow().is_empty());

        view.update(cx, |view, cx| {
            view.choose_folder_action("Clients".into(), 0, false, cx)
        });
        assert_eq!(*routes.borrow(), [Route::Folder("f-clients".into())]);

        view.update(cx, |view, cx| {
            view.choose_folder_action("Archive".into(), 0, true, cx)
        });
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.editor.as_ref().map(|editor| &*editor.path),
                Some("Archive")
            );
        });
        assert_eq!(routes.borrow().len(), 1);

        view.update(cx, |view, cx| {
            view.choose_folder_action("Clients".into(), 1, false, cx)
        });
        view.read_with(cx, |view, _| {
            assert!(matches!(&view.dialog, Some(Dialog::Delete(path)) if &**path == "Clients"));
        });
        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }
}
