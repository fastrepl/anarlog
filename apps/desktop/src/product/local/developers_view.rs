use std::{sync::Arc, time::Duration};

use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use gpui::{
    Animation, AnimationExt, AnyElement, ClipboardItem, Context, Div, ElementId, Entity,
    EventEmitter, Global, Render, SharedString, Subscription, Transformation, Window, div, img,
    percentage, prelude::*, px, rgb, svg,
};
use sqlx::SqlitePool;

use super::{
    developers::{CliState, CliStatus, DeveloperTools, SkillAgent, SkillAgentStatus},
    failure,
    webhooks::{self, WebhookInfo},
};
use crate::i18n;
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant, floating};
use crate::{
    application::toasts,
    product::{
        PlanRequired, account,
        account_view::plan_gate,
        cloud::cloud_api::{CloudApi, CloudApiKey},
        controls,
        sharing::SharingCloud,
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{MEDIUM, Theme, monospace_font, radius, theme},
    },
};

const GUIDE_URL: &str = "https://docs.anarlog.so/agents/overview";

#[derive(Clone)]
pub struct Developers {
    pub runtime: RuntimeHandle,
    pub tools: DeveloperTools,
}

impl Global for Developers {}

impl Developers {
    fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(DeveloperTools) -> std::result::Result<T, String> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let (runtime, tools) = (self.runtime.clone(), self.tools.clone());
        Box::pin(async move {
            runtime
                .service(move |_| async move {
                    tokio::task::spawn_blocking(move || work(tools))
                        .await
                        .map_err(failure)?
                        .map_err(failure)
                })?
                .receive()
                .await
        })
    }

    fn db<T: Send + 'static, F>(
        &self,
        work: impl FnOnce(SqlitePool) -> F + Send + 'static,
    ) -> BoxFuture<'static, Result<T>>
    where
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .service(move |services| work(services.db.pool().clone()))?
                .receive()
                .await
        })
    }
}

enum Load<T> {
    Pending,
    Ready(T),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Success,
    Error,
}

const SIGN_IN_FAILED: &str = "cloud-api-sign-in-failed";

pub struct DevelopersView {
    cli: Load<CliStatus>,
    installing: bool,
    agents: Vec<SkillAgentStatus>,
    skill_menu: bool,
    adding_skill: bool,
    cloud_user: Option<Arc<str>>,
    settings: Load<bool>,
    settings_requested: bool,
    toggling: bool,
    signing_in: bool,
    keys: Vec<CloudApiKey>,
    created_key: Option<String>,
    creating_key: bool,
    key_name: Entity<TextInput>,
    webhooks: Vec<WebhookInfo>,
    created_secret: Option<String>,
    creating_webhook: bool,
    testing: bool,
    webhook_url: Entity<TextInput>,
    loaded_local: bool,
    advanced: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PlanRequired> for DevelopersView {}

impl DevelopersView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let key_name =
            cx.new(|cx| TextInput::new(i18n::t("Key name (e.g. Claude Code)", cx), cx).inline());
        let webhook_url =
            cx.new(|cx| TextInput::new("https://example.com/webhooks/anarlog", cx).inline());
        let subscriptions = vec![
            cx.subscribe(&key_name, |this, _, event, cx| match event {
                InputEvent::Submitted => this.create_key(cx),
                _ => cx.notify(),
            }),
            cx.subscribe(&webhook_url, |this, _, event, cx| match event {
                InputEvent::Submitted => this.create_webhook(cx),
                _ => cx.notify(),
            }),
            cx.observe_global::<i18n::LocaleState>(|this, cx| {
                let placeholder = i18n::t("Key name (e.g. Claude Code)", cx);
                this.key_name
                    .update(cx, |input, _| input.set_placeholder(placeholder));
                cx.notify();
            }),
            cx.observe_global::<Developers>(|this, cx| this.load_local(cx)),
            cx.observe_global::<account::Account>(|this, cx| this.sync_cloud(cx)),
            cx.observe_global::<CloudApi>(|this, cx| this.sync_cloud(cx)),
        ];
        let mut view = Self {
            cli: Load::Pending,
            installing: false,
            agents: Vec::new(),
            skill_menu: false,
            adding_skill: false,
            cloud_user: None,
            settings: Load::Pending,
            settings_requested: false,
            toggling: false,
            signing_in: false,
            keys: Vec::new(),
            created_key: None,
            creating_key: false,
            key_name,
            webhooks: Vec::new(),
            created_secret: None,
            creating_webhook: false,
            testing: false,
            webhook_url,
            loaded_local: false,
            advanced: false,
            _subscriptions: subscriptions,
        };
        view.load_local(cx);
        view.sync_cloud(cx);
        view
    }

    pub fn open_advanced(&mut self, cx: &mut Context<Self>) {
        if !self.advanced {
            self.advanced = true;
            cx.notify();
        }
    }

    fn advanced_toggle(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let label = i18n::t_resolved("Advanced", cx);
        controls::disclosure(
            "advanced-developers",
            label.text,
            self.advanced,
            colors,
            cx.listener(|this, _, _, cx| {
                this.advanced = !this.advanced;
                this.skill_menu = false;
                cx.notify();
            }),
        )
        .a11y_language(label.locale)
        .into_any_element()
    }

    fn run<T: 'static>(
        &mut self,
        work: BoxFuture<'static, Result<T>>,
        done: impl FnOnce(&mut Self, Result<T>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn toast(&mut self, tone: Tone, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        match tone {
            Tone::Success => toasts::success(message, cx),
            Tone::Error => toasts::error(message, cx),
        }
    }

    fn toast_resolved(
        &mut self,
        tone: Tone,
        text: impl Into<SharedString>,
        locale: &'static str,
        cx: &mut Context<Self>,
    ) {
        let toast = match tone {
            Tone::Success => toasts::Toast::success(text),
            Tone::Error => toasts::Toast::error(text),
        };
        toasts::show(toast.locale(locale), cx);
    }

    fn copy(&mut self, text: String, message: &'static str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let resolved = i18n::t_resolved(message, cx);
        self.toast_resolved(Tone::Success, resolved.text, resolved.locale, cx);
    }

    fn load_local(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        if std::mem::replace(&mut self.loaded_local, true) {
            return;
        }
        self.run(
            developers.blocking(|tools| Ok(tools.cli_status())),
            |this, result, _| {
                this.cli = match result {
                    Ok(status) => Load::Ready(status),
                    Err(error) => Load::Failed(error.to_string()),
                }
            },
            cx,
        );
        self.load_agents(cx);
        self.load_webhooks(cx);
    }

    fn load_agents(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        self.run(
            developers.blocking(|tools| Ok(tools.skill_agents())),
            |this, result, _| {
                if let Ok(agents) = result {
                    this.agents = agents;
                }
            },
            cx,
        );
    }

    fn install_cli(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        self.installing = true;
        self.run(
            developers.blocking(|tools| tools.install_cli()),
            |this, result, cx| {
                this.installing = false;
                match result {
                    Ok(status) => {
                        if status.state == CliState::Installed {
                            let (message, locale) = i18n::tf_resolved(
                                "{0} is ready to use",
                                &[("0", status.command_name.as_str())],
                                cx,
                            );
                            this.toast_resolved(Tone::Success, message, locale, cx);
                        } else if let Some(details) = status.details.clone() {
                            this.toast(Tone::Error, details, cx);
                        } else {
                            let (message, locale) = i18n::tf_resolved(
                                "{0} could not be installed",
                                &[("0", status.command_name.as_str())],
                                cx,
                            );
                            this.toast_resolved(Tone::Error, message, locale, cx);
                        }
                        this.cli = Load::Ready(status);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }

    fn replace_cli_keeping_backup(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        self.installing = true;
        self.run(
            developers.blocking(|tools| tools.replace_cli_keeping_backup()),
            |this, result, cx| {
                this.installing = false;
                match result {
                    Ok(outcome) => {
                        let status = outcome.status;
                        if status.state == CliState::Installed {
                            match outcome.backup_path {
                                Some(backup) => {
                                    let (message, locale) = i18n::tf_resolved(
                                        "{command} replaced; previous file kept at {path}",
                                        &[
                                            ("command", status.command_name.as_str()),
                                            ("path", &backup.display().to_string()),
                                        ],
                                        cx,
                                    );
                                    this.toast_resolved(Tone::Success, message, locale, cx);
                                }
                                None => {
                                    let (message, locale) = i18n::tf_resolved(
                                        "{0} is ready to use",
                                        &[("0", status.command_name.as_str())],
                                        cx,
                                    );
                                    this.toast_resolved(Tone::Success, message, locale, cx);
                                }
                            }
                        } else {
                            let base = match status.details.clone() {
                                Some(details) => (details, i18n::SOURCE_LOCALE),
                                None => i18n::tf_resolved(
                                    "{0} could not be installed",
                                    &[("0", status.command_name.as_str())],
                                    cx,
                                ),
                            };
                            let (message, locale) = match outcome.backup_path {
                                Some(backup) => i18n::tf_resolved(
                                    "{message} Previous file kept at {path}.",
                                    &[
                                        ("message", &base.0),
                                        ("path", &backup.display().to_string()),
                                    ],
                                    cx,
                                ),
                                None => base,
                            };
                            this.toast_resolved(Tone::Error, message, locale, cx);
                        }
                        this.cli = Load::Ready(status);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }

    fn add_skill(&mut self, agents: Vec<SkillAgent>, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        self.skill_menu = false;
        self.adding_skill = true;
        self.run(
            developers.blocking(move |tools| {
                agents
                    .into_iter()
                    .map(|agent| tools.install_skill(agent))
                    .collect::<std::result::Result<Vec<_>, _>>()
            }),
            |this, result, cx| {
                this.adding_skill = false;
                match result {
                    Ok(added) => {
                        let (message, locale) = match added.as_slice() {
                            [one] => i18n::tf_resolved(
                                "Anarlog skill added to {0}",
                                &[("0", one.agent.display_name())],
                                cx,
                            ),
                            many => i18n::tf_resolved(
                                "Anarlog skill added to {0} agents",
                                &[("0", &many.len().to_string())],
                                cx,
                            ),
                        };
                        this.toast_resolved(Tone::Success, message, locale, cx);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
                this.load_agents(cx);
            },
            cx,
        );
    }

    fn sync_cloud(&mut self, cx: &mut Context<Self>) {
        let current = account::current(cx);
        let user = current.user.as_ref().map(|user| user.id.clone());
        if user != self.cloud_user {
            self.cloud_user = user;
            self.settings = Load::Pending;
            self.settings_requested = false;
            self.keys.clear();
            self.created_key = None;
        }
        let ready = current.claims.is_some();
        if !ready || !account::is_pro(cx) || self.settings_requested {
            cx.notify();
            return;
        }
        let Some(api) = cx.try_global::<CloudApi>().cloned() else {
            return;
        };
        self.settings_requested = true;
        self.run(
            api.settings(),
            |this, result, cx| match result {
                Ok(enabled) => {
                    this.settings = Load::Ready(enabled);
                    if enabled {
                        this.load_keys(cx);
                    }
                }
                Err(error) => this.settings = Load::Failed(error.to_string()),
            },
            cx,
        );
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            tracing::warn!("sign-in from Cloud API found no cloud service");
            self.sign_in_failed(cx);
            return;
        };
        self.await_sign_in(cloud.sign_in(), cx);
    }

    fn await_sign_in(&mut self, started: BoxFuture<'static, Result<()>>, cx: &mut Context<Self>) {
        self.signing_in = true;
        let work = Box::pin(async move {
            let result = started.await;
            if !matches!(result, Err(ServiceError::Cancelled | ServiceError::Closed)) {
                crate::log_err!(&result);
            }
            result
        });
        self.run(
            work,
            |this, result, cx| {
                this.signing_in = false;
                if let Err(error) = result
                    && !matches!(error, ServiceError::Cancelled | ServiceError::Closed)
                {
                    this.sign_in_failed(cx);
                }
            },
            cx,
        );
    }

    fn sign_in_failed(&mut self, cx: &mut Context<Self>) {
        let failed = i18n::t_resolved("Couldn't open sign-in. Try again.", cx);
        toasts::show(
            toasts::Toast::error(failed.text)
                .id(SIGN_IN_FAILED)
                .locale(failed.locale),
            cx,
        );
    }

    fn toggle_cloud(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(api) = cx.try_global::<CloudApi>().cloned() else {
            return;
        };
        self.toggling = true;
        self.run(
            api.set_enabled(enabled),
            |this, result, cx| {
                this.toggling = false;
                match result {
                    Ok(toggled) => {
                        this.settings = Load::Ready(toggled.enabled);
                        if toggled.enabled {
                            this.load_keys(cx);
                        }
                        let (tone, message, locale): (Tone, SharedString, &'static str) = if toggled
                            .backfill_failed
                        {
                            let resolved = i18n::t_resolved(
                                "Cloud API enabled, but existing meetings could not be uploaded. Anarlog will retry.",
                                cx,
                            );
                            (Tone::Error, resolved.text.into(), resolved.locale)
                        } else if toggled.enabled && toggled.uploaded == 1 {
                            let resolved =
                                i18n::t_resolved("Cloud API enabled — 1 meeting uploaded", cx);
                            (Tone::Success, resolved.text.into(), resolved.locale)
                        } else if toggled.enabled {
                            let (text, locale) = i18n::tf_resolved(
                                "Cloud API enabled — {uploaded} meetings uploaded",
                                &[("uploaded", &toggled.uploaded.to_string())],
                                cx,
                            );
                            (Tone::Success, text.into(), locale)
                        } else {
                            let resolved = i18n::t_resolved(
                                "Cloud API disabled and readable copies deleted",
                                cx,
                            );
                            (Tone::Success, resolved.text.into(), resolved.locale)
                        };
                        this.toast_resolved(tone, message, locale, cx);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }

    fn load_keys(&mut self, cx: &mut Context<Self>) {
        let Some(api) = cx.try_global::<CloudApi>().cloned() else {
            return;
        };
        self.run(
            api.keys(),
            |this, result, _| {
                if let Ok(keys) = result {
                    this.keys = keys;
                }
            },
            cx,
        );
    }

    fn create_key(&mut self, cx: &mut Context<Self>) {
        let Some(api) = cx.try_global::<CloudApi>().cloned() else {
            return;
        };
        if self.creating_key || !matches!(self.settings, Load::Ready(true)) {
            return;
        }
        let name = self.key_name.read(cx).buffer.text.trim().to_owned();
        let name = if name.is_empty() {
            i18n::t("Connector", cx).to_string()
        } else {
            name
        };
        self.key_name
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.creating_key = true;
        self.run(
            api.create_key(name),
            |this, result, cx| {
                this.creating_key = false;
                match result {
                    Ok(created) => {
                        this.created_key = Some(created.key);
                        this.load_keys(cx);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }

    fn revoke_key(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(api) = cx.try_global::<CloudApi>().cloned() else {
            return;
        };
        self.run(
            api.revoke_key(id),
            |this, result, cx| match result {
                Ok(()) => this.load_keys(cx),
                Err(error) => {
                    let (message, locale) = i18n::service_error(&error, cx);
                    this.toast_resolved(Tone::Error, message, locale, cx)
                }
            },
            cx,
        );
    }

    fn load_webhooks(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        self.run(
            developers.db(|pool| async move { webhooks::list(&pool).await }),
            |this, result, _| {
                if let Ok(list) = result {
                    this.webhooks = list;
                }
            },
            cx,
        );
    }

    fn create_webhook(&mut self, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        let url = self.webhook_url.read(cx).buffer.text.trim().to_owned();
        if url.is_empty() || self.creating_webhook {
            return;
        }
        self.webhook_url
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.creating_webhook = true;
        self.run(
            developers.db(move |pool| async move { webhooks::create(&pool, &url, &[]).await }),
            |this, result, cx| {
                this.creating_webhook = false;
                match result {
                    Ok(created) => {
                        this.created_secret = Some(created.secret);
                        this.load_webhooks(cx);
                    }
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }

    fn webhook_action(&mut self, id: String, action: WebhookAction, cx: &mut Context<Self>) {
        let Some(developers) = cx.try_global::<Developers>().cloned() else {
            return;
        };
        if action == WebhookAction::Test {
            self.testing = true;
        }
        self.run(
            developers.db(move |pool| async move {
                match action {
                    WebhookAction::Delete => webhooks::delete(&pool, &id).await.map(|()| None),
                    WebhookAction::SetActive(active) => {
                        webhooks::set_active(&pool, &id, active).await.map(|_| None)
                    }
                    WebhookAction::Test => webhooks::test(&pool, &id).await.map(Some),
                }
            }),
            move |this, result, cx| {
                if action == WebhookAction::Test {
                    this.testing = false;
                }
                match result {
                    Ok(Some(delivery)) if delivery.delivered => {
                        let (message, locale) = i18n::tf_resolved(
                            "Test delivered ({0})",
                            &[("0", &delivery.status.to_string())],
                            cx,
                        );
                        this.toast_resolved(Tone::Success, message, locale, cx);
                        this.load_webhooks(cx);
                    }
                    Ok(Some(delivery)) => {
                        let (message, locale) = i18n::tf_resolved(
                            "Test failed ({0})",
                            &[("0", &delivery.status.to_string())],
                            cx,
                        );
                        this.toast_resolved(Tone::Error, message, locale, cx);
                        this.load_webhooks(cx);
                    }
                    Ok(None) => this.load_webhooks(cx),
                    Err(error) => {
                        let (message, locale) = i18n::service_error(&error, cx);
                        this.toast_resolved(Tone::Error, message, locale, cx)
                    }
                }
            },
            cx,
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
enum WebhookAction {
    Delete,
    SetActive(bool),
    Test,
}

fn spinner(id: &'static str, size: f32, color: gpui::Hsla) -> AnyElement {
    controls::icon("product/LoaderCircleIcon.svg", size, color)
        .with_animation(
            id,
            Animation::new(Duration::from_secs(1)).repeat(),
            |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
        )
        .into_any_element()
}

fn small(colors: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(px(16.))
        .text_color(colors.muted_foreground)
}

fn label(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .line_height(px(20.))
        .font_weight(MEDIUM)
        .child(text.into())
}

fn code(text: impl Into<SharedString>, colors: &Theme, cx: &gpui::App) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .px(px(6.))
        .py(px(2.))
        .rounded(radius::SM)
        .bg(colors.muted)
        .font_family(monospace_font(cx))
        .text_xs()
        .line_height(px(16.))
        .whitespace_nowrap()
        .child(text.into())
}

fn row(left: impl IntoElement, right: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(div().min_w_0().child(left))
        .child(div().flex().flex_shrink_0().gap_2().child(right))
}

fn input_box(input: Entity<TextInput>, max_width: f32, colors: &Theme) -> Div {
    div()
        .flex_1()
        .max_w(px(max_width))
        .h(px(32.))
        .px_3()
        .flex()
        .items_center()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.input)
        .text_sm()
        .overflow_hidden()
        .child(div().w_full().child(input))
}

fn agent_icon(agent: SkillAgent, dark: bool, colors: &Theme) -> AnyElement {
    let image = |path: &'static str| img(path).size(px(16.)).flex_shrink_0().into_any_element();
    let tinted = |path: &'static str| {
        svg()
            .path(path)
            .size(px(16.))
            .flex_shrink_0()
            .text_color(colors.popover_foreground)
            .into_any_element()
    };
    match agent {
        SkillAgent::ClaudeCode => image("product/providers/claude.svg"),
        SkillAgent::Codex => tinted("product/providers/openai.svg"),
        SkillAgent::Cursor => tinted("product/providers/cursor.svg"),
        SkillAgent::Opencode if dark => image("product/OpenCodeDark.svg"),
        SkillAgent::Opencode => image("product/OpenCodeLight.svg"),
    }
}

impl DevelopersView {
    fn cli_section(&mut self, colors: &Theme, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let status = match &self.cli {
            Load::Ready(status) => Some(status.clone()),
            _ => None,
        };
        let installed = status
            .as_ref()
            .is_some_and(|status| status.state == CliState::Installed);
        let mcp_ready = status.as_ref().is_some_and(CliStatus::managed_binary_ready);
        let replace_with_backup = status.as_ref().is_some_and(|status| {
            status.state == CliState::Conflict && status.can_replace_with_backup
        });
        let can_install = status.as_ref().is_some_and(|status| {
            status.supported
                && status.state != CliState::ResourceMissing
                && (status.state != CliState::Conflict || status.can_replace_with_backup)
        });
        let detail = match &self.cli {
            Load::Pending => Some(
                div()
                    .mt_1()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(spinner("cli-checking", 12., colors.muted_foreground))
                    .child(i18n::t("Checking…", cx)),
            ),
            Load::Failed(error) => Some(
                div()
                    .mt_1()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.destructive)
                    .child(i18n::tf(
                        "Could not check the CLI: {0}",
                        &[("0", error)],
                        cx,
                    )),
            ),
            Load::Ready(status) if status.state == CliState::Installed => None,
            Load::Ready(status) => {
                let text = if matches!(
                    status.state,
                    CliState::Shadowed
                        | CliState::Conflict
                        | CliState::Unsupported
                        | CliState::ResourceMissing
                ) {
                    status
                        .details
                        .clone()
                        .map(SharedString::from)
                        .unwrap_or_else(|| i18n::t_shared("Unavailable", cx))
                } else {
                    i18n::t_shared("Not installed", cx)
                };
                let dot = if matches!(status.state, CliState::Conflict | CliState::Shadowed) {
                    rgb(0xf59e0b).into()
                } else {
                    colors.muted_foreground.opacity(0.5)
                };
                Some(
                    div()
                        .mt_1()
                        .flex()
                        .items_start()
                        .gap(px(6.))
                        .text_xs()
                        .line_height(px(16.))
                        .child(
                            div()
                                .mt_1()
                                .size(px(8.))
                                .flex_shrink_0()
                                .rounded(radius::FULL)
                                .bg(dot),
                        )
                        .child(div().text_color(colors.muted_foreground).child(text)),
                )
            }
        };
        let check: gpui::Hsla = if colors.background.l < 0.5 {
            rgb(0x34d399).into()
        } else {
            rgb(0x059669).into()
        };
        let cli = row(
            div()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(label(i18n::t("Anarlog CLI", cx)))
                        .when(installed, |view| {
                            view.child(controls::icon(
                                "product/CheckmarkCircle02Icon.svg",
                                14.,
                                check,
                            ))
                        }),
                )
                .children(detail),
            Button::new("install-cli", ButtonVariant::Primary, colors)
                .disabled(!(can_install && !self.installing))
                .map(|button| {
                    if self.installing {
                        button.child(spinner("cli-installing", 14., colors.primary_foreground))
                    } else if replace_with_backup {
                        button.child(i18n::t("Replace (keep backup)", cx))
                    } else if mcp_ready {
                        button.child(i18n::t("Reinstall", cx))
                    } else {
                        button.child(i18n::t("Install", cx))
                    }
                })
                .when(can_install && !self.installing, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        if replace_with_backup {
                            this.replace_cli_keeping_backup(cx);
                        } else {
                            this.install_cli(cx);
                        }
                    }))
                }),
        );
        let configuration = super::developers::mcp_configuration(
            status
                .as_ref()
                .map(|status| {
                    if mcp_ready {
                        status.install_path.as_str()
                    } else {
                        status.command_name.as_str()
                    }
                })
                .unwrap_or("anarlog"),
        );
        let copy_config = i18n::t_resolved("Copy config", cx);
        let mcp = row(
            label(i18n::t("MCP server", cx)),
            Button::new("copy-mcp", ButtonVariant::Outline, colors)
                .disabled(!mcp_ready)
                .a11y_button(copy_config.text)
                .a11y_language(copy_config.locale)
                .child(controls::icon(
                    "product/CopyIcon.svg",
                    14.,
                    colors.foreground,
                ))
                .child(copy_config.text)
                .when(mcp_ready, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(configuration.clone(), "MCP configuration copied", cx)
                    }))
                }),
        );
        let guide = i18n::t_resolved("Guide", cx);
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(controls::section_title(i18n::t("CLI & MCP", cx)))
                    .child(
                        Button::new("developers-guide", ButtonVariant::Outline, colors)
                            .a11y_button(guide.text)
                            .a11y_language(guide.locale)
                            .child(guide.text)
                            .child(controls::icon(
                                "product/ExternalLinkIcon.svg",
                                14.,
                                colors.foreground,
                            ))
                            .on_click(|_, _, cx| cx.open_url(GUIDE_URL)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(cli)
                    .child(mcp)
                    .child(self.skills_row(colors, window, cx)),
            )
    }

    fn skills_row(&mut self, colors: &Theme, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let enabled = !self.agents.is_empty() && !self.adding_skill;
        let add_skill_to = i18n::t_resolved("Add skill to…", cx);
        let trigger = Button::new("add-skill", ButtonVariant::Outline, colors)
            .disabled(!enabled)
            .a11y_button(add_skill_to.text)
            .a11y_language(add_skill_to.locale)
            .map(|button| {
                if self.adding_skill {
                    button.child(spinner("skill-installing", 14., colors.foreground))
                } else {
                    button.child(add_skill_to.text).child(controls::icon(
                        "product/ArrowDown01Icon.svg",
                        14.,
                        colors.foreground,
                    ))
                }
            })
            .when(enabled, |button| {
                button.on_click(cx.listener(|this, _, _, cx| {
                    this.skill_menu = !this.skill_menu;
                    cx.notify();
                }))
            });
        row(
            div()
                .child(label(i18n::t("Agent skills", cx)))
                .child(small(colors).mt_1().child(i18n::t(
                    "Teach coding agents when and how to use the Anarlog CLI and MCP",
                    cx,
                ))),
            div().relative().child(trigger).child(controls::dropdown(
                "add-skill-menu",
                self.skill_menu.then(|| self.skill_menu(colors, cx)),
                true,
                |this: &mut Self| this.skill_menu = false,
                window,
                cx,
            )),
        )
    }

    fn skill_menu(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let dark = colors.background.l < 0.5;
        let detected = self
            .agents
            .iter()
            .filter(|agent| agent.detected)
            .map(|agent| agent.agent)
            .collect::<Vec<_>>();
        let accent = colors.accent;
        let item = |id: ElementId, enabled: bool| {
            div()
                .id(id)
                .px_3()
                .py(px(6.))
                .flex()
                .items_center()
                .gap_2()
                .rounded(floating::inner_radius(floating::MENU_PADDING))
                .text_sm()
                .line_height(px(20.))
                .when(!enabled, |item| item.opacity(0.5))
                .when(enabled, |item| item.hover(move |style| style.bg(accent)))
        };
        let all_enabled = !detected.is_empty();
        floating::ring(*colors).mt_1().w(px(208.)).occlude().child(
            floating::menu(*colors)
                .child(
                    item("skill-all".into(), all_enabled)
                        .child(i18n::t("Install to all agents", cx))
                        .when(all_enabled, |item| {
                            item.on_click(cx.listener(move |this, _, _, cx| {
                                this.add_skill(detected.clone(), cx)
                            }))
                        }),
                )
                .child(div().mx(px(-4.)).my_1().h(px(1.)).bg(colors.muted))
                .children(self.agents.iter().map(|status| {
                    let agent = status.agent;
                    item(
                        SharedString::from(format!("skill-{agent:?}")).into(),
                        status.detected,
                    )
                    .child(agent_icon(agent, dark, colors))
                    .child(div().flex_1().child(agent.display_name()))
                    .when(status.installed, |item| {
                        item.child(controls::icon(
                            "product/CheckIcon.svg",
                            14.,
                            colors.popover_foreground,
                        ))
                    })
                    .when(status.detected, |item| {
                        item.on_click(
                            cx.listener(move |this, _, _, cx| this.add_skill(vec![agent], cx)),
                        )
                    })
                })),
        )
    }

    fn cloud_heading(error: Option<String>, colors: &Theme, cx: &gpui::App) -> Div {
        div()
            .min_w_0()
            .child(controls::section_title(i18n::t(
                "Cloud API & Connectors",
                cx,
            )))
            .child(small(colors).mt_1().child(i18n::t(
                "Uploads meeting content for remote access while Anarlog is closed.",
                cx,
            )))
            .child(small(colors).mt_1().child(i18n::t(
                "Enabling it uploads a separate server-readable copy of your meeting titles, notes, summaries, participants, action items, and transcripts. Notes kept only on this device aren't uploaded or updated; a copy uploaded before a note moved there can stay until you delete the note or turn this off. Your normal cloud sync stays end-to-end encrypted. Turning it off deletes the server-readable copies.",
                cx,
            )))
            .when_some(error, |view, error| {
                view.child(
                    div()
                        .mt_2()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.destructive)
                        .child(error),
                )
            })
    }

    fn endpoints(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let (rest, mcp) = cx
            .try_global::<CloudApi>()
            .map(CloudApi::endpoints)
            .unwrap_or_default();
        let endpoint =
            |id: &'static str, title: &'static str, value: String, copied: &'static str| {
                let title_text = i18n::t(title, cx);
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(MEDIUM)
                            .text_color(colors.muted_foreground)
                            .child(title_text),
                    )
                    .child(
                        div()
                            .mt_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(code(value.clone(), colors, cx))
                            .child(
                                Button::new(id, ButtonVariant::Ghost, colors)
                                    .size(px(28.))
                                    .p_0()
                                    .child(controls::icon(
                                        "product/CopyIcon.svg",
                                        14.,
                                        colors.foreground,
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy(value.clone(), copied, cx)
                                    })),
                            ),
                    )
            };
        div()
            .flex()
            .gap_3()
            .child(endpoint(
                "copy-rest",
                "REST API",
                rest,
                "Cloud API URL copied",
            ))
            .child(endpoint(
                "copy-remote-mcp",
                "Remote MCP",
                mcp,
                "Remote MCP URL copied",
            ))
    }

    fn cloud_section(&mut self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let current = account::current(cx);
        let signed_out = cx
            .try_global::<account::Account>()
            .is_some_and(|account| !account.signed_in());
        if signed_out {
            let action = i18n::t_resolved(
                if self.signing_in {
                    "Opening…"
                } else {
                    "Sign in"
                },
                cx,
            );
            return div()
                .flex()
                .items_start()
                .justify_between()
                .gap_4()
                .child(Self::cloud_heading(None, colors, cx))
                .child(
                    Button::new("cloud-api-sign-in", ButtonVariant::Outline, colors)
                        .disabled(self.signing_in)
                        .a11y_button(action.text)
                        .a11y_language(action.locale)
                        .when(!self.signing_in, |button| {
                            button.on_click(cx.listener(|this, _, _, cx| this.sign_in(cx)))
                        })
                        .child(action.text),
                )
                .into_any_element();
        }
        if current.claims.is_none() {
            return div()
                .flex()
                .items_start()
                .justify_between()
                .gap_4()
                .child(Self::cloud_heading(None, colors, cx))
                .child(div().mt_1().child(spinner(
                    "cloud-api-loading",
                    16.,
                    colors.muted_foreground,
                )))
                .into_any_element();
        }
        let enable_label = i18n::t_resolved("Enable Cloud API & Connectors", cx);
        if !account::is_pro(cx) {
            let section = div()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_4()
                        .child(Self::cloud_heading(None, colors, cx))
                        .child(
                            controls::switch("cloud-api-switch", false, true, colors, |_, _, _| {})
                                .aria_label(enable_label.text)
                                .a11y_language(enable_label.locale),
                        ),
                )
                .child(self.endpoints(colors, cx));
            return plan_gate(
                false,
                section,
                cx.listener(|_, _, _, cx| cx.emit(PlanRequired)),
            )
            .into_any_element();
        }
        let (enabled, error) = match &self.settings {
            Load::Ready(enabled) => (*enabled, None),
            Load::Failed(error) => (false, Some(error.clone())),
            Load::Pending => (false, None),
        };
        let interactive = matches!(self.settings, Load::Ready(_)) && !self.toggling;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_4()
                    .child(Self::cloud_heading(error, colors, cx))
                    .child(
                        controls::switch(
                            "cloud-api-switch",
                            enabled,
                            interactive,
                            colors,
                            cx.listener(move |this, _, _, cx| this.toggle_cloud(!enabled, cx)),
                        )
                        .aria_label(enable_label.text)
                        .a11y_disabled_language(!interactive, enable_label.locale),
                    ),
            )
            .when(enabled, |view| {
                view.child(self.endpoints(colors, cx))
                    .child(self.keys_block(colors, cx))
            })
            .into_any_element()
    }

    fn created(
        &self,
        id: &'static str,
        notice: &'static str,
        value: String,
        copied: &'static str,
        clear_key: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let copy = i18n::t_resolved("Copy", cx);
        div()
            .mt_3()
            .p_3()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .bg(colors.muted.opacity(0.3))
            .child(small(colors).child(i18n::t(notice, cx)))
            .child(
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(code(value.clone(), colors, cx))
                    .child(
                        Button::new(id, ButtonVariant::Ghost, colors)
                            .a11y_button(copy.text)
                            .a11y_language(copy.locale)
                            .child(controls::icon(
                                "product/CopyIcon.svg",
                                14.,
                                colors.foreground,
                            ))
                            .child(copy.text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(value.clone(), copied, cx);
                                if clear_key {
                                    this.created_key = None;
                                } else {
                                    this.created_secret = None;
                                }
                            })),
                    ),
            )
    }

    fn keys_block(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let create_key = i18n::t_resolved("Create key", cx);
        div()
            .child(
                div()
                    .mb_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        svg()
                            .path(crate::workspace::catalog_icons::path("Key01Icon"))
                            .size(px(16.))
                            .flex_shrink_0()
                            .text_color(colors.muted_foreground),
                    )
                    .child(label(i18n::t("Cloud API keys", cx))),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(input_box(self.key_name.clone(), 256., colors))
                    .child(
                        Button::new("create-key", ButtonVariant::Outline, colors)
                            .disabled(self.creating_key)
                            .a11y_button(create_key.text)
                            .a11y_language(create_key.locale)
                            .child(create_key.text)
                            .when(!self.creating_key, |button| {
                                button.on_click(cx.listener(|this, _, _, cx| this.create_key(cx)))
                            }),
                    ),
            )
            .when_some(self.created_key.clone(), |view, key| {
                view.child(self.created(
                    "copy-created-key",
                    "Copy this key now — it is only shown once.",
                    key,
                    "Cloud API key copied",
                    true,
                    colors,
                    cx,
                ))
            })
            .when(!self.keys.is_empty(), |view| {
                view.child(div().mt_3().flex().flex_col().gap(px(6.)).children(
                    self.keys.iter().map(|key| {
                        let id = key.id.clone();
                        let when = match &key.last_used_at {
                            Some(used) => i18n::tf("Last used {0}", &[("0", date(used))], cx),
                            None => i18n::tf("Created {0}", &[("0", date(&key.created_at))], cx),
                        };
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .text_sm()
                            .line_height(px(20.))
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        code(format!("{}…", key.key_prefix), colors, cx)
                                            .flex_shrink_0(),
                                    )
                                    .child(div().min_w_0().truncate().child(key.name.clone())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_2()
                                    .child(small(colors).child(when))
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("revoke-{}", key.id)),
                                            ButtonVariant::Ghost,
                                            colors,
                                        )
                                        .text_color(colors.destructive)
                                        .child(i18n::t("Revoke", cx))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.revoke_key(id.clone(), cx)
                                            }),
                                        ),
                                    ),
                            )
                    }),
                ))
            })
    }

    fn webhooks_section(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::section_title(i18n::t("Webhooks", cx)))
            .child(
                div()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(input_box(self.webhook_url.clone(), 448., colors))
                            .child(
                                Button::new("add-webhook", ButtonVariant::Outline, colors)
                                    .disabled(self.creating_webhook)
                                    .child(i18n::t("Add webhook", cx))
                                    .when(!self.creating_webhook, |button| {
                                        button.on_click(
                                            cx.listener(|this, _, _, cx| this.create_webhook(cx)),
                                        )
                                    }),
                            ),
                    )
                    .when_some(self.created_secret.clone(), |view, secret| {
                        view.child(self.created(
                            "copy-signing-secret",
                            "Copy this signing secret now — it is only shown once.",
                            secret,
                            "Signing secret copied",
                            false,
                            colors,
                            cx,
                        ))
                    })
                    .when(!self.webhooks.is_empty(), |view| {
                        view.child(
                            div().mt_3().flex().flex_col().gap(px(6.)).children(
                                self.webhooks
                                    .iter()
                                    .map(|webhook| self.webhook_row(webhook, colors, cx)),
                            ),
                        )
                    }),
            )
    }

    fn webhook_row(&self, webhook: &WebhookInfo, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let mut status = Vec::new();
        if !webhook.active {
            status.extend([
                i18n::t("Paused", cx).to_string(),
                i18n::t("not receiving events", cx).to_string(),
            ]);
        }
        status.push(if webhook.events.is_empty() {
            i18n::t("All events", cx).to_string()
        } else {
            webhook.events.join(", ")
        });
        if webhook.last_delivery_at.is_some() {
            status.push(
                i18n::tf(
                    "Last delivery {0}",
                    &[("0", &webhook.last_delivery_status.to_string())],
                    cx,
                )
                .to_string(),
            );
        }
        let (id, active) = (webhook.id.clone(), webhook.active);
        let key = |name: &str| SharedString::from(format!("webhook-{name}-{}", webhook.id));
        let toggle_label = i18n::t_resolved(if active { "Pause" } else { "Enable" }, cx);
        let test_label = i18n::t_resolved("Test", cx);
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .text_sm()
            .line_height(px(20.))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .when(!active, |view| {
                                view.text_color(colors.muted_foreground).line_through()
                            })
                            .child(webhook.url.clone()),
                    )
                    .child(small(colors).child(status.join(" · "))),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(key("toggle"), ButtonVariant::Ghost, colors)
                            .a11y_button(toggle_label.text)
                            .a11y_language(toggle_label.locale)
                            .child(toggle_label.text)
                            .on_click(cx.listener({
                                let id = id.clone();
                                move |this, _, _, cx| {
                                    this.webhook_action(
                                        id.clone(),
                                        WebhookAction::SetActive(!active),
                                        cx,
                                    )
                                }
                            })),
                    )
                    .child(
                        Button::new(key("test"), ButtonVariant::Ghost, colors)
                            .disabled(self.testing)
                            .a11y_button(test_label.text)
                            .a11y_language(test_label.locale)
                            .child(test_label.text)
                            .when(!self.testing, |button| {
                                let id = id.clone();
                                button.on_click(cx.listener(move |this, _, _, cx| {
                                    this.webhook_action(id.clone(), WebhookAction::Test, cx)
                                }))
                            }),
                    )
                    .child(
                        Button::new(key("delete"), ButtonVariant::Ghost, colors)
                            .child(controls::icon(
                                "sharing/TrashIcon.svg",
                                14.,
                                colors.destructive,
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.webhook_action(id.clone(), WebhookAction::Delete, cx)
                            })),
                    ),
            )
    }
}

fn date(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

impl Render for DevelopersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let device_only = crate::device_only::is_enforced();
        let advanced = self.advanced.then(|| {
            div()
                .debug_selector(|| "integrations-advanced".into())
                .flex()
                .flex_col()
                .gap_8()
                .child(self.cli_section(&colors, window, cx))
                .when(!device_only, |view| {
                    view.child(self.webhooks_section(&colors, cx))
                })
        });
        div()
            .when(!device_only, |view| {
                view.child(self.cloud_section(&colors, cx))
            })
            .child(controls::disclosure_section(
                self.advanced_toggle(&colors, cx),
                advanced,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn sign_in_without_a_cloud_service_says_it_could_not_start(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            toasts::install(cx);
        });
        let view = cx.new(DevelopersView::new);
        view.update(cx, |view, cx| view.sign_in(cx));
        cx.update(|cx| {
            assert!(toasts::is_showing(SIGN_IN_FAILED, cx));
            assert!(!view.read(cx).signing_in);
        });
    }

    #[gpui::test]
    fn a_sign_in_that_fails_to_start_says_so_and_can_be_retried(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            toasts::install(cx);
        });
        let view = cx.new(DevelopersView::new);
        let (fail, failed) = futures::channel::oneshot::channel::<()>();
        view.update(cx, |view, cx| {
            view.await_sign_in(
                Box::pin(async move {
                    let _ = failed.await;
                    Err(ServiceError::Failed("no browser".into()))
                }),
                cx,
            )
        });
        cx.update(|cx| {
            assert!(view.read(cx).signing_in);
            assert!(!toasts::is_showing(SIGN_IN_FAILED, cx));
        });
        fail.send(()).unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(toasts::is_showing(SIGN_IN_FAILED, cx));
            assert!(!view.read(cx).signing_in);
        });
    }
}
