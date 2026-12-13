//! The folders route: `FoldersSidebar` in the left panel and `FolderEditor` (name, icon,
//! context and materials) in the main surface.

use std::sync::Arc;

use desktop_runtime::{CancellationToken, Reply, RuntimeHandle};
use gpui::{
    Anchor, AnyElement, AnyView, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, PathPromptOptions, Render, SharedString, Subscription, Window, div, prelude::*,
    px,
};

use super::{
    folders::{self, Library, Material, MaterialCommand, Update},
    icon_picker::{IconPicker, IconPickerEvent},
    resource_list::{
        self as list, Glyph, MenuOwner, dropdown, floating_menu, floating_menu_body,
        ghost_icon_button, icon, menu_item,
    },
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
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
    },
};

pub enum FoldersEvent {
    Back,
    SignIn,
    Navigate(crate::workspace::navigation::Route),
}

impl EventEmitter<FoldersEvent> for FoldersView {}

/// Lets a folder rename or delete refuse while one of its notes is recording or still saving.
fn capture(cx: &App) -> Option<CaptureService> {
    cx.try_global::<crate::meeting::MeetingServices>()
        .map(|services| services.capture.clone())
}

/// A confirmation dialog over the route.
enum Dialog {
    Create {
        input: Entity<TextInput>,
        error: Option<&'static str>,
    },
    Delete(Arc<str>),
}

/// The selected folder's fields.
struct Editor {
    path: Arc<str>,
    /// Assigned when the editor is built or retargeted; replies issued for an earlier
    /// generation are dropped, since its path may now hold another folder.
    generation: u64,
    /// The folder's catalog id when it has one, so only its own rename moves this editor and its
    /// text saves to no other folder.
    id: Option<Arc<str>>,
    name: Entity<TextInput>,
    instructions: Entity<TextInput>,
    saved_instructions: Arc<str>,
    materials: Vec<Material>,
    _subscriptions: Vec<Subscription>,
}

pub struct FoldersView {
    runtime: RuntimeHandle,
    library: Arc<Library>,
    selected: Option<Arc<str>>,
    /// The catalog id `Route::Folder` shows, so a rename elsewhere keeps that folder open.
    route: Option<Arc<str>>,
    /// On macOS, what the `Route::Folder` header starts with as the title bar.
    title_bar: Option<AnyView>,
    search: Entity<TextInput>,
    editor: Option<Editor>,
    editor_generation: u64,
    dialog: Option<Dialog>,
    picker: Option<(Entity<IconPicker>, Subscription)>,
    /// Icons chosen but not yet read back, so the change shows immediately.
    icon_overrides: std::collections::HashMap<Arc<str>, Glyph>,
    actions_open: bool,
    signed_in: bool,
    sharing: Option<(Entity<ResourceShareDialog>, Subscription)>,
    shared_library: Entity<SharedLibrary>,
    busy: bool,
    message: String,
    cancel: CancellationToken,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _locale_subscription: Subscription,
}

impl FoldersView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let placeholder = crate::i18n::t("Search folders...", cx);
        let search = cx.new(|cx| TextInput::new(placeholder, cx).inline());
        let subscription = cx.subscribe(&search, |_, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                cx.notify();
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let search_placeholder = crate::i18n::t("Search folders...", cx);
            this.search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder);
                cx.notify();
            });
            if let Some(editor) = &this.editor {
                let name_placeholder = crate::i18n::t("Folder name", cx);
                let instructions_placeholder = crate::i18n::t("Add context for this folder", cx);
                editor.name.update(cx, |input, cx| {
                    input.set_placeholder(name_placeholder);
                    cx.notify();
                });
                editor.instructions.update(cx, |input, cx| {
                    input.set_placeholder(instructions_placeholder);
                    cx.notify();
                });
            }
            cx.notify();
        });
        let shared_library = cx.new(|cx| {
            SharedLibrary::new(runtime.clone(), ResourceKind::Folder, search.clone(), cx)
        });
        Self {
            runtime,
            library: Arc::default(),
            selected: None,
            route: None,
            title_bar: None,
            search,
            editor: None,
            editor_generation: 0,
            dialog: None,
            picker: None,
            icon_overrides: std::collections::HashMap::new(),
            actions_open: false,
            signed_in: false,
            sharing: None,
            shared_library,
            busy: false,
            message: String::new(),
            cancel: CancellationToken::new(),
            focus: cx.focus_handle(),
            _subscriptions: vec![subscription],
            _locale_subscription: locale_subscription,
        }
    }

    /// Shipping's `ResourceShareButton` dialog for the selected folder.
    fn share(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.editor.as_ref().map(|editor| editor.path.clone()) else {
            return;
        };
        let title = folders::display_name(&path).into();
        let runtime = self.runtime.clone();
        let dialog =
            cx.new(|cx| ResourceShareDialog::new(runtime, ResourceKind::Folder, path, title, cx));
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

    pub(super) fn set_title_bar(&mut self, leading: AnyView) {
        self.title_bar = Some(leading);
    }

    /// Whether `Route::Folder` draws its header as the title bar: only while it shows a folder.
    pub(super) fn in_title_bar(&self) -> bool {
        self.title_bar.is_some() && self.route.is_some()
    }

    pub fn set_signed_in(&mut self, signed_in: bool, cx: &mut Context<Self>) {
        self.signed_in = signed_in;
        cx.notify();
    }

    /// Watches the folder list for the life of the workspace: the navigation sidebar lists it
    /// too.
    pub fn watch(&mut self, cx: &mut Context<Self>) {
        list::watch(
            &self.runtime,
            folders::LIBRARY_SQL,
            self.cancel.clone(),
            cx,
            |this, rows, cx| {
                match rows {
                    Ok(rows) => {
                        this.message.clear();
                        this.apply_library(folders::decode_library(&rows), cx);
                    }
                    Err(error) => this.message = format!("Could not load folders: {error}"),
                }
                cx.notify();
            },
        );
    }

    fn apply_library(&mut self, library: Library, cx: &mut Context<Self>) {
        self.icon_overrides
            .retain(|path, icon| library.icon(path) != *icon);
        self.library = Arc::new(library);
        // An inferred folder gets its catalog row on its first save; later saves go by that id.
        if let Some(editor) = self.editor.as_mut().filter(|editor| editor.id.is_none()) {
            editor.id = self.library.ids.get(&editor.path).cloned();
        }
        self.follow_route(cx);
        // A folder renamed, deleted or replaced elsewhere takes its editor along. Its unsaved
        // context saves by catalog id, which follows a rename but reaches neither a deleted folder
        // nor the one now at its path; without an id, saving would create the folder again.
        if self.editor.as_ref().is_some_and(|editor| {
            !self.library.paths.contains(&editor.path)
                || editor
                    .id
                    .as_ref()
                    .is_some_and(|id| self.library.ids.get(&editor.path) != Some(id))
        }) {
            if self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.id.is_some())
            {
                self.commit_instructions(cx);
            }
            self.editor = None;
        }
        self.sync_editor(cx);
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.actions_open = false;
        self.commit_instructions(cx);
    }

    /// Shows the folder `Route::Folder` names by catalog row id; `None` once the route shows
    /// something else.
    pub fn set_route(&mut self, id: Option<Arc<str>>, cx: &mut Context<Self>) {
        self.route = id.clone();
        let Some(id) = id else { return };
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
                match path {
                    Some(path) => this.select(path, cx),
                    None => this.leave_route(cx),
                }
            },
            cx,
        );
    }

    /// Keeps the route's folder open when another client renames it, and leaves the route once
    /// the folder is deleted.
    fn follow_route(&mut self, cx: &mut Context<Self>) {
        let Some(id) = &self.route else { return };
        let Some(path) = self
            .library
            .ids
            .iter()
            .find(|(_, folder)| *folder == id)
            .map(|(path, _)| path.clone())
        else {
            self.leave_route(cx);
            return;
        };
        self.selected = Some(path.clone());
        // Retargeting keeps typed context, which would otherwise save under the old path. Only
        // the routed folder's own editor moves: another folder's is still open while a new
        // route's path is read.
        let Some(editor) = self
            .editor
            .as_mut()
            .filter(|editor| editor.id.as_ref() == Some(id) && editor.path != path)
        else {
            return;
        };
        self.editor_generation += 1;
        let generation = self.editor_generation;
        editor.generation = generation;
        editor.path = path.clone();
        editor.name.update(cx, |input, cx| {
            input.set_text(folders::display_name(&path).into(), cx)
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
        self.icon_overrides
            .get(path)
            .cloned()
            .unwrap_or_else(|| self.library.icon(path))
    }

    fn open_picker(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.picker.take().is_some() {
            cx.notify();
            return;
        }
        let path = editor.path.clone();
        let generation = editor.generation;
        let picker = cx.new(|cx| IconPicker::new(self.icon(&path), cx));
        let subscription = cx.subscribe(&picker, move |this, _, event, cx| match event {
            IconPickerEvent::Changed { icon, close } => {
                if this.editor_at(generation).is_none() {
                    this.picker = None;
                    cx.notify();
                    return;
                }
                this.icon_overrides.insert(path.clone(), icon.clone());
                let reply =
                    folders::update(&this.runtime, path.clone(), Update::Icon(icon.clone()));
                this.run(reply, |_, (), _| {}, cx);
                if *close {
                    this.picker = None;
                }
                cx.notify();
            }
        });
        self.picker = Some((picker, subscription));
        cx.notify();
    }

    /// `useActiveFolderPath`: the chosen folder, else the first one.
    fn active(&self) -> Option<Arc<str>> {
        self.selected
            .clone()
            .filter(|path| self.library.paths.contains(path))
            .or_else(|| self.library.paths.first().cloned())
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
        self.editor = active.map(|path| self.build_editor(path, cx));
    }

    fn build_editor(&mut self, path: Arc<str>, cx: &mut Context<Self>) -> Editor {
        let name_placeholder = crate::i18n::t("Folder name", cx);
        let name = cx.new(|cx| {
            let mut input = TextInput::new(name_placeholder, cx).inline();
            input.set_text(folders::display_name(&path).into(), cx);
            input
        });
        let instructions_placeholder = crate::i18n::t("Add context for this folder", cx);
        let instructions = cx.new(|cx| {
            TextInput::new(instructions_placeholder, cx)
                .inline()
                .multiline()
                .rows(4, Some(4))
        });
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
            id: self.library.ids.get(&path).cloned(),
            name,
            instructions,
            saved_instructions: "".into(),
            materials: Vec::new(),
            _subscriptions: subscriptions,
        };
        self.load_instructions(path.clone(), generation, cx);
        self.refresh_materials(path, generation, cx);
        editor
    }

    /// The editor a reply was issued for, unless another has replaced or retargeted it since.
    fn editor_at(&mut self, generation: u64) -> Option<&mut Editor> {
        self.editor
            .as_mut()
            .filter(|editor| editor.generation == generation)
    }

    fn load_instructions(&mut self, path: Arc<str>, generation: u64, cx: &mut Context<Self>) {
        let reply = folders::instructions(&self.runtime, path);
        self.run(
            reply,
            move |this, text, cx| {
                if let Some(editor) = this.editor_at(generation) {
                    // Text typed before the first read arrives is kept; it saves on blur.
                    let typed = editor.instructions.read(cx).buffer.text.as_str();
                    if typed.is_empty() && editor.saved_instructions.is_empty() {
                        editor.saved_instructions = text.clone();
                        editor
                            .instructions
                            .update(cx, |input, cx| input.set_text(text.to_string(), cx));
                    } else if typed != editor.saved_instructions.as_ref() {
                        editor.saved_instructions = text;
                    }
                }
            },
            cx,
        );
    }

    fn refresh_materials(&mut self, path: Arc<str>, generation: u64, cx: &mut Context<Self>) {
        let reply = folders::materials(&self.runtime, path);
        self.run(
            reply,
            move |this, materials, _| {
                if let Some(editor) = this.editor_at(generation) {
                    editor.materials = materials;
                }
            },
            cx,
        );
    }

    fn run<T: 'static>(
        &mut self,
        reply: desktop_runtime::Result<Reply<T>>,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => then(this, value, cx),
                    Err(error) => this.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The name field renames on Enter or blur; a blank or nested name restores the old one.
    fn commit_name(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        let path = editor.path.clone();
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
        let reply = folders::rename(&self.runtime, path, renamed.into(), capture(cx));
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(path) => {
                        if this.editor_at(generation).is_some() {
                            this.editor = None;
                            this.select(path, cx);
                        }
                    }
                    Err(error) => {
                        this.message = error.to_string();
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

    /// `FolderInstructionsField` saves on blur when the text changed.
    fn commit_instructions(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let text: Arc<str> = editor.instructions.read(cx).buffer.text.as_str().into();
        if text == editor.saved_instructions {
            return;
        }
        editor.saved_instructions = text.clone();
        let reply = match editor.id.clone() {
            Some(id) => folders::save_instructions(&self.runtime, id, text),
            None => folders::update(
                &self.runtime,
                editor.path.clone(),
                Update::Instructions(text),
            ),
        };
        self.run(reply, |_, (), _| {}, cx);
    }

    fn add_material(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.busy {
            return;
        }
        let path = editor.path.clone();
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
                if let Err(error) = result {
                    this.message = error.to_string();
                }
                if this.editor_at(generation).is_some() {
                    this.refresh_materials(path, generation, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_material(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.busy {
            return;
        }
        let path = editor.path.clone();
        let generation = editor.generation;
        self.busy = true;
        let reply =
            folders::material_command(&self.runtime, path.clone(), MaterialCommand::Remove(id));
        self.run(
            reply,
            move |this, (), cx| {
                this.busy = false;
                if this.editor_at(generation).is_some() {
                    this.refresh_materials(path, generation, cx);
                }
            },
            cx,
        );
    }

    fn open_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new("", cx).inline());
        let subscription = cx.subscribe(&input, |this, _, event, cx| match event {
            InputEvent::Submitted => this.submit_create(cx),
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
        self.dialog = Some(Dialog::Create { input, error: None });
        cx.notify();
    }

    fn submit_create(&mut self, cx: &mut Context<Self>) {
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
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(path) => {
                        this.dialog = None;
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

    fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Delete(path)) = &self.dialog else {
            return;
        };
        if self.busy {
            return;
        }
        let path = path.clone();
        let generation = self
            .editor
            .as_ref()
            .filter(|editor| editor.path == path)
            .map(|editor| editor.generation);
        self.busy = true;
        let reply = folders::delete(&self.runtime, path.clone(), capture(cx));
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.dialog = None;
                match result {
                    Ok(()) => {
                        if this.selected.as_ref() == Some(&path) {
                            this.selected = None;
                        }
                        if generation.is_some_and(|generation| this.editor_at(generation).is_some())
                        {
                            this.editor = None;
                        }
                        this.sync_editor(cx);
                    }
                    Err(error) => this.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_dialog(&mut self, cx: &mut Context<Self>) {
        if !self.busy {
            self.dialog = None;
            cx.notify();
        }
    }

    pub fn render_nav(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let search = self.search.read(cx).buffer.text.clone();
        let query = search.trim().to_lowercase();
        let paths = self
            .library
            .paths
            .iter()
            .filter(|path| query.is_empty() || path.to_lowercase().contains(&query))
            .cloned()
            .collect::<Vec<_>>();
        let active = self.active();
        let focused = self.search.focus_handle(cx).is_focused(window);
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
                    .on_click(cx.listener(|this, _, window, cx| this.open_create(window, cx)))
                    .into_any_element()],
                cx,
            ))
            .child(list::search_field(
                &self.search,
                focused,
                !search.is_empty(),
                colors,
                cx.listener(|this, _, _, cx| {
                    this.search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                }),
                cx,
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
                    .pt_1()
                    .map(|view| {
                        if paths.is_empty() {
                            view.child(list::empty_list(
                                "Folder01Icon",
                                if search.is_empty() {
                                    crate::i18n::t("No folders yet", cx)
                                } else {
                                    crate::i18n::t("No folders found", cx)
                                },
                                colors,
                            ))
                        } else {
                            view.children(paths.into_iter().map(|path| {
                                let selected = active.as_ref() == Some(&path);
                                let glyph = self.icon(&path);
                                list::list_row(
                                    SharedString::from(format!("folder-{path}")),
                                    selected,
                                    true,
                                    colors,
                                )
                                .rounded(radius::FULL)
                                .aria_label(path.clone())
                                .when(selected, |row| row.font_weight(crate::ui::theme::MEDIUM))
                                .on_click(cx.listener({
                                    let path = path.clone();
                                    move |this, _, window, cx| {
                                        this.focus.focus(window, cx);
                                        this.select(path.clone(), cx)
                                    }
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap_2()
                                        .child(glyph.render(16.))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .child(SharedString::from(path)),
                                        ),
                                )
                            }))
                        }
                    })
                    .child(self.shared_library.clone())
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
        // In the title bar the name fits its text, leaving the rest of the row empty.
        let name_width = title_bar.map(|_| {
            let font = gpui::Font {
                weight: gpui::FontWeight::SEMIBOLD,
                ..gpui::font(crate::ui::theme::system_font(cx))
            };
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
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .child({
                let header = div()
                    .when_else(
                        title_bar.is_some(),
                        |header| header.flex_1().min_w_0().h_full(),
                        |header| header.h(px(48.)).flex_shrink_0(),
                    )
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .pr_1()
                    .pl_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("folder-icon")
                                    .size(px(28.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(|this, _, _, cx| this.open_picker(cx)))
                                    .child(glyph.render(16.))
                                    .when_some(self.picker.as_ref(), |trigger, (picker, _)| {
                                        trigger.child(list::popover(
                                            picker.clone().into_any_element(),
                                            cx,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .map(|name| match name_width {
                                        Some(width) => name.w(width),
                                        None => name.flex_1(),
                                    })
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .when(self.busy, |view| view.opacity(0.5))
                                    .on_key_down(cx.listener(
                                        |this, event: &KeyDownEvent, window, cx| {
                                            if event.keystroke.key == "escape" {
                                                if let Some(editor) = &this.editor {
                                                    let name = folders::display_name(&editor.path)
                                                        .to_owned();
                                                    editor.name.update(cx, |input, cx| {
                                                        input.set_text(name, cx)
                                                    });
                                                }
                                                this.focus.focus(window, cx);
                                                cx.stop_propagation();
                                            }
                                        },
                                    ))
                                    .when(name_focused, |view| {
                                        view.on_mouse_down_out(
                                            cx.listener(|this, _, _, cx| this.commit_name(cx)),
                                        )
                                    })
                                    .child(editor.name.clone()),
                            )
                            .when(title_bar.is_some(), |group| {
                                group.h_full().child(crate::platform::windows::title_area())
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(list::share_button("folder-share", colors, cx).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.share(cx);
                                }),
                            ))
                            .child(
                                ghost_icon_button("folder-actions", "MoreHorizontalIcon", colors)
                                    .when(self.actions_open, |button| button.bg(colors.muted))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.busy {
                                            this.actions_open = !this.actions_open;
                                            cx.notify();
                                        }
                                    }))
                                    .when(self.actions_open, |button| {
                                        button.child(dropdown(
                                            Anchor::TopRight,
                                            floating_menu(128., colors).child(
                                                floating_menu_body(colors).child(
                                                    menu_item(
                                                        "delete-folder",
                                                        crate::i18n::t("Delete", cx),
                                                        true,
                                                        false,
                                                        window,
                                                        colors,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.actions_open = false;
                                                        this.dialog =
                                                            Some(Dialog::Delete(path.clone()));
                                                        cx.notify();
                                                    })),
                                                ),
                                            ),
                                            cx,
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
                            // The Default access row stays hidden until saved rules share new
                            // notes, as shipping's `FolderDefaultAccessRunner` does.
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
                                        // `rows={4}` with `px-3 py-2.5 leading-5`.
                                        div()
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
                                            .child(editor.instructions.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(heading(crate::i18n::t("Materials", cx)))
                                    .child(self.render_materials(editor, colors, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_materials(
        &self,
        editor: &Editor,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tile = || {
            div()
                .w_full()
                .aspect_ratio(4. / 3.)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
        };
        div()
            .grid()
            .grid_cols(3)
            .gap_2()
            .child(
                tile()
                    .id("add-material")
                    .border_dashed()
                    .text_color(colors.muted_foreground)
                    .cursor_pointer()
                    .when(self.busy, |tile| tile.opacity(0.5))
                    .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
                    .on_click(cx.listener(|this, _, _, cx| this.add_material(cx)))
                    .child(icon("PlusIcon", 24., colors.muted_foreground))
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(crate::i18n::t("Add file", cx)),
                    ),
            )
            .children(
                editor
                    .materials
                    .iter()
                    .enumerate()
                    .map(|(index, material)| {
                        let id = material.id.clone();
                        tile()
                            .relative()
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
                                    .id(("remove-material", index))
                                    .absolute()
                                    .top(px(6.))
                                    .right(px(6.))
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_material(id.clone(), cx)
                                    }))
                                    .child(icon("XIcon", 12., colors.muted_foreground)),
                            )
                    }),
            )
            .into_any_element()
    }

    fn render_dialog(
        &self,
        dialog: &Dialog,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let (title, body, confirm): (&str, AnyElement, &str) = match dialog {
            Dialog::Create { input, error } => (
                crate::i18n::t("New folder", cx),
                div()
                    .child(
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
                    )
                    .when_some(*error, |view, error| {
                        view.child(
                            div()
                                .pt_2()
                                .text_center()
                                .text_xs()
                                .text_color(colors.destructive)
                                .child(crate::i18n::t(error, cx)),
                        )
                    })
                    .into_any_element(),
                crate::i18n::t("Create", cx),
            ),
            Dialog::Delete(_) => (
                crate::i18n::t("Delete folder", cx),
                div()
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .line_height(px(17.7))
                    .child(crate::i18n::t(
                        "Notes stay in All notes. Materials in this folder will be deleted.",
                        cx,
                    ))
                    .into_any_element(),
                crate::i18n::t("Delete folder", cx),
            ),
        };
        let destructive = matches!(dialog, Dialog::Delete(_));
        let mut body = Some(body);
        list::glass_dialog(colors)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_dialog(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_dialog(cx)))
            // The delete description sits in the dialog header; the name field follows it.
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
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(title),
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
                        list::dialog_button(
                            "dialog-cancel",
                            crate::i18n::t("Cancel", cx),
                            false,
                            colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                    )
                    .child(
                        list::dialog_button("dialog-confirm", confirm, destructive, colors)
                            .when(self.busy, |button| button.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if matches!(this.dialog, Some(Dialog::Create { .. })) {
                                    this.submit_create(cx)
                                } else {
                                    this.confirm_delete(cx)
                                }
                            })),
                    ),
            )
            .into_any_element()
    }
}

fn heading(text: &'static str) -> gpui::Div {
    div()
        .text_sm()
        .line_height(px(20.))
        .font_weight(crate::ui::theme::MEDIUM)
        .child(text)
}

impl MenuOwner for FoldersView {
    fn close_menu(&mut self) {
        self.actions_open = false;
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
        let colors = theme(window);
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
                .child(crate::i18n::t(
                    "No folders yet. Create one to group notes and materials.",
                    cx,
                ))
                .children(crate::platform::windows::title_bar_strip(cx))
                .into_any_element(),
        };
        div()
            .relative()
            .size_full()
            .when_some(
                self.title_bar
                    .as_ref()
                    .filter(|_| self.route.is_some() && self.editor.is_none()),
                |view, leading| {
                    view.flex().flex_col().child(super::sidebar::title_bar(
                        leading,
                        crate::platform::windows::title_area(),
                        cx,
                    ))
                },
            )
            .child(content)
            .when(!self.message.is_empty(), |view| {
                view.child(
                    div()
                        .absolute()
                        .bottom_2()
                        .left_3()
                        .text_xs()
                        .text_color(colors.destructive)
                        .child(self.message.clone()),
                )
            })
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

    /// The first read of a folder's instructions once replaced text typed while it was pending.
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
        // Hold the database queue so the instructions read is still pending while typing.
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

    fn settle(
        cx: &mut gpui::TestAppContext,
        runtime: &RuntimeHandle,
        view: &Entity<FoldersView>,
        condition: &str,
        done: impl Fn(&FoldersView) -> bool,
    ) {
        for _ in 0..2000 {
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
            if view.read_with(cx, |view, _| done(view)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting until {condition}");
    }

    /// Another client renaming the open folder moved its route onto the folder sorted first, and
    /// deleting it left the route showing that other folder. Unsaved context then outlived the
    /// folder: replacing it with a new one at the same path saved that context to the new one.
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
        // Another client replaces the folder with a new one at the same path in one sync.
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

    /// A rename on another device dropped the context typed for the folder open on the Folders
    /// page, which follows no route, without saving it.
    #[gpui::test]
    fn a_rename_elsewhere_saves_the_open_folders_unsaved_context(cx: &mut gpui::TestAppContext) {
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
        let view = cx.new(|cx| FoldersView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| view.watch(cx));
        settle(cx, &runtime, &view, "Clients opens with its id", |view| {
            view.editor
                .as_ref()
                .is_some_and(|editor| &*editor.path == "Clients" && editor.id.is_some())
        });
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

    /// Retargeting the routed folder's editor after a rename elsewhere dropped its first reads,
    /// still in flight for the old path, so it showed no context or materials until the next sync.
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
        // The rename arrives before the editor's first reads are delivered.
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

    /// Replies found their editor by path, so a read issued for a folder that was then replaced
    /// at the same path filled the replacement's editor with the old folder's context.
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
        // The database runs jobs in order, so the old editor's reads finish before the swap.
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
        // Hold the database so the old replies arrive after the replacement's editor is built
        // but before its own reads.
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

    /// An inferred folder's editor kept no catalog id after its first save created one, so context
    /// typed later saved by path into the folder that then replaced it there.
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
        // Only a material names the folder, so it has no catalog row yet.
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

    /// A folder list arriving while a new folder route's path was still being read moved the
    /// previous folder's editor, with its context, onto the new folder's page.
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
            for _ in 0..2000 {
                block_on(runtime.flush().unwrap().receive()).unwrap();
                cx.run_until_parked();
                let expected = Some((path.to_string(), context.to_string()));
                if view.read_with(cx, |view, cx| shown(view, cx)) == expected {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out waiting until {path} shows {context:?}");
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
}
