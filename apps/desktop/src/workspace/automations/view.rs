use std::{collections::HashMap, rc::Rc, sync::Arc};

use chrono::{DateTime, Utc};
use desktop_runtime::{CancellationToken, Reply, RuntimeHandle, ServiceError};
use futures::future::Either;
use gpui::{
    AnyElement, BoxShadow, Context, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hsla, KeyDownEvent, MouseButton, Pixels, Point, Render, ScrollHandle, SharedString,
    Stateful, Subscription, Transformation, Window, anchored, container_query, deferred, div, img,
    percentage, prelude::*, px, rgb, svg,
};

use super::{
    BRIEF_LEAD_OPTIONS, CRM_PROVIDERS, MarkdownOptions, SELECTABLE_CRM_PROVIDERS, STARTERS,
    Settings, StarterCommand, StarterId, Step, StepKind, StepType, Target, Trigger, Workflow,
    assets, encode_brief_config,
};
use crate::ui::a11y::Accessible;
use crate::{
    application::{STARTUP_FAILED_TOAST, toasts},
    contracts::ProductRoute,
    product::{
        account,
        cloud::resources::ResourceKind,
        controls,
        sharing::{
            resource_dialog::{ResourceDialogEvent, ResourceShareDialog},
            shared_library::SharedLibrary,
        },
    },
    ui::{
        components::{BUTTON_HEIGHT, Button, ButtonVariant as Variant, floating},
        input::{InputEvent, TextInput},
        theme::{Theme, is_dark, radius, theme},
    },
    workspace::{
        automation_runner::{AutomationClient, Choice, Connection, TargetList},
        catalog_icons,
        navigation::Route,
        resource_list as list,
    },
};

const STARTER_MENU: &str = "starter";

pub enum AutomationsEvent {
    Back,
    Product(ProductRoute),
    Navigate(Route),
}

impl EventEmitter<AutomationsEvent> for AutomationsView {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Selection {
    Starter(StarterId),
    Chat(Arc<str>),
    Workflow(Arc<str>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Menu {
    Actions,
    Trigger,
    AddStep,
    StepType(Arc<str>),
    DriveFormat(Arc<str>),
    Targets(Arc<str>),
    BriefLead(Arc<str>),
    BriefCrm(Arc<str>),
}

enum Load<T> {
    Loading,
    Ready(T),
    Failed,
}

#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Success,
    Error,
}

pub struct AutomationsView {
    runtime: RuntimeHandle,
    settings: Arc<Settings>,
    chats: Vec<super::ChatAutomation>,
    selection: Option<Selection>,
    search: Entity<TextInput>,
    menu: Option<Menu>,
    context: Option<(Point<Pixels>, Selection)>,
    menu_focus: list::MenuFocus,
    menu_scroll: ScrollHandle,
    show_preview: bool,
    pending: bool,
    client: Option<AutomationClient>,
    signed_in: bool,
    connections: Option<Load<Vec<Connection>>>,
    lookup_turn: Arc<tokio::sync::Mutex<()>>,
    opening: bool,
    targets: HashMap<TargetList, Load<Vec<Choice>>>,
    notion_turn: Arc<tokio::sync::Mutex<()>>,
    client_session: CancellationToken,
    notion_queries: HashMap<Arc<str>, (Entity<TextInput>, Subscription)>,
    filenames: HashMap<Arc<str>, (Entity<TextInput>, Subscription)>,
    sharing: Option<(Entity<ResourceShareDialog>, Subscription)>,
    shared_library: Entity<SharedLibrary>,
    list_scroll: ScrollHandle,
    details_scroll: ScrollHandle,
    add_step: FocusHandle,
    more: FocusHandle,
    menu_from_keyboard: bool,
    reveal: Option<FocusHandle>,
    created: Option<Arc<str>>,
    cancel: CancellationToken,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl AutomationsView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let placeholder = crate::i18n::t("Search automations...", cx);
        let search = cx.new(|cx| list::sidebar_input(placeholder, cx).label(placeholder));
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                this.context = None;
                cx.notify();
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let search_placeholder = crate::i18n::t("Search automations...", cx);
            this.search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder);
                input.set_label(search_placeholder);
                cx.notify();
            });
            let notion_placeholder = crate::i18n::t("Search pages shared with Anarlog…", cx);
            for (input, _) in this.notion_queries.values() {
                input.update(cx, |input, cx| {
                    input.set_placeholder(notion_placeholder);
                    input.set_label(notion_placeholder);
                    cx.notify();
                });
            }
            let filename = crate::i18n::t("Filename", cx);
            for (input, _) in this.filenames.values() {
                input.update(cx, |input, cx| {
                    input.set_label(filename);
                    cx.notify();
                });
            }
            cx.notify();
        });
        search.focus_handle(cx).tab_stop(true);
        let list_scroll = ScrollHandle::new();
        let shared_library = cx.new(|cx| {
            SharedLibrary::new(
                runtime.clone(),
                ResourceKind::Automation,
                search.clone(),
                list_scroll.clone(),
                cx,
            )
        });
        Self {
            runtime,
            settings: Arc::default(),
            chats: Vec::new(),
            selection: None,
            search,
            menu: None,
            context: None,
            menu_focus: list::MenuFocus::new(cx),
            menu_scroll: ScrollHandle::new(),
            show_preview: false,
            pending: false,
            client: None,
            signed_in: false,
            connections: None,
            lookup_turn: Arc::default(),
            opening: false,
            targets: HashMap::new(),
            notion_turn: Arc::default(),
            client_session: CancellationToken::new(),
            notion_queries: HashMap::new(),
            filenames: HashMap::new(),
            sharing: None,
            shared_library,
            list_scroll,
            details_scroll: ScrollHandle::new(),
            add_step: cx.focus_handle().tab_stop(true),
            more: cx.focus_handle().tab_stop(true),
            menu_from_keyboard: false,
            reveal: None,
            created: None,
            cancel: CancellationToken::new(),
            focus: cx.focus_handle(),
            _subscriptions: vec![subscription, locale_subscription],
        }
    }

    pub(crate) fn tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let composing = self
            .filenames
            .values()
            .chain(self.notion_queries.values())
            .map(|(input, _)| input)
            .chain([&self.search])
            .any(|input| {
                input.focus_handle(cx).is_focused(window) && input.read(cx).buffer.marked.is_some()
            });
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.sharing.is_some()
            || composing
        {
            return;
        }
        if modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        self.reveal = window.focused(cx);
        self.shared_library
            .update(cx, |library, cx| library.reveal_focused(window, cx));
        cx.stop_propagation();
        cx.notify();
    }

    fn stop(
        id: impl Into<ElementId>,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        window
            .use_keyed_state(id, cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone()
            .tab_stop(enabled)
    }

    fn revealed(
        &self,
        focus: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        self.reveal.as_ref().filter(|reveal| *reveal == focus)?;
        let view = cx.weak_entity();
        let scroll = list::scroll_into_view(self.details_scroll.clone(), move |cx| {
            let _ = view.update(cx, |this, cx| {
                this.reveal = None;
                cx.notify();
            });
        });
        Some(div().absolute().inset(px(-5.)).child(scroll))
    }

    fn tracked<E: InteractiveElement + ParentElement + Styled>(
        &self,
        control: E,
        focus: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> E {
        control
            .relative()
            .track_focus(focus)
            .children(self.revealed(focus, cx))
    }

    #[allow(clippy::too_many_arguments)]
    fn button(
        &self,
        id: impl Into<ElementId>,
        icon: Option<SharedString>,
        label: impl Into<SharedString>,
        variant: Variant,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Button {
        let id = id.into();
        let focus = Self::stop(id.clone(), enabled, window, cx);
        let button = button(id, icon, label, variant, enabled, theme(window));
        self.tracked(button, &focus, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn select_field(
        &self,
        id: impl Into<ElementId>,
        name: &'static str,
        value: SharedString,
        placeholder: bool,
        large: bool,
        menu: Option<Menu>,
        options: Option<Vec<SelectOption>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let colors = theme(window);
        let id = id.into();
        let enabled = menu.is_some();
        let focus = Self::stop(id.clone(), enabled, window, cx);
        let face = || select_value(value.clone(), placeholder, large, colors);
        let trigger = select_trigger(face().id(id.clone()), enabled, colors)
            .role(gpui::Role::ComboBox)
            .aria_label(name)
            .aria_value(value.clone())
            .a11y_disabled(!enabled)
            .when(large, |trigger| trigger.min_h(px(36.)));
        let trigger = self.tracked(trigger, &focus, cx);
        let trigger = match menu {
            Some(menu) => Self::menu_trigger(trigger, menu, cx),
            None => trigger,
        };
        self.connected(id, trigger, face(), name, options, window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn connected(
        &self,
        id: ElementId,
        trigger: Stateful<Div>,
        value: Div,
        name: &'static str,
        options: Option<Vec<SelectOption>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = ElementId::from((id, "menu"));
        let open = options.is_some();
        div()
            .relative()
            .w_full()
            .child(trigger.when(open, |trigger| trigger.opacity(0.)))
            .child(controls::measure_trigger(id.clone(), open, window, cx))
            .children(options.map(|options| self.select_menu(id, value, name, options, window, cx)))
    }

    fn share(
        &mut self,
        id: Arc<str>,
        title: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let runtime = self.runtime.clone();
        let dialog = cx.new(|cx| {
            ResourceShareDialog::new(runtime, ResourceKind::Automation, id, title, window, cx)
        });
        let subscription = cx.subscribe(&dialog, |this, _, event, cx| {
            this.sharing = None;
            if let ResourceDialogEvent::Navigate(route) = event {
                cx.emit(AutomationsEvent::Navigate(route.clone()));
            }
            cx.notify();
        });
        self.sharing = Some((dialog, subscription));
        cx.notify();
    }

    pub fn set_client(&mut self, client: Option<AutomationClient>, cx: &mut Context<Self>) {
        self.signed_in = client.is_some();
        self.client = client;
        self.connections = None;
        self.targets.clear();
        std::mem::take(&mut self.client_session).cancel();
        cx.notify();
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        list::watch(
            &self.runtime,
            super::SETTINGS_SQL,
            self.cancel.clone(),
            cx,
            |this, rows, cx| {
                match rows {
                    Ok(rows) => this.settings = Arc::new(Settings::decode(&rows)),
                    Err(error) => match crate::workspace::library_not_opened(&this.runtime, cx) {
                        Some(message) => {
                            if !toasts::is_showing(STARTUP_FAILED_TOAST, cx) {
                                this.toast(Tone::Error, message, cx)
                            }
                        }
                        None => {
                            this.toast(Tone::Error, crate::i18n::message_resolved(&error, cx), cx)
                        }
                    },
                }
                cx.notify();
            },
        );
        list::watch(
            &self.runtime,
            super::CHATS_SQL,
            self.cancel.clone(),
            cx,
            |this, rows, cx| {
                if let Ok(rows) = rows {
                    this.chats = super::decode_chats(&rows);
                }
                cx.notify();
            },
        );
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.details_scroll = ScrollHandle::new();
        self.menu = None;
        self.context = None;
        cx.notify();
    }

    fn current(&self) -> Option<Selection> {
        self.selection
            .clone()
            .or_else(|| self.settings.draft_template().map(Selection::Starter))
    }

    fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if self.current().as_ref() != Some(&selection) {
            self.show_preview = false;
            self.created = None;
        }
        self.selection = Some(selection.clone());
        self.menu = None;
        if let Selection::Chat(group) = &selection {
            let title = self
                .chats
                .iter()
                .find(|chat| &chat.id == group)
                .map(|chat| chat.title.trim().to_owned())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| crate::i18n::t("Untitled automation", cx).into());
            if !self
                .settings
                .workflows
                .iter()
                .any(|workflow| workflow.chat_group_id.as_ref() == Some(group))
            {
                let reply = super::ensure(
                    &self.runtime,
                    Workflow::empty(None, Some(group.clone()), &title),
                );
                self.write(reply, |_, _, _| {}, cx);
            }
        }
        cx.notify();
    }

    fn clear(&mut self, removed: &Selection) {
        if self.current().as_ref() == Some(removed) {
            self.selection = None;
            self.show_preview = false;
            self.details_scroll = ScrollHandle::new();
        }
    }

    fn billing_ready(cx: &gpui::App) -> bool {
        let account = account::current(cx);
        account.signed_in() && account.claims.is_some()
    }

    fn write<T: 'static>(
        &mut self,
        reply: desktop_runtime::Result<Reply<T>>,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.context = None;
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => then(this, value, cx),
                    Err(_) => this.toast(
                        Tone::Error,
                        crate::i18n::t_resolved("Could not update the automation", cx),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn toggle(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.menu.as_ref() == Some(&menu) {
            self.dismiss_menu(window, cx);
        } else {
            self.menu = Some(menu);
            self.menu_scroll = ScrollHandle::new();
            self.menu_focus.open(Self::dismiss_menu, window, cx);
        }
        cx.notify();
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let workflow = Workflow::empty(None, None, crate::i18n::t("Untitled automation", cx));
        let id = workflow.id.clone();
        let reply = super::save(&self.runtime, workflow);
        self.write(
            reply,
            move |this, _, cx| {
                this.select(Selection::Workflow(id.clone()), cx);
                this.created = Some(id);
            },
            cx,
        );
    }

    fn persist(&mut self, workflow: Workflow, cx: &mut Context<Self>) {
        let settings = Arc::make_mut(&mut self.settings);
        match settings
            .workflows
            .iter_mut()
            .find(|item| item.id == workflow.id)
        {
            Some(item) => *item = workflow.clone(),
            None => settings.workflows.insert(0, workflow.clone()),
        }
        self.pending = true;
        let reply = super::save(&self.runtime, workflow);
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                if result.is_err() {
                    this.toast(
                        Tone::Error,
                        crate::i18n::t_resolved("Could not update the automation", cx),
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
        self.menu = None;
        cx.notify();
    }

    fn edit_workflow(
        &mut self,
        id: &Arc<str>,
        change: impl FnOnce(&mut Workflow),
        cx: &mut Context<Self>,
    ) {
        let Some(mut workflow) = self.workflow_for(id) else {
            return;
        };
        change(&mut workflow);
        self.persist(workflow, cx);
    }

    fn edit_step(
        &mut self,
        workflow: &Arc<str>,
        step: &Arc<str>,
        change: impl FnOnce(&mut Step),
        cx: &mut Context<Self>,
    ) {
        let step = step.clone();
        self.edit_workflow(
            workflow,
            move |workflow| {
                if let Some(item) = workflow.steps.iter_mut().find(|item| item.id() == &step) {
                    change(item);
                }
            },
            cx,
        );
    }

    fn workflow_for(&self, id: &Arc<str>) -> Option<Workflow> {
        self.settings.workflow(id).cloned()
    }

    fn selected_workflow(&self, selection: &Selection, cx: &gpui::App) -> Option<Workflow> {
        let untitled = crate::i18n::t("Untitled automation", cx);
        match selection {
            Selection::Workflow(id) => Some(
                self.settings
                    .workflow(id)
                    .cloned()
                    .unwrap_or_else(|| Workflow::empty(Some(id.clone()), None, untitled)),
            ),
            Selection::Chat(group) => Some(
                self.settings
                    .workflows
                    .iter()
                    .find(|workflow| workflow.chat_group_id.as_ref() == Some(group))
                    .cloned()
                    .unwrap_or_else(|| Workflow::empty(None, Some(group.clone()), untitled)),
            ),
            Selection::Starter(_) => None,
        }
    }

    fn set_enabled(&mut self, workflow: Workflow, enabled: bool, cx: &mut Context<Self>) {
        if enabled && !account::is_pro(cx) {
            self.notify_pro(cx);
            return;
        }
        let mut workflow = workflow;
        workflow.enabled = enabled;
        self.persist(workflow, cx);
    }

    fn leave_toggle(&self, event: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending && event.is_keyboard() {
            self.more.focus(window, cx);
        }
    }

    fn delete(&mut self, selection: Selection, cx: &mut Context<Self>) {
        let reply = match &selection {
            Selection::Workflow(id) => super::delete(&self.runtime, Some(id.clone()), None),
            Selection::Chat(group) => super::delete(&self.runtime, None, Some(group.clone())),
            Selection::Starter(id) => {
                super::starter_command(&self.runtime, *id, StarterCommand::Remove)
            }
        };
        let message = match selection {
            Selection::Starter(_) => "Automation removed",
            _ => "Automation deleted",
        };
        self.write(
            reply,
            move |this, _, cx| {
                this.clear(&selection);
                this.toast(Tone::Success, crate::i18n::t_resolved(message, cx), cx);
            },
            cx,
        );
    }

    fn starter(&mut self, id: StarterId, command: StarterCommand, cx: &mut Context<Self>) {
        let success = match &command {
            StarterCommand::SaveDraft => Some("Automation draft saved"),
            StarterCommand::SetEnabled(true) => Some("Automation enabled"),
            StarterCommand::SetEnabled(false) => Some("Automation disabled"),
            _ => None,
        };
        let failure = match &command {
            StarterCommand::SaveDraft => "Could not save the automation draft",
            StarterCommand::SetTarget(_)
            | StarterCommand::SetBriefLead(_)
            | StarterCommand::SetBriefCrm(_) => "Could not save the automation setting",
            _ => "Could not update the automation",
        };
        match &command {
            StarterCommand::SetBriefLead(lead_minutes) => {
                let (_, current_crm) = self.settings.brief_starter_config();
                let encoded = encode_brief_config(*lead_minutes, current_crm.as_deref());
                Arc::make_mut(&mut self.settings).set_setting_value(
                    "automation_pre_meeting_brief_config",
                    serde_json::Value::String(encoded),
                );
            }
            StarterCommand::SetBriefCrm(crm_provider) => {
                let (current_lead, _) = self.settings.brief_starter_config();
                let encoded = encode_brief_config(current_lead, crm_provider.as_deref());
                Arc::make_mut(&mut self.settings).set_setting_value(
                    "automation_pre_meeting_brief_config",
                    serde_json::Value::String(encoded),
                );
            }
            StarterCommand::SetTarget(target) => {
                if let Some([_, key, _]) = id.keys() {
                    Arc::make_mut(&mut self.settings)
                        .set_setting_value(key, serde_json::Value::String(target.clone()));
                }
            }
            _ => {}
        }
        self.pending = true;
        self.menu = None;
        let reply = super::starter_command(&self.runtime, id, command);
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                match (result, success) {
                    (Ok(()), Some(message)) => {
                        this.toast(Tone::Success, crate::i18n::t_resolved(message, cx), cx)
                    }
                    (Ok(()), None) => {}
                    (Err(_), _) => {
                        this.toast(Tone::Error, crate::i18n::t_resolved(failure, cx), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_folder(&mut self, target: FolderTarget, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(crate::i18n::t("Choose export folder", cx).into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let path = path.to_string_lossy().into_owned();
            let _ = this.update(cx, |this, cx| match target {
                FolderTarget::Starter => this.starter(
                    StarterId::MarkdownExport,
                    StarterCommand::SetTarget(path),
                    cx,
                ),
                FolderTarget::Step(workflow, step) => this.edit_step(
                    &workflow,
                    &step,
                    |step| {
                        if let Step::Markdown { directory, .. } = step {
                            *directory = path;
                        }
                    },
                    cx,
                ),
            });
        })
        .detach();
    }

    fn connect(
        &mut self,
        integration: &'static str,
        connection: Option<Connection>,
        cx: &mut Context<Self>,
    ) {
        if self.opening {
            return;
        }
        let cloud = cx
            .try_global::<crate::product::sharing::SharingCloud>()
            .map(|cloud| cloud.0.clone())
            .filter(|_| self.client.is_some());
        let Some(cloud) = cloud else {
            let message = if !self.signed_in {
                crate::i18n::t_resolved("Sign in to continue", cx)
            } else {
                crate::i18n::t_resolved(crate::product::integrations::SETUP_ERROR, cx)
            };
            self.toast(Tone::Error, message, cx);
            return;
        };
        let action = if connection.is_some() {
            "reconnect"
        } else {
            "connect"
        };
        let job = cloud.open_integration(
            integration.into(),
            action,
            connection.map(|connection| connection.id.to_string()),
            None,
        );
        self.opening = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.opening = false;
                if let Err(error) = result
                    && !matches!(error, desktop_runtime::ServiceError::Cancelled)
                {
                    if crate::product::integrations::is_pro_required(&error) {
                        this.notify_pro(cx);
                    } else {
                        let message =
                            crate::product::integrations::setup_error_resolved(&error, cx);
                        this.toast(Tone::Error, message, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn refresh_connections(&mut self, cx: &mut Context<Self>) {
        self.connections = None;
        cx.notify();
    }

    fn request_connections(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if self.connections.is_some() {
            return;
        }
        self.connections = Some(Load::Loading);
        let (runtime, turn) = (self.runtime.clone(), self.lookup_turn.clone());
        let work = |client: AutomationClient| async move { client.connections().await };
        cx.spawn(async move |this, cx| {
            let result = client.lookup(runtime, turn, work).await;
            let _ = this.update(cx, |this, cx| {
                this.connections = Some(match result {
                    Ok(connections) => Load::Ready(connections),
                    Err(_) => Load::Failed,
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn request_targets(&mut self, kind: TargetList, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if self.targets.contains_key(&kind) {
            return;
        }
        self.targets.insert(kind.clone(), Load::Loading);
        let request = kind.clone();
        let work = |client: AutomationClient| async move { client.targets(request).await };
        let session = matches!(kind, TargetList::Notion(..)).then(|| self.client_session.clone());
        let reply = if let Some(session) = session.clone() {
            let (runtime, turn) = (self.runtime.clone(), self.notion_turn.clone());
            let still_signed_in = move || {
                if session.is_cancelled() {
                    Err(ServiceError::Cancelled)
                } else {
                    Ok(())
                }
            };
            Either::Left(async move {
                let _turn = turn.lock().await;
                still_signed_in()?;
                runtime
                    .abandonable_service(move |_| async move {
                        still_signed_in()?;
                        work(client).await
                    })?
                    .receive()
                    .await
            })
        } else {
            let (runtime, turn) = (self.runtime.clone(), self.lookup_turn.clone());
            Either::Right(client.lookup(runtime, turn, work))
        };
        cx.spawn(async move |this, cx| {
            let result = reply.await;
            if session.is_some_and(|session| session.is_cancelled()) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.targets.insert(
                    kind,
                    match result {
                        Ok(choices) => Load::Ready(choices),
                        Err(_) => Load::Failed,
                    },
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn toast(
        &mut self,
        tone: Tone,
        message: impl Into<crate::application::toasts::Localized>,
        cx: &mut Context<Self>,
    ) {
        match tone {
            Tone::Success => crate::application::toasts::localized_success(message, cx),
            Tone::Error => crate::application::toasts::localized_error(message, cx),
        }
    }

    fn notify_pro(&mut self, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        crate::product::account::plan_required_toast(
            move |_, cx| {
                let _ = view.update(cx, |_, cx| {
                    cx.emit(AutomationsEvent::Product(ProductRoute::Billing))
                });
            },
            cx,
        );
    }

    fn filename_input(
        &mut self,
        workflow: &Arc<str>,
        step: &Arc<str>,
        value: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        if let Some((input, _)) = self.filenames.get(step) {
            return input.clone();
        }
        let input = cx.new(|cx| {
            let mut input = TextInput::new("{date} {title}.md", cx)
                .inline()
                .label(crate::i18n::t("Filename", cx));
            input.set_text(value.into(), cx);
            input
        });
        input.focus_handle(cx).tab_stop(true);
        let (workflow, id) = (workflow.clone(), step.clone());
        let subscription = cx.subscribe(&input, move |this, input, event, cx| {
            if matches!(event, InputEvent::Changed) {
                let text = input.read(cx).buffer.text.clone();
                this.edit_step(
                    &workflow,
                    &id,
                    |step| {
                        if let Step::Markdown { options, .. } = step {
                            options
                                .get_or_insert_with(MarkdownOptions::default)
                                .filename = text;
                        }
                    },
                    cx,
                );
            }
        });
        self.filenames
            .insert(step.clone(), (input.clone(), subscription));
        input
    }

    fn notion_input(&mut self, key: &Arc<str>, cx: &mut Context<Self>) -> Entity<TextInput> {
        if let Some((input, _)) = self.notion_queries.get(key) {
            return input.clone();
        }
        let placeholder = crate::i18n::t("Search pages shared with Anarlog…", cx);
        let input = cx.new(|cx| TextInput::new(placeholder, cx).inline().label(placeholder));
        input.focus_handle(cx).tab_stop(true);
        let subscription = cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Submitted) {
                cx.notify();
                this.search_notion(cx);
            }
        });
        self.notion_queries
            .insert(key.clone(), (input.clone(), subscription));
        input
    }

    fn search_notion(&mut self, cx: &mut Context<Self>) {
        let Some(Load::Ready(connections)) = &self.connections else {
            return;
        };
        let Some(connection) = connections
            .iter()
            .find(|connection| connection.integration.as_ref() == "notion")
            .map(|connection| connection.id.clone())
        else {
            return;
        };
        let queries = self
            .notion_queries
            .values()
            .map(|(input, _)| input.read(cx).buffer.text.trim().to_owned())
            .collect::<Vec<_>>();
        for query in queries {
            let kind = TargetList::Notion(
                connection.clone(),
                (!query.is_empty()).then(|| query.into()),
            );
            if matches!(self.targets.get(&kind), Some(Load::Loading)) {
                continue;
            }
            self.targets.remove(&kind);
            self.request_targets(kind, cx);
        }
    }

    fn visible_items(&self, search: &str, cx: &gpui::App) -> Vec<Selection> {
        let search = search.trim();
        let query = search.to_lowercase();
        let matches = |text: &str| query.is_empty() || text.to_lowercase().contains(&query);
        let locale = crate::i18n::current_locale(cx);
        let with_workflow = self
            .settings
            .workflows
            .iter()
            .filter_map(|workflow| workflow.chat_group_id.clone())
            .collect::<Vec<_>>();
        STARTERS
            .iter()
            .filter(|starter| {
                [starter.title, starter.description]
                    .into_iter()
                    .flat_map(|text| [text, crate::i18n::t(text, cx)])
                    .any(|text| crate::i18n::label_contains(text, search, locale))
            })
            .map(|starter| Selection::Starter(starter.id))
            .chain(
                self.settings
                    .workflows
                    .iter()
                    .filter(|workflow| {
                        workflow.id.as_ref() != super::DRIVE_STARTER_ID && matches(&workflow.title)
                    })
                    .map(|workflow| Selection::Workflow(workflow.id.clone())),
            )
            .chain(
                self.chats
                    .iter()
                    .filter(|chat| !with_workflow.contains(&chat.id) && matches(&chat.title))
                    .map(|chat| Selection::Chat(chat.id.clone())),
            )
            .collect()
    }

    pub fn render_nav(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let search = self.search.read(cx).buffer.text.clone();
        let searching = !search.is_empty();
        let items = self.visible_items(&search, cx);
        let current = self.current();
        let starters = items
            .iter()
            .filter(|item| matches!(item, Selection::Starter(_)))
            .cloned()
            .collect::<Vec<_>>();
        let mine = items
            .iter()
            .filter(|item| !matches!(item, Selection::Starter(_)))
            .cloned()
            .collect::<Vec<_>>();
        let focused = self.search.focus_handle(cx).is_focused(window);
        let create = crate::i18n::t_resolved("Create", cx);
        let selected = |item: &Selection| match (&current, item) {
            (Some(Selection::Chat(group)), Selection::Workflow(id)) => self
                .settings
                .workflow(id)
                .is_some_and(|workflow| workflow.chat_group_id.as_ref() == Some(group)),
            (current, item) => current.as_ref() == Some(item),
        };
        let section = |title: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(list::section_label(title, colors))
        };
        list::menu_sidebar(div())
            .id("automations-nav")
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
                "automations-back",
                colors,
                cx.listener(|_, _, _, cx| cx.emit(AutomationsEvent::Back)),
                [
                    list::ghost_icon_button("automations-new", "PlusIcon", colors)
                        .a11y_button(create.text)
                        .a11y_language(create.locale)
                        .a11y_press_when_uncovered()
                        .tab_index(0)
                        .focus_visible(move |style| style.bg(colors.accent))
                        .on_click(cx.listener(|this, _, _, cx| this.create(cx)))
                        .into_any_element(),
                ],
                cx,
            ))
            .child(crate::i18n::locale_scope(
                "automations-search-locale",
                crate::i18n::t_resolved("Search automations...", cx).locale,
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
                    .id("automations-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .child(list::list_rows().map(|view| {
                        if items.is_empty() && self.shared_library.read(cx).has_matches(cx) {
                            view.child(self.shared_library.clone())
                        } else if items.is_empty() {
                            view.child(list::empty_list(
                                "ZapIcon",
                                if searching {
                                    crate::i18n::t("No automations found", cx)
                                } else {
                                    crate::i18n::t("No automations yet", cx)
                                },
                                colors,
                            ))
                        } else {
                            view.when(!starters.is_empty(), |view| {
                                view.child(
                                    section(crate::i18n::t("Get started", cx)).pb_2().children(
                                        starters.iter().map(|item| {
                                            self.list_item(item, selected(item), colors, window, cx)
                                        }),
                                    ),
                                )
                            })
                            .when(!mine.is_empty(), |view| {
                                view.child(section(crate::i18n::t("My automations", cx)).children(
                                    mine.iter().map(|item| {
                                        self.list_item(item, selected(item), colors, window, cx)
                                    }),
                                ))
                            })
                            .child(self.shared_library.clone())
                        }
                    })),
            )
            .when_some(self.context.clone(), |view, (position, item)| {
                let automations = crate::i18n::t_resolved("Automations", cx);
                view.child(list::drawn_menu(
                    div()
                        .id(&self.menu_focus.handle)
                        .aria_label(automations.text)
                        .a11y_language(automations.locale)
                        .track_focus(&self.menu_focus.handle)
                        .on_key_down(cx.listener(Self::menu_key)),
                    position,
                    Self::context_items(&item, cx),
                    self.menu_focus.selected,
                    colors,
                    cx.listener(move |this, index: &usize, window, cx| {
                        this.dismiss_menu(window, cx);
                        this.choose_context(item.clone(), *index, cx)
                    }),
                    cx.listener(|this, _: &(), window, cx| this.dismiss_menu(window, cx)),
                ))
            })
            .into_any_element()
    }

    fn list_item(
        &self,
        item: &Selection,
        selected: bool,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let violet: Hsla = rgb(0x8b5cf6).into();
        let (key, glyph, title, subtitle): (
            SharedString,
            AnyElement,
            SharedString,
            Option<SharedString>,
        ) = match item {
            Selection::Starter(id) => (
                format!("starter-{id:?}").into(),
                starter_icon(*id, 16., false, colors),
                crate::i18n::t_shared(super::starter(*id).title, cx),
                None,
            ),
            Selection::Workflow(id) => {
                let Some(workflow) = self.settings.workflow(id) else {
                    return div().into_any_element();
                };
                (
                    match &workflow.chat_group_id {
                        Some(group) => format!("chat-{group}"),
                        None => format!("workflow-{id}"),
                    }
                    .into(),
                    list::icon("ZapIcon", 16., violet).into_any_element(),
                    workflow.localized_display_title(cx).to_owned().into(),
                    Some(crate::i18n::t_shared(
                        if workflow.enabled { "Enabled" } else { "Draft" },
                        cx,
                    )),
                )
            }
            Selection::Chat(id) => {
                let Some(chat) = self.chats.iter().find(|chat| &chat.id == id) else {
                    return div().into_any_element();
                };
                (
                    format!("chat-{id}").into(),
                    list::icon("ZapIcon", 16., violet).into_any_element(),
                    chat.title.clone().into(),
                    relative(&chat.created_at).map(SharedString::from),
                )
            }
        };
        let (click, menu) = (item.clone(), item.clone());
        let label = match &subtitle {
            Some(subtitle) => SharedString::from(format!("{title}, {subtitle}")),
            None => title.clone(),
        };
        let focus = window
            .use_keyed_state(key.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let created = match item {
            Selection::Workflow(id) => match self
                .settings
                .workflow(id)
                .and_then(|workflow| workflow.chat_group_id.as_ref())
            {
                Some(group) => self.created.as_ref() == Some(group) && focus.is_focused(window),
                None => self.created.as_ref() == Some(id),
            },
            _ => false,
        };
        let revealed = created || self.reveal.as_ref() == Some(&focus);
        let view = cx.weak_entity();
        list::list_row(key, label, selected, subtitle.is_some(), colors)
            .relative()
            .px(px(7.))
            .when(subtitle.is_some(), |row| row.py(px(3.)))
            .border_1()
            .border_color(gpui::transparent_black())
            .track_focus(&focus)
            .focus_visible(move |style| style.border_color(colors.ring))
            .when(revealed, |row| {
                row.child(
                    div()
                        .absolute()
                        .inset(px(-5.))
                        .child(list::scroll_into_view(
                            self.list_scroll.clone(),
                            move |cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.reveal = None;
                                    this.created = None;
                                    cx.notify();
                                });
                            },
                        )),
                )
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    this.select(click.clone(), cx);
                    if !event.is_keyboard() {
                        this.focus.focus(window, cx);
                    } else if let Selection::Chat(group) = &click {
                        this.created = Some(group.clone());
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.select(menu.clone(), cx);
                    let items = Self::context_items(&menu, cx);
                    let chosen = menu.clone();
                    if !list::native_context_menu(
                        event.position,
                        &items,
                        window,
                        cx,
                        move |this, index, _, cx| this.choose_context(chosen, index, cx),
                    ) {
                        this.context = Some((event.position, menu.clone()));
                        this.menu_focus.open(Self::dismiss_menu, window, cx);
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph),
            )
            .child(list::row_label(title, subtitle, colors))
            .into_any_element()
    }

    fn context_items(item: &Selection, cx: &gpui::App) -> Vec<list::MenuItem> {
        let remove = if matches!(item, Selection::Starter(_)) {
            "Remove"
        } else {
            "Delete"
        };
        vec![
            list::MenuItem::new(crate::i18n::t("Edit", cx)),
            list::MenuItem::new(crate::i18n::t(remove, cx)).after_separator(),
        ]
    }

    fn dismiss_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.context = None;
        self.menu_focus.close(window, cx);
        cx.notify();
    }

    fn menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, item)) = self.context.clone() else {
            return;
        };
        let items = Self::context_items(&item, cx).len();
        if let Some(index) = self.menu_choice(event, items, window, cx) {
            self.choose_context(item, index, cx);
        }
    }

    fn menu_choice(
        &mut self,
        event: &KeyDownEvent,
        items: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let command = self.menu_focus.key(event, items, cx)?;
        self.dismiss_menu(window, cx);
        match command {
            list::MenuCommand::Dismiss => None,
            list::MenuCommand::Choose(index) => Some(index),
        }
    }

    fn menu_trigger(control: Stateful<Div>, menu: Menu, cx: &mut Context<Self>) -> Stateful<Div> {
        let clicked = menu.clone();
        control
            .capture_key_down(|event, window, _| {
                if event.is_held {
                    window.prevent_default();
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.menu_from_keyboard = false;
                    this.toggle(menu.clone(), window, cx)
                }),
            )
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.is_keyboard() {
                        this.menu_from_keyboard = true;
                        this.toggle(clicked.clone(), window, cx);
                    }
                }),
            )
    }

    fn choose_context(&mut self, item: Selection, index: usize, cx: &mut Context<Self>) {
        if index == 0 {
            self.select(item, cx);
        } else {
            self.delete(item, cx);
        }
        cx.notify();
    }

    fn render_overview(
        width: Pixels,
        colors: Theme,
        window: &Window,
        cx: &gpui::App,
    ) -> AnyElement {
        let column = column()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(page_title(
                        crate::i18n::t("Automations", cx),
                        width - px(48.),
                        window,
                    ))
                    .child(description(
                        crate::i18n::t(
                            "Automate what happens before, during, or after meetings based on the conditions you choose.",
                            cx,
                        ),
                        colors,
                    )),
            )
            .child(
                div()
                    .min_h(px(224.))
                    .px_6()
                    .py_10()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .rounded(radius::XL)
                    .border_1()
                    .border_dashed()
                    .corner_smoothing(0.)
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.2))
                    .child(
                        div()
                            .size(px(44.))
                            .rounded(radius::LG)
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.background)
                            .child(list::icon("ZapIcon", 20., colors.muted_foreground)),
                    )
                    .child(
                        div()
                            .mt_4()
                            .text_sm()
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(crate::i18n::t("No automation draft yet", cx)),
                    )
                    .child(
                        div()
                            .mt_1()
                            .max_w(px(384.))
                            .text_center()
                            .text_xs()
                            .line_height(px(19.5))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t(
                                "Choose a starter from the sidebar, or create a workflow and add steps like Zapier.",
                                cx,
                            )),
                    ),
            );
        scroll_area("automations-overview", None, column).into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn details(
        &self,
        icon: AnyElement,
        title: SharedString,
        description: Option<SharedString>,
        actions: Option<AnyElement>,
        menu: AnyElement,
        body: AnyElement,
        colors: Theme,
    ) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .min_h(px(48.))
                    .flex_shrink_0()
                    .flex()
                    .gap_2()
                    .py_2()
                    .pr_1()
                    .pl_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_3()
                            .child(
                                div()
                                    .flex_auto()
                                    .min_w_0()
                                    .min_h(BUTTON_HEIGHT)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .size(px(28.))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon),
                                    )
                                    .child(
                                        div()
                                            .id("automation-title")
                                            .min_w_0()
                                            .max_h(px(120.))
                                            .overflow_y_scroll()
                                            .text_sm()
                                            .line_height(px(20.))
                                            .font(crate::ui::theme::heading_font())
                                            .child(title),
                                    )
                                    .children(
                                        crate::platform::windows::title_bar_space()
                                            .map(|space| space.h_auto().self_stretch().mt(px(-8.))),
                                    ),
                            )
                            .children(actions),
                    )
                    .child(
                        div()
                            .h(BUTTON_HEIGHT)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .child(menu),
                    ),
            )
            .child(scroll_area(
                "automation-details",
                Some(&self.details_scroll),
                column()
                    .when_some(description, |view, text| {
                        view.child(description_text(text, colors))
                    })
                    .child(body),
            ))
            .into_any_element()
    }

    fn actions_menu(
        &self,
        label: &'static str,
        selection: Selection,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.menu == Some(Menu::Actions);
        let more = crate::i18n::t_resolved("More", cx);
        div()
            .relative()
            .child(
                Self::menu_trigger(
                    list::ghost_icon_button("automation-actions", "MoreHorizontalIcon", colors),
                    Menu::Actions,
                    cx,
                )
                .a11y_button(more.text)
                .a11y_language(more.locale)
                .aria_expanded(open)
                .track_focus(&self.more)
                .focus_visible(move |style| style.bg(colors.accent)),
            )
            .when(open, |view| {
                let chosen = selection.clone();
                view.child(
                    div().absolute().top(px(32.)).right_0().child(
                        deferred(
                            anchored()
                                .anchor(gpui::Anchor::TopRight)
                                .snap_to_window()
                                .child(
                                    floating::ring(colors)
                                        .min_w(px(128.))
                                        .id(&self.menu_focus.handle)
                                        .a11y_group(gpui::Role::Menu, more.text)
                                        .a11y_language(more.locale)
                                        .track_focus(&self.menu_focus.handle)
                                        .on_key_down(cx.listener(
                                            move |this, event: &KeyDownEvent, window, cx| {
                                                if this.menu_choice(event, 1, window, cx).is_some()
                                                {
                                                    this.delete(chosen.clone(), cx);
                                                }
                                            },
                                        ))
                                        .occlude()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .child(
                                            floating::menu(colors).child(
                                                list::menu_item(
                                                    "automation-delete",
                                                    label,
                                                    false,
                                                    false,
                                                    colors,
                                                )
                                                .when(self.menu_focus.selected.is_some(), |item| {
                                                    item.bg(colors.accent).aria_active_descendant()
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.dismiss_menu(window, cx);
                                                        this.delete(selection.clone(), cx)
                                                    },
                                                )),
                                            ),
                                        ),
                                ),
                        )
                        .with_priority(1),
                    ),
                )
            })
            .into_any_element()
    }

    fn select_menu(
        &self,
        id: ElementId,
        value: Div,
        label: &'static str,
        options: Vec<SelectOption>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let connection =
            controls::connection(id, controls::options_height(options.len()), window, cx);
        let options = Rc::new(options);
        let enabled = (0..options.len())
            .filter(|index| options[*index].enabled)
            .collect::<Vec<_>>();
        let highlighted = self
            .menu_focus
            .selected
            .and_then(|index| enabled.get(index).copied());
        let (view, choices) = (cx.weak_entity(), options.clone());
        let rows = options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let dismiss = cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                    this.dismiss_menu(window, cx)
                });
                let options = options.clone();
                div()
                    .id(ElementId::Name(option.key.clone()))
                    .a11y_option(option.label.clone(), option.selected)
                    .a11y_disabled(!option.enabled)
                    .relative()
                    .w_full()
                    .py(px(6.))
                    .pl_2()
                    .pr(px(36.))
                    .rounded(radius::FULL)
                    .text_sm()
                    .line_height(px(20.))
                    .whitespace_nowrap()
                    .when(
                        highlighted.map_or(option.selected, |row| row == index),
                        |item| item.bg(colors.accent),
                    )
                    .when(highlighted == Some(index), |item| {
                        item.aria_active_descendant()
                    })
                    .map(|item| {
                        if option.enabled {
                            item.cursor_pointer()
                                .hover(|style| style.bg(colors.accent))
                                .on_click(move |event, window, cx| {
                                    dismiss(event, window, cx);
                                    (options[index].on_select)(event, window, cx);
                                })
                        } else {
                            item.opacity(0.5)
                        }
                    })
                    .child(option.label.clone())
                    .when(option.selected, |item| {
                        item.child(
                            div()
                                .absolute()
                                .right(px(4.))
                                .top_0()
                                .bottom_0()
                                .flex()
                                .items_center()
                                .child(list::icon("CheckIcon", 16., colors.foreground)),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        let press = cx.listener(|this, _: &gpui::MouseDownEvent, window, cx| {
            this.dismiss_menu(window, cx);
            cx.stop_propagation();
        });
        let panel = controls::connected_panel(connection, value, None, &colors, press)
            .aria_label(label)
            .a11y_language(crate::i18n::t_resolved("Action", cx).locale)
            .track_focus(&self.menu_focus.handle)
            .on_key_down(move |event, window, cx| {
                let choice = view.update(cx, |this, cx| {
                    let choice = this.menu_choice(event, enabled.len(), window, cx);
                    if let Some(index) = this.menu_focus.selected.and_then(|row| enabled.get(row)) {
                        this.menu_scroll.scroll_to_item(*index);
                    }
                    choice
                });
                let chosen = choice.ok().flatten().and_then(|index| enabled.get(index));
                if let Some(index) = chosen {
                    (choices[*index].on_select)(&Default::default(), window, cx);
                    let focused = window.focused(cx);
                    let _ = view.update(cx, |this, _| {
                        if this.menu_from_keyboard {
                            this.reveal = focused;
                        }
                    });
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                controls::options_list("select-options", rows, &colors, cx)
                    .track_scroll(&self.menu_scroll),
            );
        controls::place(
            connection.placement(true),
            1,
            div().id(&self.menu_focus.handle).child(panel),
        )
        .into_any_element()
    }

    fn render_workflow(
        &mut self,
        selection: &Selection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let Some(workflow) = self.selected_workflow(selection, cx) else {
            return div().into_any_element();
        };
        let (title, description): (SharedString, Option<SharedString>) = match selection {
            Selection::Chat(group) => {
                let chat = self.chats.iter().find(|chat| &chat.id == group);
                let title = chat
                    .map(|chat| chat.title.trim().to_owned())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| workflow.localized_display_title(cx).to_owned());
                let created = chat
                    .and_then(|chat| relative(&chat.created_at))
                    .map(|created| {
                        crate::i18n::tf("Created {createdAt}", &[("createdAt", &created)], cx)
                            .into()
                    });
                (title.into(), created)
            }
            _ => (
                workflow.localized_display_title(cx).to_owned().into(),
                Some(crate::i18n::t_shared(
                    "Add a trigger and actions. Chat on the right can help you refine the workflow.",
                    cx,
                )),
            ),
        };
        let ready_billing = Self::billing_ready(cx);
        let pro = account::is_pro(cx);
        let enabled = workflow.enabled;
        let toggle = workflow.clone();
        let enable_disabled = !ready_billing || self.pending || (pro && !workflow.ready());
        let actions = div()
            .max_w_full()
            .ml_auto()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_2()
            .child(
                list::share_button("automation-share", colors, cx)
                    .tab_index(0)
                    .focus_visible(|style| style.bg(colors.accent).text_color(colors.foreground))
                    .on_click({
                        let (id, title): (Arc<str>, Arc<str>) = (
                            workflow.id.clone(),
                            workflow.localized_display_title(cx).into(),
                        );
                        cx.listener(move |this, _, window, cx| {
                            this.share(id.clone(), title.clone(), window, cx)
                        })
                    }),
            )
            .child(if enabled {
                button(
                    "automation-toggle",
                    None,
                    crate::i18n::t("Disable", cx),
                    Variant::Outline,
                    ready_billing && !self.pending,
                    colors,
                )
                .tab_index(0)
                .tab_stop(ready_billing && !self.pending)
                .on_click(cx.listener(move |this, event, window, cx| {
                    if Self::billing_ready(cx) && !this.pending {
                        this.set_enabled(toggle.clone(), false, cx);
                        this.leave_toggle(event, window, cx);
                    }
                }))
            } else {
                button(
                    "automation-toggle",
                    Some(catalog_icons::path("ZapIcon")),
                    crate::i18n::t("Save & enable", cx),
                    Variant::Primary,
                    !enable_disabled,
                    colors,
                )
                .tab_index(0)
                .tab_stop(!enable_disabled)
                .on_click(cx.listener(move |this, event, window, cx| {
                    if !enable_disabled {
                        this.set_enabled(toggle.clone(), true, cx);
                        this.leave_toggle(event, window, cx);
                    }
                }))
            })
            .into_any_element();
        let menu = self.actions_menu(
            crate::i18n::t("Delete automation", cx),
            selection.clone(),
            colors,
            cx,
        );
        let body = self.render_builder(&workflow, window, cx);
        self.details(
            list::icon("ZapIcon", 16., rgb(0x8b5cf6).into()).into_any_element(),
            title,
            description,
            Some(actions),
            menu,
            body,
            colors,
        )
    }

    fn render_builder(
        &mut self,
        workflow: &Workflow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let id = workflow.id.clone();
        let requires_summary = workflow.requires_summary();
        let trigger_open = self.menu == Some(Menu::Trigger);
        let trigger_id = id.clone();
        let trigger_select = div()
            .relative()
            .w_full()
            .max_w(px(320.))
            .child(self.select_field(
                "workflow-trigger",
                crate::i18n::t("Trigger", cx),
                crate::i18n::t_shared(workflow.trigger.label(), cx),
                false,
                false,
                Some(Menu::Trigger),
                trigger_open.then(|| {
                    let has_brief = workflow
                        .steps
                        .iter()
                        .any(|step| step.kind() == StepType::PreMeetingBrief);
                    let has_post_meeting = workflow
                        .steps
                        .iter()
                        .any(|step| step.kind() != StepType::PreMeetingBrief);
                    [
                        Trigger::BeforeMeeting,
                        Trigger::NoteEnhanced,
                        Trigger::MeetingCompleted,
                    ]
                    .into_iter()
                    .map(|trigger| {
                        let id = trigger_id.clone();
                        SelectOption {
                            key: trigger.key().into(),
                            label: crate::i18n::t_shared(trigger.label(), cx),
                            selected: workflow.trigger == trigger,
                            enabled: match trigger {
                                Trigger::BeforeMeeting => !has_post_meeting,
                                Trigger::NoteEnhanced => !has_brief,
                                Trigger::MeetingCompleted => !requires_summary && !has_brief,
                            },
                            on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                this.edit_workflow(&id, |workflow| workflow.trigger = trigger, cx)
                            })),
                        }
                    })
                    .collect()
                }),
                window,
                cx,
            ));
        let mut cards = vec![workflow_card(
            WorkflowCardKind::Trigger,
            crate::i18n::t_shared("When this happens", cx),
            crate::i18n::t("Trigger", cx),
            true,
            None,
            trigger_select.into_any_element(),
            colors,
            cx,
        )];
        for (index, step) in workflow.steps.iter().enumerate() {
            let remove = {
                let (id, step_id) = (id.clone(), step.id().clone());
                let last = index + 1 == workflow.steps.len();
                let name = crate::i18n::t(step.kind().short_label(), cx);
                let label = crate::i18n::tf("Remove {0}", &[("0", name)], cx);
                let (focus, action) = window.with_id(index, |window| {
                    (
                        Self::stop("remove-step", true, window, cx),
                        Self::stop("step-type", true, window, cx),
                    )
                });
                let next = if last { self.add_step.clone() } else { action };
                self.tracked(
                    button_ghost_icon("remove-step", colors).a11y_button(label),
                    &focus,
                    cx,
                )
                .on_click(cx.listener(
                    move |this, event: &gpui::ClickEvent, window, cx| {
                        let step = step_id.clone();
                        next.focus(window, cx);
                        if event.is_keyboard() {
                            this.reveal = window.focused(cx);
                        }
                        this.edit_workflow(
                            &id,
                            |workflow| workflow.steps.retain(|item| item.id() != &step),
                            cx,
                        )
                    },
                ))
            };
            let content =
                window.with_id(index, |window| self.render_step(workflow, step, window, cx));
            cards.push(
                div()
                    .id(index)
                    .child(arrow(colors))
                    .child(workflow_card(
                        WorkflowCardKind::Action,
                        format!("Then {}", index + 1).into(),
                        crate::i18n::t("Action", cx),
                        step.ready(),
                        Some(remove.into_any_element()),
                        content,
                        colors,
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        cards.push(arrow(colors));
        cards.push(self.render_add_step(workflow, colors, window, cx));
        div()
            .rounded(radius::XL)
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.background)
            .child(
                div()
                    .px_5()
                    .py_4()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font(crate::ui::theme::heading_font())
                                    .child(crate::i18n::t("Workflow", cx)),
                            )
                            .child(badge(
                                crate::i18n::t(
                                    if workflow.enabled { "Enabled" } else { "Draft" },
                                    cx,
                                ),
                                false,
                                colors,
                            )),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t(
                                "Add a trigger, then stack actions like Zapier.",
                                cx,
                            )),
                    ),
            )
            .child(div().p_5().flex().flex_col().gap_2().children(cards))
            .child(
                div()
                    .px_5()
                    .py_4()
                    .border_t_1()
                    .border_color(colors.border)
                    .when(!workflow.ready(), |view| {
                        view.child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t(
                                    "Add at least one configured action before enabling.",
                                    cx,
                                )),
                        )
                    })
                    .children(last_run_line(workflow.last_run.as_ref(), colors, cx)),
            )
            .into_any_element()
    }

    fn render_add_step(
        &self,
        workflow: &Workflow,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.menu == Some(Menu::AddStep);
        let id = workflow.id.clone();
        let before_meeting = workflow.trigger == Trigger::BeforeMeeting;
        let note_enhanced = workflow.trigger == Trigger::NoteEnhanced;
        let add_step = crate::i18n::t_resolved("Add step", cx);
        let face = || {
            div()
                .px_3()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(list::icon("PlusIcon", 12., colors.muted_foreground))
                        .child(div().min_w_0().child(add_step.text)),
                )
                .child(caret(colors))
        };
        let trigger = select_trigger(face().id("add-step"), true, colors)
            .a11y_button(add_step.text)
            .a11y_language(add_step.locale);
        let trigger = self.tracked(trigger, &self.add_step, cx);
        let trigger = Self::menu_trigger(trigger, Menu::AddStep, cx);
        div()
            .p_4()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .rounded(radius::LG)
            .border_1()
            .border_dashed()
            .corner_smoothing(0.)
            .border_color(colors.border)
            .bg(colors.muted.opacity(0.2))
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(crate::i18n::t("Add an action", cx)),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t(
                                "Stack another destination. Steps run top to bottom.",
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .relative()
                    .w(px(176.))
                    .max_w_full()
                    .child(self.connected(
                        "add-step".into(),
                        trigger,
                        face(),
                        add_step.text,
                        open.then(|| {
                            StepType::ALL
                                .into_iter()
                                .map(|kind| {
                                    let id = id.clone();
                                    SelectOption {
                                        key: format!("{kind:?}").into(),
                                        label: crate::i18n::t_shared(kind.short_label(), cx),
                                        selected: false,
                                        enabled: match kind {
                                            StepType::PreMeetingBrief => before_meeting,
                                            StepType::Drive | StepType::CrmUpdate => note_enhanced,
                                            _ => !before_meeting,
                                        },
                                        on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                            this.edit_workflow(
                                                &id,
                                                |workflow| workflow.steps.push(Step::new(kind)),
                                                cx,
                                            )
                                        })),
                                    }
                                })
                                .collect()
                        }),
                        window,
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn render_step(
        &mut self,
        workflow: &Workflow,
        step: &Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (workflow_id, step_id) = (workflow.id.clone(), step.id().clone());
        let open = self.menu == Some(Menu::StepType(step_id.clone()));
        let before_meeting = workflow.trigger == Trigger::BeforeMeeting;
        let note_enhanced = workflow.trigger == Trigger::NoteEnhanced;
        let action = crate::i18n::t("Action", cx);
        let kind_select = div()
            .relative()
            .w_full()
            .max_w(px(320.))
            .child(self.select_field(
                "step-type",
                action,
                crate::i18n::t_shared(step.kind().label(), cx),
                false,
                false,
                Some(Menu::StepType(step_id.clone())),
                open.then(|| {
                    StepType::ALL
                        .into_iter()
                        .map(|kind| {
                            let (workflow_id, step_id) = (workflow_id.clone(), step_id.clone());
                            SelectOption {
                                key: format!("{kind:?}").into(),
                                label: crate::i18n::t_shared(kind.label(), cx),
                                selected: step.kind() == kind,
                                enabled: match kind {
                                    StepType::PreMeetingBrief => before_meeting,
                                    StepType::Drive | StepType::CrmUpdate => note_enhanced,
                                    _ => !before_meeting,
                                },
                                on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                    this.filenames.remove(&step_id);
                                    this.edit_step(
                                        &workflow_id,
                                        &step_id,
                                        |step| *step = Step::new(kind),
                                        cx,
                                    )
                                })),
                            }
                        })
                        .collect()
                }),
                window,
                cx,
            ));
        let config = self.render_step_config(Some(workflow), step, window, cx);
        div()
            .child(kind_select)
            .child(div().mt_3().child(config))
            .into_any_element()
    }

    fn render_step_config(
        &mut self,
        workflow: Option<&Workflow>,
        step: &Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let workflow_id = workflow.map(|workflow| workflow.id.clone());
        let step_id = step.id().clone();
        match step {
            Step::Brief {
                lead_minutes,
                crm_provider,
                ..
            } => self.brief_config(
                *lead_minutes,
                crm_provider.as_deref(),
                workflow_id,
                step_id,
                window,
                cx,
            ),
            Step::Markdown {
                directory, options, ..
            } => {
                let options = options.clone().unwrap_or_default();
                let target = match &workflow_id {
                    Some(workflow) => FolderTarget::Step(workflow.clone(), step_id.clone()),
                    None => FolderTarget::Starter,
                };
                let folder = self.folder_row(directory, target, window, cx);
                let Some(workflow_id) = workflow_id else {
                    return folder;
                };
                let filename = self.filename_input(&workflow_id, &step_id, &options.filename, cx);
                div()
                    .child(folder)
                    .child(self.markdown_options(
                        &workflow_id,
                        &step_id,
                        &options,
                        filename,
                        window,
                        cx,
                    ))
                    .into_any_element()
            }
            Step::Target {
                kind: StepType::CrmUpdate,
                target,
                ..
            } => self.crm_update_config(target.as_ref(), workflow_id, step_id, window, cx),
            Step::Target { kind, target, .. } => {
                self.target_config(*kind, target.as_ref(), workflow_id, step_id, window, cx)
            }
            Step::Drive { .. } => match workflow {
                Some(workflow) => {
                    let workflow = workflow.clone();
                    self.drive_config(&workflow, false, step, window, cx)
                }
                None => div().into_any_element(),
            },
        }
    }

    fn folder_row(
        &self,
        directory: &str,
        target: FolderTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let directory = directory.trim();
        config_row(
            crate::i18n::t("Export folder", cx),
            if directory.is_empty() {
                crate::i18n::t_shared("No folder selected yet.", cx)
            } else {
                directory.to_owned().into()
            },
            Some(
                self.button(
                    "choose-folder",
                    Some(assets::path("FolderOpenIcon").into()),
                    crate::i18n::t("Choose folder", cx),
                    Variant::Outline,
                    true,
                    window,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.choose_folder(target.clone(), cx)))
                .into_any_element(),
            ),
            theme(window),
        )
    }

    fn markdown_options(
        &self,
        workflow: &Arc<str>,
        step: &Arc<str>,
        options: &MarkdownOptions,
        filename: Entity<TextInput>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let filename_focus = filename.focus_handle(cx);
        let filename_focused = filename_focus.is_focused(window);
        let mut field = |label: &'static str,
                         checked: bool,
                         apply: fn(&mut MarkdownOptions, bool),
                         example: Option<Div>,
                         cx: &mut Context<Self>| {
            let (workflow, step) = (workflow.clone(), step.clone());
            let focus = Self::stop(label, true, window, cx);
            let name = crate::i18n::t(label, cx);
            self.tracked(div().id(label), &focus, cx)
                .a11y_checkbox(name, checked)
                .rounded(radius::SM)
                .focus_visible(|style| {
                    style.shadow(vec![
                        BoxShadow::new(px(0.), px(0.), colors.ring).spread_radius(px(3.)),
                        BoxShadow::new(px(0.), px(0.), colors.card).spread_radius(px(2.)),
                    ])
                })
                .max_w_full()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_xs()
                .line_height(px(16.))
                .cursor_pointer()
                .child(checkbox(checked, colors))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap_x(px(6.))
                        .child(div().min_w_0().child(name))
                        .children(example),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.edit_step(
                        &workflow,
                        &step,
                        |step| {
                            if let Step::Markdown { options, .. } = step {
                                apply(
                                    options.get_or_insert_with(MarkdownOptions::default),
                                    !checked,
                                );
                            }
                        },
                        cx,
                    )
                }))
        };
        let label = |text: &'static str| {
            div()
                .text_xs()
                .line_height(px(16.))
                .font_weight(crate::ui::theme::MEDIUM)
                .child(text)
        };
        let mono = crate::ui::theme::monospace_font(cx);
        let code = |text: &'static str| div().font_family(mono.clone()).child(text);
        div()
            .mt_4()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .child(label(crate::i18n::t("Include", cx)).mb_2())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_x_4()
                                    .gap_y_2()
                                    .child(field("Memo", options.memo, |o, v| o.memo = v, None, cx))
                                    .child(field(
                                        "Summary",
                                        options.summary,
                                        |o, v| o.summary = v,
                                        None,
                                        cx,
                                    ))
                                    .child(field(
                                        "Transcript",
                                        options.transcript,
                                        |o, v| o.transcript = v,
                                        None,
                                        cx,
                                    ))
                                    .child(field(
                                        "Collect action items",
                                        options.action_items,
                                        |o, v| o.action_items = v,
                                        None,
                                        cx,
                                    )),
                            )
                            .when(!options.has_content(), |view| {
                                view.child(
                                    div()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(colors.alert_foreground)
                                        .child(crate::i18n::t(
                                            "Choose at least one section to export.",
                                            cx,
                                        )),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label(crate::i18n::t("Filename", cx)))
                    .child(
                        div()
                            .relative()
                            .children(self.revealed(&filename_focus, cx))
                            .h(px(32.))
                            .w_full()
                            .px_3()
                            .rounded(radius::FULL)
                            .flex()
                            .items_center()
                            .border_1()
                            .border_color(if filename_focused {
                                colors.ring
                            } else {
                                colors.input
                            })
                            .shadow_xs()
                            .text_sm()
                            .child(filename),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t(
                                "Leave blank to use the meeting date and title.",
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_x_4()
                            .gap_y_1()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(
                                div()
                                    .max_w_full()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(code("{title}"))
                                    .child(
                                        div().min_w_0().child(crate::i18n::t("Session title", cx)),
                                    ),
                            )
                            .child(
                                div()
                                    .max_w_full()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(code("{date}"))
                                    .child(div().min_w_0().child(crate::i18n::t("Date", cx))),
                            ),
                    ),
            )
            .child(div().flex().flex_col().gap_2().child(field(
                "Include meeting ID",
                options.id_suffix,
                |o, v| o.id_suffix = v,
                Some(code("(a1b2c3d4)").text_color(colors.muted_foreground)),
                cx,
            )))
            .into_any_element()
    }

    fn gate(
        &mut self,
        integration: &'static str,
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Connection, AnyElement> {
        self.request_connections(cx);
        let connection = match &self.connections {
            Some(Load::Loading) => {
                return Err(div()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(theme(window).muted_foreground)
                    .child(crate::i18n::t("Checking connection…", cx))
                    .into_any_element());
            }
            Some(Load::Ready(connections)) => connections
                .iter()
                .find(|connection| connection.integration.as_ref() == integration)
                .cloned(),
            Some(Load::Failed) | None => None,
        };
        match connection {
            Some(connection) if !connection.reconnect => Ok(connection),
            connection => {
                let label = if connection.is_some() {
                    crate::i18n::tf("Reconnect {0}", &[("0", name)], cx)
                } else {
                    crate::i18n::tf("Connect {0}", &[("0", name)], cx)
                };
                Err(self
                    .button(
                        ElementId::Name(format!("connect-{integration}").into()),
                        None,
                        label,
                        Variant::Outline,
                        !self.opening,
                        window,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.connect(integration, connection.clone(), cx)
                    }))
                    .into_any_element())
            }
        }
    }

    fn brief_config(
        &mut self,
        lead_minutes: u32,
        crm_provider: Option<&str>,
        workflow: Option<Arc<str>>,
        step: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let menu_key: Arc<str> = workflow
            .as_ref()
            .map_or_else(|| STARTER_MENU.into(), |_| step.clone());
        let lead_open = self.menu == Some(Menu::BriefLead(menu_key.clone()));
        let crm_open = self.menu == Some(Menu::BriefCrm(menu_key.clone()));
        let apply_lead = Arc::new({
            let workflow = workflow.clone();
            let step = step.clone();
            move |this: &mut Self, next_lead: u32, cx: &mut Context<Self>| match &workflow {
                Some(workflow) => this.edit_step(
                    workflow,
                    &step,
                    |step| {
                        if let Step::Brief { lead_minutes, .. } = step {
                            *lead_minutes = next_lead;
                        }
                    },
                    cx,
                ),
                None => this.starter(
                    StarterId::PreMeetingBrief,
                    StarterCommand::SetBriefLead(next_lead),
                    cx,
                ),
            }
        });
        let apply_crm = Arc::new({
            let workflow = workflow.clone();
            let step = step.clone();
            move |this: &mut Self, next_crm: Option<String>, cx: &mut Context<Self>| match &workflow
            {
                Some(workflow) => this.edit_step(
                    workflow,
                    &step,
                    |step| {
                        if let Step::Brief { crm_provider, .. } = step {
                            *crm_provider = next_crm;
                        }
                    },
                    cx,
                ),
                None => this.starter(
                    StarterId::PreMeetingBrief,
                    StarterCommand::SetBriefCrm(next_crm),
                    cx,
                ),
            }
        });
        let current_crm = crm_provider.map(str::to_owned);
        let auto_crm_label = crate::i18n::t_shared("Connected CRMs (auto)", cx);
        let past_notes_label = crate::i18n::t_shared("Past notes only", cx);
        let crm_label: SharedString = match current_crm.as_deref() {
            Some("none") => past_notes_label.clone(),
            Some(id) => CRM_PROVIDERS
                .iter()
                .find(|(k, _)| *k == id)
                .map_or_else(|| auto_crm_label.clone(), |(_, name)| (*name).into()),
            None => auto_crm_label.clone(),
        };
        let lead_label: SharedString = crate::i18n::tf(
            "{0} minutes before start",
            &[("0", &lead_minutes.to_string())],
            cx,
        )
        .into();
        let when_label = crate::i18n::t("When to generate", cx);
        let crm_context_label = crate::i18n::t("CRM context", cx);

        let lead_select =
            div()
                .relative()
                .w(px(208.))
                .max_w_full()
                .child(self.select_field(
                    ElementId::Name(format!("brief-lead-{menu_key}").into()),
                    when_label,
                    lead_label.clone(),
                    false,
                    false,
                    Some(Menu::BriefLead(menu_key.clone())),
                    lead_open.then(|| {
                        BRIEF_LEAD_OPTIONS
                            .into_iter()
                            .map(|minutes| {
                                let apply_lead = apply_lead.clone();
                                SelectOption {
                                    key: format!("lead-{minutes}").into(),
                                    label: crate::i18n::tf(
                                        "{0} minutes before start",
                                        &[("0", &minutes.to_string())],
                                        cx,
                                    )
                                    .into(),
                                    selected: lead_minutes == minutes,
                                    enabled: true,
                                    on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                        apply_lead(this, minutes, cx)
                                    })),
                                }
                            })
                            .collect()
                    }),
                    window,
                    cx,
                ))
                .into_any_element();

        let crm_select = div()
            .relative()
            .w(px(208.))
            .max_w_full()
            .child(self.select_field(
                ElementId::Name(format!("brief-crm-{menu_key}").into()),
                crm_context_label,
                crm_label.clone(),
                current_crm.as_deref() == Some("none"),
                false,
                Some(Menu::BriefCrm(menu_key.clone())),
                crm_open.then(|| {
                    let mut options = vec![
                        SelectOption {
                            key: "auto".into(),
                            label: auto_crm_label.clone(),
                            selected: current_crm.is_none(),
                            enabled: true,
                            on_select: Box::new(cx.listener({
                                let apply_crm = apply_crm.clone();
                                move |this, _, _, cx| apply_crm(this, None, cx)
                            })),
                        },
                        SelectOption {
                            key: "none".into(),
                            label: past_notes_label.clone(),
                            selected: current_crm.as_deref() == Some("none"),
                            enabled: true,
                            on_select: Box::new(cx.listener({
                                let apply_crm = apply_crm.clone();
                                move |this, _, _, cx| apply_crm(this, Some("none".to_owned()), cx)
                            })),
                        },
                    ];
                    for (id, name) in SELECTABLE_CRM_PROVIDERS {
                        let apply_crm = apply_crm.clone();
                        options.push(SelectOption {
                            key: id.into(),
                            label: name.into(),
                            selected: current_crm.as_deref() == Some(id),
                            enabled: true,
                            on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                apply_crm(this, Some(id.to_owned()), cx)
                            })),
                        });
                    }
                    options
                }),
                window,
                cx,
            ))
            .into_any_element();

        let crm_gate = current_crm.as_deref().and_then(|provider_id| {
            CRM_PROVIDERS
                .iter()
                .find(|(id, _)| *id == provider_id)
                .map(|(id, name)| match self.gate(id, name, window, cx) {
                    Err(btn) => btn,
                    Ok(connection) => self
                        .button(
                            ElementId::Name(format!("reconnect-{id}").into()),
                            None,
                            crate::i18n::tf("Reconnect {0}", &[("0", name)], cx),
                            Variant::Link,
                            !self.opening,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect(id, Some(connection.clone()), cx)
                        }))
                        .into_any_element(),
                })
        });

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(config_row(
                when_label,
                lead_label,
                Some(lead_select),
                colors,
            ))
            .child(config_row(
                crm_context_label,
                crm_label,
                Some(crm_select),
                colors,
            ))
            .when_some(crm_gate, |view, gate| {
                view.child(div().flex().justify_end().child(gate))
            })
            .into_any_element()
    }

    fn crm_update_config(
        &mut self,
        selected: Option<&Target>,
        workflow: Option<Arc<str>>,
        step: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let menu_key: Arc<str> = workflow
            .as_ref()
            .map_or_else(|| STARTER_MENU.into(), |_| step.clone());
        let open = self.menu == Some(Menu::Targets(menu_key.clone()));
        let valid_selected = selected.filter(|target| {
            CRM_PROVIDERS
                .iter()
                .any(|(id, _)| *id == target.id.as_ref())
        });
        let value: SharedString = valid_selected
            .map(|target| target.name.clone().into())
            .unwrap_or_else(|| crate::i18n::t_shared("No CRM selected yet.", cx));
        let choose_crm = crate::i18n::t("Choose a CRM", cx);
        let apply = Arc::new({
            let workflow = workflow.clone();
            let step = step.clone();
            move |this: &mut Self, target: Target, cx: &mut Context<Self>| match &workflow {
                Some(workflow) => this.edit_step(
                    workflow,
                    &step,
                    |step| {
                        if let Step::Target {
                            target: current, ..
                        } = step
                        {
                            *current = Some(target);
                        }
                    },
                    cx,
                ),
                None => {
                    let stored =
                        serde_json::json!({"id": target.id, "name": target.name}).to_string();
                    this.starter(StarterId::CrmUpdate, StarterCommand::SetTarget(stored), cx)
                }
            }
        });
        let picker = div()
            .relative()
            .w(px(208.))
            .max_w_full()
            .child(
                self.select_field(
                    ElementId::Name(format!("targets-{menu_key}").into()),
                    choose_crm,
                    valid_selected
                        .map(|target| SharedString::from(target.name.to_string()))
                        .unwrap_or_else(|| choose_crm.into()),
                    valid_selected.is_none(),
                    false,
                    Some(Menu::Targets(menu_key.clone())),
                    open.then(|| {
                        SELECTABLE_CRM_PROVIDERS
                            .into_iter()
                            .map(|(id, name)| {
                                let apply = apply.clone();
                                let target = Target {
                                    id: id.into(),
                                    name: name.into(),
                                };
                                SelectOption {
                                    key: id.into(),
                                    label: name.into(),
                                    selected: valid_selected
                                        .is_some_and(|current| current.id.as_ref() == id),
                                    enabled: true,
                                    on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                        apply(this, target.clone(), cx)
                                    })),
                                }
                            })
                            .collect()
                    }),
                    window,
                    cx,
                ),
            )
            .into_any_element();

        let gate = valid_selected.and_then(|target| {
            CRM_PROVIDERS
                .iter()
                .find(|(id, _)| *id == target.id.as_ref())
                .map(|(id, name)| match self.gate(id, name, window, cx) {
                    Err(btn) => btn,
                    Ok(connection) => self
                        .button(
                            ElementId::Name(format!("reconnect-{id}").into()),
                            None,
                            crate::i18n::tf("Reconnect {0}", &[("0", name)], cx),
                            Variant::Link,
                            !self.opening,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect(id, Some(connection.clone()), cx)
                        }))
                        .into_any_element(),
                })
        });

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(config_row(
                crate::i18n::t("CRM", cx),
                value,
                Some(picker),
                colors,
            ))
            .when_some(gate, |view, gate| {
                view.child(div().flex().justify_end().child(gate))
            })
            .into_any_element()
    }

    fn target_config(
        &mut self,
        kind: StepType,
        selected: Option<&Target>,
        workflow: Option<Arc<str>>,
        step: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let (title, empty, integration, name) = match kind {
            StepType::Slack => (
                crate::i18n::t("Slack channel", cx),
                crate::i18n::t("No channel selected yet.", cx),
                "slack",
                "Slack",
            ),
            StepType::Linear => (
                crate::i18n::t("Linear team", cx),
                crate::i18n::t("No team selected yet.", cx),
                "linear",
                "Linear",
            ),
            _ => (
                crate::i18n::t("Notion page", cx),
                crate::i18n::t("No page selected yet.", cx),
                "notion",
                "Notion",
            ),
        };
        let value: SharedString = match (kind, selected) {
            (StepType::Slack, Some(target)) => format!("#{}", target.name).into(),
            (_, Some(target)) => target.name.clone().into(),
            (_, None) => empty.into(),
        };
        let gate = self.gate(integration, name, window, cx);
        let menu_key: Arc<str> = workflow
            .as_ref()
            .map_or_else(|| STARTER_MENU.into(), |_| step.clone());
        let apply = {
            let workflow = workflow.clone();
            let step = step.clone();
            move |this: &mut Self, target: Target, cx: &mut Context<Self>| match &workflow {
                Some(workflow) => this.edit_step(
                    workflow,
                    &step,
                    |step| {
                        if let Step::Target {
                            target: current, ..
                        } = step
                        {
                            *current = Some(target);
                        }
                    },
                    cx,
                ),
                None => {
                    let id = match kind {
                        StepType::Slack => StarterId::SlackRecap,
                        StepType::Linear => StarterId::LinearActionItems,
                        _ => StarterId::NotionProjectNotes,
                    };
                    let stored =
                        serde_json::json!({"id": target.id, "name": target.name}).to_string();
                    this.starter(id, StarterCommand::SetTarget(stored), cx)
                }
            }
        };
        let control = match gate {
            Err(element) if kind == StepType::Notion => {
                return div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(config_row(title, value, None, colors))
                    .child(div().flex().flex_col().child(element))
                    .into_any_element();
            }
            Err(element) => element,
            Ok(connection) if kind == StepType::Notion => {
                return self.notion_search(
                    &menu_key,
                    &connection,
                    selected,
                    title,
                    value,
                    apply,
                    window,
                    cx,
                );
            }
            Ok(connection) => {
                let list = match kind {
                    StepType::Slack => TargetList::Slack,
                    _ => TargetList::Linear(connection.id.clone()),
                };
                self.request_targets(list.clone(), cx);
                let choices = match self.targets.get(&list) {
                    Some(Load::Ready(choices)) => Some(choices.clone()),
                    _ => None,
                };
                let loading = matches!(self.targets.get(&list), Some(Load::Loading));
                let placeholder = crate::i18n::t(
                    match (kind, loading) {
                        (StepType::Slack, true) => "Loading channels…",
                        (StepType::Slack, false) => "Choose a channel",
                        (_, true) => "Loading teams…",
                        (_, false) => "Choose a team",
                    },
                    cx,
                );
                let open = self.menu == Some(Menu::Targets(menu_key.clone()));
                let label = selected.map(|target| SharedString::from(target.name.to_string()));
                let apply = Arc::new(apply);
                div()
                    .relative()
                    .w(px(208.))
                    .max_w_full()
                    .child(self.select_field(
                        ElementId::Name(format!("targets-{menu_key}").into()),
                        placeholder,
                        label.unwrap_or_else(|| placeholder.into()),
                        selected.is_none(),
                        false,
                        (!loading).then(|| Menu::Targets(menu_key.clone())),
                        open.then(|| {
                            choices
                                .unwrap_or_default()
                                .into_iter()
                                .map(|choice| {
                                    let apply = apply.clone();
                                    let target = Target {
                                        id: choice.id.clone(),
                                        name: choice.name.clone(),
                                    };
                                    SelectOption {
                                        key: choice.id.to_string().into(),
                                        label: if kind == StepType::Slack && !choice.private {
                                            format!("# {}", choice.name).into()
                                        } else {
                                            choice.name.to_string().into()
                                        },
                                        selected: selected
                                            .is_some_and(|current| current.id == choice.id),
                                        enabled: true,
                                        on_select: Box::new(cx.listener(move |this, _, _, cx| {
                                            apply(this, target.clone(), cx)
                                        })),
                                    }
                                })
                                .collect()
                        }),
                        window,
                        cx,
                    ))
                    .into_any_element()
            }
        };
        config_row(title, value, Some(control), colors)
    }

    #[allow(clippy::too_many_arguments)]
    fn notion_search(
        &mut self,
        key: &Arc<str>,
        connection: &Connection,
        selected: Option<&Target>,
        title: &'static str,
        value: SharedString,
        apply: impl Fn(&mut Self, Target, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let input = self.notion_input(key, cx);
        let input_focus = input.focus_handle(cx);
        let query = input.read(cx).buffer.text.trim().to_owned();
        let submitted = self
            .targets
            .iter()
            .find(|(kind, _)| matches!(kind, TargetList::Notion(id, q) if id == &connection.id && q.as_deref().unwrap_or("") == query))
            .map(|(_, load)| load);
        let fetching = matches!(submitted, Some(Load::Loading));
        let pages = match submitted {
            Some(Load::Ready(pages)) => Some(pages.clone()),
            _ => None,
        };
        let apply = Arc::new(apply);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(config_row(title, value, None, colors))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .relative()
                                    .children(self.revealed(&input_focus, cx))
                                    .h(px(32.))
                                    .flex_1()
                                    .min_w_0()
                                    .px_3()
                                    .rounded(radius::FULL)
                                    .flex()
                                    .items_center()
                                    .border_1()
                                    .border_color(if input_focus.is_focused(window) {
                                        colors.ring
                                    } else {
                                        colors.border
                                    })
                                    .bg(colors.accent.opacity(0.5))
                                    .text_xs()
                                    .child(input),
                            )
                            .child(
                                self.button(
                                    "notion-search",
                                    Some(if fetching {
                                        assets::path("LoaderCircleIcon").into()
                                    } else {
                                        catalog_icons::path("Search01Icon")
                                    }),
                                    crate::i18n::t("Search", cx),
                                    Variant::Outline,
                                    !fetching,
                                    window,
                                    cx,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !fetching {
                                        cx.notify();
                                        this.search_notion(cx);
                                    }
                                })),
                            ),
                    )
                    .map(|view| match pages {
                        Some(pages) if !pages.is_empty() => view.child(
                            div().flex().flex_col().gap_1().children(pages.into_iter().map(|page| {
                                let apply = apply.clone();
                                let target = Target {
                                    id: page.id.clone(),
                                    name: page.name.clone(),
                                };
                                let current = selected.is_some_and(|selected| selected.id == page.id);
                                let id = ElementId::Name(format!("notion-{}", page.id).into());
                                let focus = Self::stop(id.clone(), true, window, cx);
                                self.tracked(div().id(id), &focus, cx)
                                    .a11y_row(page.name.to_string(), current)
                                    .px(px(11.))
                                    .py(px(5.))
                                    .border_1()
                                    .border_color(gpui::transparent_black())
                                    .focus_visible(|style| style.border_color(colors.ring))
                                    .rounded(radius::FULL)
                                    .text_xs()
                                    .line_height(px(16.))
                                    .cursor_pointer()
                                    .map(|row| {
                                        if current {
                                            row.bg(colors.accent)
                                        } else {
                                            row.hover(|style| style.bg(colors.accent.opacity(0.5)))
                                        }
                                    })
                                    .child(page.name.to_string())
                                    .on_click(cx.listener(move |this, _, _, cx| apply(this, target.clone(), cx)))
                            })),
                        ),
                        Some(_) => view.child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t(
                                    "No pages found. Share the page with the Anarlog integration in Notion first.",
                                    cx,
                                )),
                        ),
                        None => view,
                    }),
            )
            .into_any_element()
    }

    fn drive_config(
        &mut self,
        workflow: &Workflow,
        starter: bool,
        step: &Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let Step::Drive {
            google_docs,
            connection_id,
            target,
            ..
        } = step
        else {
            return div().into_any_element();
        };
        let key: Arc<str> = if starter {
            STARTER_MENU.into()
        } else {
            step.id().clone()
        };
        let open = self.menu == Some(Menu::DriveFormat(key.clone()));
        let change = {
            let workflow = (!starter).then(|| workflow.id.clone());
            let step = step.clone();
            move |this: &mut Self, google: bool, cx: &mut Context<Self>| {
                let mut next = step.clone();
                if let Step::Drive { google_docs, .. } = &mut next {
                    *google_docs = google;
                }
                match &workflow {
                    Some(workflow) => {
                        let id = next.id().clone();
                        this.edit_step(workflow, &id, |step| *step = next, cx)
                    }
                    None => this.starter(
                        StarterId::GoogleDrive,
                        StarterCommand::ConfigureDrive(next),
                        cx,
                    ),
                }
            }
        };
        let change = Arc::new(change);
        let file_format = crate::i18n::t("File format", cx);
        let format = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .line_height(px(20.))
            .child(file_format)
            .child(div().relative().w_full().child(self.select_field(
                ElementId::Name(format!("drive-format-{key}").into()),
                file_format,
                crate::i18n::t_shared(
                    if *google_docs {
                        "Google Docs"
                    } else {
                        "Markdown (.md)"
                    },
                    cx,
                ),
                false,
                true,
                Some(Menu::DriveFormat(key.clone())),
                open.then(|| {
                    [(false, "Markdown (.md)"), (true, "Google Docs")]
                        .into_iter()
                        .map(|(google, label)| {
                            let change = change.clone();
                            SelectOption {
                                key: label.into(),
                                label: crate::i18n::t_shared(label, cx),
                                selected: *google_docs == google,
                                enabled: true,
                                on_select: Box::new(
                                    cx.listener(move |this, _, _, cx| change(this, google, cx)),
                                ),
                            }
                        })
                        .collect()
                }),
                window,
                cx,
            )));
        let gate = self.gate("google-drive", "Google Drive", window, cx);
        let picker = match gate {
            Err(element) => element,
            Ok(connection) => {
                let choose = crate::i18n::t("Choose Google Drive folder", cx);
                let folder = target
                    .as_ref()
                    .filter(|_| connection_id.as_str() == connection.id.as_ref())
                    .map(|target| target.name.to_string());
                let name = match &folder {
                    Some(folder) => format!("{choose}, {folder}"),
                    None => choose.into(),
                };
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .child(
                        self.button(
                            "drive-folder",
                            None,
                            folder.unwrap_or_else(|| choose.into()),
                            Variant::Outline,
                            true,
                            window,
                            cx,
                        )
                        .a11y_button(name)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toast(
                            Tone::Error,
                            crate::i18n::t_resolved(
                                "Choosing a Google Drive folder is not available in this app yet",
                                cx,
                            ),
                            cx,
                        )
                        })),
                    )
                    .child(
                        self.button(
                            "drive-reconnect",
                            None,
                            crate::i18n::t("Reconnect Google Drive", cx),
                            Variant::Link,
                            !self.opening,
                            window,
                            cx,
                        )
                        .on_click({
                            let connection = connection.clone();
                            cx.listener(move |this, _, _, cx| {
                                this.connect("google-drive", Some(connection.clone()), cx)
                            })
                        }),
                    )
                    .when(
                        !connection_id.is_empty()
                            && connection_id.as_str() != connection.id.as_ref(),
                        |view| {
                            view.child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(colors.alert_foreground)
                                    .child(crate::i18n::t(
                                        "Your Google account changed. Choose a folder again.",
                                        cx,
                                    )),
                            )
                        },
                    )
                    .into_any_element()
            }
        };
        let result = workflow.drive_result(step).map(|run| {
            let url = (run.success)
                .then(|| run.file_id.clone())
                .flatten()
                .map(|file| format!("https://drive.google.com/file/d/{file}/view"));
            div()
                .mt_2()
                .flex()
                .flex_col()
                .items_start()
                .gap_2()
                .text_xs()
                .map(|view| match url {
                    Some(url) => view.child(
                        self.button(
                            "drive-open",
                            None,
                            crate::i18n::t("Open exported file in Google Drive", cx),
                            Variant::Link,
                            true,
                            window,
                            cx,
                        )
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                    ),
                    None => view
                        .child(div().text_color(colors.alert_foreground).child(
                            if run.detail.is_empty() {
                                crate::i18n::t("Google Drive export did not finish.", cx).to_owned()
                            } else {
                                run.detail.to_string()
                            },
                        ))
                        .child(button(
                            "drive-retry",
                            None,
                            crate::i18n::t("Retry Google Drive export", cx),
                            Variant::Outline,
                            false,
                            colors,
                        )),
                })
        });
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .child(format)
            .when(*google_docs, |view| {
                view.child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(crate::i18n::t(
                            "Updating a note replaces the Google document's content, including edits made in Google Docs. Changing formats keeps previously exported files.",
                            cx,
                        )),
                )
            })
            .child(picker)
            .child(
                div()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t(
                        "Every note summarized after enabling this automation is saved here as one file with its summary and transcript in the selected format. Anarlog must be open.",
                        cx,
                    )),
            )
            .children(result)
            .into_any_element()
    }

    fn render_starter(
        &mut self,
        id: StarterId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let starter = super::starter(id);
        let enabled = self.settings.starter_enabled(id);
        let ready = self.settings.starter_ready(id);
        let billing = Self::billing_ready(cx);
        let pro = account::is_pro(cx);
        let pending = self.pending;
        let enable_blocked = !billing || pending || (pro && !ready);
        let header = div()
            .px_5()
            .py_4()
            .flex()
            .flex_wrap()
            .items_start()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(list::icon("ZapIcon", 17., colors.primary))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .line_height(px(20.))
                                            .font(crate::ui::theme::heading_font())
                                            .child(crate::i18n::t(starter.title, cx)),
                                    ),
                            )
                            .child(badge(
                                crate::i18n::t(if enabled { "Enabled" } else { "Draft" }, cx),
                                false,
                                colors,
                            )),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t("Steps run from top to bottom.", cx)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        self.button(
                            "starter-preview",
                            Some(assets::path("EyeIcon").into()),
                            crate::i18n::t(
                                if self.show_preview {
                                    "Hide preview"
                                } else {
                                    "Preview"
                                },
                                cx,
                            ),
                            Variant::Outline,
                            true,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_preview = !this.show_preview;
                            cx.notify();
                        })),
                    )
                    .child(button(
                        "starter-test",
                        Some(assets::path("PlayIcon").into()),
                        crate::i18n::t("Test", cx),
                        Variant::Outline,
                        false,
                        colors,
                    ))
                    .child(
                        self.button(
                            "starter-save",
                            Some(assets::path("FloppyDiskIcon").into()),
                            crate::i18n::t("Save draft", cx),
                            Variant::Primary,
                            billing && !pending,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !Self::billing_ready(cx) || this.pending {
                            } else if !account::is_pro(cx) {
                                this.notify_pro(cx);
                            } else {
                                this.starter(id, StarterCommand::SaveDraft, cx);
                            }
                        })),
                    )
                    .child(if enabled {
                        self.button(
                            "starter-toggle",
                            None,
                            crate::i18n::t("Disable", cx),
                            Variant::Outline,
                            billing && !pending,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(
                            move |this, event, window, cx| {
                                if Self::billing_ready(cx) && !this.pending {
                                    this.starter(id, StarterCommand::SetEnabled(false), cx);
                                    this.leave_toggle(event, window, cx);
                                }
                            },
                        ))
                    } else {
                        self.button(
                            "starter-toggle",
                            Some(catalog_icons::path("ZapIcon")),
                            crate::i18n::t("Save & enable", cx),
                            Variant::Primary,
                            !enable_blocked,
                            window,
                            cx,
                        )
                        .on_click(cx.listener(
                            move |this, event, window, cx| {
                                if enable_blocked {
                                } else if !account::is_pro(cx) {
                                    this.notify_pro(cx);
                                } else {
                                    this.starter(id, StarterCommand::SetEnabled(true), cx);
                                    this.leave_toggle(event, window, cx);
                                }
                            },
                        ))
                    }),
            );
        let mut steps = Vec::new();
        for (index, (kind, title, detail)) in starter.steps.iter().enumerate() {
            let (bg, fg) = step_colors(
                match kind {
                    StepKind::Trigger => WorkflowCardKind::Trigger,
                    StepKind::Ai => WorkflowCardKind::Ai,
                    StepKind::Action => WorkflowCardKind::Action,
                },
                window,
            );
            steps.push(
                div()
                    .p_4()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap_3()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .child(
                        div()
                            .mt(px(2.))
                            .size(px(28.))
                            .rounded(radius::LG)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .map(|badge| {
                                if *kind == StepKind::Ai {
                                    badge.child(list::icon("SparkleIcon", 13., fg))
                                } else {
                                    badge.child(format!("{}", index + 1))
                                }
                            }),
                    )
                    .child(
                        div()
                            .flex_grow_1()
                            .flex_basis(px(100.))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .line_height(px(20.))
                                            .font(crate::ui::theme::heading_font())
                                            .child(crate::i18n::t(title, cx)),
                                    )
                                    .child(badge(
                                        crate::i18n::t(
                                            match kind {
                                                StepKind::Ai => "AI step",
                                                StepKind::Trigger => "Trigger",
                                                StepKind::Action => "Action",
                                            },
                                            cx,
                                        ),
                                        true,
                                        colors,
                                    )),
                            )
                            .child(
                                div()
                                    .mt_1()
                                    .text_xs()
                                    .line_height(px(19.5))
                                    .text_color(colors.muted_foreground)
                                    .child(crate::i18n::t(detail, cx)),
                            ),
                    ),
            );
        }
        let count = steps.len();
        let steps = steps.into_iter().enumerate().map(|(index, card)| {
            div()
                .child(card)
                .when(index + 1 < count, |view| view.child(arrow(colors)))
        });
        let config = match id.keys() {
            None => {
                let workflow = self.settings.drive_starter();
                match workflow.steps.first().cloned() {
                    Some(step) => self.drive_config(&workflow, true, &step, window, cx),
                    None => div().into_any_element(),
                }
            }
            Some([_, target_key, _]) => {
                let raw = self.settings.text(target_key).to_owned();
                let step = match id {
                    StarterId::PreMeetingBrief => {
                        let (lead_minutes, crm_provider) = self.settings.brief_starter_config();
                        Step::Brief {
                            id: STARTER_MENU.into(),
                            lead_minutes,
                            crm_provider,
                        }
                    }
                    StarterId::MarkdownExport => Step::Markdown {
                        id: STARTER_MENU.into(),
                        directory: raw,
                        options: None,
                    },
                    _ => Step::Target {
                        id: STARTER_MENU.into(),
                        kind: match id {
                            StarterId::CrmUpdate => StepType::CrmUpdate,
                            StarterId::SlackRecap => StepType::Slack,
                            StarterId::LinearActionItems => StepType::Linear,
                            _ => StepType::Notion,
                        },
                        target: Target::parse_stored(&raw),
                    },
                };
                self.render_step_config(None, &step, window, cx)
            }
        };
        let last_run = self.settings.starter_last_run(id);
        let section = div()
            .rounded(radius::XL)
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.background)
            .child(header)
            .child(div().p_5().flex().flex_col().gap_2().children(steps))
            .child(
                div()
                    .px_5()
                    .py_4()
                    .border_t_1()
                    .border_color(colors.border)
                    .child(config)
                    .children(last_run_line(last_run.as_ref(), colors, cx)),
            )
            .when(self.show_preview, |view| {
                view.child(
                    div()
                        .px_5()
                        .py_4()
                        .border_t_1()
                        .border_color(colors.border)
                        .bg(colors.muted.opacity(0.35))
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap_3()
                                .child(
                                    svg()
                                        .path(assets::path("EyeIcon"))
                                        .mt(px(2.))
                                        .size(px(15.))
                                        .flex_shrink_0()
                                        .text_color(colors.muted_foreground),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .line_height(px(16.))
                                                .font(crate::ui::theme::heading_font())
                                                .child(crate::i18n::t("Expected output", cx)),
                                        )
                                        .child(
                                            div()
                                                .mt_1()
                                                .text_xs()
                                                .line_height(px(19.5))
                                                .text_color(colors.muted_foreground)
                                                .child(crate::i18n::t(starter.preview, cx)),
                                        ),
                                ),
                        ),
                )
            });
        let menu = self.actions_menu(
            crate::i18n::t("Remove automation", cx),
            Selection::Starter(id),
            colors,
            cx,
        );
        self.details(
            starter_icon(id, 16., true, colors),
            crate::i18n::t_shared(starter.title, cx),
            Some(crate::i18n::t_shared(starter.description, cx)),
            None,
            menu,
            section.into_any_element(),
            colors,
        )
    }
}

#[derive(Clone)]
enum FolderTarget {
    Starter,
    Step(Arc<str>, Arc<str>),
}

impl Drop for AutomationsView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for AutomationsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let current = self.current();
        let content = match &current {
            None => container_query(move |size, window, cx| {
                Self::render_overview(size.width, colors, window, cx)
            })
            .into_any_element(),
            Some(Selection::Starter(id)) => self.render_starter(*id, window, cx),
            Some(selection) => self.render_workflow(selection, window, cx),
        };
        list::menu_page(div(), cx)
            .id("automations")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::tab))
            .when(is_dark(window), |view| view.bg(colors.accent))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if this.menu.is_some() {
                        this.dismiss_menu(window, cx);
                    }
                }),
            )
            .child(crate::i18n::locale_scope(
                "automation-locale",
                crate::i18n::t_resolved("Action", cx).locale,
                content,
            ))
            .when(current.is_none(), |view| {
                view.children(crate::platform::windows::title_bar_strip(cx))
            })
            .when_some(self.sharing.as_ref(), |view, (dialog, _)| {
                view.child(list::modal(window, dialog.clone().into_any_element()))
            })
    }
}

fn scroll_area(id: &'static str, scroll: Option<&ScrollHandle>, column: Div) -> Div {
    div().flex_1().min_h_0().w_full().child(
        div()
            .id(id)
            .size_full()
            .overflow_y_scroll()
            .when_some(scroll, |area, scroll| area.track_scroll(scroll))
            .px_6()
            .pt_3()
            .pb_8()
            .child(column),
    )
}

fn column() -> Div {
    div()
        .mx_auto()
        .w_full()
        .max_w(px(1024.))
        .flex()
        .flex_col()
        .gap_6()
}

fn description(text: &'static str, colors: Theme) -> Div {
    description_text(text.into(), colors)
}

fn description_text(text: SharedString, colors: Theme) -> Div {
    div()
        .max_w(px(672.))
        .text_sm()
        .line_height(px(22.75))
        .text_color(colors.muted_foreground)
        .child(text)
}

fn starter_icon(id: StarterId, size: f32, header: bool, colors: Theme) -> AnyElement {
    let name = match id {
        StarterId::PreMeetingBrief => {
            return svg()
                .path(catalog_icons::path("SparkleIcon"))
                .size(px(size))
                .flex_shrink_0()
                .text_color(colors.primary)
                .into_any_element();
        }
        StarterId::CrmUpdate => {
            return svg()
                .path(catalog_icons::path("Briefcase01Icon"))
                .size(px(size))
                .flex_shrink_0()
                .text_color(colors.primary)
                .into_any_element();
        }
        StarterId::GoogleDrive => "google-drive",
        StarterId::SlackRecap => "slack-icon",
        StarterId::NotionProjectNotes => "notion-icon",
        StarterId::LinearActionItems => "linear-icon",
        StarterId::MarkdownExport => {
            let width = if header { size * 208. / 128. } else { size };
            return svg()
                .path(assets::path("MarkdownMark"))
                .w(px(width))
                .h(px(width * 128. / 208.))
                .flex_shrink_0()
                .text_color(colors.foreground)
                .into_any_element();
        }
    };
    img(SharedString::from(assets::path(name)))
        .size(px(size))
        .flex_shrink_0()
        .into_any_element()
}

fn button(
    id: impl Into<ElementId>,
    icon: Option<SharedString>,
    label: impl Into<SharedString>,
    variant: Variant,
    enabled: bool,
    colors: Theme,
) -> Button {
    let label = label.into();
    Button::new(id, variant, &colors)
        .a11y_button(label.clone())
        .a11y_disabled(!enabled)
        .h_auto()
        .min_h(BUTTON_HEIGHT)
        .max_w_full()
        .py(px(5.))
        .rounded(radius::WRAPPING_FIELD)
        .whitespace_normal()
        .when_some(icon, |button, icon| button.icon(icon, 14.))
        .child(div().min_w_0().text_center().child(label))
        .disabled(!enabled)
}

fn button_ghost_icon(id: &'static str, colors: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .ml_auto()
        .size(px(28.))
        .rounded(radius::FULL)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent))
        .focus_visible(|style| style.bg(colors.accent))
        .child(
            svg()
                .path(assets::path("TrashIcon"))
                .size(px(13.))
                .text_color(colors.muted_foreground),
        )
}

fn badge(label: &'static str, small: bool, colors: Theme) -> Div {
    div()
        .flex_shrink_0()
        .max_w_full()
        .px(px(if small { 7. } else { 9. }))
        .py(px(1.))
        .rounded(px(10.))
        .border_1()
        .border_color(colors.border)
        .text_xs()
        .line_height(px(16.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors.foreground)
        .child(label)
}

fn caret(colors: Theme) -> gpui::Svg {
    svg()
        .path(assets::path("ArrowDown01Icon"))
        .size(px(16.))
        .mr(px(-4.))
        .flex_shrink_0()
        .text_color(colors.foreground.opacity(0.5))
}

fn select_value(label: SharedString, placeholder: bool, large: bool, colors: Theme) -> Div {
    div()
        .px_3()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .line_height(px(16.))
        .when(large, |view| view.text_sm().line_height(px(20.)))
        .child(
            div()
                .min_w_0()
                .when(placeholder, |view| view.text_color(colors.muted_foreground))
                .child(label),
        )
        .child(caret(colors))
}

fn select_trigger(value: Stateful<Div>, enabled: bool, colors: Theme) -> Stateful<Div> {
    value
        .focus_visible(move |style| style.border_color(colors.ring))
        .min_h(px(32.))
        .w_full()
        .py(px(5.))
        .rounded(radius::WRAPPING_FIELD)
        .border_1()
        .border_color(colors.input)
        .shadow_xs()
        .map(|trigger| {
            if enabled {
                trigger.cursor_pointer()
            } else {
                trigger.opacity(0.5).cursor_not_allowed()
            }
        })
}

type Handler = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App)>;

struct SelectOption {
    key: SharedString,
    label: SharedString,
    selected: bool,
    enabled: bool,
    on_select: Handler,
}

fn page_title(title: &'static str, width: Pixels, window: &Window) -> Stateful<Div> {
    let font = crate::ui::theme::heading_font();
    let words_fit = title.split_whitespace().all(|word| {
        let run = gpui::TextRun {
            len: word.len(),
            font: font.clone(),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window
            .text_system()
            .shape_line(word.into(), px(28.), &[run], None);
        line.width <= width
    });
    let (size, line_height) = if words_fit { (28., 34.) } else { (20., 28.) };
    div()
        .id("automations-title")
        .a11y_heading(title, 1)
        .text_size(px(size))
        .line_height(px(line_height))
        .font(font)
        .child(title)
}

fn checkbox(checked: bool, colors: Theme) -> Div {
    div()
        .size(px(13.))
        .rounded(radius::SM)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .map(|box_| {
            if checked {
                box_.bg(colors.primary).child(list::icon(
                    "CheckIconBold",
                    11.,
                    colors.primary_foreground,
                ))
            } else {
                box_.border_1()
                    .border_color(rgb(0x767676))
                    .bg(colors.background)
            }
        })
}

fn config_row(
    title: &'static str,
    value: SharedString,
    control: Option<AnyElement>,
    colors: Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .mt_1()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(value),
                ),
        )
        .children(control)
        .into_any_element()
}

fn arrow(colors: Theme) -> AnyElement {
    div()
        .h(px(24.))
        .pl_6()
        .flex()
        .items_center()
        .child(
            svg()
                .path(assets::path("ArrowRight02Icon"))
                .size(px(13.))
                .with_transformation(Transformation::rotate(percentage(0.25)))
                .text_color(colors.muted_foreground),
        )
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq)]
enum WorkflowCardKind {
    Trigger,
    Ai,
    Action,
}

fn step_colors(kind: WorkflowCardKind, window: &Window) -> (Hsla, Hsla) {
    let dark = is_dark(window);
    let (light_bg, light_fg, dark_bg, dark_fg) = match kind {
        WorkflowCardKind::Ai => (0xede9fe, 0x6d28d9, 0x2e1065, 0xc4b5fd),
        WorkflowCardKind::Trigger => (0xfef3c7, 0xb45309, 0x451a03, 0xfcd34d),
        WorkflowCardKind::Action => (0xdbeafe, 0x1d4ed8, 0x172554, 0x93c5fd),
    };
    if dark {
        (rgb(dark_bg).into(), rgb(dark_fg).into())
    } else {
        (rgb(light_bg).into(), rgb(light_fg).into())
    }
}

#[allow(clippy::too_many_arguments)]
fn workflow_card(
    kind: WorkflowCardKind,
    title: SharedString,
    label: &'static str,
    ready: bool,
    remove: Option<AnyElement>,
    content: AnyElement,
    colors: Theme,
    cx: &gpui::App,
) -> AnyElement {
    let (bg, fg) = match kind {
        WorkflowCardKind::Trigger => (rgb(0xfef3c7), rgb(0xb45309)),
        _ => (rgb(0xdbeafe), rgb(0x1d4ed8)),
    };
    div()
        .p_4()
        .flex()
        .flex_wrap()
        .items_start()
        .gap_3()
        .rounded(radius::LG)
        .border_1()
        .border_color(colors.border)
        .bg(colors.card)
        .child(
            div()
                .mt(px(2.))
                .size(px(28.))
                .rounded(radius::LG)
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(bg)
                .text_color(fg)
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .child(if kind == WorkflowCardKind::Trigger {
                    "1"
                } else {
                    "+"
                }),
        )
        .child(
            div()
                .flex_grow_1()
                .flex_basis(px(100.))
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .text_sm()
                                .line_height(px(20.))
                                .font(crate::ui::theme::heading_font())
                                .child(title),
                        )
                        .child(badge(label, true, colors))
                        .when(!ready, |view| {
                            view.child(badge(crate::i18n::t("Needs setup", cx), true, colors))
                        })
                        .children(remove),
                )
                .child(div().mt_3().child(content)),
        )
        .into_any_element()
}

fn last_run_line(
    run: Option<&super::RunRecord>,
    colors: Theme,
    cx: &gpui::App,
) -> Option<AnyElement> {
    let run = run?;
    let when = relative(&run.at).unwrap_or_default();
    Some(
        div()
            .mt_3()
            .text_xs()
            .line_height(px(16.))
            .text_color(if run.success {
                colors.muted_foreground
            } else {
                colors.alert_foreground
            })
            .child(if run.success {
                crate::i18n::tf(
                    "Last run {relative}: {0}",
                    &[("relative", &when), ("0", run.detail.as_ref())],
                    cx,
                )
            } else {
                crate::i18n::tf(
                    "Last run failed {relative}: {0}",
                    &[("relative", &when), ("0", run.detail.as_ref())],
                    cx,
                )
            })
            .into_any_element(),
    )
}

fn relative(at: &str) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc);
    Some(crate::chat::state::distance_to_now(at, Utc::now()))
}
