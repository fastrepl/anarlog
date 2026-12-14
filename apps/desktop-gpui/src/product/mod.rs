pub mod account;
mod account_view;
pub mod assets;
pub mod catalog_remote;
pub mod cloud;
mod controls;
pub mod crm;
mod dictation_shortcut;
mod insights;
pub mod integrations;
pub mod local;
pub(crate) mod locale;
pub(crate) mod navigation;
pub mod onboarding;
mod pages;
mod preferences_view;
pub(crate) use preferences_view::GENERAL_SETTINGS_KEYS;
pub mod processing;
mod profile;
pub(crate) mod provider_catalog;
mod provider_models;
pub(crate) mod providers;
mod service_view;
pub mod services;
pub mod settings;
pub mod sharing;
mod surface_view;
pub mod ticket;
pub mod trial;

use std::sync::Arc;

use gpui::{
    Context, Div, Entity, EventEmitter, Focusable, KeyDownEvent, Render, SharedString,
    Subscription, Window, WindowAppearance, div, prelude::*, px,
};

use crate::{
    contracts::{LaneContext, ProductEvent, ProductRoute},
    ui::{
        components::{Button, ButtonVariant},
        input::{InputEvent, TextInput},
        theme::{Theme, radius, system_font, theme},
    },
    workspace::resource_list as workspace_list,
};

use crate::ui::a11y::Accessible;
use onboarding::OnboardingView;
use preferences_view::PreferencesView;
use services::{ProductServices, Scope, Surface, UnavailableServices};
use surface_view::SurfaceView;

#[derive(Clone, Debug)]
pub struct OpenWorkspaceSection(pub &'static str);

/// A press on Pro-gated content, answered with `useNotifyPlanRequired`'s toast.
pub struct PlanRequired;

/// A settings page's link to another settings page.
pub struct OpenSettingsPage(pub &'static str);

/// Settings' Restart for a downloaded update, which installs it like the tray's.
pub struct RestartToUpdate;

type ReferralState = Result<cloud::Referrals, String>;

pub struct ProductPane {
    pub context: LaneContext,
    pub route: ProductRoute,
    services: Arc<dyn ProductServices>,
    cloud: Option<cloud::CloudServices>,
    scope: Scope,
    search: Entity<TextInput>,
    preferences: Option<Entity<PreferencesView>>,
    preferences_root: Option<Entity<crate::i18n::LocalizedRoot<PreferencesView>>>,
    /// AI's transcription and summaries-and-chat providers, in that order.
    providers: Vec<Entity<providers::ProviderView>>,
    service: Option<Entity<SurfaceView>>,
    /// The Permissions surface shown at the end of Privacy and data.
    permissions: Option<(Entity<SurfaceView>, Subscription)>,
    /// The on-device models listed on AI's open tab.
    local_models: Option<(Entity<local::view::LocalSettingsView>, [Subscription; 2])>,
    /// AI's Add model dialog is open.
    add_model: bool,
    active: navigation::Page,
    ai_tab: navigation::AiTab,
    account_ui: account_view::AccountUi,
    profile: Option<(profile::ProfileKey, Entity<profile::ProfileCard>)>,
    onboarding: Option<Entity<OnboardingView>>,
    onboarding_root: Option<Entity<crate::i18n::LocalizedRoot<OnboardingView>>>,
    notice: String,
    insights: Option<(String, Entity<insights::InsightsView>)>,
    imports: Option<(Entity<local::imports_view::ImportsView>, Subscription)>,
    crm: Option<Entity<crm::CrmView>>,
    /// The signed-in account's referral summary: loading, failed, or loaded.
    referrals: Option<(Arc<str>, Option<ReferralState>)>,
    referral_copied: bool,
    last_pro_notice: Option<std::time::Instant>,
    _search_subscription: Subscription,
    _download_subscriptions: Vec<Subscription>,
    service_subscription: Option<Subscription>,
    settings_subscription: Option<Subscription>,
    plan_subscription: Option<Subscription>,
    surface_plan_subscription: Option<Subscription>,
    open_page_subscription: Option<Subscription>,
    restart_subscription: Option<Subscription>,
    scope_subscription: Option<Subscription>,
    _account_subscriptions: [Subscription; 2],
}

impl ProductPane {
    pub fn new(
        context: LaneContext,
        route: ProductRoute,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_services(
            context,
            route,
            Arc::new(UnavailableServices),
            None,
            Scope::default(),
            window,
            cx,
        )
    }

    pub fn with_services(
        context: LaneContext,
        route: ProductRoute,
        services: Arc<dyn ProductServices>,
        cloud: Option<cloud::CloudServices>,
        scope: Scope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Search settings...", cx), cx)
                .inline()
                .label("Search settings")
        });
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed | InputEvent::Rejected) {
                this.open_search_match(cx);
                cx.notify();
            }
        });
        let account_subscriptions = [
            cx.observe_global::<account::Account>(|_, cx| cx.notify()),
            cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
                let placeholder = crate::i18n::t("Search settings...", cx);
                this.search
                    .update(cx, |input, _| input.set_placeholder(placeholder));
                cx.notify();
            }),
        ];
        let providers: Vec<_> = cx
            .try_global::<crate::meeting::config::ProviderServices>()
            .cloned()
            .map(|services| {
                (0..2)
                    .map(|_| cx.new(|cx| providers::ProviderView::new(services.clone(), cx)))
                    .collect()
            })
            .unwrap_or_default();
        let download_subscriptions = providers
            .iter()
            .map(|view| {
                cx.subscribe(
                    view,
                    |this, view, providers::DownloadModel(model): &providers::DownloadModel, cx| {
                        this.download_model(view, model.clone(), cx)
                    },
                )
            })
            .collect();
        let mut this = Self {
            context,
            route: route.clone(),
            services,
            cloud,
            scope,
            search,
            preferences: None,
            preferences_root: None,
            providers,
            service: None,
            permissions: None,
            local_models: None,
            add_model: false,
            active: navigation::page("app"),
            ai_tab: navigation::AiTab::default(),
            account_ui: Default::default(),
            profile: None,
            onboarding: None,
            onboarding_root: None,
            notice: String::new(),
            insights: None,
            imports: None,
            crm: None,
            referrals: None,
            referral_copied: false,
            last_pro_notice: None,
            _search_subscription: subscription,
            _download_subscriptions: download_subscriptions,
            service_subscription: None,
            settings_subscription: None,
            plan_subscription: None,
            surface_plan_subscription: None,
            open_page_subscription: None,
            restart_subscription: None,
            scope_subscription: None,
            _account_subscriptions: account_subscriptions,
        };
        this.open_route(route, window, cx);
        this
    }

    #[cfg(test)]
    pub(crate) fn search(&self) -> &Entity<TextInput> {
        &self.search
    }

    pub fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.preferences = None;
            self.preferences_root = None;
            self.settings_subscription = None;
            self.scope = scope.clone();
            if let Some(service) = &self.service {
                service.update(cx, |service, cx| service.change_scope(scope, cx));
            } else {
                self.show_surface(None, cx);
            }
            cx.notify();
        }
    }

    pub fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some((_, card)) = &self.profile {
            card.update(cx, |card, cx| card.flush(cx));
        }
        if self.show_unsaved_provider(cx)
            || self
                .preferences
                .as_ref()
                .is_some_and(|view| view.read(cx).has_unsaved(cx))
            || self.surface_busy(cx)
        {
            self.notice =
                "Save or restore your edits and wait for pending work before leaving.".into();
            cx.notify();
            false
        } else {
            true
        }
    }

    pub fn open_route(&mut self, route: ProductRoute, window: &mut Window, cx: &mut Context<Self>) {
        self.route = route.clone();
        self.scope.session_id = match &route {
            ProductRoute::Share(id) | ProductRoute::Export(id) => Some(id.clone()),
            _ => None,
        };
        self.onboarding = None;
        self.onboarding_root = None;
        let (page, surface) = match route {
            ProductRoute::Settings => ("app", None),
            ProductRoute::Transcription => {
                self.set_ai_tab(navigation::AiTab::Transcription, cx);
                ("ai", None)
            }
            ProductRoute::Intelligence => {
                self.set_ai_tab(navigation::AiTab::Intelligence, cx);
                ("ai", None)
            }
            ProductRoute::Account => ("account", None),
            ProductRoute::Billing => ("account", None),
            ProductRoute::CloudSync => ("sync", Some(Surface::CloudSync)),
            ProductRoute::Permissions => ("privacy", None),
            ProductRoute::Share(_) => ("account", Some(Surface::Sharing)),
            ProductRoute::Export(_) => ("app", Some(Surface::Exports)),
            ProductRoute::Import => ("imports", None),
            ProductRoute::Models => {
                self.set_ai_tab(navigation::AiTab::Transcription, cx);
                ("ai", None)
            }
            ProductRoute::Integrations => ("developers", Some(Surface::Developers)),
            ProductRoute::Calendar => ("calendar", Some(Surface::Calendar)),
            ProductRoute::Onboarding => {
                let view = cx.new(|cx| {
                    OnboardingView::new(
                        self.services.clone(),
                        self.cloud.clone(),
                        self.context.runtime.clone(),
                        window,
                        cx,
                    )
                });
                self.service_subscription =
                    Some(cx.subscribe(&view, |_, _, event: &ProductEvent, cx| {
                        cx.emit(event.clone())
                    }));
                let root = cx.new(|cx| {
                    crate::i18n::LocalizedRoot::with_id("onboarding-locale-root", view.clone(), cx)
                });
                self.onboarding = Some(view);
                self.onboarding_root = Some(root);
                cx.notify();
                return;
            }
        };
        self.active = navigation::page(page);
        self.show_surface(surface, cx);
    }

    pub fn navigate_section(&mut self, section: &str, cx: &mut Context<Self>) {
        self.select_page(navigation::page(section), cx);
    }

    pub fn active_section(&self) -> &'static str {
        self.active.id
    }

    /// Drops a model list check that hasn't started once no model list is on screen.
    fn hide_model_lists(&mut self, cx: &mut Context<Self>) {
        for providers in &self.providers {
            providers.update(cx, |view, _| view.hide());
        }
    }

    /// No model list check starts while the main window is hidden or inactive.
    pub fn set_main_window_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        for providers in &self.providers {
            providers.update(cx, |view, _| view.set_window_hidden(hidden));
        }
    }

    pub fn cancel_shortcut_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(preferences) = &self.preferences {
            preferences.update(cx, |view, cx| view.cancel_shortcut_capture(cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn start_recording_shortcut_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(preferences) = &self.preferences {
            preferences.update(cx, |view, cx| {
                view.set_shortcut_capture(Some(preferences_view::ShortcutCapture::Recording), cx);
                cx.notify();
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_capturing_shortcut(&self, cx: &gpui::App) -> bool {
        self.preferences
            .as_ref()
            .is_some_and(|preferences| preferences.read(cx).shortcut_capture.is_some())
    }

    fn show_surface(&mut self, surface: Option<Surface>, cx: &mut Context<Self>) {
        if surface.is_some() || self.active.id != "ai" {
            self.hide_model_lists(cx);
        }
        if let Some(previous) = self.service.take() {
            previous.update(cx, |view, cx| view.suspend(cx));
        }
        if let Some((previous, _)) = self.permissions.take() {
            previous.update(cx, |view, cx| view.suspend(cx));
        }
        self.service_subscription = None;
        self.scope_subscription = None;
        if let Some(surface) = surface {
            if let Some(preferences) = &self.preferences {
                preferences.update(cx, |view, cx| view.suspend(cx));
            }
            let view = cx.new(|cx| {
                SurfaceView::new(
                    self.services.clone(),
                    self.cloud.clone(),
                    surface,
                    self.scope.clone(),
                    cx,
                )
            });
            self.service_subscription =
                Some(cx.subscribe(&view, |_, _, event: &ProductEvent, cx| {
                    cx.emit(event.clone())
                }));
            self.surface_plan_subscription =
                Some(cx.subscribe(&view, |this, _, _: &PlanRequired, cx| {
                    this.notify_plan_required(cx)
                }));
            self.scope_subscription = Some(cx.subscribe(&view, |this, _, scope: &Scope, cx| {
                this.scope = scope.clone();
                this.preferences = None;
                this.preferences_root = None;
                this.settings_subscription = None;
                cx.emit(scope.clone());
                cx.notify();
            }));
            self.service = Some(view);
        } else {
            if self.active.id == "ai" {
                let kinds = [
                    crate::meeting::config::ProviderKind::Stt,
                    crate::meeting::config::ProviderKind::Llm,
                ];
                for (providers, kind) in self.providers.iter().zip(kinds) {
                    providers.update(cx, |view, cx| {
                        view.select_kind(kind, cx);
                        view.refresh(cx);
                    });
                }
            }
            if self.preferences.is_none() {
                let storage_locations = self.services.storage_locations();
                let view = cx.new(|cx| {
                    PreferencesView::new(self.context.runtime.clone(), storage_locations, cx)
                });
                self.settings_subscription = Some(cx.subscribe(
                    &view,
                    |_, _, error: &desktop_runtime::ServiceError, cx| {
                        cx.emit(ProductEvent::Failed(error.clone()))
                    },
                ));
                self.plan_subscription =
                    Some(cx.subscribe(&view, |this, _, _: &PlanRequired, cx| {
                        this.notify_plan_required(cx)
                    }));
                self.open_page_subscription = Some(cx.subscribe(
                    &view,
                    |this, _, OpenSettingsPage(id): &OpenSettingsPage, cx| {
                        this.select_page(navigation::page(id), cx)
                    },
                ));
                self.restart_subscription =
                    Some(cx.subscribe(&view, |_, _, _: &RestartToUpdate, cx| {
                        cx.emit(RestartToUpdate)
                    }));
                let root = cx.new(|cx| {
                    crate::i18n::LocalizedRoot::with_id("settings-locale-root", view.clone(), cx)
                });
                self.preferences = Some(view);
                self.preferences_root = Some(root);
            }
            if let Some(view) = &self.preferences {
                view.update(cx, |view, cx| view.select(self.active.id, cx));
            }
            if self.active.id == "privacy" {
                let view = cx.new(|cx| {
                    SurfaceView::new(
                        self.services.clone(),
                        self.cloud.clone(),
                        Surface::Permissions,
                        self.scope.clone(),
                        cx,
                    )
                });
                let subscription = cx.subscribe(&view, |_, _, event: &ProductEvent, cx| {
                    cx.emit(event.clone())
                });
                self.permissions = Some((view, subscription));
            }
        }
        self.show_local_models(cx);
        self.notice.clear();
        cx.notify();
    }

    fn set_ai_tab(&mut self, tab: navigation::AiTab, cx: &mut Context<Self>) {
        if tab != self.ai_tab {
            self.drop_drafts(cx);
        }
        self.ai_tab = tab;
        if let Some((view, _)) = &self.local_models {
            view.update(cx, |view, cx| {
                view.show_models(tab == navigation::AiTab::Intelligence, cx)
            });
        }
        cx.notify();
    }

    /// The open AI tab's provider list.
    fn ai_providers(&self) -> Option<&Entity<providers::ProviderView>> {
        let index = navigation::AiTab::ALL
            .iter()
            .position(|tab| *tab == self.ai_tab)?;
        self.providers.get(index)
    }

    /// Drops the provider or on-device model being added on AI's open tab.
    fn drop_drafts(&mut self, cx: &mut Context<Self>) {
        self.add_model = false;
        if let Some(view) = self.ai_providers() {
            view.update(cx, |view, cx| view.drop_draft(cx));
        }
        if let Some((view, _)) = &self.local_models {
            view.update(cx, |view, cx| view.drop_model_draft(cx));
        }
    }

    /// Opens Add model, dropping anything added before that wasn't finished.
    fn open_add_model(&mut self, cx: &mut Context<Self>) {
        self.drop_drafts(cx);
        self.add_model = true;
        cx.notify();
    }

    /// Mounts the on-device models list while the AI page is open, and suspends it otherwise so
    /// it stops checking on downloads.
    fn show_local_models(&mut self, cx: &mut Context<Self>) {
        let shown = self.active.id == "ai" && self.service.is_none();
        if shown == self.local_models.is_some() {
            return;
        }
        self.add_model = false;
        if let Some((view, _)) = self.local_models.take() {
            view.update(cx, |view, _| view.suspend());
            return;
        }
        let language = self.ai_tab == navigation::AiTab::Intelligence;
        let view = cx.new(|cx| {
            let mut view = local::view::LocalSettingsView::new(
                self.services.clone(),
                Surface::Models,
                self.scope.clone(),
                cx,
            );
            view.show_models(language, cx);
            view
        });
        let subscriptions = [
            cx.subscribe(&view, |_, _, event: &ProductEvent, cx| {
                cx.emit(event.clone())
            }),
            // Use, Start and Delete can change the saved model, so the pickers reload.
            cx.subscribe(&view, |this, _, _: &local::view::ModelsChanged, cx| {
                for view in &this.providers {
                    view.update(cx, |view, cx| view.reload_saved(cx));
                }
            }),
        ];
        self.local_models = Some((view, subscriptions));
    }

    /// Downloads the on-device model picked in a transcription model menu, as Download on an
    /// on-device model does.
    fn download_model(
        &mut self,
        view: Entity<providers::ProviderView>,
        model: String,
        cx: &mut Context<Self>,
    ) {
        let reply = self.services.perform(
            Surface::Models,
            services::Request {
                scope: self.scope.clone(),
                generation: 0,
                cancel: Default::default(),
            },
            services::Mutation {
                operation: local::operation(
                    "download",
                    "Download",
                    services::Action::DownloadModel,
                    Some(&model),
                ),
                fields: Arc::from([]),
            },
        );
        cx.spawn(async move |_, cx| {
            if let Err(error) = reply.await {
                view.update(cx, |view, cx| {
                    view.download_failed(&model, error.to_string(), cx)
                });
            }
        })
        .detach();
    }

    /// Whether the open surface, or the Permissions section of Privacy and data, has edits or
    /// a request in flight.
    fn surface_busy(&self, cx: &gpui::App) -> bool {
        self.service
            .iter()
            .chain(self.permissions.as_ref().map(|(view, _)| view))
            .any(|view| view.read(cx).has_unsaved(cx))
            || self
                .local_models
                .as_ref()
                .is_some_and(|(view, _)| view.read(cx).has_unsaved())
    }

    /// Whether a provider has unsaved edits, opening its AI tab so they're on screen.
    fn show_unsaved_provider(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .providers
            .iter()
            .position(|view| view.read(cx).has_unsaved_besides_adding(cx))
        else {
            return false;
        };
        if self.active.id == "ai" {
            self.set_ai_tab(navigation::AiTab::ALL[index], cx);
        }
        true
    }

    fn select_page(&mut self, page: navigation::Page, cx: &mut Context<Self>) {
        if page != self.active {
            self.drop_drafts(cx);
        }
        if page != self.active && self.show_unsaved_provider(cx) {
            self.notice = "Save or restore provider edits before changing pages.".into();
            cx.notify();
            return;
        }
        if self.surface_busy(cx) {
            self.notice =
                "Finish the current operation or restore form edits before changing pages.".into();
            cx.notify();
            return;
        }
        // Insights and referrals reload on each visit, as shipping's queries do.
        self.insights = None;
        self.imports = None;
        self.crm = None;
        self.referrals = None;
        self.referral_copied = false;
        let surface = match page.id {
            "team" => Some(Surface::Teams),
            "sync" => Some(Surface::CloudSync),
            "developers" => Some(Surface::Developers),
            "changelog" => {
                cx.emit(OpenWorkspaceSection("changelog"));
                cx.notify();
                return;
            }
            _ if navigation::opens_workspace(page) => {
                cx.emit(OpenWorkspaceSection(page.id));
                cx.notify();
                return;
            }
            _ => None,
        };
        if page.id == "referrals" && self.active.id != "referrals" {
            crate::telemetry::track(
                "referral_page_viewed",
                &[("surface", serde_json::json!("desktop"))],
            );
        }
        self.active = page;
        self.show_surface(surface, cx);
        self.open_search_match(cx);
    }

    /// Shows the row the settings search names on the open page: AI's tab holding it, or the
    /// page's expanded Advanced group.
    fn open_search_match(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).buffer.text.clone();
        let page = self.active;
        let locale = crate::i18n::current_locale(cx);
        if page.id == "ai"
            && navigation::matches(page, &query, locale)
            && let Some(tab) = navigation::ai_tab(&query, locale)
        {
            self.set_ai_tab(tab, cx);
        }
        if !navigation::opens_advanced(page, &query, locale) {
            return;
        }
        if let Some(view) = &self.service {
            view.update(cx, |view, cx| view.open_advanced(cx));
        } else if let Some(view) = &self.preferences {
            view.update(cx, |view, cx| view.open_advanced(page.id, cx));
        }
    }
}

impl ProductPane {
    /// `useNotifyPlanRequired`: a six-second warning toast whose Upgrade opens checkout.
    /// Presses within 400 ms of the last one are ignored, like `PlanGate`.
    pub(crate) fn notify_plan_required(&mut self, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        if self
            .last_pro_notice
            .is_some_and(|last| now.duration_since(last).as_millis() < 400)
        {
            return;
        }
        self.last_pro_notice = Some(now);
        crate::telemetry::track(
            "paywall_viewed",
            &[
                ("entry_point", serde_json::json!("plan_gate")),
                ("feature", serde_json::json!("pro_plan")),
            ],
        );
        // The toast outlives the pane when Settings closes.
        account::plan_required_toast(
            |_, cx| {
                crate::telemetry::track(
                    "upgrade_clicked",
                    &[
                        ("target_plan", serde_json::json!("pro")),
                        ("period", serde_json::json!("monthly")),
                        ("source", serde_json::json!("feature_gate")),
                    ],
                );
                account::open_checkout(cx);
            },
            cx,
        );
    }
}

impl EventEmitter<ProductEvent> for ProductPane {}
impl EventEmitter<Scope> for ProductPane {}
impl EventEmitter<OpenWorkspaceSection> for ProductPane {}
impl EventEmitter<RestartToUpdate> for ProductPane {}

impl ProductPane {
    /// `sidebar/settings.tsx`: back arrow, search field, then the grouped pages.
    fn sidebar(&self, colors: &Theme, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let query = self.search.read(cx).buffer.text.clone();
        let searching = !query.is_empty();
        let locale = crate::i18n::current_locale(cx);
        let account = account::current(cx);
        let focused = self.search.focus_handle(cx).is_focused(window);
        let mut groups: Vec<(&'static str, Vec<navigation::Page>)> = Vec::new();
        for page in navigation::PAGES
            .iter()
            .copied()
            .filter(|page| navigation::in_sidebar(*page))
            .filter(|page| navigation::matches(*page, &query, locale))
        {
            // Folders, Calendar, Contacts and Templates list under App while keeping their place in
            // Cmd-K's page order, so a page joins its group wherever PAGES lists it.
            match groups.iter_mut().find(|(group, _)| *group == page.group) {
                Some((_, pages)) => pages.push(page),
                None => groups.push((page.group, vec![page])),
            }
        }
        let muted = colors.muted_foreground;
        let hover = colors.sidebar_accent.opacity(0.5);
        let go_home = crate::i18n::t_resolved("Go home", cx);
        let clear_search = crate::i18n::t_resolved("Clear search", cx);
        let no_results = crate::i18n::t_resolved("No results found.", cx);
        let requires_pro = crate::i18n::t_resolved("Requires Anarlog Pro", cx);
        let settings_nav_label = crate::i18n::t_resolved("Settings", cx);
        let header = div()
            .h(px(48.))
            .flex_shrink_0()
            .pt(crate::zoom::window_controls_top(cx))
            .pl(crate::zoom::window_controls_gutter(cx))
            .pr_1()
            .flex()
            .items_start()
            .child(
                div()
                    .id("settings-back")
                    .debug_selector(|| "settings-back".into())
                    .a11y_button(go_home.text)
                    .a11y_language(go_home.locale)
                    .group("settings-back")
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius::FULL)
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.can_close(cx) {
                            cx.emit(ProductEvent::NavigateWorkspace);
                        }
                    }))
                    .child(
                        controls::icon("workspace/ArrowLeft02Icon.svg", 16., muted)
                            .group_hover("settings-back", |style| {
                                style.text_color(colors.foreground)
                            }),
                    ),
            )
            .child(crate::platform::windows::title_area());
        let search = div().pb_2().flex_shrink_0().child(
            controls::search_field(focused, self.search.clone(), colors)
                .w_full()
                .when(searching, |view| {
                    view.child(
                        div()
                            .id("clear-settings-search")
                            .a11y_button(clear_search.text)
                            .a11y_language(clear_search.locale)
                            .group("clear-settings-search")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.search
                                    .update(cx, |search, cx| search.set_text(String::new(), cx));
                                cx.notify();
                            }))
                            .child(
                                controls::icon("product/XIcon.svg", 16., muted)
                                    .group_hover("clear-settings-search", |style| {
                                        style.text_color(colors.foreground)
                                    }),
                            ),
                    )
                }),
        );
        let list = div()
            .flex()
            .flex_col()
            .gap_5()
            .pb_6()
            .when(groups.is_empty(), |view| {
                view.child(
                    div()
                        .px_3()
                        .py_8()
                        .flex()
                        .flex_col()
                        .items_center()
                        .text_color(muted)
                        .child(controls::icon("Search01Icon.svg", 32., muted.opacity(0.7)).mb_2())
                        .child(
                            div()
                                .id("settings-no-results")
                                .a11y_text(no_results.text)
                                .a11y_language(no_results.locale)
                                .text_sm()
                                .child(no_results.text),
                        ),
                )
            })
            .children(groups.into_iter().map(|(group, pages)| {
                let group_label = crate::i18n::t_resolved(group, cx);
                div()
                    .id(group)
                    .a11y_group(gpui::Role::List, group_label.text)
                    .a11y_language(group_label.locale)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .px_3()
                            .pb_1()
                            .text_size(px(11.))
                            .line_height(px(16.5))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(muted.opacity(0.6))
                            .child(group_label.text.to_uppercase()),
                    )
                    .children(pages.into_iter().map(|page| {
                        let active = page.id == self.active.id;
                        let locked = account::locked(page.id, page.requires_pro, &account);
                        let tint = if active { colors.foreground } else { muted };
                        let group = SharedString::from(format!("settings-nav-{}", page.id));
                        let page_label = crate::i18n::t_resolved(page.label, cx);
                        div()
                            .id(page.id)
                            .a11y_row(
                                if locked {
                                    format!("{}, {}", page_label.text, requires_pro.text)
                                } else {
                                    page_label.text.to_owned()
                                },
                                active,
                            )
                            .a11y_language(page_label.locale)
                            .group(group.clone())
                            .w_full()
                            .px_3()
                            .py_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(radius::FULL)
                            .text_sm()
                            .line_height(px(20.))
                            .cursor_pointer()
                            .text_color(tint)
                            .when(active, |view| {
                                view.bg(colors.sidebar_accent)
                                    .font_weight(crate::ui::theme::MEDIUM)
                            })
                            .when(!active, |view| {
                                view.hover(|style| style.bg(hover).text_color(colors.foreground))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.select_page(page, cx)))
                            .child(
                                controls::icon(page.icon, 15., tint)
                                    .group_hover(group.clone(), |style| {
                                        style.text_color(colors.foreground)
                                    }),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(page_label.text))
                            .when(locked, |view| {
                                view.child(
                                    controls::icon("product/LockPasswordIcon.svg", 14., tint)
                                        .group_hover(group, |style| {
                                            style.text_color(colors.foreground)
                                        }),
                                )
                            })
                    }))
            }));
        div()
            .w(px(200.))
            .h_full()
            .flex_shrink_0()
            .pr_1()
            .flex()
            .flex_col()
            .child(header)
            .child(search)
            .child(
                div()
                    .id("settings-navigation")
                    .a11y_group(gpui::Role::Navigation, settings_nav_label.text)
                    .a11y_language(settings_nav_label.locale)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
    }

    /// The open page's title, which the header shows.
    fn title(&self, cx: &gpui::App) -> &'static str {
        match self.service.as_ref().map(|view| view.read(cx).surface) {
            Some(surface) => surface.title(),
            None => match self.active.id {
                "insights" => "Your insights",
                "todo" => "Ticket",
                _ => self.active.label,
            },
        }
    }

    /// The content pane's header: the open page's title and its action, on the line of the
    /// sidebar's back arrow. Its empty space is `title_area`, so on macOS it drags the window.
    fn header(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let title = crate::i18n::t_resolved(self.title(cx), cx);
        let action = (self.active.id == "imports" && self.service.is_none())
            .then(|| local::imports_view::documentation_button(colors, cx));
        // The sidebar's header: 48px, its 28px controls `window_controls_top` down.
        let inset = crate::zoom::window_controls_top(cx);
        div()
            .h(px(48.))
            .flex_shrink_0()
            .flex()
            .child(
                crate::platform::windows::title_area()
                    .pt(inset)
                    .pl_6()
                    .child(
                        div().h(px(28.)).flex().items_center().child(
                            controls::page_title(title.text)
                                .debug_selector(|| "settings-title".into())
                                .a11y_language(title.locale),
                        ),
                    ),
            )
            .children(action.map(|action| div().pt(inset).pr_6().child(action)))
    }

    fn notice(&self, colors: &Theme) -> Option<gpui::Stateful<Div>> {
        (!self.notice.is_empty()).then(|| {
            div()
                .id("settings-notice")
                .debug_selector(|| "settings-notice".into())
                .a11y_status(self.notice.clone(), true)
                .text_sm()
                .text_color(colors.destructive)
                .child(self.notice.clone())
        })
    }

    fn page(&mut self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let preferences = self.service.is_none()
            && matches!(
                self.active.id,
                "app" | "notifications" | "meetings" | "privacy" | "dictation" | "todo"
            );
        if preferences && let Some(view) = self.preferences.clone() {
            let permissions = self.permissions.as_ref().map(|(view, _)| view.clone());
            let notice = self.notice(colors);
            let page = div().flex().flex_col().gap_8();
            if let Some(localized) = self.preferences_root.clone() {
                return page.child(localized).children(notice).children(permissions);
            }
            return page.child(view).children(notice).children(permissions);
        }
        let surface = self.service.as_ref().map(|view| view.read(cx).surface);
        if matches!(
            surface,
            None | Some(Surface::Teams | Surface::CloudSync | Surface::Developers)
        ) && let Some(page) = self.account_page(colors, cx)
        {
            return page;
        }
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children(self.notice(colors))
            .when_some(self.service.clone(), |view, service| view.child(service))
            .when(self.active.id == "ai" && self.service.is_none(), |view| {
                let label = crate::i18n::t_resolved("AI", cx);
                let tabs = navigation::AiTab::ALL.map(|tab| {
                    let tab_label = crate::i18n::t_resolved(tab.label(), cx);
                    controls::tab(
                        tab.id(),
                        tab.icon(),
                        tab_label.text,
                        tab == self.ai_tab,
                        colors,
                    )
                    .a11y_language(tab_label.locale)
                    .debug_selector(move || tab.id().into())
                    .tooltip(crate::ui::tooltip::Tooltip::text(
                        crate::i18n::t_resolved(tab.tooltip(), cx).text,
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_ai_tab(tab, cx)))
                });
                let local_models = self
                    .local_models
                    .as_ref()
                    .map(|(view, _)| view.clone())
                    .filter(|view| !view.read(cx).shows_nothing());
                let content = match self.ai_tab {
                    navigation::AiTab::Transcription => {
                        let vocabulary = self
                            .preferences_root
                            .clone()
                            .map(|root| root.into_any_element())
                            .or_else(|| {
                                self.preferences.clone().map(|view| view.into_any_element())
                            });
                        div()
                            .flex()
                            .flex_col()
                            .gap_10()
                            .children(self.providers.first().cloned())
                            .children(local_models)
                            .children(vocabulary)
                    }
                    navigation::AiTab::Intelligence => div()
                        .flex()
                        .flex_col()
                        .gap_10()
                        .children(self.providers.get(1).cloned())
                        .children(local_models),
                };
                let add = crate::i18n::t_resolved("Add model", cx);
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            controls::tabs("ai-tabs", label.text, tabs, colors)
                                .a11y_language(label.locale),
                        )
                        .child(
                            Button::new("add-model", ButtonVariant::Outline, colors)
                                .child(controls::icon(
                                    "editor/PlusIcon.svg",
                                    14.,
                                    colors.foreground,
                                ))
                                .label(add.text)
                                .a11y_language(add.locale)
                                .debug_selector(|| "add-model".into())
                                .on_click(cx.listener(|this, _, _, cx| this.open_add_model(cx))),
                        ),
                )
                .child(content)
            })
    }
}

impl ProductPane {
    /// Add model: the providers not yet in the open AI tab's list and its on-device models.
    /// Picking one adds it to the tab's list to finish there.
    fn add_model_dialog(
        &self,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.add_model || self.active.id != "ai" || self.service.is_some() {
            return None;
        }
        let providers = self
            .ai_providers()
            .map(|view| view.read(cx).addable())
            .unwrap_or_default();
        let models = self
            .local_models
            .as_ref()
            .map(|(view, _)| view.read(cx).addable_models())
            .unwrap_or_default();
        let title = crate::i18n::t_resolved("Add model", cx);
        let group = |label: &'static str, cx: &mut Context<Self>| {
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .line_height(px(16.))
                .font_weight(crate::ui::theme::MEDIUM)
                .text_color(colors.muted_foreground)
                .child(crate::i18n::t(label, cx))
        };
        let entry = |id: String, logo: Option<gpui::AnyElement>, name: SharedString| {
            div()
                .id(SharedString::from(id.clone()))
                .debug_selector(move || id.clone())
                .a11y_button(name.clone())
                .h(px(32.))
                .px_2()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .rounded(radius::MD)
                .text_sm()
                .cursor_pointer()
                .hover(|style| style.bg(colors.accent))
                .children(logo)
                .child(name)
        };
        let provider_group = (!providers.is_empty()).then(|| group("Providers", cx));
        let provider_entries = providers
            .into_iter()
            .map(|info| {
                let id = info.id;
                entry(
                    format!("add-model-{id}"),
                    Some(providers::provider_logo(info, 14., colors)),
                    info.name.into(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.add_model = false;
                    if let Some(view) = this.ai_providers() {
                        view.update(cx, |view, cx| view.add_provider(id, cx));
                    }
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        let model_group = (!models.is_empty()).then(|| group("On-device models", cx));
        let model_entries = models
            .into_iter()
            .map(|row| {
                let id = row.id.clone();
                entry(
                    format!("add-model-{id}"),
                    None,
                    row.title.to_string().into(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.add_model = false;
                    if let Some((view, _)) = &this.local_models {
                        view.update(cx, |view, cx| view.add_model(id.clone(), cx));
                    }
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        // Opaque: the list would be hard to read over the page showing through.
        let dialog = workspace_list::glass_dialog(*colors)
            .w(px(360.))
            .bg(colors.background)
            .a11y_dialog_language(title.text, title.locale)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(title.text),
                    )
                    .child(controls::description(
                        crate::i18n::t(self.ai_tab.tooltip(), cx).to_owned(),
                        colors,
                    )),
            )
            .child(
                div()
                    .id("add-model-options")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(provider_group)
                    .children(provider_entries)
                    .children(model_group)
                    .children(model_entries),
            )
            .child(div().flex().justify_end().child(
                workspace_list::dialog_button("dialog-cancel", "Cancel", false, *colors).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.add_model = false;
                        cx.notify();
                    }),
                ),
            ));
        Some(workspace_list::modal(window, dialog.into_any_element()))
    }
}

impl Render for ProductPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Onboarding is edge to edge, without the settings sidebar or content card.
        if let Some(onboarding) = self.onboarding_root.clone() {
            return div().size_full().child(onboarding);
        }
        if let Some(onboarding) = self.onboarding.clone() {
            return div().size_full().child(onboarding);
        }
        let colors = theme(window);
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let sidebar = self.sidebar(&colors, window, cx);
        let header = self.header(&colors, cx);
        let page = self.page(&colors, cx);
        let dialog = self.sign_out_dialog(&colors, cx);
        let add_model = self.add_model_dialog(&colors, window, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .pl(px(4.))
            .bg(colors.background)
            .text_color(colors.foreground)
            .font_family(system_font(cx))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    if this.add_model {
                        this.add_model = false;
                    } else {
                        this.search
                            .update(cx, |search, cx| search.set_text(String::new(), cx));
                    }
                    cx.notify();
                }
            }))
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .bg(if dark { colors.accent } else { colors.card })
                    .border_l_1()
                    .border_color(colors.border)
                    .child(header)
                    .child(
                        div()
                            .id("product-content")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_6()
                            .pt_6()
                            .pb_10()
                            .child(page),
                    ),
            )
            .children(dialog)
            .children(add_model)
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{Profile, RuntimeHandle};
    use gpui::{Modifiers, TestAppContext};

    use super::*;

    #[gpui::test]
    fn about_whats_new_opens_changelog_from_general(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Settings,
                window,
                cx,
            )
        });
        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = opened.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&pane, move |_, OpenWorkspaceSection(section), _| {
                recorded.lock().unwrap().push(*section);
            })
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        // Wait for the stored settings to load so General renders its sections.
        for _ in 0..400 {
            if cx.debug_bounds("settings-whats-new").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }

        let button = cx
            .debug_bounds("settings-whats-new")
            .expect("About's What's new button");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(*opened.lock().unwrap(), vec!["changelog"]);

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_header_titles_the_open_page_on_the_back_arrows_line_and_models_open_on_ai(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Models,
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let home = cx.debug_bounds("settings-back").expect("the back arrow");
        let title = cx
            .debug_bounds("settings-title")
            .expect("the header's title");
        assert_eq!(
            title.center().y,
            home.center().y,
            "{title:?} beside {home:?}"
        );
        assert!(title.left() > home.right());
        assert_eq!(pane.read_with(cx, |pane, cx| pane.title(cx)), "AI");
        let open = |pane: &Entity<ProductPane>, cx: &mut gpui::VisualTestContext| {
            pane.read_with(cx, |pane, _| {
                (pane.ai_tab, pane.local_models.is_some(), pane.add_model)
            })
        };
        assert_eq!(
            open(&pane, cx),
            (navigation::AiTab::Transcription, true, false)
        );

        let add = cx.debug_bounds("add-model").expect("Add model");
        let tabs = cx.debug_bounds("ai-tab-intelligence").expect("AI's tabs");
        assert_eq!(add.center().y, tabs.center().y, "{add:?} beside {tabs:?}");
        cx.simulate_click(add.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            open(&pane, cx),
            (navigation::AiTab::Transcription, true, true)
        );

        pane.update(cx, |pane, cx| {
            pane.set_ai_tab(navigation::AiTab::Intelligence, cx)
        });
        assert_eq!(
            open(&pane, cx),
            (navigation::AiTab::Intelligence, true, false)
        );
        pane.update(cx, |pane, cx| pane.select_page(navigation::page("app"), cx));
        assert!(!pane.read_with(cx, |pane, _| pane.local_models.is_some()));

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn ai_tabs_open_by_click_and_by_settings_search(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Intelligence,
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let tab = |pane: &Entity<ProductPane>, cx: &mut gpui::VisualTestContext| {
            pane.read_with(cx, |pane, _| pane.ai_tab)
        };
        assert_eq!(tab(&pane, cx), navigation::AiTab::Intelligence);

        let transcription = cx
            .debug_bounds("ai-tab-transcription")
            .expect("AI's Transcription tab");
        cx.simulate_click(transcription.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(tab(&pane, cx), navigation::AiTab::Transcription);

        for (query, expected) in [
            ("reasoning effort", navigation::AiTab::Intelligence),
            ("vocabulary", navigation::AiTab::Transcription),
            // The tab's earlier name still finds it.
            ("summaries", navigation::AiTab::Intelligence),
            ("vocabulary", navigation::AiTab::Transcription),
            ("chat", navigation::AiTab::Intelligence),
        ] {
            pane.update(cx, |pane, cx| {
                pane.search
                    .update(cx, |search, cx| search.set_text(query.into(), cx));
                pane.open_search_match(cx);
            });
            assert_eq!(tab(&pane, cx), expected, "searching {query:?}");
        }

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// The Models surface with one transcription model that isn't downloaded.
    struct ModelToDownload;

    impl ProductServices for ModelToDownload {
        fn load(
            &self,
            _: Surface,
            _: services::Request,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<services::Panel>> {
            Box::pin(async move {
                Ok(services::Panel {
                    scope: Scope::default(),
                    status: "".into(),
                    rows: Arc::from([services::Row {
                        id: "parakeet".into(),
                        title: "Parakeet".into(),
                        detail: "Not downloaded".into(),
                    }]),
                    fields: Arc::from([]),
                    operations: Arc::from([local::operation(
                        "parakeet:download",
                        "Download",
                        services::Action::DownloadModel,
                        Some("parakeet"),
                    )]),
                    permissions_ready: true,
                })
            })
        }

        fn perform(
            &self,
            _: Surface,
            _: services::Request,
            _: services::Mutation,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<services::Outcome>>
        {
            Box::pin(async { Ok(services::Outcome::Refresh) })
        }
    }

    #[gpui::test]
    fn an_on_device_model_picked_in_add_model_is_listed_until_left(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let services = Arc::new(ModelToDownload);

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::with_services(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Transcription,
                services,
                None,
                Scope::default(),
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let listed = |pane: &Entity<ProductPane>, cx: &mut gpui::VisualTestContext| {
            pane.read_with(cx, |pane, cx| {
                !pane
                    .local_models
                    .as_ref()
                    .unwrap()
                    .0
                    .read(cx)
                    .shows_nothing()
            })
        };
        assert!(!listed(&pane, cx));

        let add = |cx: &mut gpui::VisualTestContext| {
            let button = cx.debug_bounds("add-model").expect("Add model");
            cx.simulate_click(button.center(), Modifiers::none());
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let model = cx
                .debug_bounds("add-model-parakeet")
                .expect("the transcription model in Add model");
            cx.simulate_click(model.center(), Modifiers::none());
            cx.run_until_parked();
        };
        add(cx);
        assert!(listed(&pane, cx));
        assert!(!pane.read_with(cx, |pane, _| pane.add_model));

        // Reopening Add model drops it, and so does leaving its tab.
        pane.update(cx, |pane, cx| pane.open_add_model(cx));
        assert!(!listed(&pane, cx));
        pane.update(cx, |pane, cx| {
            pane.add_model = false;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        add(cx);
        assert!(listed(&pane, cx));
        for tab in [
            navigation::AiTab::Intelligence,
            navigation::AiTab::Transcription,
        ] {
            pane.update(cx, |pane, cx| pane.set_ai_tab(tab, cx));
        }
        assert!(!listed(&pane, cx));

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn privacy_and_data_shows_why_leaving_was_blocked(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Permissions,
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |pane, _| pane.active.id), "privacy");

        pane.update(cx, |pane, cx| {
            pane.notice =
                "Finish the current operation or restore form edits before changing pages.".into();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-notice").is_some());

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn hub_pages_open_their_linked_pages(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        for (route, hub, link, selector) in [
            (
                ProductRoute::Billing,
                "account",
                "insights",
                "page-link-insights",
            ),
            (
                ProductRoute::Integrations,
                "developers",
                "calendar",
                "page-link-calendar",
            ),
            (
                ProductRoute::Integrations,
                "developers",
                "crm",
                "page-link-crm",
            ),
            (
                ProductRoute::Integrations,
                "developers",
                "imports",
                "page-link-imports",
            ),
            (
                ProductRoute::Integrations,
                "developers",
                "automations",
                "page-link-automations",
            ),
        ] {
            let (pane, cx) = cx.add_window_view(|window, cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: runtime.clone(),
                    },
                    route,
                    window,
                    cx,
                )
            });
            let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = opened.clone();
            let _subscription = cx.update(|_, cx| {
                cx.subscribe(&pane, move |_, OpenWorkspaceSection(section), _| {
                    recorded.lock().unwrap().push(*section);
                })
            });
            cx.simulate_resize(gpui::size(px(900.), px(4000.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            assert_eq!(pane.read_with(cx, |pane, _| pane.active.id), hub);
            // Your info sits above the account links and grows once its profile read lands.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !pane.read_with(cx, |pane, cx| {
                pane.profile
                    .as_ref()
                    .is_none_or(|(_, card)| card.read(cx).loaded_for_test())
            }) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for Your info"
                );
                cx.run_until_parked();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            cx.update(|window, cx| window.draw(cx).clear(cx));

            let button = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{hub} links to {link}"));
            cx.simulate_click(button.center(), Modifiers::none());
            cx.run_until_parked();
            if navigation::opens_workspace(navigation::page(link)) {
                assert_eq!(*opened.lock().unwrap(), vec![link]);
                assert_eq!(pane.read_with(cx, |pane, _| pane.active.id), hub);
            } else {
                assert_eq!(pane.read_with(cx, |pane, _| pane.active.id), link);
            }
            drop(pane);
        }

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn searching_for_webhooks_opens_integrations_advanced_group(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let (pane, cx) = cx.add_window_view(|window, cx| {
            ProductPane::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ProductRoute::Integrations,
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("integrations-advanced").is_none());

        pane.update(cx, |pane, cx| {
            pane.search
                .update(cx, |search, cx| search.set_text("webhooks".into(), cx));
            pane.open_search_match(cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("integrations-advanced").is_some());

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Opens checkout and refuses every other call.
    #[derive(Default)]
    struct Checkout(std::sync::Mutex<Vec<&'static str>>);

    impl cloud::calls::CloudCalls for Checkout {
        fn rpc(
            &self,
            _: &'static str,
            _: serde_json::Value,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>>
        {
            unreachable!()
        }
        fn api(
            &self,
            _: reqwest::Method,
            _: String,
            _: Option<serde_json::Value>,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>>
        {
            unreachable!()
        }
        fn select(
            &self,
            _: &'static str,
            _: Vec<(&'static str, String)>,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>>
        {
            unreachable!()
        }
        fn open_web(
            &self,
            path: &'static str,
            _: Vec<(&'static str, String)>,
            _: Option<&'static str>,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.lock().unwrap().push(path);
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: zeroize::Zeroizing<String>,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<()>> {
            unreachable!()
        }
        fn invitation_url(&self, _: &str, _: &str) -> desktop_runtime::Result<String> {
            unreachable!()
        }
        fn devices(
            &self,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>>
        {
            unreachable!()
        }
        fn sync_state(
            &self,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<cloud::calls::SyncState>>
        {
            unreachable!()
        }
        fn sync(
            &self,
            _: cloud::calls::SyncCommand,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<Option<zeroize::Zeroizing<String>>>,
        > {
            unreachable!()
        }
        fn refresh_account(&self, _: &mut gpui::App) {}
    }

    /// Settings' Pro toast stays up after Settings closes, but its Upgrade reached checkout
    /// only through the pane, so a press after closing did nothing.
    #[gpui::test]
    fn the_pro_toasts_upgrade_opens_checkout_after_settings_closes(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let checkout = Arc::new(Checkout::default());
        cx.update(|cx| {
            crate::application::toasts::install(cx);
            cx.set_global(cloud::calls::AccountCloud(checkout.clone()));
        });
        let cx = cx.add_empty_window();
        let pane = cx.update(|window, cx| {
            cx.new(|cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: runtime.clone(),
                    },
                    ProductRoute::Settings,
                    window,
                    cx,
                )
            })
        });
        pane.update(cx, |pane, cx| pane.notify_plan_required(cx));
        let closed = pane.downgrade();
        drop(pane);
        cx.run_until_parked();
        assert!(closed.upgrade().is_none(), "Settings closed");
        assert!(cx.update(|window, cx| {
            crate::application::toasts::trigger_action("plan-required", window, cx)
        }));
        assert_eq!(*checkout.0.lock().unwrap(), ["/app/checkout"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
