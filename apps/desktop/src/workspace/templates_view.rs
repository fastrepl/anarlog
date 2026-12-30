use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{CancellationToken, Reply, RuntimeHandle, ServiceError};
use gpui::{
    Anchor, AnyElement, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, Pixels, Point, Render, ScrollHandle, SharedString, Subscription,
    Task, Window, div, prelude::*, px, rgb,
};

use super::{
    format_examples::{FormatExamplesDialog, FormatExamplesEvent},
    icon_picker::{IconPicker, IconPickerEvent},
    resource_list::{self as list, Glyph, MenuOwner, dropdown, ghost_icon_button, icon, menu_item},
    template_text,
    templates::{self, Changes, Library, Section, Selection, Sort},
};
use crate::ui::a11y::Accessible;
use crate::{
    contracts::{LaneContext, ProductRoute},
    editor::{EditorPane, EditorReadOnlyReason, comment_anchors::EditorExternalEvent},
    product::{
        account,
        cloud::resources::ResourceKind,
        sharing::{
            resource_dialog::{ResourceDialogEvent, ResourceShareDialog},
            shared_library::SharedLibrary,
        },
    },
    ui::{
        components::{BUTTON_HEIGHT, Button, ButtonVariant, floating},
        input::{InputEvent, TextInput},
        theme::{Theme, is_dark, radius, theme},
        wrapped_text::wrapped_text,
    },
};

const SAVE_DELAY: Duration = Duration::from_millis(250);

fn save_failed(id: &str) -> gpui::SharedString {
    format!("template-save-failed-{id}").into()
}

pub enum TemplatesEvent {
    Back,
    Product(ProductRoute),
    Navigate(super::navigation::Route),
}

impl EventEmitter<TemplatesEvent> for TemplatesView {}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Sort,
    Actions,
    Section(usize),
    AutoActions,
}

impl Menu {
    fn label(self, cx: &gpui::App) -> (String, &'static str) {
        match self {
            Self::Sort => crate::i18n::tf_resolved("Sort templates", &[], cx),
            Self::Section(index) => {
                let number = (index + 1).to_string();
                crate::i18n::tf_resolved("Section {0} actions", &[("0", &number)], cx)
            }
            Self::Actions | Self::AutoActions => {
                crate::i18n::tf_resolved("Template actions", &[], cx)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MenuAction {
    Sort(Sort),
    Duplicate,
    Delete,
    InsertSection(usize),
    SwapSections(usize, usize),
    DeleteSection(usize),
    ResetFormat,
}

struct MenuRow {
    id: &'static str,
    label: &'static str,
    action: MenuAction,
    disabled: bool,
}

struct SectionInputs {
    title: Entity<TextInput>,
    description: Arc<str>,
    editor: Option<(Entity<EditorPane>, Subscription)>,
    actions: FocusHandle,
}

struct Form {
    id: Arc<str>,
    title: Entity<TextInput>,
    description: Entity<TextInput>,
    tag: Option<(Entity<TextInput>, Subscription)>,
    targets: Vec<Arc<str>>,
    sections: Vec<SectionInputs>,
    icon: Glyph,
    pending: Changes,
    saving: Changes,
    failed: Option<ServiceError>,
    leaving: bool,
    built: u64,
    latest_save: u64,
    _debounce: Task<()>,
    _subscriptions: [Subscription; 2],
    section_titles: Vec<Subscription>,
}

fn typed_text(editor: &Entity<EditorPane>, cx: &gpui::App) -> Option<String> {
    let editor = editor.read(cx);
    let document = editor.document_value().filter(|_| !editor.is_read_only())?;
    Some(template_text::text(&document))
}

impl SectionInputs {
    fn text(&self, cx: &gpui::App) -> String {
        self.editor
            .as_ref()
            .and_then(|(editor, _)| typed_text(editor, cx))
            .unwrap_or_else(|| self.description.to_string())
    }
}

impl Form {
    fn unsaved(&self) -> bool {
        !self.pending.is_empty() || !self.saving.is_empty()
    }

    fn tags(&self, cx: &gpui::App) -> Vec<Arc<str>> {
        let typed = self
            .tag
            .as_ref()
            .map_or("", |(tag, _)| tag.read(cx).buffer.text.as_str());
        let typed = typed
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty());
        self.targets
            .iter()
            .cloned()
            .chain(typed.map(Arc::from))
            .collect()
    }

    fn draft(&self, cx: &gpui::App) -> u64 {
        let input = |input: &Entity<TextInput>| input.read(cx).buffer.text.clone();
        let sections = self
            .sections
            .iter()
            .map(|section| (input(&section.title), section.text(cx)))
            .collect::<Vec<_>>();
        let mut draft = DefaultHasher::new();
        (&self.id, input(&self.title), input(&self.description)).hash(&mut draft);
        (self.tags(cx), sections, &self.icon).hash(&mut draft);
        draft.finish()
    }

    fn text(&self, cx: &gpui::App) -> String {
        let input = |input: &Entity<TextInput>| input.read(cx).buffer.text.clone();
        let tags = self.tags(cx).join(", ");
        [input(&self.title), input(&self.description), tags]
            .into_iter()
            .chain(
                self.sections
                    .iter()
                    .flat_map(|section| [input(&section.title), section.text(cx)]),
            )
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

pub struct TemplatesView {
    runtime: RuntimeHandle,
    library: Arc<Library>,
    selected: Option<Selection>,
    created: Option<Arc<str>>,
    search: Entity<TextInput>,
    sort: Sort,
    menu: Option<Menu>,
    menu_index: Option<usize>,
    menu_focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    context: Option<(Point<Pixels>, Arc<str>)>,
    form: Option<Form>,
    noticed: bool,
    restoring: bool,
    saves: u64,
    picker: Option<(Entity<IconPicker>, Subscription)>,
    signed_in: bool,
    sharing: Option<(Entity<ResourceShareDialog>, Subscription)>,
    improving: Option<(Entity<FormatExamplesDialog>, Subscription)>,
    shared_library: Entity<SharedLibrary>,
    message: String,
    cancel: CancellationToken,
    focus: FocusHandle,
    add_tag: FocusHandle,
    add_section: FocusHandle,
    save_format: FocusHandle,
    reveal: Option<FocusHandle>,
    list_scroll: ScrollHandle,
    form_scroll: ScrollHandle,
    auto_scroll: ScrollHandle,
    auto: Option<AutoEditor>,
    dragged_section: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

struct SectionDrag;

impl Render for SectionDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

struct AutoEditor {
    stored: Arc<str>,
    initial: String,
    text: String,
    editor: Entity<EditorPane>,
    previous: Vec<String>,
    _subscription: Subscription,
}

impl TemplatesView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let search_label = crate::i18n::t("Search templates...", cx);
        let search = cx.new(|cx| list::sidebar_input(search_label, cx).label(search_label));
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                this.context = None;
                cx.notify();
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let search_placeholder = crate::i18n::t("Search templates...", cx);
            this.search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder);
                input.set_label(search_placeholder);
                cx.notify();
            });
            if let Some(form) = &this.form {
                let title_placeholder = crate::i18n::t("Enter template title", cx);
                let desc_placeholder = crate::i18n::t("Describe the template purpose...", cx);
                let section_title = crate::i18n::t("Untitled", cx);
                let section_desc = crate::i18n::t(
                    "Template content with Jinja2: {{ variable }}, {% if condition %}",
                    cx,
                );
                form.title.update(cx, |input, cx| {
                    input.set_placeholder(title_placeholder);
                    input.set_label(title_placeholder);
                    cx.notify();
                });
                form.description.update(cx, |input, cx| {
                    input.set_placeholder(desc_placeholder);
                    input.set_label(desc_placeholder);
                    cx.notify();
                });
                for section in &form.sections {
                    section.title.update(cx, |input, cx| {
                        input.set_placeholder(section_title);
                        cx.notify();
                    });
                    if let Some((editor, _)) = &section.editor {
                        editor.update(cx, |editor, cx| {
                            editor.set_placeholder(Some(section_desc.into()));
                            cx.notify();
                        });
                    }
                }
            }
            cx.notify();
        });
        let list_scroll = ScrollHandle::new();
        let shared_library = cx.new(|cx| {
            SharedLibrary::new(
                runtime.clone(),
                ResourceKind::Template,
                search.clone(),
                list_scroll.clone(),
                cx,
            )
        });
        Self {
            runtime,
            library: Arc::default(),
            selected: None,
            created: None,
            search,
            sort: Sort::default(),
            menu: None,
            menu_index: None,
            menu_focus: cx.focus_handle(),
            return_focus: None,
            context: None,
            form: None,
            noticed: false,
            restoring: false,
            saves: 0,
            picker: None,
            signed_in: false,
            sharing: None,
            improving: None,
            shared_library,
            message: String::new(),
            auto: None,
            dragged_section: None,
            cancel: CancellationToken::new(),
            focus: cx.focus_handle(),
            add_tag: cx.focus_handle().tab_stop(true),
            add_section: cx.focus_handle().tab_stop(true),
            save_format: cx.focus_handle(),
            reveal: None,
            list_scroll,
            form_scroll: ScrollHandle::new(),
            auto_scroll: ScrollHandle::new(),
            _subscriptions: vec![subscription, locale_subscription],
        }
    }

    pub fn set_signed_in(&mut self, signed_in: bool, cx: &mut Context<Self>) {
        self.signed_in = signed_in;
        cx.notify();
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        self.restoring = true;
        if let Some((dialog, _)) = &self.improving {
            dialog.update(cx, |dialog, cx| dialog.refresh(cx));
        }
        list::watch(
            &self.runtime,
            templates::LIBRARY_SQL,
            self.cancel.clone(),
            cx,
            |this, rows, cx| {
                match rows {
                    Ok(rows) => this.apply(templates::decode_library(&rows), cx),
                    Err(error) => this.message = format!("Could not load templates: {error}"),
                }
                cx.notify();
            },
        );
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.close_menu();
        self.noticed &= self.form.as_ref().is_some_and(Form::unsaved);
        self.flush(cx).detach();
    }

    pub(super) fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some((dialog, _)) = &self.sharing {
            dialog.update(cx, |dialog, cx| dialog.close(cx));
        } else if let Some((dialog, _)) = &self.improving {
            dialog.update(cx, |dialog, cx| dialog.dismiss(window, cx));
        } else if self.menu.is_some() || self.picker.is_some() || self.context.is_some() {
            self.close_menu();
            self.restore_focus(window, cx);
        } else {
            return false;
        }
        cx.notify();
        true
    }

    fn restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self
            .return_focus
            .take()
            .into_iter()
            .chain([self.focus.clone()])
            .find(|focus| focus.is_rendered(window));
        if let Some(focus) = focus {
            focus.focus(window, cx);
        }
    }

    fn toggle_menu(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu == Some(menu) {
            self.dismiss_overlay(window, cx);
            return;
        }
        self.return_focus = window.focused(cx);
        self.menu = Some(menu);
        self.menu_index = None;
        self.menu_focus.focus(window, cx);
        cx.notify();
    }

    fn menu_rows(&self, menu: Menu, cx: &gpui::App) -> Vec<MenuRow> {
        let row = |id, label, action| MenuRow {
            id,
            label,
            action,
            disabled: false,
        };
        match menu {
            Menu::Sort => vec![
                row(
                    "a-to-z",
                    crate::i18n::t("A to Z", cx),
                    MenuAction::Sort(Sort::AToZ),
                ),
                row(
                    "z-to-a",
                    crate::i18n::t("Z to A", cx),
                    MenuAction::Sort(Sort::ZToA),
                ),
            ],
            Menu::Actions => vec![
                row(
                    "duplicate",
                    crate::i18n::t("Duplicate", cx),
                    MenuAction::Duplicate,
                ),
                row("delete", crate::i18n::t("Delete", cx), MenuAction::Delete),
            ],
            Menu::Section(index) => {
                let total = self.form.as_ref().map_or(0, |form| form.sections.len());
                vec![
                    row(
                        "insert-above",
                        crate::i18n::t("Insert above", cx),
                        MenuAction::InsertSection(index),
                    ),
                    row(
                        "insert-below",
                        crate::i18n::t("Insert below", cx),
                        MenuAction::InsertSection(index + 1),
                    ),
                    MenuRow {
                        disabled: index == 0,
                        ..row(
                            "move-up",
                            crate::i18n::t("Move up", cx),
                            MenuAction::SwapSections(index, index.saturating_sub(1)),
                        )
                    },
                    MenuRow {
                        disabled: index + 1 >= total,
                        ..row(
                            "move-down",
                            crate::i18n::t("Move down", cx),
                            MenuAction::SwapSections(index, index + 1),
                        )
                    },
                    row(
                        "delete-section",
                        crate::i18n::t("Delete", cx),
                        MenuAction::DeleteSection(index),
                    ),
                ]
            }
            Menu::AutoActions => vec![MenuRow {
                disabled: !self.library.auto_customized,
                ..row(
                    "reset-format",
                    crate::i18n::t("Reset to default format", cx),
                    MenuAction::ResetFormat,
                )
            }],
        }
    }

    fn choose(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlay(window, cx);
        let template = self.form.as_ref().map(|form| form.id.clone());
        match action {
            MenuAction::Sort(sort) => self.sort = sort,
            MenuAction::Duplicate => {
                if let Some(id) = template {
                    self.duplicate(id, cx);
                }
            }
            MenuAction::Delete => {
                if let Some(id) = template {
                    self.focus.focus(window, cx);
                    self.delete(id, cx);
                }
            }
            MenuAction::InsertSection(index) => self.insert_section(index, cx),
            MenuAction::SwapSections(from, to) => {
                self.change_sections(move |sections, _| sections.swap(from, to), cx)
            }
            MenuAction::DeleteSection(index) => {
                let sections = self.form.as_ref().map_or(&[][..], |form| &form.sections);
                sections
                    .get(index + 1)
                    .or_else(|| sections.get(index.checked_sub(1)?))
                    .map_or(&self.add_section, |section| &section.actions)
                    .focus(window, cx);
                self.change_sections(
                    move |sections, _| {
                        sections.remove(index);
                    },
                    cx,
                );
            }
            MenuAction::ResetFormat => self.save_auto_format(default_format().into(), cx),
        }
    }

    fn menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.filter(|_| !event.keystroke.modifiers.modified()) else {
            return;
        };
        let rows = self.menu_rows(menu, cx);
        match event.keystroke.key.as_str() {
            key @ ("up" | "down") => {
                let enabled = (0..rows.len())
                    .filter(|index| !rows[*index].disabled)
                    .collect::<Vec<_>>();
                self.menu_index = list::step_menu(self.menu_index, &enabled, key == "down");
            }
            "enter" => {
                if let Some(row) = self.menu_index.and_then(|index| rows.get(index)) {
                    self.choose(row.action, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.sharing.is_some()
        {
            return;
        }
        if let Some((dialog, _)) = &self.improving {
            dialog.update(cx, |dialog, cx| dialog.tab(modifiers.shift, window, cx));
            cx.stop_propagation();
            return;
        }
        if self.picker.is_none() {
            self.dismiss_overlay(window, cx);
        }
        if modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if let Some((picker, _)) = &self.picker
            && !picker.focus_handle(cx).contains_focused(window, cx)
        {
            self.dismiss_overlay(window, cx);
        }
        self.reveal = window.focused(cx);
        self.shared_library
            .update(cx, |library, cx| library.reveal_focused(window, cx));
        cx.stop_propagation();
        cx.notify();
    }

    fn revealed(
        &self,
        stops: &[FocusHandle],
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        self.reveal
            .as_ref()
            .filter(|reveal| stops.contains(reveal))?;
        let view = cx.weak_entity();
        Some(list::scroll_into_view(scroll.clone(), move |cx| {
            let _ = view.update(cx, |this, cx| {
                this.reveal = None;
                cx.notify();
            });
        }))
    }

    fn apply(&mut self, library: Library, cx: &mut Context<Self>) {
        self.message.clear();
        self.library = Arc::new(library);
        self.restoring = false;
        self.sync_form(cx);
    }

    fn share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (source, title): (Arc<str>, Arc<str>) = match self.current() {
            Selection::Mine(id) => {
                let title = self
                    .template(&id)
                    .map(|template| template.title.trim().to_owned())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| crate::i18n::t("Untitled template", cx).into());
                (id.clone(), title.into())
            }
            Selection::Auto => ("auto".into(), "Auto".into()),
        };
        let runtime = self.runtime.clone();
        let dialog = cx.new(|cx| {
            ResourceShareDialog::new(runtime, ResourceKind::Template, source, title, window, cx)
        });
        let subscription = cx.subscribe_in(&dialog, window, |this, _, event, window, cx| {
            this.sharing = None;
            this.restore_focus(window, cx);
            if let ResourceDialogEvent::Navigate(route) = event {
                cx.emit(TemplatesEvent::Navigate(route.clone()));
            }
            cx.notify();
        });
        self.return_focus = window.focused(cx);
        self.sharing = Some((dialog, subscription));
        cx.notify();
    }

    fn improve(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        self.return_focus = window.focused(cx);
        let dialog = cx.new(|cx| FormatExamplesDialog::new(window, cx));
        let subscription = cx.subscribe_in(&dialog, window, |this, _, event, window, cx| {
            this.improving = None;
            this.restore_focus(window, cx);
            match event {
                FormatExamplesEvent::Close => {}
                FormatExamplesEvent::Generated(format) => {
                    let mut previous = Vec::new();
                    this.read_editors(cx);
                    if let Some(auto) = this.auto.take() {
                        previous = auto.previous;
                        if auto.text != *format {
                            previous.push(auto.text);
                        }
                    }
                    this.set_auto_text(format.clone(), previous, window, cx);
                }
                FormatExamplesEvent::OpenSettings(route) => {
                    cx.emit(TemplatesEvent::Navigate(route.clone()))
                }
            }
            cx.notify();
        });
        self.improving = Some((dialog, subscription));
        cx.notify();
    }

    fn restore_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(auto) = &mut self.auto else { return };
        if let Some(text) = auto.previous.pop() {
            let previous = std::mem::take(&mut auto.previous);
            self.set_auto_text(text, previous, window, cx);
            cx.notify();
        }
    }

    fn current(&self) -> Selection {
        match &self.form {
            Some(form) if form.unsaved() && !form.leaving => Selection::Mine(form.id.clone()),
            _ => templates::resolve(&self.library, self.selected.as_ref()),
        }
    }

    fn template(&self, id: &str) -> Option<&templates::Template> {
        self.library.templates.iter().find(|t| t.id.as_ref() == id)
    }

    fn sync_form(&mut self, cx: &mut Context<Self>) {
        self.read_editors(cx);
        let id = match self.current() {
            Selection::Mine(id) => Some(id),
            Selection::Auto => None,
        };
        if self
            .form
            .as_ref()
            .is_some_and(|form| form.unsaved() || Some(&form.id) == id.as_ref())
        {
            return;
        }
        self.form = id.filter(|_| !self.restoring).and_then(|id| {
            let template = self.template(&id)?.clone();
            Some(self.build_form(template, cx))
        });
    }

    fn build_form(&self, template: templates::Template, cx: &mut Context<Self>) -> Form {
        let input = |placeholder: &str, text: &str, muted: bool, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, cx)
                    .inline()
                    .label(placeholder.to_owned());
                if muted {
                    input = input.muted();
                }
                input.set_text(text.into(), cx);
                input
            })
        };
        let title = input(
            crate::i18n::t("Enter template title", cx),
            &template.title,
            false,
            cx,
        );
        let description = input(
            crate::i18n::t("Describe the template purpose...", cx),
            &template.description,
            true,
            cx,
        );
        let watch = |input: &Entity<TextInput>, title: bool, cx: &mut Context<Self>| {
            cx.subscribe(input, move |this, input, event, cx| {
                if matches!(event, InputEvent::Changed) {
                    let text = input.read(cx).buffer.text.clone();
                    let changes = if title {
                        Changes {
                            title: Some(text),
                            ..Changes::default()
                        }
                    } else {
                        Changes {
                            description: Some(text),
                            ..Changes::default()
                        }
                    };
                    this.edit(changes, cx);
                }
            })
        };
        let subscriptions = [watch(&title, true, cx), watch(&description, false, cx)];
        let mut form = Form {
            id: template.id.clone(),
            title,
            description,
            tag: None,
            targets: template.targets.clone(),
            sections: Vec::new(),
            icon: template.icon.clone(),
            pending: Changes::default(),
            saving: Changes::default(),
            failed: None,
            leaving: false,
            built: self.saves + 1,
            latest_save: 0,
            _debounce: Task::ready(()),
            _subscriptions: subscriptions,
            section_titles: Vec::new(),
        };
        for section in &template.sections {
            let inputs = Self::section_inputs(section, cx);
            form.section_titles.push(Self::watch_section(&inputs, cx));
            form.sections.push(inputs);
        }
        form
    }

    fn section_inputs(section: &Section, cx: &mut Context<Self>) -> SectionInputs {
        SectionInputs {
            title: cx.new(|cx| {
                let mut input = TextInput::new(crate::i18n::t("Untitled", cx), cx).inline();
                input.set_text(section.title.to_string(), cx);
                input
            }),
            description: section.description.clone(),
            editor: None,
            actions: cx.focus_handle(),
        }
    }

    fn watch_section(inputs: &SectionInputs, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(&inputs.title, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                this.sections_changed(cx);
            }
        })
    }

    fn prompt_editor(
        &self,
        text: &str,
        placeholder: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorPane> {
        let context = LaneContext {
            runtime: self.runtime.clone(),
        };
        let focus = self.focus.clone();
        let (document, read_only) = match template_text::document(text) {
            Some(document) => (document, !account::is_pro(cx)),
            None => (template_text::document("").expect("an empty prompt"), true),
        };
        cx.new(|cx| {
            let mut editor = EditorPane::external(context, document, read_only, focus, window, cx);
            editor.set_placeholder(placeholder.map(Into::into));
            editor
        })
    }

    fn sync_prompt_access(
        editor: &Entity<EditorPane>,
        text: &str,
        placeholder: Option<&'static str>,
        cx: &mut gpui::App,
    ) {
        let pro = account::is_pro(cx);
        if editor.read(cx).is_read_only() != pro || (pro && template_text::document(text).is_none())
        {
            return;
        }
        editor.update(cx, |editor, cx| {
            editor.set_read_only_reason(EditorReadOnlyReason::SharedReadOnly, !pro, cx);
            editor.set_placeholder(placeholder.map(Into::into));
        });
    }

    fn ensure_section_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = crate::i18n::t(
            "Template content with Jinja2: {{ variable }}, {% if condition %}",
            cx,
        );
        let missing = self.form.as_ref().map_or(Vec::new(), |form| {
            form.sections
                .iter()
                .enumerate()
                .filter(|(_, section)| section.editor.is_none())
                .map(|(index, section)| (index, section.description.clone()))
                .collect()
        });
        for (index, description) in missing {
            let editor = self.prompt_editor(&description, Some(placeholder), window, cx);
            let subscription = cx.subscribe(&editor, |this, _, _: &EditorExternalEvent, cx| {
                this.read_editors(cx)
            });
            if let Some(section) = self
                .form
                .as_mut()
                .and_then(|form| form.sections.get_mut(index))
            {
                section.editor = Some((editor, subscription));
            }
        }
        for (index, section) in self.form.iter().flat_map(|form| &form.sections).enumerate() {
            let number = (index + 1).to_string();
            let title = crate::i18n::tf("Section {0} title", &[("0", &number)], cx);
            section.title.update(cx, |input, cx| {
                input.set_label(title);
                input.set_read_only(!account::is_pro(cx), cx);
            });
            if let Some((editor, _)) = &section.editor {
                Self::sync_prompt_access(editor, &section.description, Some(placeholder), cx);
                let content = crate::i18n::tf("Section {0} content", &[("0", &number)], cx);
                editor.update(cx, |editor, _| editor.set_label(content));
            }
        }
    }

    fn read_editors(&mut self, cx: &mut Context<Self>) {
        if let Some(auto) = &mut self.auto
            && let Some(text) = typed_text(&auto.editor, cx)
            && auto.text != text
        {
            auto.text = text;
            cx.notify();
        }
        let mut changed = false;
        for section in self.form.iter_mut().flat_map(|form| &mut form.sections) {
            if let Some((editor, _)) = &section.editor
                && let Some(text) = typed_text(editor, cx)
                && *section.description != text
            {
                section.description = text.into();
                changed = true;
            }
        }
        if changed {
            self.sections_changed(cx);
        }
    }

    fn sections_changed(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        let sections = form
            .sections
            .iter()
            .map(|inputs| Section {
                title: inputs.title.read(cx).buffer.text.trim().into(),
                description: inputs.description.clone(),
            })
            .collect();
        self.edit(
            Changes {
                sections: Some(sections),
                ..Changes::default()
            },
            cx,
        );
    }

    fn edit(&mut self, changes: Changes, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        form.pending.merge(changes);
        form._debounce = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| this.flush(cx).detach());
        });
        cx.notify();
    }

    pub(super) fn flush(&mut self, cx: &mut Context<Self>) -> Task<desktop_runtime::Result<()>> {
        self.read_editors(cx);
        let Some(form) = &mut self.form else {
            return Task::ready(Ok(()));
        };
        if form.pending.is_empty() && form.saving.is_empty() {
            return Task::ready(Ok(()));
        }
        let mut changes = form.saving.clone();
        changes.merge(std::mem::take(&mut form.pending));
        self.saves += 1;
        let save = self.saves;
        form.saving = changes.clone();
        form.latest_save = save;
        cx.notify();
        let id = form.id.clone();
        let reply = templates::save(&self.runtime, id.clone(), changes.clone());
        cx.spawn(async move |this, cx| {
            let result = receive(reply).await;
            let _ = this.update(cx, |this, cx| {
                let form = this.form.as_mut();
                match form.filter(|form| form.id == id && form.built <= save) {
                    Some(form) if form.latest_save > save => return,
                    Some(form) => {
                        form.saving = Changes::default();
                        form.failed = result.as_ref().err().cloned();
                        if result.is_err() {
                            let _ = crate::log_err!(result.as_ref());
                            this.noticed = true;
                            let newer = std::mem::replace(&mut form.pending, changes);
                            form.pending.merge(newer);
                        }
                        if result.is_err() || !form.leaving {
                            form.leaving = false;
                            this.selected = Some(Selection::Mine(id.clone()));
                        }
                        form.leaving &= !form.pending.is_empty();
                        this.sync_form(cx);
                        cx.notify();
                    }
                    None => _ = crate::log_err!(result.as_ref()),
                }
                let notice = save_failed(&id);
                if let Err(error) = &result {
                    let keeps_text = this.form.as_ref().is_some_and(|form| {
                        form.id == id && form.pending.adds_text(this.template(&id))
                    });
                    let (error, _) = match error {
                        desktop_runtime::ServiceError::Conflict => {
                            crate::i18n::service_error(error, cx)
                        }
                        error => crate::i18n::save_error(error, keeps_text, cx),
                    };
                    let (message, locale) = crate::i18n::tf_resolved(
                        "Could not save the template: {error}",
                        &[("error", &error)],
                        cx,
                    );
                    crate::application::toasts::show(
                        crate::application::toasts::Toast::error(message)
                            .locale(locale)
                            .id(notice),
                        cx,
                    );
                } else {
                    crate::application::toasts::dismiss(&notice, cx);
                }
            });
            result
        })
    }

    pub(super) fn quit_error(
        &self,
        error: desktop_runtime::ServiceError,
        cx: &gpui::App,
    ) -> desktop_runtime::ServiceError {
        let unsaved_text = self.form.as_ref().is_some_and(|form| {
            let stored = self.template(&form.id);
            [&form.saving, &form.pending]
                .iter()
                .any(|changes| changes.adds_text(stored))
        });
        crate::i18n::quit_save_error(error, unsaved_text, cx)
    }

    pub(super) fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.close_menu();
        self.read_editors(cx);
        if let Some(form) = &mut self.form {
            form.leaving = selection != Selection::Mine(form.id.clone());
            if !form.pending.is_empty() {
                self.flush(cx).detach();
            }
        }
        self.noticed &= self.selected.as_ref() == Some(&selection);
        self.selected = Some(selection);
        self.created = None;
        if self.restoring && !self.cancel.is_cancelled() {
            self.activate(cx);
        }
        self.sync_form(cx);
        cx.notify();
    }

    fn failed_form(&self, draft: u64, cx: &gpui::App) -> Option<&Form> {
        self.form
            .as_ref()
            .filter(|form| form.failed.is_some() && form.draft(cx) == draft)
    }

    fn copy_unsaved(&mut self, draft: u64, cx: &mut Context<Self>) {
        let Some(text) = self.failed_form(draft, cx).map(|form| form.text(cx)) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        crate::application::toasts::localized_success(
            crate::i18n::t_resolved("Draft copied to clipboard", cx),
            cx,
        );
    }

    fn discard_unsaved(&mut self, draft: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .failed_form(draft, cx)
            .is_some_and(|form| form.saving.is_empty())
        {
            return;
        }
        self.close_menu();
        if let Some(form) = self.form.take() {
            crate::application::toasts::dismiss(&save_failed(&form.id), cx);
            self.selected = Some(Selection::Mine(form.id));
        }
        self.focus.focus(window, cx);
        self.activate(cx);
        cx.notify();
    }

    fn notify_pro(&mut self, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        crate::product::account::plan_required_toast(
            move |_, cx| {
                let _ = view.update(cx, |_, cx| {
                    cx.emit(TemplatesEvent::Product(ProductRoute::Billing))
                });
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
        self.menu = None;
        self.context = None;
        cx.spawn(async move |this, cx| {
            let result = receive(reply).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => then(this, value, cx),
                    Err(error) => {
                        let (error, _) = crate::i18n::service_error(&error, cx);
                        crate::application::toasts::localized_error(
                            crate::i18n::tf_resolved(
                                "Could not update templates: {error}",
                                &[("error", &error)],
                                cx,
                            ),
                            cx,
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        let default_title = crate::i18n::t_resolved("New template", cx);
        let title = if default_title.locale == crate::i18n::SOURCE_LOCALE {
            "New Template"
        } else {
            default_title.text
        };
        let reply = templates::create(&self.runtime, title);
        self.run(
            reply,
            |this, id, cx| {
                crate::telemetry::track(
                    "template_created",
                    &[
                        ("entry_point", serde_json::json!("templates")),
                        ("section_count", serde_json::json!(0)),
                        ("target_count", serde_json::json!(0)),
                    ],
                );
                this.select(Selection::Mine(id.clone()), cx);
                this.created = Some(id);
            },
            cx,
        );
    }

    fn duplicate(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.menu = None;
        self.context = None;
        if !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        let (section_count, target_count) = self
            .library
            .templates
            .iter()
            .find(|template| template.id == id)
            .map(|template| (template.sections.len(), template.targets.len()))
            .unwrap_or((0, 0));
        self.flush(cx).detach();
        let reply = templates::duplicate(&self.runtime, id);
        self.run(
            reply,
            move |this, id, cx| {
                crate::telemetry::track(
                    "template_created",
                    &[
                        ("entry_point", serde_json::json!("templates")),
                        ("section_count", serde_json::json!(section_count)),
                        ("target_count", serde_json::json!(target_count)),
                    ],
                );
                this.select(Selection::Mine(id), cx);
            },
            cx,
        );
    }

    fn delete(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.flush(cx).detach();
        let reply = templates::delete(&self.runtime, id.clone());
        self.run(
            reply,
            move |this, (), cx| {
                crate::telemetry::track(
                    "template_deleted",
                    &[("entry_point", serde_json::json!("templates"))],
                );
                if this.form.as_ref().is_some_and(|form| form.id == id) {
                    this.form = None;
                }
                this.selected = None;
                this.sync_form(cx);
            },
            cx,
        );
    }

    fn toggle_favorite(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        let reply = templates::toggle_favorite(&self.runtime, id);
        self.run(reply, |_, (), _| {}, cx);
    }

    fn auto_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<EditorPane> {
        let stored = self.library.auto_format.clone();
        if let Some(auto) = self.auto.as_ref().filter(|auto| auto.stored == stored) {
            return auto.editor.clone();
        }
        let text = templates::auto_format(&stored, default_format());
        self.set_auto_text(text, Vec::new(), window, cx)
    }

    fn set_auto_text(
        &mut self,
        text: String,
        previous: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorPane> {
        let stored = self.library.auto_format.clone();
        let editor = self.prompt_editor(&text, None, window, cx);
        let subscription = cx.subscribe(&editor, |this, _, _: &EditorExternalEvent, cx| {
            this.read_editors(cx)
        });
        self.auto = Some(AutoEditor {
            initial: templates::auto_format(&stored, default_format()),
            stored,
            text,
            editor: editor.clone(),
            previous,
            _subscription: subscription,
        });
        editor
    }

    fn save_auto_format(&mut self, source: String, cx: &mut Context<Self>) {
        if !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        match templates::stored_format_for_locale(
            &source,
            default_format(),
            crate::i18n::current_locale(cx),
        ) {
            Ok(stored) => {
                let reply = templates::save_auto_format(&self.runtime, stored.clone());
                self.run(
                    reply,
                    move |this, (), _| {
                        if this
                            .auto
                            .as_ref()
                            .is_some_and(|auto| auto.stored.as_ref() == stored)
                        {
                            this.auto = None;
                        }
                    },
                    cx,
                );
            }
            Err(error) => {
                self.message = error;
                cx.notify();
            }
        }
    }

    fn set_default(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        let reply = templates::set_default(&self.runtime, id);
        self.run(reply, |_, (), _| {}, cx);
    }

    fn change_sections(
        &mut self,
        change: impl FnOnce(&mut Vec<SectionInputs>, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let Some(mut form) = self.form.take() else {
            return;
        };
        change(&mut form.sections, cx);
        form.section_titles = form
            .sections
            .iter()
            .map(|inputs| Self::watch_section(inputs, cx))
            .collect();
        self.form = Some(form);
        self.sections_changed(cx);
    }

    fn insert_section(&mut self, index: usize, cx: &mut Context<Self>) {
        let inputs = Self::section_inputs(
            &Section {
                title: "".into(),
                description: "".into(),
            },
            cx,
        );
        self.change_sections(
            move |sections, _| sections.insert(index.min(sections.len()), inputs),
            cx,
        );
    }

    fn set_targets(&mut self, targets: Vec<Arc<str>>, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        form.targets = targets.clone();
        self.edit(
            Changes {
                targets: Some(targets),
                ..Changes::default()
            },
            cx,
        );
    }

    fn start_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        if let Some((tag, _)) = &form.tag {
            tag.focus_handle(cx).focus(window, cx);
            return;
        }
        let tag = cx.new(|cx| {
            TextInput::new("", cx)
                .inline()
                .muted()
                .text_size(px(12.))
                .label("Add tag")
        });
        let subscription = cx.subscribe_in(&tag, window, |this, input, event, window, cx| {
            let submitted = match event {
                InputEvent::Submitted => true,
                InputEvent::Changed => input.read(cx).buffer.text.contains(','),
                _ => false,
            };
            if submitted {
                this.submit_tag(cx);
                this.add_tag.focus(window, cx);
            }
        });
        tag.focus_handle(cx).focus(window, cx);
        form.tag = Some((tag, subscription));
        cx.notify();
    }

    fn submit_tag(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        let targets = form.tags(cx);
        if form.tag.take().is_none() {
            return;
        }
        if targets != form.targets {
            self.set_targets(targets, cx);
        }
        cx.notify();
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        if self.picker.is_some() {
            self.dismiss_overlay(window, cx);
            return;
        }
        let picker = cx.new(|cx| IconPicker::new(form.icon.clone(), cx));
        let subscription =
            cx.subscribe_in(&picker, window, |this, _, event, window, cx| match event {
                IconPickerEvent::Changed { icon, close } => {
                    this.set_icon(icon.clone(), cx);
                    if *close {
                        this.dismiss_overlay(window, cx);
                    }
                }
            });
        self.return_focus = window.focused(cx);
        picker.update(cx, |picker, cx| picker.focus_search(window, cx));
        self.picker = Some((picker, subscription));
        cx.notify();
    }

    fn set_icon(&mut self, icon: Glyph, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        form.icon = icon.clone();
        self.edit(
            Changes {
                icon: Some(icon),
                ..Changes::default()
            },
            cx,
        );
    }

    fn typing(&self, window: &Window, cx: &gpui::App) -> bool {
        let mut fields = vec![self.search.focus_handle(cx)];
        if let Some(form) = &self.form {
            fields.extend([
                form.title.focus_handle(cx),
                form.description.focus_handle(cx),
            ]);
            fields.extend(form.tag.iter().map(|(tag, _)| tag.focus_handle(cx)));
            for section in &form.sections {
                fields.push(section.title.focus_handle(cx));
                fields.extend(
                    section
                        .editor
                        .iter()
                        .map(|(editor, _)| editor.focus_handle(cx)),
                );
            }
        }
        fields.extend(self.auto.iter().map(|auto| auto.editor.focus_handle(cx)));
        fields.extend(
            self.picker
                .iter()
                .map(|(picker, _)| picker.focus_handle(cx)),
        );
        fields
            .iter()
            .any(|field| field.contains_focused(window, cx))
    }

    fn step_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if modifiers.alt
            && !modifiers.platform
            && !modifiers.control
            && !modifiers.shift
            && matches!(key, "up" | "down")
            && self.sharing.is_none()
            && self.improving.is_none()
            && !self.typing(window, cx)
        {
            self.step(key == "down", window, cx);
            cx.stop_propagation();
        }
    }

    fn step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let search = self.search.read(cx).buffer.text.clone();
        let items = templates::visible(&self.library, &search, self.sort);
        if items.is_empty() {
            return;
        }
        let current = self.current();
        let next = match items.iter().position(|item| *item == current) {
            None if forward => 0,
            None => items.len() - 1,
            Some(index) if forward => (index + 1).min(items.len() - 1),
            Some(index) => index.saturating_sub(1),
        };
        if items[next] != current {
            self.focus.focus(window, cx);
            self.select(items[next].clone(), cx);
        }
    }

    pub fn render_nav(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let search = self.search.read(cx).buffer.text.clone();
        let items = templates::visible(&self.library, &search, self.sort);
        let current = self.current();
        let searching = !search.is_empty();
        let mut actions = Vec::new();
        if self.library.templates.len() > 1 {
            actions.push(
                self.menu_button("templates-sort", "ArrowUpDownIcon", Menu::Sort, colors, cx)
                    .tab_index(0)
                    .into_any_element(),
            );
        }
        actions.push(
            icon_button(
                "templates-new",
                "PlusIcon",
                crate::i18n::tf_resolved("New template", &[], cx),
                colors,
            )
            .tab_index(0)
            .on_click(cx.listener(|this, _, _, cx| this.create(cx)))
            .into_any_element(),
        );
        let focused = self
            .search
            .focus_handle(cx)
            .tab_stop(true)
            .is_focused(window);
        div()
            .id("templates-nav")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let searching = this.search.focus_handle(cx).is_focused(window);
                if event.keystroke.key == "escape" && searching {
                    this.search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(Self::step_key))
            .on_key_down(cx.listener(Self::tab))
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .pb_2()
            .child(list::sidebar_header(
                "templates-back",
                colors,
                cx.listener(|_, _, _, cx| cx.emit(TemplatesEvent::Back)),
                actions,
                cx,
            ))
            .child(crate::i18n::locale_scope(
                "templates-search-locale",
                crate::i18n::t_resolved("Search templates...", cx).locale,
                list::search_field(
                    &self.search,
                    focused,
                    searching,
                    colors,
                    cx.listener(|this, _, _, cx| {
                        this.search
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                    }),
                    cx,
                ),
            ))
            .child(
                div()
                    .id("templates-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .child(
                        list::list_rows()
                            .map(|view| {
                                if searching
                                    && items.is_empty()
                                    && self.shared_library.read(cx).has_matches(cx)
                                {
                                    view
                                } else if items.is_empty() {
                                    view.child(
                                        list::empty_list(
                                            "BookOpenTextIcon",
                                            if searching {
                                                "No templates found"
                                            } else {
                                                crate::i18n::t("No templates yet", cx)
                                            },
                                            colors,
                                        )
                                        .when(
                                            !searching,
                                            |empty| {
                                                empty.child(
                                                    div()
                                                        .id("create-first-template")
                                                        .a11y_button("Create my first template")
                                                        .mt_3()
                                                        .text_sm()
                                                        .underline()
                                                        .cursor_pointer()
                                                        .hover(|style| {
                                                            style.text_color(colors.foreground)
                                                        })
                                                        .child("Create my first template")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.create(cx)
                                                        })),
                                                )
                                            },
                                        ),
                                    )
                                } else {
                                    view.children(items.into_iter().map(|item| {
                                        self.list_item(
                                            item.clone(),
                                            item == current,
                                            colors,
                                            window,
                                            cx,
                                        )
                                    }))
                                }
                            })
                            .child(self.shared_library.clone()),
                    ),
            )
            .when_some(self.context.clone(), |view, (position, id)| {
                view.child(list::drawn_context_menu(
                    "template-context-menu",
                    position,
                    self.context_items(&id, cx),
                    colors,
                    cx.listener(move |this, index: &usize, _, cx| {
                        this.choose_context(id.clone(), *index, cx)
                    }),
                    cx.listener(|this, _: &(), _, cx| {
                        this.context = None;
                        cx.notify();
                    }),
                ))
            })
            .into_any_element()
    }

    fn list_item(
        &self,
        item: Selection,
        selected: bool,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (key, glyph, title, subtitle): (SharedString, AnyElement, SharedString, Option<&str>) =
            match &item {
                Selection::Auto => (
                    "template-auto".into(),
                    icon("SparkleIcon", 16., rgb(0x8b5cf6).into()).into_any_element(),
                    "Auto".into(),
                    self.library
                        .auto_customized
                        .then(|| crate::i18n::t("Customized", cx)),
                ),
                Selection::Mine(id) => {
                    let Some(template) = self.template(id) else {
                        return div().into_any_element();
                    };
                    (
                        format!("template-{id}").into(),
                        template.icon.render(16.),
                        template.localized_display_title(cx).to_owned().into(),
                        None,
                    )
                }
            };
        let context_id = match &item {
            Selection::Mine(id) => Some(id.clone()),
            Selection::Auto => None,
        };
        let label = match subtitle {
            Some(subtitle) => SharedString::from(format!("{title}, {subtitle}")),
            None => title.clone(),
        };
        let focus = window
            .use_keyed_state(key.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let created = context_id.is_some() && context_id == self.created;
        let view = cx.weak_entity();
        list::list_row(key, label, selected, subtitle.is_some(), colors)
            .relative()
            .px(px(7.))
            .when(subtitle.is_some(), |row| row.py(px(3.)))
            .border_1()
            .border_color(gpui::transparent_black())
            .track_focus(&focus)
            .focus_visible(move |style| style.border_color(colors.ring))
            .children(self.revealed(&[focus], &self.list_scroll, cx))
            .when(created, |row| {
                row.child(list::scroll_into_view(
                    self.list_scroll.clone(),
                    move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.created = None;
                            cx.notify();
                        });
                    },
                ))
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if !event.is_keyboard() {
                        this.focus.focus(window, cx);
                    }
                    this.select(item.clone(), cx);
                }),
            )
            .when_some(context_id, |row, id| {
                row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.select(Selection::Mine(id.clone()), cx);
                        let items = this.context_items(&id, cx);
                        let chosen = id.clone();
                        if !list::native_context_menu(
                            event.position,
                            &items,
                            window,
                            cx,
                            move |this, index, _, cx| this.choose_context(chosen, index, cx),
                        ) {
                            this.context = Some((event.position, id.clone()));
                        }
                        cx.notify();
                    }),
                )
            })
            .child(glyph)
            .child(list::row_label(
                title,
                subtitle.map(SharedString::from),
                colors,
            ))
            .into_any_element()
    }

    fn menu_button(
        &self,
        id: impl Into<SharedString>,
        icon_name: &'static str,
        menu: Menu,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let open = self.menu == Some(menu);
        icon_button(id, icon_name, menu.label(cx), colors)
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, window, cx| this.toggle_menu(menu, window, cx)))
            .when(open, |button| {
                button.child(self.render_menu(menu, colors, cx))
            })
    }

    fn render_menu(&self, menu: Menu, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.menu_rows(menu, cx).into_iter().enumerate();
        dropdown(
            Anchor::TopRight,
            menu.label(cx),
            floating::ring(colors)
                .map(|ring| match menu {
                    Menu::Sort | Menu::Actions => ring.w(px(128.)),
                    Menu::Section(_) => ring.w(px(160.)),
                    Menu::AutoActions => ring.min_w(px(224.)),
                })
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(Self::menu_key))
                .child(floating::menu(colors).children(rows.map(|(index, row)| {
                    let destructive = matches!(
                        row.action,
                        MenuAction::Delete | MenuAction::DeleteSection(_)
                    );
                    menu_item(row.id, row.label, destructive, row.disabled, colors)
                        .when(self.menu_index == Some(index), |item| {
                            item.bg(if destructive {
                                colors.alert
                            } else {
                                colors.accent
                            })
                            .aria_active_descendant()
                        })
                        .when(!row.disabled, |item| {
                            item.on_click(cx.listener(move |this, _, window, cx| {
                                this.choose(row.action, window, cx)
                            }))
                        })
                }))),
            cx,
        )
    }

    fn context_items(&self, id: &str, cx: &gpui::App) -> Vec<list::MenuItem> {
        let pinned = self.template(id).is_some_and(|template| template.pinned);
        vec![
            list::MenuItem::new(if pinned { "Unfavorite" } else { "Favorite" }),
            list::MenuItem::new(crate::i18n::t("Duplicate", cx)).after_separator(),
            list::MenuItem::new(crate::i18n::t("Delete", cx)),
        ]
    }

    fn choose_context(&mut self, id: Arc<str>, index: usize, cx: &mut Context<Self>) {
        self.context = None;
        match index {
            0 => self.toggle_favorite(id, cx),
            1 => self.duplicate(id, cx),
            _ => self.delete(id, cx),
        }
        cx.notify();
    }

    fn header_button(
        id: &'static str,
        label: &'static str,
        default: bool,
        colors: Theme,
        window: &Window,
        cx: &gpui::App,
    ) -> gpui::Stateful<gpui::Div> {
        let emerald: gpui::Hsla = if is_dark(window) {
            rgb(0x34d399).into()
        } else {
            rgb(0x059669).into()
        };
        let resolved = if default {
            crate::i18n::t_resolved("Current default", cx)
        } else {
            crate::i18n::t_resolved(label, cx)
        };
        div()
            .id(id)
            .a11y_button(resolved.text)
            .a11y_language(resolved.locale)
            .group(id)
            .h(BUTTON_HEIGHT)
            .px_3()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .rounded(radius::FULL)
            .text_xs()
            .line_height(px(16.))
            .font_weight(crate::ui::theme::MEDIUM)
            .map(|button| {
                if default {
                    button
                        .text_color(emerald)
                        .focus_visible(move |style| style.bg(colors.accent))
                        .child(icon("CheckIconBold", 14., emerald))
                        .child(div().min_w_0().truncate().child(resolved.text))
                } else {
                    let hover = if is_dark(window) {
                        colors.foreground
                    } else {
                        rgb(0x000000).into()
                    };
                    button
                        .cursor_pointer()
                        .text_color(colors.muted_foreground)
                        .hover(move |style| style.bg(colors.accent).text_color(hover))
                        .focus_visible(move |style| style.bg(colors.accent).text_color(hover))
                        .child(div().min_w_0().truncate().child(resolved.text))
                }
            })
    }

    fn render_form(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let Some(form) = &self.form else {
            return self.render_empty(colors, cx);
        };
        let template = self.template(&form.id);
        let warnings = template.map_or(&[][..], |template| &template.warnings);
        let id = form.id.clone();
        let is_default = self.library.default_id == id;
        let pinned = template.is_some_and(|template| template.pinned);
        let rose: gpui::Hsla = rgb(0xf43f5e).into();
        let pro = account::is_pro(cx);
        let sections_editable = pro && warnings.is_empty();
        let (default_id, favorite_id) = (id.clone(), id);
        let choose_icon = crate::i18n::t_resolved("Choose template icon", cx);
        let favorite = if pinned {
            crate::i18n::t_resolved("Unfavorite template", cx)
        } else {
            crate::i18n::t_resolved("Favorite template", cx)
        };
        let description = form.description.focus_handle(cx).tab_stop(pro);
        form.title.focus_handle(cx).tab_stop(pro);
        for input in [&form.title, &form.description] {
            input.update(cx, |input, cx| input.set_read_only(!pro, cx));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .min_h(px(48.))
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x_3()
                    .py_2()
                    .pr_1()
                    .pl_3()
                    .child(
                        self.gate(
                            div()
                                .flex_1()
                                .min_w(px(120.))
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("template-icon")
                                        .a11y_button(choose_icon.text)
                                        .a11y_disabled_language(!pro, choose_icon.locale)
                                        .aria_expanded(self.picker.is_some())
                                        .when(pro, |button| {
                                            button.tab_index(0).on_click(cx.listener(
                                                |this, _, window, cx| this.open_picker(window, cx),
                                            ))
                                        })
                                        .size(px(28.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius::FULL)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.accent))
                                        .focus_visible(|style| style.bg(colors.accent))
                                        .child(form.icon.render(16.))
                                        .when_some(self.picker.as_ref(), |trigger, (picker, _)| {
                                            trigger.child(list::popover(
                                                picker.clone().into_any_element(),
                                                cx,
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .font(crate::ui::theme::heading_font())
                                        .child(crate::i18n::locale_scope(
                                            "template-title-locale",
                                            crate::i18n::t_resolved("Enter template title", cx)
                                                .locale,
                                            form.title.clone(),
                                        )),
                                ),
                            cx,
                        ),
                    )
                    .when(template.is_some(), |header| {
                        header.child(
                            div()
                                .max_w_full()
                                .ml_auto()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_end()
                                .child(
                                    list::share_button("template-share", colors, cx)
                                        .tab_index(0)
                                        .focus_visible(|style| {
                                            style.bg(colors.accent).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.share(window, cx);
                                        })),
                                )
                                .child(
                                    Self::header_button(
                                        "template-default",
                                        "Set as default",
                                        is_default,
                                        colors,
                                        window,
                                        cx,
                                    )
                                    .tab_index(0)
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            let next = if is_default {
                                                "".into()
                                            } else {
                                                default_id.clone()
                                            };
                                            this.set_default(next, cx)
                                        },
                                    )),
                                )
                                .child(
                                    div()
                                        .id("template-favorite")
                                        .a11y_button(favorite.text)
                                        .a11y_language(favorite.locale)
                                        .tab_index(0)
                                        .group("template-favorite")
                                        .size(px(28.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius::FULL)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.accent))
                                        .focus_visible(|style| style.bg(colors.accent))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_favorite(favorite_id.clone(), cx)
                                        }))
                                        .child(
                                            icon(
                                                if pinned { "HeartIconBold" } else { "HeartIcon" },
                                                16.,
                                                if pinned {
                                                    rose
                                                } else {
                                                    colors.muted_foreground
                                                },
                                            )
                                            .group_hover("template-favorite", move |style| {
                                                style.text_color(if pinned {
                                                    rgb(0xe11d48).into()
                                                } else {
                                                    colors.foreground
                                                })
                                            }),
                                        ),
                                )
                                .child(
                                    self.menu_button(
                                        "template-actions",
                                        "MoreHorizontalIcon",
                                        Menu::Actions,
                                        colors,
                                        cx,
                                    )
                                    .tab_index(0)
                                    .when(self.menu == Some(Menu::Actions), |button| {
                                        button.bg(colors.muted)
                                    }),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .id("template-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.form_scroll)
                    .px_6()
                    .pt_3()
                    .pb_6()
                    .child(
                        self.gate(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .relative()
                                        .children(self.revealed(
                                            &[description],
                                            &self.form_scroll,
                                            cx,
                                        ))
                                        .h(px(24.))
                                        .text_sm()
                                        .child(
                                            div().mt(px(-2.)).child(crate::i18n::locale_scope(
                                                "template-description-locale",
                                                crate::i18n::t_resolved(
                                                    "Describe the template purpose...",
                                                    cx,
                                                )
                                                .locale,
                                                form.description.clone(),
                                            )),
                                        ),
                                )
                                .child(self.render_targets(form, colors, cx))
                                .when(!warnings.is_empty(), |view| {
                                    view.children(warnings.iter().map(|warning| {
                                        div()
                                            .mt_2()
                                            .text_xs()
                                            .text_color(colors.alert_foreground)
                                            .child(SharedString::from(warning.clone()))
                                    }))
                                })
                                .child(self.render_sections(
                                    form,
                                    sections_editable,
                                    window,
                                    colors,
                                    cx,
                                )),
                            cx,
                        ),
                    ),
            )
            .children(
                form.failed
                    .as_ref()
                    .map(|error| Self::render_unsaved(form, error, colors, cx)),
            )
            .into_any_element()
    }

    fn render_saving(form: &Form, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let saving = crate::i18n::t_resolved("Saving...", cx);
        let title = form.title.read(cx).buffer.text.trim().to_owned();
        let label = if title.is_empty() {
            saving.text.to_owned()
        } else {
            format!("{title}, {}", saving.text)
        };
        div()
            .id("template-saving")
            .a11y_status_language(label, false, saving.locale)
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .px_6()
            .text_sm()
            .child(
                div()
                    .max_w_full()
                    .truncate()
                    .font(crate::ui::theme::heading_font())
                    .child(title),
            )
            .child(div().text_color(colors.muted_foreground).child(saving.text))
            .into_any_element()
    }

    fn render_unsaved(
        form: &Form,
        error: &ServiceError,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let draft = form.draft(cx);
        let empty = form.text(cx).is_empty();
        let saving = !form.saving.is_empty();
        let (message, locale) = crate::i18n::detached_text_error(error, cx);
        let copy = crate::i18n::t_resolved("Copy", cx);
        let discard = crate::i18n::t_resolved("Discard", cx);
        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .gap_2()
            .px_6()
            .py_3()
            .border_t_1()
            .border_color(colors.border)
            .child(
                div()
                    .id("template-unsaved")
                    .a11y_status_language(message.clone(), false, locale)
                    .w_full()
                    .text_xs()
                    .text_color(colors.alert_foreground)
                    .child(wrapped_text(message)),
            )
            .child(
                Button::new(
                    ("template-unsaved-copy", draft),
                    ButtonVariant::Outline,
                    &colors,
                )
                .label(copy.text)
                .a11y_disabled_language(empty, copy.locale)
                .disabled(empty)
                .tab_index(0)
                .on_click(cx.listener(move |this, _, _, cx| this.copy_unsaved(draft, cx))),
            )
            .child(
                Button::new(
                    ("template-unsaved-discard", draft),
                    ButtonVariant::OutlineDestructive,
                    &colors,
                )
                .label(discard.text)
                .a11y_disabled_language(saving, discard.locale)
                .disabled(saving)
                .tab_index(0)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.discard_unsaved(draft, window, cx)),
                ),
            )
            .into_any_element()
    }

    fn gate(&self, content: gpui::Div, cx: &mut Context<Self>) -> AnyElement {
        if account::is_pro(cx) {
            return content.into_any_element();
        }
        content
            .relative()
            .opacity(0.6)
            .cursor_not_allowed()
            .child(
                div()
                    .id("plan-gate")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .cursor_not_allowed()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.notify_pro(cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    fn render_targets(&self, form: &Form, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let chip = || {
            div()
                .h(px(24.))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .rounded(radius::FULL)
                .border_1()
                .border_color(gpui::transparent_black())
                .bg(colors.muted)
                .text_xs()
                .line_height(px(16.))
        };
        let pro = account::is_pro(cx);
        div()
            .id("template-targets")
            .relative()
            .children(self.revealed(std::slice::from_ref(&self.add_tag), &self.form_scroll, cx))
            .mt_2()
            .min_h(px(24.))
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .cursor_text()
            .on_click(cx.listener(|this, _, window, cx| this.start_tag(window, cx)))
            .children(form.targets.iter().enumerate().map(|(index, target)| {
                let (remove, locale) =
                    crate::i18n::tf_resolved("Remove {0}", &[("0", target.as_ref())], cx);
                chip().child(SharedString::from(target.clone())).child(
                    div()
                        .id(("remove-target", index))
                        .a11y_button(remove)
                        .a11y_disabled_language(!pro, locale)
                        .when(pro, |button| {
                            button
                                .tab_index(0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    let Some(form) = &this.form else { return };
                                    let mut targets = form.targets.clone();
                                    targets.remove(index);
                                    if index == targets.len() {
                                        this.add_tag.focus(window, cx);
                                    }
                                    this.set_targets(targets, cx);
                                }))
                        })
                        .rounded(radius::FULL)
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .focus_visible(|style| style.border_color(colors.ring))
                        .ml(px(2.))
                        .size(px(12.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .child(icon("XIcon", 10., colors.foreground)),
                )
            }))
            .map(|row| match &form.tag {
                Some((tag, _)) => row.child(
                    div()
                        .flex_1()
                        .min_w(px(84.))
                        .text_xs()
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                            let Some(form) = &mut this.form else { return };
                            let empty = form
                                .tag
                                .as_ref()
                                .is_some_and(|(tag, _)| tag.read(cx).buffer.text.is_empty());
                            match event.keystroke.key.as_str() {
                                "escape" => {
                                    form.tag = None;
                                    this.add_tag.focus(window, cx);
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                                "tab" if empty => form.tag = None,
                                "tab" => {
                                    this.submit_tag(cx);
                                    this.add_tag.focus(window, cx);
                                    cx.stop_propagation();
                                }
                                "backspace" if empty && !form.targets.is_empty() => {
                                    let mut targets = form.targets.clone();
                                    targets.pop();
                                    this.set_targets(targets, cx);
                                    cx.stop_propagation();
                                }
                                _ => {}
                            }
                        }))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.submit_tag(cx)))
                        .child(tag.clone()),
                ),
                None => row.child(
                    chip()
                        .id("add-tag")
                        .a11y_button("Add tag")
                        .a11y_disabled(!pro)
                        .when(pro, |button| {
                            button.track_focus(&self.add_tag).on_click(cx.listener(
                                |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.start_tag(window, cx);
                                },
                            ))
                        })
                        .focus_visible(|style| style.border_color(colors.ring))
                        .text_color(colors.muted_foreground)
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.muted.opacity(0.8)))
                        .child(icon("PlusIcon", 12., colors.muted_foreground))
                        .child("Add tag"),
                ),
            })
            .into_any_element()
    }

    fn render_sections(
        &self,
        form: &Form,
        editable: bool,
        window: &Window,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let total = form.sections.len();
        let shown = form.title.entity_id();
        let add_section = move |this: &mut Self, cx: &mut Context<Self>| {
            if this
                .form
                .as_ref()
                .is_some_and(|form| form.title.entity_id() == shown)
            {
                this.insert_section(total, cx);
            }
        };
        let title_locale = crate::i18n::t_resolved("Section {0} title", cx).locale;
        let content_locale = crate::i18n::t_resolved("Section {0} content", cx).locale;
        div()
            .mt_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(form.sections.iter().enumerate().map(|(index, inputs)| {
                        let group: SharedString = format!("template-section-{index}").into();
                        let menu_open = self.menu == Some(Menu::Section(index));
                        let stops = [
                            inputs.title.focus_handle(cx).tab_stop(editable),
                            inputs.actions.clone().tab_stop(editable),
                        ];
                        let view_entity = cx.entity().downgrade();
                        div()
                            .group(group.clone())
                            .relative()
                            .rounded(radius::LG)
                            .bg(colors.card)
                            .children(self.revealed(&stops, &self.form_scroll, cx))
                            .on_drag_move(cx.listener(
                                move |this, event: &gpui::DragMoveEvent<SectionDrag>, _, cx| {
                                    if let Some(from) = this.dragged_section
                                        && from != index
                                        && event.bounds.contains(&event.event.position)
                                    {
                                        this.change_sections(
                                            move |sections, _| {
                                                let moved = sections.remove(from);
                                                sections.insert(index, moved);
                                            },
                                            cx,
                                        );
                                        this.dragged_section = Some(index);
                                    }
                                },
                            ))
                            .when(editable, |view| {
                                view.child(
                                    div()
                                        .id(("template-section-grip", index))
                                        .absolute()
                                        .top(px(10.))
                                        .left(px(-20.))
                                        .cursor_move()
                                        .opacity(0.)
                                        .group_hover(group.clone(), |style| style.opacity(0.3))
                                        .hover(|style| style.opacity(0.6))
                                        .on_drag(SectionDrag, move |_, _, _, cx| {
                                            let _ = view_entity.update(cx, |this, _| {
                                                this.dragged_section = Some(index)
                                            });
                                            cx.new(|_| SectionDrag)
                                        })
                                        .child(icon(
                                            "GripVerticalIcon",
                                            16.,
                                            colors.muted_foreground,
                                        )),
                                )
                                .child(
                                    div().absolute().top_2().right_2().child(
                                        self.menu_button(
                                            format!("section-actions-{index}"),
                                            "MoreHorizontalIcon",
                                            Menu::Section(index),
                                            colors,
                                            cx,
                                        )
                                        .track_focus(&inputs.actions)
                                        .when(
                                            !menu_open,
                                            |button| {
                                                button
                                                    .opacity(0.)
                                                    .group_hover(group.clone(), |style| {
                                                        style.opacity(1.)
                                                    })
                                                    .focus_visible(|style| {
                                                        style.opacity(1.).bg(colors.accent)
                                                    })
                                            },
                                        ),
                                    ),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .pr_9()
                                    .child(
                                        div()
                                            .h(px(36.))
                                            .flex()
                                            .items_center()
                                            .text_sm()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .when(!editable, |view| view.opacity(0.5))
                                            .child(crate::i18n::locale_scope(
                                                ("section-title-locale", index),
                                                title_locale,
                                                inputs.title.clone(),
                                            )),
                                    )
                                    .children(inputs.editor.as_ref().map(|(editor, _)| {
                                        div()
                                            .h(px(100.))
                                            .w_full()
                                            .pb_1()
                                            .rounded(radius::MD)
                                            .overflow_hidden()
                                            .border_1()
                                            .map(|view| {
                                                if !editable {
                                                    view.bg(colors.muted).border_color(colors.input)
                                                } else if editor.focus_handle(cx).is_focused(window)
                                                {
                                                    view.border_color(rgb(0x3b82f6))
                                                } else {
                                                    view.border_color(colors.input)
                                                }
                                            })
                                            .child(crate::i18n::locale_scope(
                                                ("section-content-locale", index),
                                                content_locale,
                                                editor.clone(),
                                            ))
                                    })),
                            )
                    })),
            )
            .when(editable, |view| {
                view.child(
                    div().flex().child(
                        div()
                            .id(SharedString::from(format!("add-section-{}", form.id)))
                            .a11y_button("Add Section")
                            .a11y_press(cx, move |this, _, cx| add_section(this, cx))
                            .track_focus(&self.add_section)
                            .focus_visible(|style| style.border_color(colors.ring))
                            .relative()
                            .children(self.revealed(
                                std::slice::from_ref(&self.add_section),
                                &self.form_scroll,
                                cx,
                            ))
                            .px_4()
                            .py(px(10.))
                            .flex()
                            .items_center()
                            .gap_4()
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.card)
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .shadow_sm()
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.background))
                            .on_click(cx.listener(move |this, _, _, cx| add_section(this, cx)))
                            .child(icon("PlusIcon", 16., colors.foreground))
                            .child("Add Section"),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_empty(&self, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let create = crate::i18n::t_resolved("Create template", cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font(crate::ui::theme::heading_font())
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t("No templates yet", cx)),
            )
            .child(
                Button::new("create-template", ButtonVariant::Outline, &colors)
                    .child(icon("PlusIcon", 16., colors.foreground))
                    .label(create.text)
                    .a11y_language(create.locale)
                    .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
            )
            .into_any_element()
    }

    fn render_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let is_default = self.library.default_id.is_empty();
        let editor = self.auto_editor(window, cx);
        if let Some(auto) = &self.auto {
            Self::sync_prompt_access(&editor, &auto.text, None, cx);
        }
        let can_save = account::is_pro(cx)
            && self
                .auto
                .as_ref()
                .is_some_and(|auto| auto.text != auto.initial);
        let label = crate::i18n::t_resolved("Auto summary format", cx);
        editor.update(cx, |editor, _| editor.set_label(label.text));
        let save = crate::i18n::t_resolved("Save", cx);
        let save_focus = self.save_format.clone().tab_stop(can_save);
        let drafted = account::is_pro(cx)
            && self
                .auto
                .as_ref()
                .is_some_and(|auto| !auto.previous.is_empty());
        let improve = crate::i18n::t_resolved("Improve with examples", cx);
        let restore = crate::i18n::t_resolved("Restore previous format", cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(48.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .pr_1()
                    .pl_3()
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .child(icon("SparkleIcon", 16., rgb(0x8b5cf6).into()))
                            .child(
                                div()
                                    .text_sm()
                                    .font(crate::ui::theme::heading_font())
                                    .child("Auto"),
                            ),
                    )
                    .children(crate::platform::windows::title_bar_space())
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Self::header_button(
                                    "auto-default",
                                    "Set as default",
                                    is_default,
                                    colors,
                                    window,
                                    cx,
                                )
                                .when(!is_default, |button| {
                                    button.tab_index(0).on_click(
                                        cx.listener(|this, _, _, cx| this.set_default("".into(), cx)),
                                    )
                                }),
                            )
                            .child(
                                self.menu_button(
                                    "auto-actions",
                                    "MoreHorizontalIcon",
                                    Menu::AutoActions,
                                    colors,
                                    cx,
                                )
                                .tab_index(0),
                            ),
                    ),
            )
            .child(
                div()
                    .id("auto-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.auto_scroll)
                    .px_6()
                    .pt_3()
                    .pb_6()
                    .child(
                        div()
                            .max_w(px(896.))
                            .flex()
                            .flex_col()
                            .gap_5()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_start()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(160.))
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .line_height(px(28.))
                                                    .font(crate::ui::theme::heading_font())
                                                    .child(wrapped_text(crate::i18n::t(
                                                        "Summary format",
                                                        cx,
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .mt_1()
                                                    .text_sm()
                                                    .line_height(px(20.))
                                                    .text_color(colors.muted_foreground)
                                                    .child(wrapped_text(crate::i18n::t(
                                                        "Choose how Auto structures and styles your summaries.",
                                                        cx,
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        Button::new("improve-format", ButtonVariant::Outline, &colors)
                                            .h_auto()
                                            .min_h(BUTTON_HEIGHT)
                                            .max_w_full()
                                            .py_1()
                                            .whitespace_normal()
                                            .child(
                                                icon("MagicWand01Icon", 16., colors.foreground)
                                                    .flex_shrink_0(),
                                            )
                                            .a11y_button(improve.text)
                                            .a11y_language(improve.locale)
                                            .tab_index(0)
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .text_center()
                                                    .child(wrapped_text(improve.text)),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.improve(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                self.gate(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_5()
                                        .when(drafted, |view| {
                                            view.child(
                                                div()
                                                    .p_3()
                                                    .flex()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap_3()
                                                    .rounded(radius::LG)
                                                    .bg(colors.accent.opacity(0.45))
                                                    .text_sm()
                                                    .line_height(px(20.))
                                                    .child(
                                                        div().flex_1().min_w(px(160.)).when(can_save, |view| {
                                                            view.child(wrapped_text(crate::i18n::t(
                                                                "New format from your examples. It is not used until you save it.",
                                                                cx,
                                                            )))
                                                        }),
                                                    )
                                                    .child(
                                                        Button::new(
                                                            "restore-format",
                                                            ButtonVariant::Outline,
                                                            &colors,
                                                        )
                                                        .label(restore.text)
                                                        .a11y_language(restore.locale)
                                                        .tab_index(0)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.restore_format(window, cx)
                                                            },
                                                        )),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("auto-format")
                                                .h(px(if drafted { 372. } else { 448. }))
                                                .px_1()
                                                .pb_2()
                                                .rounded(radius::LG)
                                                .overflow_hidden()
                                                .border_1()
                                                .border_color(colors.border)
                                                .bg(colors.card)
                                                .cursor_text()
                                                .on_click({
                                                    let focus = editor.focus_handle(cx);
                                                    move |_, window, cx| focus.focus(window, cx)
                                                })
                                                .child(crate::i18n::locale_scope(
                                                    "auto-format-locale",
                                                    label.locale,
                                                    editor.clone(),
                                                )),
                                        )
                                        .child(
                                            div().flex().justify_end().child(
                                                div()
                                                    .id("save-format")
                                                    .a11y_button(save.text)
                                                    .a11y_disabled_language(!can_save, save.locale)
                                                    .track_focus(&save_focus)
                                                    .relative()
                                                    .children(self.revealed(
                                                        std::slice::from_ref(&save_focus),
                                                        &self.auto_scroll,
                                                        cx,
                                                    ))
                                                    .h(px(36.))
                                                    .px_4()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(radius::FULL)
                                                    .bg(colors.primary)
                                                    .text_color(colors.primary_foreground)
                                                    .text_sm()
                                                    .font_weight(crate::ui::theme::MEDIUM)
                                                    .shadow_xs()
                                                    .when_else(
                                                        can_save,
                                                        |button| {
                                                            button
                                                                .cursor_pointer()
                                                                .hover(|style| style.bg(colors.primary.opacity(0.9)))
                                                                .focus_visible(|style| style.bg(colors.primary.opacity(0.8)))
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    this.read_editors(cx);
                                                                    let source = this
                                                                        .auto
                                                                        .as_ref()
                                                                        .map(|auto| auto.text.clone())
                                                                        .unwrap_or_default();
                                                                    this.save_auto_format(source, cx)
                                                                }))
                                                        },
                                                        |button| button.opacity(0.5),
                                                    )
                                                    .child(save.text),
                                            ),
                                        ),
                                    cx,
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl MenuOwner for TemplatesView {
    fn close_menu(&mut self) {
        self.menu = None;
        self.picker = None;
        self.context = None;
    }
}

pub(super) fn default_format() -> &'static str {
    anlg_template_app::template_source(anlg_template_app::EditableTemplate::EnhanceFormat)
}

fn icon_button(
    id: impl Into<SharedString>,
    icon_name: &'static str,
    (label, locale): (String, &'static str),
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    ghost_icon_button(id, icon_name, colors)
        .a11y_button(label)
        .a11y_language(locale)
        .focus_visible(move |style| style.bg(colors.accent))
}

async fn receive<T>(reply: desktop_runtime::Result<Reply<T>>) -> desktop_runtime::Result<T> {
    reply?.receive().await
}

impl Drop for TemplatesView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for TemplatesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !cx.has_active_drag() {
            self.dragged_section = None;
        }
        let colors = theme(window);
        if !account::is_pro(cx) {
            self.read_editors(cx);
            let tagging = self.form.as_ref().is_some_and(|form| form.tag.is_some());
            if tagging | self.picker.take().is_some() {
                self.submit_tag(cx);
                self.focus.focus(window, cx);
            }
        }
        let failed = self.form.as_ref().is_some_and(|form| form.failed.is_some());
        let keep_space = self.noticed && !failed;
        let content = match (&self.form, self.current()) {
            (Some(form), _) if form.leaving && form.unsaved() => {
                Self::render_saving(form, colors, cx)
            }
            (_, Selection::Auto) => self.render_auto(window, cx),
            (None, Selection::Mine(_)) if self.restoring => div().into_any_element(),
            (_, Selection::Mine(_)) => {
                self.ensure_section_editors(window, cx);
                self.render_form(window, cx)
            }
        };
        div()
            .relative()
            .size_full()
            .on_key_down(cx.listener(Self::step_key))
            .on_key_down(cx.listener(Self::tab))
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().child(content))
            .when(keep_space, |view| {
                view.child(div().flex_shrink_0().h(px(48.)))
            })
            .map(|view| {
                let line = div().text_xs().text_color(colors.alert_foreground);
                match super::library_not_opened(&self.runtime, cx) {
                    Some((message, locale)) => view.child(
                        line.id("templates-library-unavailable")
                            .a11y_status_language(message.clone(), false, locale)
                            .flex_shrink_0()
                            .px_6()
                            .py_2()
                            .child(wrapped_text(message)),
                    ),
                    None if self.message.is_empty() => view,
                    None => view.child(
                        line.id("templates-message")
                            .a11y_status(self.message.clone(), false)
                            .absolute()
                            .bottom_2()
                            .left_6()
                            .child(self.message.clone()),
                    ),
                }
            })
            .when_some(self.sharing.as_ref(), |view, (dialog, _)| {
                view.child(list::modal(window, dialog.clone().into_any_element()))
            })
            .when_some(self.improving.as_ref(), |view, (dialog, _)| {
                view.child(list::modal(window, dialog.clone().into_any_element()))
            })
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;
    use futures::{FutureExt, executor::block_on};
    use serde_json::json;

    use super::*;

    #[gpui::test]
    fn a_failed_save_after_switching_templates_is_reported(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        cx.update(crate::application::toasts::install);
        let create = || {
            block_on(
                templates::create(&runtime, "New Template")
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let (first, second) = (create(), create());
        let sql = |sql: &'static str, params: Vec<serde_json::Value>| {
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        let library = templates::decode_library(&sql(templates::LIBRARY_SQL, vec![]));
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply(library, cx);
            view.select(Selection::Mine(first.clone()), cx);
            view.edit(
                Changes {
                    title: Some("Weekly review".into()),
                    ..Changes::default()
                },
                cx,
            );
        });
        sql("DELETE FROM templates WHERE id=?", vec![json!(first)]);
        view.update(cx, |view, cx| view.select(Selection::Mine(second), cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| crate::application::toasts::is_showing(&save_failed(&first), cx)));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn saving_one_template_keeps_the_alert_of_another(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        cx.update(crate::application::toasts::install);
        let create = || {
            block_on(
                templates::create(&runtime, "New Template")
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let (first, second) = (create(), create());
        let sql = |sql: &'static str| {
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        let library = templates::decode_library(&sql(templates::LIBRARY_SQL));
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| view.apply(library, cx));
        let save = |id: &str, title: &'static str, cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, cx| {
                view.select(Selection::Mine(id.into()), cx);
                view.edit(
                    Changes {
                        title: Some(title.into()),
                        ..Changes::default()
                    },
                    cx,
                );
                view.flush(cx).detach();
            });
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
        };
        let alerts = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                [&first, &second]
                    .map(|id| crate::application::toasts::is_showing(&save_failed(id), cx))
            })
        };
        let open = |id: &str, cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, cx| view.select(Selection::Mine(id.into()), cx));
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.form.as_ref().unwrap().id.clone())
        };
        let refuse = "CREATE TRIGGER refuse BEFORE UPDATE ON templates
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END";
        sql(refuse);
        save(&first, "First", cx);
        assert_eq!(open(&second, cx), first);
        assert_eq!(alerts(cx), [true, false]);
        sql("DROP TRIGGER refuse");
        assert_eq!(open(&second, cx), second);
        assert_eq!(alerts(cx), [false, false]);
        sql(refuse);
        save(&second, "Second", cx);
        assert_eq!(open(&first, cx), second);
        assert_eq!(alerts(cx), [false, true]);
        sql("DROP TRIGGER refuse");
        save(&second, "Second again", cx);
        assert_eq!(alerts(cx), [false, false]);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_template_redraws_when_its_save_starts(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            templates::create(&runtime, "New Template")
                .unwrap()
                .receive(),
        )
        .unwrap();
        let rows = runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(templates::LIBRARY_SQL.into(), vec![])
                    .await
                    .map_err(super::super::mutations::failure)
            })
            .unwrap();
        let library = templates::decode_library(&block_on(rows.receive()).unwrap());
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply(library, cx);
            view.edit(
                Changes {
                    title: Some("Draft".into()),
                    ..Changes::default()
                },
                cx,
            );
        });
        let redrawn = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = redrawn.clone();
        cx.update(|cx| {
            cx.observe(&view, move |view, cx| {
                let saving = |form: &Form| !form.saving.is_empty();
                seen.set(seen.get() || view.read(cx).form.as_ref().is_some_and(saving));
            })
            .detach();
        });
        view.update(cx, |view, cx| view.flush(cx).detach());
        assert!(redrawn.get());
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_template_added_after_leaving_waits_for_the_return_to_read_the_list() {
        use crate::{
            test_support::{block_queue, run_queued},
            ui::a11y::TestA11yWindow,
        };

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let source = block_on(templates::create(&runtime, "Source").unwrap().receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(800.), px(600.)),
            sign_in_with_pro,
            move |_, cx| TemplatesView::new(view_runtime, cx),
        );
        let executor = window.app.update(|cx| cx.background_executor().clone());
        for (duplicate, title) in [(false, "New Template"), (true, "Source (Copy)")] {
            let release = block_queue(&runtime, "SELECT 1".into(), false);
            window.update_view(|view, _, cx| {
                view.activate(cx);
                if duplicate {
                    view.duplicate(source.clone(), cx);
                } else {
                    view.create(cx);
                }
                view.suspend(cx);
            });
            release();
            assert_eq!(run_queued(executor.clone(), &runtime), 0);
            window.update_view(|view, _, cx| view.activate(cx));
            run_queued(executor.clone(), &runtime);
            let opened = window.update_view(|view, _, cx| {
                let form = view.form.as_ref()?;
                Some(form.title.read(cx).buffer.text.clone())
            });
            assert_eq!(opened.as_deref(), Some(title));
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_stale_save_from_a_replaced_form_does_not_revert_newer_edits(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let id = block_on(
            templates::create(&runtime, "New Template")
                .unwrap()
                .receive(),
        )
        .unwrap();
        let sql = |sql: &'static str, params: Vec<serde_json::Value>| {
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        let library = templates::decode_library(&sql(templates::LIBRARY_SQL, vec![]));
        let row = sql("SELECT * FROM templates WHERE id=?", vec![json!(id)]);
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        view.update(cx, |view, cx| {
            view.apply(library, cx);
            view.select(Selection::Mine(id.clone()), cx);
        });
        sql("DELETE FROM templates WHERE id=?", vec![json!(id)]);
        for title in ["Draft", "Final"] {
            view.update(cx, |view, cx| {
                view.edit(
                    Changes {
                        title: Some(title.into()),
                        ..Changes::default()
                    },
                    cx,
                );
                view.flush(cx).detach();
            });
        }
        view.update(cx, |view, cx| {
            view.select(Selection::Auto, cx);
            view.select(Selection::Mine(id.clone()), cx);
        });
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        sql(
            "INSERT INTO templates (id,title,description,pinned,icon_json,targets_json,sections_json,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?)",
            [
                "id",
                "title",
                "description",
                "pinned",
                "icon_json",
                "targets_json",
                "sections_json",
                "created_at",
                "updated_at",
            ]
            .iter()
            .map(|column| row[0][*column].clone())
            .collect(),
        );
        let flush = view.update(cx, |view, cx| view.flush(cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        assert!(flush.now_or_never().expect("the save finished").is_ok());
        assert_eq!(
            sql("SELECT title FROM templates WHERE id=?", vec![json!(id)])[0]["title"],
            "Final"
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn template_edits_are_flushed_on_demand_and_kept_until_they_persist(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let id = block_on(
            templates::create(&runtime, "New Template")
                .unwrap()
                .receive(),
        )
        .unwrap();
        let sql = |sql: &'static str| {
            let id = id.clone();
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![json!(id)])
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        let library = block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(templates::LIBRARY_SQL.into(), vec![])
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        let flush = |cx: &mut gpui::TestAppContext| {
            let task = view.update(cx, |view, cx| view.flush(cx));
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
            task.now_or_never().expect("the save finished")
        };
        view.update(cx, |view, cx| {
            view.apply(templates::decode_library(&library), cx);
            view.select(Selection::Mine(id.clone()), cx);
            view.edit(
                Changes {
                    title: Some("Weekly review".into()),
                    ..Changes::default()
                },
                cx,
            );
        });
        let row = sql("SELECT * FROM templates WHERE id=?");
        let restore = || {
            let row = row[0].clone();
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO templates (id,title,description,pinned,icon_json,targets_json,sections_json,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?)".into(),
                            ["id", "title", "description", "pinned", "icon_json", "targets_json", "sections_json", "created_at", "updated_at"]
                                .iter()
                                .map(|column| row[*column].clone())
                                .collect(),
                        )
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap()
        };
        sql("DELETE FROM templates WHERE id=?");
        assert!(flush(cx).is_err());
        block_on(restore().receive()).unwrap();
        assert!(flush(cx).is_ok());
        assert_eq!(
            sql("SELECT title FROM templates WHERE id=?")[0]["title"],
            "Weekly review"
        );

        sql("DELETE FROM templates WHERE id=?");
        let save_title = |title: &str, cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, cx| {
                view.edit(
                    Changes {
                        title: Some(title.into()),
                        ..Changes::default()
                    },
                    cx,
                );
                view.flush(cx)
            })
        };
        let older = save_title("Draft", cx);
        let restored = restore();
        let newer = save_title("Final", cx);
        block_on(restored.receive()).unwrap();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        assert!(older.now_or_never().expect("the save finished").is_err());
        assert!(newer.now_or_never().expect("the save finished").is_ok());
        assert!(flush(cx).is_ok());
        assert_eq!(
            sql("SELECT title FROM templates WHERE id=?")[0]["title"],
            "Final"
        );

        sql("DELETE FROM templates WHERE id=?");
        let debounced = save_title("Shipped", cx);
        let quit = view.update(cx, |view, cx| view.flush(cx));
        block_on(runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        assert!(
            debounced
                .now_or_never()
                .expect("the save finished")
                .is_err()
        );
        assert!(quit.now_or_never().expect("the save finished").is_err());
        block_on(restore().receive()).unwrap();
        assert!(flush(cx).is_ok());
        assert_eq!(
            sql("SELECT title FROM templates WHERE id=?")[0]["title"],
            "Shipped"
        );
        let idle = view.update(cx, |view, cx| view.flush(cx));
        assert!(idle.now_or_never().expect("nothing to save").is_ok());
        block_on(runtime.shutdown()).unwrap();
    }

    fn sign_in_with_pro(cx: &mut gpui::App) {
        use crate::product::account::{Account, Claims, User};
        account::set(
            Account {
                user: Some(User {
                    id: "user".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    subscription_status: Some("active".into()),
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        );
    }

    #[gpui::test]
    fn prompts_in_the_note_editor_save_back_unchanged_until_edited(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let sql = |sql: &str, params: Vec<serde_json::Value>| {
            let sql = sql.to_owned();
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql, params)
                        .await
                        .map_err(super::super::mutations::failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        };
        let format = "# Next Steps\n- Owners, in # (h1) sections\n  - Deadlines\n\n\n1. First\n* as typed\n| a | b |";
        let description = "## Decisions\n- {{ decision }} {% if owner %}by {{ owner }}{% endif %}\n    - why\n\n**Bold** _as typed_";
        let sections = json!([{"title": "Decisions", "description": description}, "Legacy"]);
        sql(
            "INSERT INTO templates (id,title,description,pinned,icon_json,targets_json,sections_json,created_at,updated_at) VALUES ('t','Sync','',0,'',NULL,?,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            vec![json!(sections.to_string())],
        );
        block_on(
            templates::save_auto_format(&runtime, format.into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let stored = || {
            (
                sql("SELECT sections_json, updated_at FROM templates", vec![]),
                sql(
                    "SELECT value_json FROM app_settings WHERE id='auto_summary_prompt'",
                    vec![],
                ),
            )
        };
        let before = stored();
        let library = templates::decode_library(&sql(templates::LIBRARY_SQL, vec![]));
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(sign_in_with_pro);
        let (view, cx) = cx.add_window_view(|_, cx| TemplatesView::new(runtime.clone(), cx));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        };
        let settle = |cx: &mut gpui::VisualTestContext| {
            block_on(runtime.flush().unwrap().receive()).unwrap();
            cx.run_until_parked();
        };
        view.update(cx, |view, cx| {
            view.apply(library, cx);
            view.select(Selection::Auto, cx);
        });
        draw(cx);
        let (text, initial) = view.read_with(cx, |view, _| {
            let auto = view.auto.as_ref().unwrap();
            (auto.text.clone(), auto.initial.clone())
        });
        assert_eq!((text.as_str(), initial.as_str()), (format, format));
        let prompt = |format: &str| {
            anlg_template_app::render(anlg_template_app::Template::EnhanceSystem(
                anlg_template_app::EnhanceSystem {
                    language: Some("en".into()),
                    format_override: format.into(),
                    dictionary_terms: Vec::new(),
                    brief: false,
                },
            ))
            .unwrap()
        };
        assert_eq!(
            prompt(&templates::stored_format(&text, default_format()).unwrap()),
            prompt(format)
        );
        view.update(cx, |view, cx| view.save_auto_format(text, cx));
        settle(cx);

        view.update(cx, |view, cx| view.select(Selection::Mine("t".into()), cx));
        draw(cx);
        let editors = view.read_with(cx, |view, cx| {
            view.form
                .as_ref()
                .unwrap()
                .sections
                .iter()
                .map(|section| {
                    let (editor, _) = section.editor.as_ref().unwrap();
                    template_text::text(&editor.read(cx).document_value().unwrap())
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(editors, [description, ""]);
        let flush = view.update(cx, |view, cx| view.flush(cx));
        assert!(flush.now_or_never().expect("nothing to save").is_ok());
        settle(cx);
        assert_eq!(stored(), before);

        cx.update(|window, cx| {
            let form = view.read(cx).form.as_ref().unwrap();
            let (editor, _) = form.sections[1].editor.as_ref().unwrap();
            editor.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_input("Owners");
        draw(cx);
        cx.update(|window, cx| {
            let form = view.read(cx).form.as_ref().unwrap();
            let editor = form.sections[1].editor.as_ref().unwrap().0.clone();
            editor.update(cx, |editor, cx| {
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    editor, None, " 会議", None, window, cx,
                )
            });
        });
        view.update(cx, |view, cx| view.select(Selection::Auto, cx));
        settle(cx);
        let saved = sql("SELECT sections_json FROM templates WHERE id='t'", vec![]);
        assert_eq!(
            templates::decode_sections(saved[0]["sections_json"].as_str().unwrap()).unwrap(),
            [
                Section {
                    title: "Decisions".into(),
                    description: description.into(),
                },
                Section {
                    title: "Legacy".into(),
                    description: "Owners 会議".into(),
                },
            ]
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn narrow_templates_keep_their_title_and_actions_in_view() {
        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            templates::create(&runtime, "New Template")
                .unwrap()
                .receive(),
        )
        .unwrap();
        let view_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(275.), px(900.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |_, cx| {
                let mut view = TemplatesView::new(view_runtime, cx);
                view.activate(cx);
                view.select(Selection::Auto, cx);
                view
            },
        );
        block_until("the template library", || {
            window.update_view(|view, _, _| !view.library.templates.is_empty())
        });
        let improve = window
            .draw_tree()
            .find(Role::Button, "Improve with examples")
            .raw()
            .bounds()
            .unwrap();
        assert!(improve.x1 <= 251.);
        window.update_view(|view, _, cx| {
            let id = view.library.templates[0].id.clone();
            view.select(Selection::Mine(id), cx);
        });
        let title = window.draw_tree().root().items(Role::TextInput)[0]
            .raw()
            .bounds()
            .unwrap();
        assert!(title.width() >= 80.);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn escape_closes_an_open_menu_before_leaving_templates(cx: &mut gpui::TestAppContext) {
        use super::super::{navigation::Route, shell::tests::shortcut_workspace};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let id = block_on(
            templates::create(&runtime, "New Template")
                .unwrap()
                .receive(),
        )
        .unwrap();
        let view = workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Templates, false, cx);
            workspace.templates.clone()
        });
        crate::test_support::wait_until(cx.executor(), "the template library", || {
            view.read_with(cx, |view, _| view.template(&id).is_some())
        });
        let route =
            |cx: &mut gpui::VisualTestContext| workspace.read_with(cx, |w, _| w.current_route());
        let open: [fn(&mut TemplatesView, &mut Window, &mut Context<TemplatesView>); 5] = [
            |view, window, cx| view.toggle_menu(Menu::Sort, window, cx),
            |view, window, cx| view.toggle_menu(Menu::Actions, window, cx),
            |view, _, _| view.context = Some((Point::default(), "template".into())),
            |view, window, cx| view.open_picker(window, cx),
            |view, window, cx| view.share(window, cx),
        ];
        cx.update(|_, cx| sign_in_with_pro(cx));
        view.update(cx, |view, cx| view.select(Selection::Mine(id), cx));
        for open in open {
            view.update_in(cx, |view, window, cx| {
                open(view, window, cx);
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.simulate_keystrokes("escape");
            assert_eq!(route(cx), Route::Templates);
            assert!(view.read_with(cx, |view, _| {
                view.menu.is_none()
                    && view.context.is_none()
                    && view.picker.is_none()
                    && view.sharing.is_none()
            }));
        }
        cx.simulate_keystrokes("escape");
        assert_eq!(route(cx), Route::Home);
        workspace.update(cx, |w, cx| w.open_route(Route::Templates, false, cx));
        view.update_in(cx, |view, window, cx| view.share(window, cx));
        workspace.update_in(cx, |w, window, cx| {
            w.open_route(Route::Calendar, false, cx);
            w.focus.focus(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            let (dialog, _) = view.sharing.as_ref().unwrap();
            dialog.update(cx, |dialog, cx| dialog.close(cx));
        });
        assert!(workspace.update_in(cx, |w, window, _| w.focus.is_focused(window)));
        view.update_in(cx, |view, window, cx| view.share(window, cx));
        cx.simulate_keystrokes("escape");
        assert_ne!(route(cx), Route::Calendar);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_pro_notice_is_an_app_toast_whose_upgrade_opens_billing(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let cx = cx.add_empty_window();
        cx.update(|_, cx| crate::application::toasts::install(cx));
        let view = cx.new(|cx| TemplatesView::new(runtime.clone(), cx));
        let billing = std::rc::Rc::new(std::cell::Cell::new(false));
        cx.update(|_, cx| {
            let billing = billing.clone();
            cx.subscribe(&view, move |_, event, _| {
                if matches!(event, TemplatesEvent::Product(ProductRoute::Billing)) {
                    billing.set(true);
                }
            })
            .detach();
        });
        view.update(cx, |view, cx| view.notify_pro(cx));
        assert!(cx.update(|_, cx| crate::application::toasts::is_showing("plan-required", cx)));
        assert!(cx.update(|window, cx| {
            crate::application::toasts::trigger_action("plan-required", window, cx)
        }));
        assert!(billing.get());
        block_on(runtime.shutdown()).unwrap();
    }
}
