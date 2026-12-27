use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, Reply, RuntimeHandle};
use gpui::{
    Anchor, AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, Pixels, Point, Render, SharedString, Subscription, Task, Window, div, prelude::*,
    px, rgb,
};

use super::{
    icon_picker::{IconPicker, IconPickerEvent},
    resource_list::{self as list, Glyph, MenuOwner, dropdown, ghost_icon_button, icon, menu_item},
    template_text,
    templates::{self, Changes, Library, Section, Selection, Sort},
};
use crate::ui::a11y::Accessible;
use crate::{
    contracts::{LaneContext, ProductRoute},
    editor::{EditorPane, comment_anchors::EditorExternalEvent},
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
const SAVE_FAILED: &str = "template-save-failed";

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

struct SectionInputs {
    title: Entity<TextInput>,
    description: Arc<str>,
    editor: Option<(Entity<EditorPane>, Subscription)>,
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
    built: u64,
    latest_save: u64,
    _debounce: Task<()>,
    _subscriptions: [Subscription; 2],
    section_titles: Vec<Subscription>,
}

pub struct TemplatesView {
    runtime: RuntimeHandle,
    library: Arc<Library>,
    selected: Option<Selection>,
    search: Entity<TextInput>,
    sort: Sort,
    menu: Option<Menu>,
    context: Option<(Point<Pixels>, Arc<str>)>,
    form: Option<Form>,
    saves: u64,
    picker: Option<(Entity<IconPicker>, Subscription)>,
    signed_in: bool,
    sharing: Option<(Entity<ResourceShareDialog>, Subscription)>,
    shared_library: Entity<SharedLibrary>,
    message: String,
    cancel: CancellationToken,
    focus: FocusHandle,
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
    _subscription: Subscription,
}

impl TemplatesView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| list::sidebar_input(crate::i18n::t("Search templates...", cx), cx));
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
                    cx.notify();
                });
                form.description.update(cx, |input, cx| {
                    input.set_placeholder(desc_placeholder);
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
        let shared_library = cx.new(|cx| {
            SharedLibrary::new(runtime.clone(), ResourceKind::Template, search.clone(), cx)
        });
        Self {
            runtime,
            library: Arc::default(),
            selected: None,
            search,
            sort: Sort::default(),
            menu: None,
            context: None,
            form: None,
            saves: 0,
            picker: None,
            signed_in: false,
            sharing: None,
            shared_library,
            message: String::new(),
            auto: None,
            dragged_section: None,
            cancel: CancellationToken::new(),
            focus: cx.focus_handle(),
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
        self.flush(cx).detach();
    }

    pub(super) fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some((dialog, _)) = &self.sharing {
            dialog.update(cx, |dialog, cx| dialog.close(cx));
        } else if self.menu.is_some() || self.picker.is_some() || self.context.is_some() {
            self.close_menu();
            self.focus.focus(window, cx);
        } else {
            return false;
        }
        cx.notify();
        true
    }

    fn apply(&mut self, library: Library, cx: &mut Context<Self>) {
        self.message.clear();
        self.library = Arc::new(library);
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
            if this.focus.is_rendered(window) {
                this.focus.focus(window, cx);
            }
            if let ResourceDialogEvent::Navigate(route) = event {
                cx.emit(TemplatesEvent::Navigate(route.clone()));
            }
            cx.notify();
        });
        self.sharing = Some((dialog, subscription));
        cx.notify();
    }

    fn current(&self) -> Selection {
        templates::resolve(&self.library, self.selected.as_ref())
    }

    fn template(&self, id: &str) -> Option<&templates::Template> {
        self.library.templates.iter().find(|t| t.id.as_ref() == id)
    }

    fn sync_form(&mut self, cx: &mut Context<Self>) {
        let id = match self.current() {
            Selection::Mine(id) => Some(id),
            Selection::Auto => None,
        };
        if self.form.as_ref().map(|form| &form.id) == id.as_ref() {
            return;
        }
        self.flush(cx).detach();
        self.form = id.and_then(|id| {
            let template = self.template(&id)?.clone();
            Some(self.build_form(template, cx))
        });
    }

    fn build_form(&self, template: templates::Template, cx: &mut Context<Self>) -> Form {
        let input = |placeholder: &str, text: &str, muted: bool, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, cx).inline();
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
            built: self.saves,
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
            Some(document) => (document, false),
            None => (template_text::document("").expect("an empty prompt"), true),
        };
        cx.new(|cx| {
            let mut editor = EditorPane::external(context, document, read_only, focus, window, cx);
            editor.set_placeholder(placeholder.map(Into::into));
            editor
        })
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
    }

    fn read_editors(&mut self, cx: &mut Context<Self>) {
        let text = |editor: &Entity<EditorPane>, cx: &gpui::App| {
            let editor = editor.read(cx);
            let document = editor.document_value().filter(|_| !editor.is_read_only())?;
            Some(template_text::text(&document))
        };
        if let Some(auto) = &mut self.auto
            && let Some(text) = text(&auto.editor, cx)
            && auto.text != text
        {
            auto.text = text;
            cx.notify();
        }
        let mut changed = false;
        for section in self.form.iter_mut().flat_map(|form| &mut form.sections) {
            if let Some((editor, _)) = &section.editor
                && let Some(text) = text(editor, cx)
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
                        if result.is_err() {
                            let newer = std::mem::replace(&mut form.pending, changes);
                            form.pending.merge(newer);
                        }
                    }
                    None => _ = crate::log_err!(result.as_ref()),
                }
                if let Err(error) = &result {
                    let (error, _) = crate::i18n::service_error(error, cx);
                    let (message, locale) = crate::i18n::tf_resolved(
                        "Could not save the template: {error}",
                        &[("error", &error)],
                        cx,
                    );
                    crate::application::toasts::show(
                        crate::application::toasts::Toast::error(message)
                            .locale(locale)
                            .id(SAVE_FAILED),
                        cx,
                    );
                }
            });
            result
        })
    }

    fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.selected = Some(selection);
        self.menu = None;
        self.sync_form(cx);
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
        let reply = templates::create(&self.runtime);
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
                this.select(Selection::Mine(id), cx);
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
        if self.form.as_ref().is_some_and(|form| form.id == id) {
            self.form = None;
        }
        let reply = templates::delete(&self.runtime, id);
        self.run(
            reply,
            |this, (), cx| {
                crate::telemetry::track(
                    "template_deleted",
                    &[("entry_point", serde_json::json!("templates"))],
                );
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
        let initial = templates::auto_format(&stored, Self::default_format());
        let editor = self.prompt_editor(&initial, None, window, cx);
        let subscription = cx.subscribe(&editor, |this, _, _: &EditorExternalEvent, cx| {
            this.read_editors(cx)
        });
        self.auto = Some(AutoEditor {
            stored,
            text: initial.clone(),
            initial,
            editor: editor.clone(),
            _subscription: subscription,
        });
        editor
    }

    fn default_format() -> &'static str {
        anlg_template_app::template_source(anlg_template_app::EditableTemplate::EnhanceFormat)
    }

    fn save_auto_format(&mut self, source: String, cx: &mut Context<Self>) {
        if !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        match templates::stored_format_for_locale(
            &source,
            Self::default_format(),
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
        let tag = cx.new(|cx| TextInput::new("", cx).inline().muted().text_size(px(12.)));
        let subscription = cx.subscribe(&tag, |this, input, event, cx| match event {
            InputEvent::Submitted => this.submit_tag(cx),
            InputEvent::Changed if input.read(cx).buffer.text.contains(',') => this.submit_tag(cx),
            _ => {}
        });
        tag.focus_handle(cx).focus(window, cx);
        form.tag = Some((tag, subscription));
        cx.notify();
    }

    fn submit_tag(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        let Some((tag, _)) = form.tag.take() else {
            return;
        };
        let text = tag.read(cx).buffer.text.clone();
        let added = text
            .split(',')
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .map(Arc::from)
            .collect::<Vec<_>>();
        if !added.is_empty() {
            let mut targets = form.targets.clone();
            targets.extend(added);
            self.set_targets(targets, cx);
        }
        cx.notify();
    }

    fn open_picker(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        if self.picker.take().is_some() {
            cx.notify();
            return;
        }
        let picker = cx.new(|cx| IconPicker::new(form.icon.clone(), cx));
        let subscription = cx.subscribe(&picker, |this, _, event, cx| match event {
            IconPickerEvent::Changed { icon, close } => {
                this.set_icon(icon.clone(), cx);
                if *close {
                    this.picker = None;
                }
            }
        });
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

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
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
                ghost_icon_button("templates-sort", "ArrowUpDownIcon", colors)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu = (this.menu != Some(Menu::Sort)).then_some(Menu::Sort);
                        cx.notify();
                    }))
                    .when(self.menu == Some(Menu::Sort), |button| {
                        button.child(self.sort_menu(window, colors, cx))
                    })
                    .into_any_element(),
            );
        }
        actions.push(
            ghost_icon_button("templates-new", "PlusIcon", colors)
                .on_click(cx.listener(|this, _, _, cx| this.create(cx)))
                .into_any_element(),
        );
        let focused = self.search.focus_handle(cx).is_focused(window);
        div()
            .id("templates-nav")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let key = event.keystroke.key.as_str();
                let searching = this.search.focus_handle(cx).is_focused(window);
                if key == "escape" && searching {
                    this.search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    cx.stop_propagation();
                } else if modifiers.alt
                    && !modifiers.platform
                    && !modifiers.control
                    && !modifiers.shift
                    && matches!(key, "up" | "down")
                    && !searching
                {
                    this.step(key == "down", cx);
                    cx.stop_propagation();
                }
            }))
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
            .child(list::search_field(
                &self.search,
                focused,
                searching,
                colors,
                cx.listener(|this, _, _, cx| {
                    this.search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                }),
                cx,
            ))
            .child(
                div()
                    .id("templates-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        list::list_rows()
                            .map(|view| {
                                if items.is_empty() {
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
                                        self.list_item(item.clone(), item == current, colors, cx)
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
        list::list_row(key, label, selected, subtitle.is_some(), colors)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus.focus(window, cx);
                this.select(item.clone(), cx);
            }))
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

    fn sort_menu(&self, window: &Window, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let option = |label: &'static str, sort: Sort, cx: &mut Context<Self>| {
            menu_item(
                label,
                crate::i18n::t(label, cx),
                false,
                false,
                window,
                colors,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.sort = sort;
                this.menu = None;
                cx.notify();
            }))
        };
        dropdown(
            Anchor::TopRight,
            floating::ring(colors).w(px(128.)).child(
                floating::menu(colors)
                    .child(option("A to Z", Sort::AToZ, cx))
                    .child(option("Z to A", Sort::ZToA, cx)),
            ),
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
                        .child(div().min_w_0().truncate().child(resolved.text))
                }
            })
    }

    fn render_form(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let Some(form) = &self.form else {
            return self.render_empty(colors, cx);
        };
        let Some(template) = self.template(&form.id) else {
            return div().into_any_element();
        };
        let id = form.id.clone();
        let is_default = self.library.default_id == id;
        let pinned = template.pinned;
        let rose: gpui::Hsla = rgb(0xf43f5e).into();
        let sections_editable = account::is_pro(cx) && template.warnings.is_empty();
        let actions_open = self.menu == Some(Menu::Actions);
        let (default_id, favorite_id) = (id.clone(), id.clone());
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
                                        .size(px(28.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius::FULL)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.accent))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.open_picker(cx)),
                                        )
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
                                        .child(form.title.clone()),
                                ),
                            cx,
                        ),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .ml_auto()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .child(list::share_button("template-share", colors, cx).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.share(window, cx);
                                }),
                            ))
                            .child(
                                Self::header_button(
                                    "template-default",
                                    "Set as default",
                                    is_default,
                                    colors,
                                    window,
                                    cx,
                                )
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
                                    .group("template-favorite")
                                    .size(px(28.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.accent))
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
                                        .group_hover(
                                            "template-favorite",
                                            move |style| {
                                                style.text_color(if pinned {
                                                    rgb(0xe11d48).into()
                                                } else {
                                                    colors.foreground
                                                })
                                            },
                                        ),
                                    ),
                            )
                            .child(
                                ghost_icon_button("template-actions", "MoreHorizontalIcon", colors)
                                    .when(actions_open, |button| button.bg(colors.muted))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.menu = (this.menu != Some(Menu::Actions))
                                            .then_some(Menu::Actions);
                                        cx.notify();
                                    }))
                                    .when(actions_open, |button| {
                                        button.child(self.actions_menu(
                                            id.clone(),
                                            window,
                                            colors,
                                            cx,
                                        ))
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("template-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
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
                                        .h(px(24.))
                                        .overflow_hidden()
                                        .text_sm()
                                        .child(div().mt(px(-2.)).child(form.description.clone())),
                                )
                                .child(self.render_targets(form, colors, cx))
                                .when(!template.warnings.is_empty(), |view| {
                                    view.children(template.warnings.iter().map(|warning| {
                                        div()
                                            .mt_2()
                                            .text_xs()
                                            .text_color(colors.destructive)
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
        div()
            .id("template-targets")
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
                chip().child(SharedString::from(target.clone())).child(
                    div()
                        .id(("remove-target", index))
                        .ml(px(2.))
                        .size(px(12.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let Some(form) = &this.form else { return };
                            let mut targets = form.targets.clone();
                            targets.remove(index);
                            this.set_targets(targets, cx);
                        }))
                        .child(icon("XIcon", 10., colors.foreground)),
                )
            }))
            .map(|row| match &form.tag {
                Some((tag, _)) => row.child(
                    div()
                        .flex_1()
                        .min_w(px(84.))
                        .text_xs()
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            let Some(form) = &mut this.form else { return };
                            let empty = form
                                .tag
                                .as_ref()
                                .is_some_and(|(tag, _)| tag.read(cx).buffer.text.is_empty());
                            match event.keystroke.key.as_str() {
                                "escape" => {
                                    form.tag = None;
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                                "tab" if !empty => {
                                    this.submit_tag(cx);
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
                        .text_color(colors.muted_foreground)
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.muted.opacity(0.8)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_tag(window, cx);
                        }))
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
                        let view_entity = cx.entity().downgrade();
                        div()
                            .group(group.clone())
                            .relative()
                            .rounded(radius::LG)
                            .bg(colors.card)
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
                                    div()
                                        .absolute()
                                        .top_2()
                                        .right_2()
                                        .when(!menu_open, |view| {
                                            view.opacity(0.).group_hover(group.clone(), |style| {
                                                style.opacity(1.)
                                            })
                                        })
                                        .child(
                                            ghost_icon_button(
                                                format!("section-actions-{index}"),
                                                "MoreHorizontalIcon",
                                                colors,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.menu = (this.menu
                                                    != Some(Menu::Section(index)))
                                                .then_some(Menu::Section(index));
                                                cx.notify();
                                            }))
                                            .when(
                                                menu_open,
                                                |button| {
                                                    button.child(self.section_menu(
                                                        index, total, window, colors, cx,
                                                    ))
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
                                            .child(inputs.title.clone()),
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
                                            .child(editor.clone())
                                    })),
                            )
                    })),
            )
            .when(editable, |view| {
                view.child(
                    div().flex().child(
                        div()
                            .id("add-section")
                            .a11y_button("Add Section")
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
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.insert_section(total, cx)),
                            )
                            .child(icon("PlusIcon", 16., colors.foreground))
                            .child("Add Section"),
                    ),
                )
            })
            .into_any_element()
    }

    fn section_menu(
        &self,
        index: usize,
        total: usize,
        window: &Window,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = |id: &'static str, label: &'static str, destructive, disabled| {
            menu_item(
                id,
                crate::i18n::t(label, cx),
                destructive,
                disabled,
                window,
                colors,
            )
        };
        dropdown(
            Anchor::TopRight,
            floating::ring(colors).w(px(160.)).child(
                floating::menu(colors)
                    .child(item("insert-above", "Insert above", false, false).on_click(
                        cx.listener(move |this, _, _, cx| this.insert_section(index, cx)),
                    ))
                    .child(item("insert-below", "Insert below", false, false).on_click(
                        cx.listener(move |this, _, _, cx| this.insert_section(index + 1, cx)),
                    ))
                    .child(
                        item("move-up", "Move up", false, index == 0).when(index > 0, |item| {
                            item.on_click(cx.listener(move |this, _, _, cx| {
                                this.change_sections(
                                    move |sections, _| sections.swap(index, index - 1),
                                    cx,
                                )
                            }))
                        }),
                    )
                    .child(
                        item("move-down", "Move down", false, index + 1 == total).when(
                            index + 1 < total,
                            |item| {
                                item.on_click(cx.listener(move |this, _, _, cx| {
                                    this.change_sections(
                                        move |sections, _| sections.swap(index, index + 1),
                                        cx,
                                    )
                                }))
                            },
                        ),
                    )
                    .child(
                        item("delete-section", "Delete", true, false).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.change_sections(
                                    move |sections, _| {
                                        sections.remove(index);
                                    },
                                    cx,
                                )
                            },
                        )),
                    ),
            ),
            cx,
        )
    }

    fn actions_menu(
        &self,
        id: Arc<str>,
        window: &Window,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let duplicate = id.clone();
        dropdown(
            Anchor::TopRight,
            floating::ring(colors).w(px(128.)).child(
                floating::menu(colors)
                    .child(
                        menu_item(
                            "duplicate",
                            crate::i18n::t("Duplicate", cx),
                            false,
                            false,
                            window,
                            colors,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.duplicate(duplicate.clone(), cx)
                            }),
                        ),
                    )
                    .child(
                        menu_item(
                            "delete",
                            crate::i18n::t("Delete", cx),
                            true,
                            false,
                            window,
                            colors,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.delete(id.clone(), cx))),
                    ),
            ),
            cx,
        )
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
        let dirty = self
            .auto
            .as_ref()
            .is_some_and(|auto| auto.text != auto.initial);
        let menu_open = self.menu == Some(Menu::AutoActions);
        let improve = crate::i18n::t("Improve with examples", cx);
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
                                    button.on_click(
                                        cx.listener(|this, _, _, cx| this.set_default("".into(), cx)),
                                    )
                                }),
                            )
                            .child(
                                ghost_icon_button("auto-actions", "MoreHorizontalIcon", colors)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.menu = (this.menu != Some(Menu::AutoActions))
                                            .then_some(Menu::AutoActions);
                                        cx.notify();
                                    }))
                                    .when(menu_open, |button| {
                                        button.child(dropdown(
                                            Anchor::TopRight,
                                            floating::ring(colors).min_w(px(224.)).child(
                                                floating::menu(colors).child(
                                                    menu_item(
                                                        "reset-format",
                                                        crate::i18n::t(
                                                            "Reset to default format",
                                                            cx,
                                                        ),
                                                        false,
                                                        !self.library.auto_customized,
                                                        window,
                                                        colors,
                                                    )
                                                    .when(self.library.auto_customized, |item| {
                                                        item.on_click(cx.listener(|this, _, _, cx| {
                                                            this.save_auto_format(
                                                                Self::default_format().into(),
                                                                cx,
                                                            )
                                                        }))
                                                    }),
                                                ),
                                            ),
                                            cx,
                                        ))
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("auto-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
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
.child(icon("MagicWand01Icon", 16., colors.foreground).flex_shrink_0())
.a11y_button(improve)
.child(div().min_w_0().text_center().child(wrapped_text(improve)))
.on_click(cx.listener(|this, _, _, cx| {
if !account::is_pro(cx) {
this.notify_pro(cx);
}
})),
                                    ),
                            )
                            .child(
                                self.gate(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_5()
                                        .child(
                                            div()
                                                .id("auto-format")
                                                .h(px(448.))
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
                                                .child(editor.clone()),
                                        )
                                        .child(
                                            div().flex().justify_end().child(
                                                div()
                                                    .id("save-format")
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
                                                        dirty,
                                                        |button| {
                                                            button
                                                                .cursor_pointer()
                                                                .hover(|style| style.bg(colors.primary.opacity(0.9)))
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
                                                    .child(crate::i18n::t("Save", cx)),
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
        let content = match self.current() {
            Selection::Auto => self.render_auto(window, cx),
            Selection::Mine(_) => {
                self.ensure_section_editors(window, cx);
                self.render_form(window, cx)
            }
        };
        div()
            .relative()
            .size_full()
            .child(content)
            .when(!self.message.is_empty(), |view| {
                view.child(
                    div()
                        .absolute()
                        .bottom_2()
                        .left_6()
                        .text_xs()
                        .text_color(colors.destructive)
                        .child(self.message.clone()),
                )
            })
            .when_some(self.sharing.as_ref(), |view, (dialog, _)| {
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
        let create = || block_on(templates::create(&runtime).unwrap().receive()).unwrap();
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
        assert!(cx.update(|cx| crate::application::toasts::is_showing(SAVE_FAILED, cx)));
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
        let id = block_on(templates::create(&runtime).unwrap().receive()).unwrap();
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
        let id = block_on(templates::create(&runtime).unwrap().receive()).unwrap();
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
        cx.update(|cx| {
            use crate::product::account::{self, Account, Claims};
            let claims = Claims {
                entitlements: vec!["hyprnote_pro".into()],
                subscription_status: Some("active".into()),
                ..Claims::default()
            };
            account::set(
                Account {
                    claims: Some(claims),
                    ..Account::default()
                },
                cx,
            );
        });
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
            prompt(&templates::stored_format(&text, TemplatesView::default_format()).unwrap()),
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
        block_on(templates::create(&runtime).unwrap().receive()).unwrap();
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
        let id = block_on(templates::create(&runtime).unwrap().receive()).unwrap();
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
            |view, _, _| view.menu = Some(Menu::Sort),
            |view, _, _| view.menu = Some(Menu::Actions),
            |view, _, _| view.context = Some((Point::default(), "template".into())),
            |view, _, cx| view.open_picker(cx),
            |view, window, cx| view.share(window, cx),
        ];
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
