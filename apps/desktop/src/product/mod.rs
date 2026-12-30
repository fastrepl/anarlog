pub mod account;
mod account_view;
pub mod assets;
pub mod catalog_remote;
pub mod cloud;
pub(crate) mod controls;
pub mod crm;
pub(crate) mod dictation_shortcut;
mod insights;
pub mod integrations;
pub mod local;
pub(crate) mod locale;
pub(crate) mod navigation;
pub mod onboarding;
mod pages;
mod preferences_view;
pub(crate) use pages::binding_label;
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
    Context, Div, Entity, EventEmitter, Focusable, KeyDownEvent, Pixels, Render, SharedString,
    Subscription, Window, WindowAppearance, div, prelude::*, px,
};

use crate::{
    contracts::{LaneContext, ProductEvent, ProductRoute},
    ui::{
        components::{BUTTON_HEIGHT, Button, ButtonVariant},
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

pub struct OpenContact(pub Arc<str>);

pub struct PlanRequired;

pub struct OpenSettingsPage(pub &'static str);

pub struct RestartToUpdate;

type ReferralState = Result<cloud::Referrals, String>;

pub struct ProductPane {
    pub context: LaneContext,
    pub route: ProductRoute,
    services: Arc<dyn ProductServices>,
    cloud: Option<cloud::CloudServices>,
    scope: Scope,
    search: Entity<TextInput>,
    shortcut_search: Entity<TextInput>,
    shortcut_search_button: gpui::FocusHandle,
    preferences: Option<Entity<PreferencesView>>,
    preferences_root: Option<Entity<crate::i18n::LocalizedRoot<PreferencesView>>>,
    providers: Vec<Entity<providers::ProviderView>>,
    content_scroll: gpui::ScrollHandle,
    _model_focus_subscriptions: Vec<gpui::Subscription>,
    service: Option<Entity<SurfaceView>>,
    permissions: Option<(Entity<SurfaceView>, Subscription)>,
    local_models: Option<(Entity<local::view::LocalSettingsView>, [Subscription; 2])>,
    add_model: bool,
    ignored_repeats: Vec<&'static str>,
    active: navigation::Page,
    account_ui: account_view::AccountUi,
    profile: Option<(
        profile::ProfileKey,
        Entity<profile::ProfileCard>,
        [Subscription; 2],
    )>,
    onboarding: Option<Entity<OnboardingView>>,
    onboarding_root: Option<Entity<crate::i18n::LocalizedRoot<OnboardingView>>>,
    notice: String,
    insights: Option<(String, Entity<insights::InsightsView>)>,
    imports: Option<(Entity<local::imports_view::ImportsView>, Subscription)>,
    crm: Option<Entity<crm::CrmView>>,
    referrals: Option<(Arc<str>, Option<ReferralState>)>,
    referral_copied: bool,
    last_pro_notice: Option<std::time::Instant>,
    _search_subscription: Subscription,
    _shortcut_search_subscriptions: [Subscription; 2],
    _download_subscriptions: Vec<Subscription>,
    onboarding_subscription: Option<Subscription>,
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
                .label(search_settings(cx).text)
        });
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed | InputEvent::Rejected) {
                this.open_search_match(cx);
                cx.notify();
            }
        });
        let shortcut_search = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Search shortcuts", cx), cx)
                .inline()
                .label(crate::i18n::t("Search shortcuts", cx))
        });
        let shortcut_search_subscriptions = [
            cx.subscribe(&shortcut_search, |this, input, _, cx| {
                this.cancel_shortcut_capture(cx);
                let query = input.read(cx).buffer.text.clone();
                this.filter_shortcuts(query, cx);
            }),
            cx.on_focus_in(&shortcut_search.focus_handle(cx), window, |this, _, cx| {
                this.cancel_shortcut_capture(cx)
            }),
        ];
        let account_subscriptions = [
            cx.observe_global::<account::Account>(|_, cx| cx.notify()),
            cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
                let placeholder = crate::i18n::t("Search settings...", cx);
                let label = search_settings(cx).text;
                this.search.update(cx, |input, _| {
                    input.set_placeholder(placeholder);
                    input.set_label(label);
                });
                let placeholder = crate::i18n::t("Search shortcuts", cx);
                this.shortcut_search.update(cx, |input, _| {
                    input.set_placeholder(placeholder);
                    input.set_label(placeholder);
                });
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
        let content_scroll = gpui::ScrollHandle::new();
        let model_focus_subscriptions = providers
            .iter()
            .map(|view| {
                let focus = view.read(cx).model_focus.clone();
                let view = view.clone();
                cx.on_focus(&focus, window, move |this, window, cx| {
                    if window.last_input_was_keyboard() {
                        this.reveal_model(&view, cx);
                    }
                })
            })
            .collect();
        let mut this = Self {
            context,
            content_scroll,
            _model_focus_subscriptions: model_focus_subscriptions,
            route: route.clone(),
            services,
            cloud,
            scope,
            search,
            shortcut_search,
            shortcut_search_button: cx.focus_handle(),
            preferences: None,
            preferences_root: None,
            providers,
            service: None,
            permissions: None,
            local_models: None,
            add_model: false,
            ignored_repeats: Vec::new(),
            active: navigation::page("app"),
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
            _shortcut_search_subscriptions: shortcut_search_subscriptions,
            _download_subscriptions: download_subscriptions,
            onboarding_subscription: None,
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
            self.clear_shortcut_search(cx);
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
        if let Some((_, card, _)) = &self.profile {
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
            ProductRoute::Transcription => ("transcription", None),
            ProductRoute::Intelligence => ("intelligence", None),
            ProductRoute::Account => ("profile", None),
            ProductRoute::Billing => ("plan", None),
            ProductRoute::CloudSync => ("sync", Some(Surface::CloudSync)),
            ProductRoute::Permissions => ("privacy", None),
            ProductRoute::Share(_) => ("profile", Some(Surface::Sharing)),
            ProductRoute::Export(_) => ("app", Some(Surface::Exports)),
            ProductRoute::Import => ("imports", None),
            ProductRoute::Models => ("transcription", None),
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
                self.onboarding_subscription =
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

    fn hide_model_lists(&mut self, cx: &mut Context<Self>) {
        for providers in &self.providers {
            providers.update(cx, |view, _| view.hide());
        }
    }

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
        if surface.is_some() || navigation::AiPage::of(self.active).is_none() {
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
            view.update(cx, |view, cx| {
                view.set_scroll(self.content_scroll.clone(), cx)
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
            if navigation::AiPage::of(self.active).is_some() {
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
                    let mut view =
                        PreferencesView::new(self.context.runtime.clone(), storage_locations, cx);
                    view.page_scroll = self.content_scroll.clone();
                    view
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

    fn ai_providers(&self) -> Option<&Entity<providers::ProviderView>> {
        let page = navigation::AiPage::of(self.active)?;
        let index = navigation::AiPage::ALL.iter().position(|ai| *ai == page)?;
        self.providers.get(index)
    }

    pub(crate) fn tab(
        &mut self,
        stroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = stroke.modifiers;
        if stroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.add_model
            || self.search.focus_handle(cx).is_focused(window)
                && self.search.read(cx).buffer.marked.is_some()
        {
            return;
        }
        if let Some(service) = self.service.clone() {
            service.update(cx, |view, cx| view.tab(modifiers.shift, window, cx));
            return;
        }
        let providers = self.ai_providers().cloned();
        if providers.is_none() && self.onboarding.is_none() {
            if !self.tab_enters_general(cx) {
                return;
            }
            self.ignored_repeats = vec!["enter", "space"];
        }
        if let Some(providers) = &providers {
            providers.update(cx, |view, cx| view.leave_picker(window, cx));
        }
        if modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if let Some(providers) = providers
            && providers.read(cx).model_focus.is_focused(window)
        {
            self.reveal_model(&providers, cx);
        }
        if let Some(onboarding) = &self.onboarding {
            onboarding.update(cx, |view, cx| {
                view.reveal = window.focused(cx);
                cx.notify();
            });
        }
    }

    fn tab_enters_general(&self, cx: &gpui::App) -> bool {
        self.active.id == "app"
            && self
                .preferences
                .as_ref()
                .is_some_and(|view| view.read(cx).menu.is_none())
    }

    fn reveal_model(&self, view: &Entity<providers::ProviderView>, cx: &mut Context<Self>) {
        let scroll = self.content_scroll.clone();
        view.update(cx, |view, cx| {
            view.reveal_model = Some(scroll);
            cx.notify();
        });
    }

    fn drop_drafts(&mut self, cx: &mut Context<Self>) {
        self.add_model = false;
        if let Some(view) = self.ai_providers() {
            view.update(cx, |view, cx| view.drop_draft(cx));
        }
        if let Some((view, _)) = &self.local_models {
            view.update(cx, |view, cx| view.drop_model_draft(cx));
        }
    }

    fn open_add_model(&mut self, cx: &mut Context<Self>) {
        self.drop_drafts(cx);
        self.add_model = true;
        cx.notify();
    }

    fn show_local_models(&mut self, cx: &mut Context<Self>) {
        let page = navigation::AiPage::of(self.active).filter(|_| self.service.is_none());
        let language = page == Some(navigation::AiPage::Intelligence);
        if page.is_some()
            && let Some((view, _)) = &self.local_models
        {
            view.update(cx, |view, cx| view.show_models(language, cx));
            return;
        }
        if page.is_some() == self.local_models.is_some() {
            return;
        }
        self.add_model = false;
        if let Some((view, _)) = self.local_models.take() {
            view.update(cx, |view, _| view.suspend());
            return;
        }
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
            cx.subscribe(&view, |this, _, _: &local::view::ModelsChanged, cx| {
                for view in &this.providers {
                    view.update(cx, |view, cx| view.reload_saved(cx));
                }
            }),
        ];
        self.local_models = Some((view, subscriptions));
    }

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

    fn show_unsaved_provider(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .providers
            .iter()
            .position(|view| view.read(cx).has_unsaved_besides_adding(cx))
        else {
            return false;
        };
        if navigation::AiPage::of(self.active).is_some() {
            let id = navigation::AiPage::ALL[index].id();
            self.active = navigation::page(id);
            if let Some(view) = &self.preferences {
                view.update(cx, |view, cx| view.select(id, cx));
            }
            self.show_local_models(cx);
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
        if page != self.active {
            self.clear_shortcut_search(cx);
        }
        self.active = page;
        self.show_surface(surface, cx);
        self.open_search_match(cx);
    }

    fn open_search_match(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).buffer.text.clone();
        let page = self.active;
        let locale = crate::i18n::current_locale(cx);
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
impl EventEmitter<OpenContact> for ProductPane {}
impl EventEmitter<RestartToUpdate> for ProductPane {}

const SIDEBAR_WIDTH: Pixels = px(224.);
const DIVIDER_WIDTH: Pixels = px(1.);
const CONTENT_TOP: Pixels = px(18.);

pub(crate) fn navigation_width() -> Pixels {
    SIDEBAR_WIDTH + DIVIDER_WIDTH
}

fn search_settings(cx: &gpui::App) -> crate::i18n::LocalizedText {
    let label = crate::i18n::t_resolved("Search settings...", cx);
    crate::i18n::LocalizedText {
        text: label.text.trim_end_matches(['.', '…', ' ']),
        ..label
    }
}

fn nav_item(
    id: &'static str,
    active: bool,
    colors: &Theme,
    surface: gpui::Hsla,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .h(px(34.))
        .flex_shrink_0()
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .border_1()
        .border_color(gpui::transparent_black())
        .text_sm()
        .line_height(px(20.))
        .cursor_pointer()
        .when_else(
            active,
            |row| {
                row.border_color(colors.border)
                    .bg(surface)
                    .text_color(colors.foreground)
                    .font_weight(crate::ui::theme::MEDIUM)
            },
            |row| {
                row.text_color(colors.muted_foreground)
                    .hover(|style| style.bg(surface.opacity(0.7)).text_color(colors.foreground))
            },
        )
}

impl ProductPane {
    fn sidebar(
        &self,
        colors: &Theme,
        surface: gpui::Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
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
            .filter(|page| searching || page.id != "profile")
            .filter(|page| navigation::matches(*page, &query, locale))
        {
            match groups.iter_mut().find(|(group, _)| *group == page.group) {
                Some((_, pages)) => pages.push(page),
                None => groups.push((page.group, vec![page])),
            }
        }
        groups.sort_by_key(|(group, _)| navigation::GROUPS.iter().position(|name| name == group));
        let muted = colors.muted_foreground;
        let go_home = crate::i18n::t_resolved("Go home", cx);
        let clear_search = crate::i18n::t_resolved("Clear search", cx);
        let no_results = crate::i18n::t_resolved("No results found.", cx);
        let requires_pro = crate::i18n::t_resolved("Requires Anarlog Pro", cx);
        let settings_nav_label = crate::i18n::t_resolved("Settings", cx);
        let inset = crate::zoom::window_controls_top(cx);
        let header = div()
            .h(inset + px(31.))
            .flex_shrink_0()
            .pt(inset)
            .pl(crate::zoom::window_controls_gutter(cx) - px(8.))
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
                    .when(self.active.id == "app", |view| {
                        view.tab_index(1)
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .focus_visible(|style| style.border_color(colors.ring))
                    })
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
        let search_input = controls::localized_input(&self.search, search_settings(cx).locale);
        let search = div().pb_3().flex_shrink_0().child(
            controls::search_field(focused, search_input, colors)
                .when(!focused, |view| view.bg(gpui::transparent_black()))
                .w_full()
                .h(px(32.))
                .px(px(9.))
                .text_size(px(14.))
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
            .gap_6()
            .pb_8()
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
                let identity = (group == "Account" && !searching)
                    .then(|| self.identity_row(&account, colors, surface, cx));
                div()
                    .id(group)
                    .a11y_group(gpui::Role::List, group_label.text)
                    .a11y_language(group_label.locale)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(identity.is_none(), |view| {
                        view.child(
                            div()
                                .px_2()
                                .pb_1()
                                .text_size(px(11.))
                                .line_height(px(16.5))
                                .font(crate::ui::theme::heading_font())
                                .text_color(muted.opacity(0.6))
                                .child(group_label.to_uppercase()),
                        )
                    })
                    .children(identity)
                    .children(pages.into_iter().map(|page| {
                        let active = page.id == self.active.id;
                        let locked = account::locked(page.id, page.requires_pro, &account);
                        let tint = if active { colors.foreground } else { muted };
                        let group = SharedString::from(format!("settings-nav-{}", page.id));
                        let page_label = crate::i18n::t_resolved(page.label, cx);
                        nav_item(page.id, active, colors, surface)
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
            .w(SIDEBAR_WIDTH)
            .h_full()
            .flex_shrink_0()
            .px_2()
            .flex()
            .flex_col()
            .child(header)
            .child(crate::application::toasts::keep_clear())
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

    fn identity_row(
        &self,
        account: &account::Account,
        colors: &Theme,
        surface: gpui::Hsla,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let active = self.active.id == "profile";
        let email = account
            .user
            .as_ref()
            .and_then(|user| user.email.as_deref())
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_owned);
        let name = self
            .profile
            .as_ref()
            .map(|(_, card, _)| card.read(cx).label(cx))
            .filter(|name| !name.is_empty());
        let photo = self
            .profile
            .as_ref()
            .and_then(|(_, card, _)| card.read(cx).photo().cloned());
        let (title, detail) = if account.signed_in() {
            let title = name
                .clone()
                .or_else(|| email.clone())
                .unwrap_or_else(|| crate::i18n::t("Profile", cx).to_owned());
            let detail = email.filter(|email| *email != title);
            (title, detail)
        } else {
            let sign_in = crate::i18n::t("Sign in to Anarlog", cx).to_owned();
            match name.clone() {
                Some(name) => (name, Some(sign_in)),
                None => (sign_in, None),
            }
        };
        let label = match &detail {
            Some(detail) => format!("{title}, {detail}"),
            None => title.clone(),
        };
        div()
            .id("settings-identity")
            .debug_selector(|| "settings-identity".into())
            .a11y_row(label, active)
            .px_2()
            .py(px(6.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(10.))
            .rounded(if detail.is_some() {
                radius::LG
            } else {
                radius::FULL
            })
            .border_1()
            .border_color(gpui::transparent_black())
            .cursor_pointer()
            .when(active, |row| row.border_color(colors.border).bg(surface))
            .when(!active, |row| {
                row.hover(|style| style.bg(surface.opacity(0.7)))
            })
            .on_click(
                cx.listener(|this, _, _, cx| this.select_page(navigation::page("profile"), cx)),
            )
            .child(profile::avatar(
                name.as_deref().unwrap_or_default(),
                photo.as_ref(),
                28.,
                colors,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(title),
                    )
                    .children(detail.map(|detail| {
                        div()
                            .truncate()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(detail)
                    })),
            )
    }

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

    fn header(&self, colors: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let title = crate::i18n::t_resolved(self.title(cx), cx);
        let add = crate::i18n::t_resolved("Add model", cx);
        let action = if navigation::AiPage::of(self.active).is_some() && self.service.is_none() {
            Some(
                Button::new("add-model", ButtonVariant::Outline, colors)
                    .child(controls::icon(
                        "editor/PlusIcon.svg",
                        14.,
                        colors.foreground,
                    ))
                    .label(add.text)
                    .a11y_language(add.locale)
                    .debug_selector(|| "add-model".into())
                    .on_click(cx.listener(|this, _, _, cx| this.open_add_model(cx)))
                    .into_any_element(),
            )
        } else {
            (self.active.id == "imports" && self.service.is_none())
                .then(|| local::imports_view::documentation_button(colors, cx).into_any_element())
        };
        let (action, stacked) = if self.service.is_none() && self.active.id == "shortcuts" {
            let (action, stacked) = self.shortcut_search(colors, window, cx);
            (Some(action), stacked)
        } else {
            (action, None)
        };
        let inset = crate::zoom::window_controls_top(cx);
        let height = (inset + BUTTON_HEIGHT).max(px(48.));
        let header = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .child(
                crate::platform::windows::title_area()
                    .flex_auto()
                    .h(height)
                    .pt(if crate::ui::heading_script::needs_sans(title.text) {
                        inset.max(px(2.))
                    } else {
                        inset
                    })
                    .pl_5()
                    .child(
                        div().h(px(28.)).flex().items_center().child(
                            controls::page_title(title.text)
                                .debug_selector(|| "settings-title".into())
                                .a11y_language(title.locale),
                        ),
                    ),
            )
            .children(action.map(|action| {
                div()
                    .ml_auto()
                    .h(height)
                    .pt((inset - px(2.)).max(px(0.)))
                    .pl_3()
                    .pr_5()
                    .child(div().h(BUTTON_HEIGHT).flex().items_center().child(action))
            }));
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(header)
            .children(stacked.map(|row| div().px_5().pb_2().child(row)))
    }

    fn clear_shortcut_search(&mut self, cx: &mut Context<Self>) {
        self.shortcut_search
            .update(cx, |search, cx| search.set_text(String::new(), cx));
        self.filter_shortcuts(String::new(), cx);
    }

    fn filter_shortcuts(&mut self, query: String, cx: &mut Context<Self>) {
        if let Some(preferences) = &self.preferences {
            preferences.update(cx, |view, cx| {
                view.shortcut_query = query;
                cx.notify();
            });
        }
        cx.notify();
    }

    fn shortcut_search(
        &self,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (gpui::AnyElement, Option<gpui::AnyElement>) {
        let label = crate::i18n::t_resolved("Search shortcuts", cx);
        let clear = crate::i18n::t_resolved("Clear search", cx);
        let searching = !self.shortcut_search.read(cx).buffer.text.is_empty();
        let focused = self.shortcut_search.focus_handle(cx).is_focused(window);
        let expanded = focused || searching;
        let stacked = expanded && window.viewport_size().width < px(716.);
        let muted = colors.muted_foreground;
        let hover = colors.accent;
        let button = div()
            .id("shortcut-search-button")
            .debug_selector(|| "shortcut-search-button".into())
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .track_focus(&self.shortcut_search_button.clone().tab_stop(!expanded))
            .size(px(28.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(radius::FULL)
            .cursor_pointer()
            .when(!expanded, |button| {
                button
                    .hover(move |style| style.bg(hover))
                    .focus_visible(move |style| style.bg(hover))
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.cancel_shortcut_capture(cx);
                this.shortcut_search
                    .update(cx, |input, cx| input.focus_handle(cx).focus(window, cx));
                cx.notify();
            }))
            .child(controls::icon(
                "Search01Icon.svg",
                16.,
                if expanded { muted } else { colors.foreground },
            ));
        if !expanded {
            return (button.into_any_element(), None);
        }
        let field = div()
            .id("shortcut-search")
            .debug_selector(|| "shortcut-search".into())
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.cancel_shortcut_capture(cx)))
            .h(px(32.))
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .text_sm()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.cancel_shortcut_capture(cx);
                    this.clear_shortcut_search(cx);
                    this.shortcut_search_button.focus(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(20.))
                    .line_height(px(20.))
                    .flex()
                    .items_center()
                    .child(controls::localized_input(
                        &self.shortcut_search,
                        label.locale,
                    )),
            )
            .when(searching, |field| {
                field.child(
                    div()
                        .id("clear-shortcut-search")
                        .a11y_button(clear.text)
                        .a11y_language(clear.locale)
                        .group("clear-shortcut-search")
                        .size(px(20.))
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_shortcut_search(cx);
                            this.shortcut_search
                                .update(cx, |search, cx| search.focus_handle(cx).focus(window, cx));
                        }))
                        .child(
                            controls::icon("product/XIcon.svg", 13., muted)
                                .group_hover("clear-shortcut-search", |style| {
                                    style.text_color(colors.foreground)
                                }),
                        ),
                )
            });
        if stacked {
            let field = field
                .w_full()
                .pl_3()
                .pr_1()
                .rounded(radius::FULL)
                .when(focused, |field| field.bg(colors.muted));
            return (button.into_any_element(), Some(field.into_any_element()));
        }
        let field = div()
            .w(px(192.))
            .h(px(32.))
            .flex()
            .items_center()
            .rounded(radius::FULL)
            .border_1()
            .border_color(if focused { colors.ring } else { colors.input })
            .child(button)
            .child(field.flex_1().pr_1());
        (field.into_any_element(), None)
    }

    fn notice(&self, colors: &Theme) -> Option<gpui::Stateful<Div>> {
        (!self.notice.is_empty()).then(|| {
            div()
                .id("settings-notice")
                .debug_selector(|| "settings-notice".into())
                .a11y_status(self.notice.clone(), true)
                .text_sm()
                .text_color(colors.alert_foreground)
                .child(self.notice.clone())
        })
    }

    fn page(&mut self, colors: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let preferences = self.service.is_none()
            && matches!(
                self.active.id,
                "app"
                    | "notifications"
                    | "shortcuts"
                    | "meetings"
                    | "privacy"
                    | "dictation"
                    | "todo"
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
        ) && let Some(page) = self.account_page(colors, window, cx)
        {
            return page;
        }
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children(self.notice(colors))
            .when_some(self.service.clone(), |view, service| view.child(service))
            .when_some(
                navigation::AiPage::of(self.active).filter(|_| self.service.is_none()),
                |view, page| {
                    let subtitle = crate::i18n::t_resolved(page.subtitle(), cx);
                    let local_models = self
                        .local_models
                        .as_ref()
                        .map(|(view, _)| view.clone())
                        .filter(|view| !view.read(cx).shows_nothing());
                    let content = match page {
                        navigation::AiPage::Voice => {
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
                        navigation::AiPage::Intelligence => div()
                            .flex()
                            .flex_col()
                            .gap_10()
                            .children(self.providers.get(1).cloned())
                            .children(local_models),
                    };
                    view.child(
                        controls::description(subtitle.text, colors).a11y_language(subtitle.locale),
                    )
                    .child(content)
                },
            )
    }
}

impl ProductPane {
    fn add_model_dialog(
        &self,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let page = navigation::AiPage::of(self.active)
            .filter(|_| self.add_model && self.service.is_none())?;
        let models = self
            .local_models
            .as_ref()
            .map(|(view, _)| view.read(cx).addable_models())
            .unwrap_or_default();
        let title = crate::i18n::t_resolved("Add model", cx);
        let subtitle = crate::i18n::t_resolved(page.subtitle(), cx);
        let cancel = crate::i18n::t_resolved("Cancel", cx);
        let group = |label: &'static str, cx: &mut Context<Self>| {
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .line_height(px(16.))
                .font(crate::ui::theme::heading_font())
                .text_color(colors.muted_foreground)
                .child(crate::i18n::t(label, cx))
        };
        let entry = |id: String, name: SharedString| {
            div()
                .id(SharedString::from(id.clone()))
                .debug_selector(move || id.clone())
                .a11y_button(name.clone())
                .a11y_language(crate::i18n::SOURCE_LOCALE)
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
                .child(name)
        };
        let empty = models.is_empty().then(|| {
            let text = crate::i18n::t_resolved("No on-device models to add.", cx);
            controls::description(text.text, colors).a11y_language(text.locale)
        });
        let model_group = (!models.is_empty()).then(|| group("On-device models", cx));
        let model_entries = models
            .into_iter()
            .map(|row| {
                let id = row.id.clone();
                entry(format!("add-model-{id}"), row.title.to_string().into()).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.add_model = false;
                        if let Some((view, _)) = &this.local_models {
                            view.update(cx, |view, cx| view.add_model(id.clone(), cx));
                        }
                        cx.notify();
                    }),
                )
            })
            .collect::<Vec<_>>();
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
                            .font(crate::ui::theme::heading_font())
                            .child(title.text),
                    )
                    .child(
                        controls::description(subtitle.text, colors).a11y_language(subtitle.locale),
                    ),
            )
            .child(
                div()
                    .id("add-model-options")
                    .debug_selector(|| "add-model-options".into())
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(empty)
                    .children(model_group)
                    .children(model_entries),
            )
            .child(
                div().flex().justify_end().child(
                    workspace_list::dialog_button("dialog-cancel", cancel.text, false, *colors)
                        .a11y_language(cancel.locale)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.add_model = false;
                            cx.notify();
                        })),
                ),
            );
        Some(workspace_list::modal(window, dialog.into_any_element()))
    }
}

impl Render for ProductPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let account = account::current(cx);
        self.profile(&account, cx);
        let surface = if dark { colors.accent } else { colors.card };
        let sidebar = self.sidebar(&colors, surface, window, cx);
        let header = self.header(&colors, window, cx);
        let page = self.page(&colors, window, cx);
        let dialog = self.sign_out_dialog(&colors, cx);
        let add_model = self.add_model_dialog(&colors, window, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .bg(colors.background)
            .text_color(colors.foreground)
            .font_family(system_font(cx))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if !event.is_held {
                    this.ignored_repeats.retain(|ignored| *ignored != key);
                } else if this.ignored_repeats.contains(&key)
                    && this.tab_enters_general(cx)
                    && !this.search.focus_handle(cx).is_focused(window)
                {
                    cx.stop_propagation();
                }
            }))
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
                    .bg(surface)
                    .border_l(DIVIDER_WIDTH)
                    .border_color(colors.border)
                    .child(header)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("product-content")
                                    .track_scroll(&self.content_scroll)
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .px_5()
                                    .pt(CONTENT_TOP)
                                    .pb_6()
                                    .child(page),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(CONTENT_TOP)
                                    .bg(gpui::linear_gradient(
                                        180.,
                                        gpui::linear_color_stop(surface, 0.),
                                        gpui::linear_color_stop(surface.opacity(0.), 1.),
                                    )),
                            ),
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
        for _ in 0..400 {
            if cx.debug_bounds("settings-whats-new").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }

        let back = cx.debug_bounds("settings-back").expect("the back arrow");
        let title = cx
            .debug_bounds("settings-title")
            .expect("the header's title");
        assert_eq!(
            title.center().y,
            back.center().y,
            "{title:?} beside {back:?}"
        );
        assert!(title.left() > back.right());
        assert_eq!(
            back.left(),
            cx.update(|_, cx| crate::zoom::window_controls_gutter(cx))
        );

        let button = cx
            .debug_bounds("settings-whats-new")
            .expect("About's What's new button");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(*opened.lock().unwrap(), vec!["changelog"]);

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct Underlined(Entity<ProductPane>);

    impl Render for Underlined {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().underline().child(self.0.clone())
        }
    }

    #[gpui::test]
    fn a_settings_title_has_room_for_marks_at_every_size(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::new("th"));
        });
        let directory = tempfile::tempdir().unwrap();
        cx.set_global(crate::zoom::Zoom::load(directory.path().join("zoom")));
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: runtime.clone(),
                    },
                    ProductRoute::Settings,
                    window,
                    cx,
                )
            });
            pane.update(cx, |pane, cx| {
                pane.select_page(navigation::page("notifications"), cx)
            });
            Underlined(pane)
        });
        cx.simulate_resize(gpui::size(px(900.), px(600.)));
        for factor in crate::zoom::STEPS {
            cx.update(|_, cx| crate::zoom::set(factor, cx));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let title = cx.debug_bounds("settings-title").unwrap();
            let mask = cx.update(|window, _| {
                let scale = window.scale_factor();
                window
                    .painted_underlines()
                    .iter()
                    .map(|line| (line.bounds, line.content_mask.bounds))
                    .map(|(line, mask)| {
                        (
                            line.map(|length| px(length.as_f32() / scale)),
                            mask.map(|length| px(length.as_f32() / scale)),
                        )
                    })
                    .find(|(line, _)| title.contains(&line.origin))
                    .expect("the title's text")
                    .1
            });
            let content =
                view.read_with(cx, |view, cx| view.0.read(cx).content_scroll.bounds().top());
            assert!(
                mask.top() <= title.top() - px(2.)
                    && mask.bottom() >= title.bottom() + px(4.)
                    && mask.right() >= title.right() + px(4.)
                    && content >= title.bottom() + px(4.),
                "{factor}: {title:?} in {mask:?} above {content:?}"
            );
        }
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
                ProductRoute::Account,
                "profile",
                "insights",
                "page-link-insights",
            ),
            (
                ProductRoute::Billing,
                "plan",
                "referrals",
                "page-link-referrals",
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
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !pane.read_with(cx, |pane, cx| {
                pane.profile
                    .as_ref()
                    .is_none_or(|(_, card, _)| card.read(cx).loaded_for_test())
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

        pane.update(cx, |pane, cx| {
            pane.search
                .update(cx, |search, cx| search.set_text("short".into(), cx));
            pane.select_page(navigation::page("shortcuts"), cx);
            pane.start_recording_shortcut_capture(cx);
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        };
        let shown = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            cx.debug_bounds(selector).is_some()
        };
        draw(cx);
        assert!(shown(cx, "shortcut-keys:Bold"));

        let button = cx.debug_bounds("shortcut-search-button").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        draw(cx);
        assert!(!pane.read_with(cx, |pane, cx| pane.is_capturing_shortcut(cx)));
        cx.simulate_input("code block");
        draw(cx);
        assert!(shown(cx, "shortcut-keys:Code block"));
        assert!(!shown(cx, "shortcut-keys:Bold"));

        let search = if cfg!(target_os = "macos") {
            "⌘k"
        } else {
            "ctrl+k"
        };
        pane.update(cx, |pane, cx| pane.clear_shortcut_search(cx));
        cx.simulate_input(search);
        draw(cx);
        assert!(shown(cx, "shortcut-keys:Search"));
        assert!(!shown(cx, "shortcut-keys:Find"));

        pane.update(cx, |pane, cx| pane.clear_shortcut_search(cx));
        cx.simulate_input("no such shortcut");
        draw(cx);
        assert!(cx.debug_bounds("shortcut-search-empty").is_some());
        assert!(!shown(cx, "shortcut-keys:Search"));

        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(shown(cx, "shortcut-keys:Bold"));
        assert!(cx.debug_bounds("shortcut-search-empty").is_none());
        cx.update(|window, cx| {
            let pane = pane.read(cx);
            assert!(pane.shortcut_search_button.is_focused(window));
            assert_eq!(pane.search.read(cx).buffer.text, "short");
        });

        let button = cx.debug_bounds("shortcut-search-button").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.simulate_input("bold");
        draw(cx);
        assert!(!shown(cx, "shortcut-keys:Italic"));
        pane.update(cx, |pane, cx| {
            pane.select_page(navigation::page("app"), cx);
            pane.select_page(navigation::page("shortcuts"), cx);
        });
        draw(cx);
        assert!(
            shown(cx, "shortcut-keys:Italic"),
            "the search resets when the page changes"
        );

        pane.update(cx, |pane, cx| {
            pane.shortcut_search
                .update(cx, |input, cx| input.set_text("bold".into(), cx));
            pane.filter_shortcuts("bold".into(), cx);
        });
        cx.update(|window, cx| {
            let preferences = pane.read(cx).preferences.clone().unwrap();
            let focus = preferences.read(cx).recording_shortcut_focus.clone();
            focus.focus(window, cx);
        });
        pane.update(cx, |pane, cx| pane.start_recording_shortcut_capture(cx));
        draw(cx);
        let field = cx.debug_bounds("shortcut-search").unwrap();
        cx.simulate_click(field.center(), Modifiers::none());
        draw(cx);
        assert!(
            !pane.read_with(cx, |pane, cx| pane.is_capturing_shortcut(cx)),
            "focusing the search field ends an assignment"
        );
        pane.update(cx, |pane, cx| {
            pane.set_scope(
                Scope {
                    account_id: Some("other".into()),
                    ..Scope::default()
                },
                cx,
            )
        });
        assert!(pane.read_with(cx, |pane, cx| {
            pane.shortcut_search.read(cx).buffer.text.is_empty()
        }));

        drop(pane);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct LapsedCloud(RuntimeHandle, cloud::calls::SyncState);

    impl cloud::calls::CloudCalls for LapsedCloud {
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
            _: &'static str,
            _: Vec<(&'static str, String)>,
            _: Option<&'static str>,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<()>> {
            unreachable!()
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
            Box::pin(async { Ok(serde_json::json!({ "devices": [] })) })
        }
        fn sync_state(
            &self,
        ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<cloud::calls::SyncState>>
        {
            let state = self.1.clone();
            Box::pin(async { Ok(state) })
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
        fn runtime(&self) -> Option<RuntimeHandle> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn after_pro_lapses_sync_settings_can_still_send_new_notes_back_to_personal() {
        use gpui::accesskit::Role;

        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let home = |set_device: bool| {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        let pool = services.db.pool();
                        anlg_db_app::claim_cloudsync_workspace(pool, "me")
                            .await
                            .unwrap();
                        let device = anlg_db_app::ensure_device_home(pool).await.unwrap();
                        let mut conn = pool.acquire().await.unwrap();
                        if set_device {
                            sqlx::query(
                                "INSERT INTO folders (id, path) VALUES ('clients', 'Clients')",
                            )
                            .execute(&mut *conn)
                            .await
                            .unwrap();
                            anlg_db_app::set_note_home_default(&mut conn, &device)
                                .await
                                .unwrap();
                            anlg_db_app::set_note_home_folder_rule(
                                &mut conn,
                                "Clients",
                                Some(&device),
                            )
                            .await
                            .unwrap();
                        }
                        let in_clients = anlg_db_app::NewNoteOrigin {
                            folder_path: Some("Clients"),
                            ..Default::default()
                        };
                        Ok(anlg_db_app::resolve_note_home(&mut conn, in_clients)
                            .await
                            .unwrap())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        home(true);
        let cloud = LapsedCloud(runtime.clone(), Default::default());
        let pane_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(1600.)),
            move |cx| {
                cx.set_global(crate::i18n::LocaleState::new("en"));
                cx.set_global(cloud::calls::AccountCloud(Arc::new(cloud)));
                account::set(
                    account::Account {
                        user: Some(account::User {
                            id: "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b".into(),
                            email: Some("alex@example.com".into()),
                            created_at: None,
                        }),
                        claims: Some(account::Claims {
                            subscription_status: Some("canceled".into()),
                            ..account::Claims::default()
                        }),
                        workspaces: Some(vec![].into()),
                        ..account::Account::default()
                    },
                    cx,
                );
            },
            move |window, cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: pane_runtime,
                    },
                    ProductRoute::CloudSync,
                    window,
                    cx,
                )
            },
        );
        let picker = || {
            let tree = window.draw_tree();
            tree.all()
                .into_iter()
                .find(|node| {
                    node.role() == Role::ComboBox
                        && node.value() == Some(cloud::note_homes_view::device_name())
                })
                .map(|node| node.id)
        };
        block_until("the note home reset", || picker().is_some());
        window.press(picker().unwrap());
        let personal = window.draw_tree().find(Role::ListBoxOption, "Personal").id;
        window.press(personal);
        block_until("new notes back in Personal", || {
            window
                .draw_tree()
                .all()
                .into_iter()
                .any(|node| node.role() == Role::ComboBox && node.value() == Some("Personal"))
        });
        let folders = window
            .draw_tree()
            .all()
            .into_iter()
            .find(|node| node.label() == "Folders" && node.expanded().is_some())
            .unwrap()
            .id;
        window.press(folders);
        block_until("the folder rule", || picker().is_some());
        window.press(picker().unwrap());
        let not_set = window.draw_tree().find(Role::ListBoxOption, "Not set").id;
        window.press(not_set);
        block_until("the section to go once nothing is kept here", || {
            window
                .draw_tree()
                .try_find(Role::Heading, "Where notes are kept")
                .is_none()
        });
        assert_eq!(home(false), "me");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn narrow_settings_keep_sync_sign_in_and_the_profile_name_in_view() {
        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let pane_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(500.), px(900.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: pane_runtime,
                    },
                    ProductRoute::CloudSync,
                    window,
                    cx,
                )
            },
        );
        let bounds = |role, name: &str| {
            block_until(name, || window.draw_tree().try_find(role, name).is_some());
            window.draw_tree().find(role, name).raw().bounds().unwrap()
        };
        assert!(bounds(Role::Button, "Sign in").x1 <= 480.);
        window.update_view(|pane, _, cx| pane.select_page(navigation::page("profile"), cx));
        assert!(bounds(Role::TextInput, "Name").width() >= 100.);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn narrow_settings_keep_signed_in_buttons_in_view() {
        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cloud = LapsedCloud(runtime.clone(), Default::default());
        let pane_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(427.), px(900.)),
            move |cx| {
                cx.set_global(crate::i18n::LocaleState::new("en"));
                cx.set_global(cloud::calls::AccountCloud(Arc::new(cloud)));
                account::set(
                    account::Account {
                        user: Some(account::User {
                            id: "synthetic-user".into(),
                            email: Some("alex@example.com".into()),
                            created_at: None,
                        }),
                        claims: Some(account::Claims {
                            entitlements: vec!["hyprnote_pro".into()],
                            subscription_status: Some("active".into()),
                            ..account::Claims::default()
                        }),
                        workspaces: Some(Arc::from([])),
                        ..account::Account::default()
                    },
                    cx,
                );
            },
            move |window, cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: pane_runtime,
                    },
                    ProductRoute::CloudSync,
                    window,
                    cx,
                )
            },
        );
        for (page, name, lines) in [
            ("sync", "Sync now", 1.),
            ("sync", "Add device", 1.),
            ("profile", "Edit in Contacts", 1.),
            ("profile", "Manage sign-in methods", 2.),
        ] {
            window.update_view(|pane, _, cx| pane.select_page(navigation::page(page), cx));
            block_until(name, || {
                window.draw_tree().try_find(Role::Button, name).is_some()
            });
            let tree = window.draw_tree();
            let button = tree.find(Role::Button, name).raw().bounds().unwrap();
            assert!(button.x1 <= 407., "{name} ends at {}", button.x1);
            assert!(
                button.height() >= 16. * lines + 8.,
                "{name} is {} tall",
                button.height()
            );
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn narrow_sync_settings_keep_the_recovery_action_in_view_during_device_approval() {
        use crate::{i18n, test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role;

        let label = i18n::t_for("de", "Use recovery key instead");
        for block in [
            cloud::calls::SyncBlock::ApprovalPending,
            cloud::calls::SyncBlock::ApprovalDenied,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let cloud = LapsedCloud(
                runtime.clone(),
                cloud::calls::SyncState {
                    enabled: true,
                    block: Some(block.clone()),
                    ..Default::default()
                },
            );
            let pane_runtime = runtime.clone();
            let window = TestA11yWindow::open(
                gpui::size(px(500.), px(900.)),
                move |cx| {
                    cx.set_global(i18n::LocaleState::new("de"));
                    cx.set_global(cloud::calls::AccountCloud(Arc::new(cloud)));
                    account::set(
                        account::Account {
                            user: Some(account::User {
                                id: "synthetic-user".into(),
                                email: Some("alex@example.com".into()),
                                created_at: None,
                            }),
                            claims: Some(account::Claims {
                                entitlements: vec!["hyprnote_pro".into()],
                                ..account::Claims::default()
                            }),
                            workspaces: Some(Arc::from([])),
                            ..account::Account::default()
                        },
                        cx,
                    );
                },
                move |window, cx| {
                    ProductPane::new(
                        LaneContext {
                            runtime: pane_runtime,
                        },
                        ProductRoute::CloudSync,
                        window,
                        cx,
                    )
                },
            );
            let button = || {
                window
                    .draw_tree()
                    .try_find(Role::Button, &label)
                    .map(|node| (node.id, node.raw().bounds().unwrap()))
            };
            block_until("the recovery action", || button().is_some());
            let (id, bounds) = button().unwrap();
            assert!(
                bounds.x1 <= 485.,
                "{block:?} puts the recovery action's edge at {}",
                bounds.x1
            );
            window.press(id);
            block_until("the recovery dialog", || {
                !window.draw_tree().root().items(Role::Dialog).is_empty()
            });
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[test]
    fn signed_in_sync_settings_are_tagged_with_the_language_they_are_shown_in() {
        use crate::{i18n, test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO folders (id, path) VALUES ('clients', 'Clients')")
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let cloud = LapsedCloud(runtime.clone(), Default::default());
        let pane_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(1600.)),
            move |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(cloud::calls::AccountCloud(Arc::new(cloud)));
                account::set(
                    account::Account {
                        user: Some(account::User {
                            id: "synthetic-user".into(),
                            email: Some("alex@example.com".into()),
                            created_at: None,
                        }),
                        claims: Some(account::Claims {
                            entitlements: vec!["hyprnote_pro".into()],
                            ..account::Claims::default()
                        }),
                        workspaces: Some(Arc::from([])),
                        ..account::Account::default()
                    },
                    cx,
                );
            },
            move |window, cx| {
                ProductPane::new(
                    LaneContext {
                        runtime: pane_runtime,
                    },
                    ProductRoute::CloudSync,
                    window,
                    cx,
                )
            },
        );
        block_until("where notes are kept", || {
            window
                .draw_tree()
                .try_find(Role::Group, "New notes")
                .is_some()
        });
        for locale in ["ko", "ar", "en"] {
            window.set_locale(locale);
            let tree = window.draw_tree();
            for (role, msgid) in [
                (Role::Switch, "Cloud sync"),
                (Role::Button, "Sync now"),
                (Role::Button, "Add device"),
                (Role::Group, "New notes"),
            ] {
                let text = i18n::t_resolved_for(locale, msgid);
                assert_eq!(
                    tree.find(role, text.text).effective_language(),
                    Some(text.locale),
                    "{msgid} in {locale}"
                );
            }
            let folders = i18n::t_resolved_for(locale, "Folders");
            assert!(tree.all().into_iter().any(|node| {
                node.label() == folders.text
                    && node.expanded().is_some()
                    && node.effective_language() == Some(folders.locale)
            }));
            let personal = i18n::t_resolved_for(locale, "Personal");
            let picker = tree
                .all()
                .into_iter()
                .find(|node| node.role() == Role::ComboBox && node.value() == Some(personal.text))
                .unwrap();
            assert_eq!(picker.effective_language(), Some(personal.locale));
            assert_eq!(
                picker.label(),
                i18n::t_resolved_for(locale, "New notes").text
            );
            let sync_now = tree.find(Role::Button, i18n::t_resolved_for(locale, "Sync now").text);
            assert!(sync_now.disabled());
            window.press(picker.id);
            assert_eq!(
                window
                    .draw_tree()
                    .find(Role::ListBoxOption, personal.text)
                    .effective_language(),
                Some(personal.locale)
            );
            window.press(picker.id);
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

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
