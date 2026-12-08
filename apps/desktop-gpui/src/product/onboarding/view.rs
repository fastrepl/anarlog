//! `OnboardingScreenContent` (`onboarding/index.tsx`): the step flow and what each step does.
//! `sections` renders the screen.

use std::{collections::HashSet, sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use gpui::{Context, EventEmitter, Global, ScrollHandle, SharedString, Subscription, Task, Window};
use serde_json::Value;

use super::{
    Access, ConnectAction, OnDevice, Permission, PermissionAction, Step, TrialPhase,
    TrialStartOutcome, bgm::Bgm, connect_action, is_switchable_account, next, permission_action,
    permissions_complete, steps, trial_decision,
};
use crate::{
    contracts::ProductEvent,
    product::{
        cloud::{AutoTrialHold, CloudServices, hold_auto_trial},
        local::{PERMISSION_ALLOWED, PERMISSION_NOT_REQUIRED},
        services::{
            Action, Mutation, Operation, Outcome, ProductServices, Request, Scope, Surface,
        },
        settings::{self, Setting},
    },
    workspace::calendar_sidebar::{self, CalendarRow},
};

mod sections;

const SCROLL_DELAY: Duration = Duration::from_millis(70);
const SPEECH_POLL: Duration = Duration::from_secs(1);

/// Everything the sections render. Live onboarding fills it from the product services; a
/// [`OnboardingPreview`] supplies it directly.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub microphone: Access,
    pub system_audio: Access,
    pub accessibility: Access,
    pub calendar: Access,
    pub pending: Option<Permission>,
    pub signed_in: bool,
    pub skipped_login: bool,
    pub signing_in: bool,
    pub switching_account: bool,
    pub switch_failed: bool,
    pub trial: Option<TrialPhase>,
    /// `None` where Apple Speech or Apple Intelligence can't run, or managed settings choose.
    pub on_device: Option<OnDevice>,
    pub enabled_calendars: usize,
    /// The calendars connected accounts discovered, which start out disabled.
    pub calendars: Vec<CalendarRow>,
    pub google_connected: bool,
    pub outlook_connected: bool,
    pub calendar_opening: Option<&'static str>,
    pub troubleshooting: bool,
    pub imported: Option<SharedString>,
    pub importing: bool,
    pub finishing: bool,
    pub finish_failed: bool,
    pub muted: bool,
    /// `telemetry_consent` is off: Settings → Privacy's "Share usage data", shown on every step.
    pub usage_sharing_off: bool,
    /// `telemetry_consent` is locked by managed settings.
    pub usage_sharing_locked: bool,
}

/// Seeded onboarding for headless captures and tests. While this global is set, onboarding
/// renders it and never touches permissions, accounts, storage or audio.
#[derive(Clone, Default)]
pub struct OnboardingPreview {
    pub step: Option<Step>,
    pub state: State,
}

impl Global for OnboardingPreview {}

pub struct OnboardingView {
    services: Arc<dyn ProductServices>,
    cloud: Option<CloudServices>,
    runtime: RuntimeHandle,
    steps: &'static [Step],
    current: Step,
    permissions_continued: bool,
    state: State,
    live: bool,
    account_id: Option<Arc<str>>,
    checked_account_id: Option<Arc<str>>,
    kept_personal: bool,
    trial_generation: u64,
    trial_hold: Option<AutoTrialHold>,
    /// Grants asked for this session. The native check cannot tell "never asked" from
    /// "denied", so a refused request is what marks a grant denied.
    requested: HashSet<Permission>,
    imports_open: bool,
    import_menu: bool,
    troubleshooting_actions: bool,
    bgm: Option<Bgm>,
    scroll: ScrollHandle,
    /// The stored `telemetry_consent`, the base its next write is checked against.
    usage: Option<Setting>,
    usage_saving: bool,
    _usage_watch: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ProductEvent> for OnboardingView {}

impl OnboardingView {
    pub fn new(
        services: Arc<dyn ProductServices>,
        cloud: Option<CloudServices>,
        runtime: RuntimeHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let steps = steps(cfg!(target_os = "macos"));
        let live = !cx.has_global::<OnboardingPreview>();
        let mut this = Self {
            services,
            cloud,
            runtime,
            steps,
            current: steps[0],
            permissions_continued: false,
            state: State::default(),
            live,
            account_id: None,
            checked_account_id: None,
            kept_personal: false,
            trial_generation: 0,
            trial_hold: None,
            requested: HashSet::new(),
            imports_open: false,
            import_menu: false,
            troubleshooting_actions: false,
            bgm: None,
            scroll: ScrollHandle::new(),
            usage: None,
            usage_saving: false,
            _usage_watch: None,
            _subscriptions: Vec::new(),
        };
        if live {
            Self::track_step_event("onboarding_step_viewed", this.current);
            this.bgm = Some(Bgm::play());
            this._subscriptions
                .push(cx.observe_window_activation(window, |this, window, cx| {
                    // Grants are made in System Settings while the app is in the background.
                    // The native check opens capture devices, so only the steps showing grants
                    // re-check instead of polling like shipping.
                    if window.is_window_active()
                        && matches!(this.current, Step::Permissions | Step::Calendar)
                    {
                        this.refresh_permissions(cx);
                        this.refresh_calendars(cx);
                    }
                }));
            this.account_id = this.account();
            this.state.signed_in = this.account_id.is_some();
            this.sync_trial_hold(cx);
            this.watch_identity(cx);
            this._usage_watch = Some(this.watch_usage(cx));
            this.refresh_permissions(cx);
            this.refresh_calendars(cx);
            this.check_on_device(cx);
            this.after_change(cx);
        } else {
            this.preview(cx);
            this._subscriptions
                .push(cx.observe_global::<OnboardingPreview>(|this, cx| this.preview(cx)));
        }
        this
    }

    fn preview(&mut self, cx: &mut Context<Self>) {
        let preview = cx.global::<OnboardingPreview>().clone();
        self.state = preview.state;
        if let Some(step) = preview.step {
            self.current = step;
        }
        cx.notify();
    }

    fn account(&self) -> Option<Arc<str>> {
        self.cloud
            .as_ref()
            .and_then(|cloud| cloud.auth_provider().identity().account_id)
    }

    fn request(&self) -> Request {
        Request {
            scope: Scope {
                account_id: self.account(),
                ..Scope::default()
            },
            generation: 0,
            cancel: CancellationToken::new(),
        }
    }

    fn perform(
        &self,
        surface: Surface,
        action: Action,
        target: Option<&str>,
        fields: &[(&str, &str)],
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<Outcome>> {
        self.services
            .perform(surface, self.request(), mutation(action, target, fields))
    }

    fn step_id(step: Step) -> &'static str {
        match step {
            Step::Permissions => "permissions",
            Step::Login => "login",
            Step::Calendar => "calendar",
            Step::Imports => "imports",
            Step::Final => "final",
        }
    }

    fn access_status(access: Access) -> &'static str {
        match access {
            Access::Authorized => "authorized",
            Access::Denied => "denied",
            Access::NeverRequested => "neverRequested",
        }
    }

    fn track_step_event(event: &'static str, step: Step) {
        crate::telemetry::track(
            event,
            &[
                ("step", serde_json::json!(Self::step_id(step))),
                ("platform", serde_json::json!(std::env::consts::OS)),
            ],
        );
    }

    fn step_next(&mut self, cx: &mut Context<Self>) {
        if let Some(step) = next(self.steps, self.current) {
            self.go_to(step, cx);
        }
    }

    fn advance(&mut self, cx: &mut Context<Self>) {
        if self.live {
            Self::track_step_event("onboarding_step_completed", self.current);
        }
        self.step_next(cx);
    }

    fn sync_trial_hold(&mut self, cx: &mut Context<Self>) {
        if self.live && self.current == Step::Login {
            if self.trial_hold.is_none() {
                self.trial_hold = Some(hold_auto_trial());
            }
        } else if self.trial_hold.take().is_some()
            && self.state.signed_in
            && let Some(cloud) = &self.cloud
        {
            cloud.publish_account(cx);
        }
    }

    fn go_to(&mut self, step: Step, cx: &mut Context<Self>) {
        if self.current != step {
            self.trial_generation += 1;
        }
        self.current = step;
        self.sync_trial_hold(cx);
        if self.live {
            Self::track_step_event("onboarding_step_viewed", step);
        }
        self.after_change(cx);
        // Bring the new section to the top once its content has laid out.
        let index = self
            .steps
            .iter()
            .position(|candidate| *candidate == step)
            .unwrap_or(0);
        let scroll = self.scroll.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SCROLL_DELAY).await;
            let _ = this.update(cx, |_, cx| {
                scroll.scroll_to_top_of_item(index);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Steps that move on by themselves: granted permissions and a signed-in account.
    fn after_change(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        if self.current == Step::Permissions
            && !self.permissions_continued
            && permissions_complete(
                self.state.microphone,
                self.state.system_audio,
                self.state.accessibility,
            )
        {
            self.permissions_continued = true;
            self.advance(cx);
            return;
        }
        if self.current == Step::Login && self.state.signed_in && self.state.trial.is_none() {
            self.start_trial(cx);
        }
    }

    fn skip(&mut self, cx: &mut Context<Self>) {
        if self.live {
            if self.current == Step::Login {
                let choice = if self.state.on_device == Some(OnDevice::Chosen) {
                    "on_device"
                } else {
                    "skip"
                };
                crate::telemetry::track(
                    "onboarding_login_skipped",
                    &[("choice", serde_json::json!(choice))],
                );
            }
            Self::track_step_event("onboarding_step_skipped", self.current);
        }
        if self.current == Step::Login {
            self.state.skipped_login = true;
        }
        self.step_next(cx);
    }

    fn check_on_device(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            if super::on_device_offered(&runtime).await {
                let _ = this.update(cx, |this, cx| {
                    this.state.on_device.get_or_insert(OnDevice::Offered);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Waits for Apple Speech's language model, then saves the on-device choice and moves on
    /// like Skip, since no account is involved. Signing in meanwhile cancels it, so the
    /// account's hosted models aren't overwritten.
    pub(super) fn use_on_device(&mut self, cx: &mut Context<Self>) {
        if !self.live
            || !matches!(
                self.state.on_device,
                Some(OnDevice::Offered | OnDevice::Failed)
            )
        {
            return;
        }
        self.state.on_device = Some(OnDevice::Preparing(None));
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            // Auth publishes a sign-in before the view's identity watcher catches up.
            let signed_in = |this: &gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
                let signed_in = this.update(cx, |this, cx| {
                    let signed_in = this.state.signed_in || this.account().is_some();
                    if signed_in {
                        this.state.on_device = Some(OnDevice::Offered);
                        cx.notify();
                    }
                    signed_in
                });
                signed_in.unwrap_or(true)
            };
            let mut started = false;
            let result = loop {
                if signed_in(&this, cx) {
                    return;
                }
                match super::prepare_apple_speech(&runtime, started).await {
                    Ok(None) => {
                        let Ok(cloud) = this.update(cx, |this, _| this.cloud.clone()) else {
                            return;
                        };
                        let account = move || {
                            cloud.is_some_and(|cloud| {
                                cloud.auth_provider().identity().account_id.is_some()
                            })
                        };
                        match super::use_on_device(&runtime, account).await {
                            Ok(true) => break Ok(()),
                            // Signing in while this waited wins: the account's models apply.
                            Ok(false) => {
                                signed_in(&this, cx);
                                return;
                            }
                            Err(error) => break Err(error),
                        }
                    }
                    Ok(Some(progress)) => {
                        started = true;
                        let _ = this.update(cx, |this, cx| {
                            this.state.on_device = Some(OnDevice::Preparing(progress));
                            cx.notify();
                        });
                    }
                    Err(error) => break Err(error),
                }
                cx.background_executor().timer(SPEECH_POLL).await;
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.state.on_device = Some(OnDevice::Chosen);
                        if this.current == Step::Login && !this.state.signed_in {
                            this.skip(cx);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "on-device AI setup failed");
                        this.state.on_device = Some(OnDevice::Failed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn set_muted(&mut self, cx: &mut Context<Self>) {
        self.state.muted = !self.state.muted;
        if let Some(bgm) = &self.bgm {
            bgm.set_muted(self.state.muted);
        }
        cx.notify();
    }

    fn fail(&mut self, error: ServiceError, cx: &mut Context<Self>) {
        cx.emit(ProductEvent::Failed(error));
        cx.notify();
    }

    fn refresh_permissions(&mut self, cx: &mut Context<Self>) {
        if !self.live || !cfg!(target_os = "macos") {
            return;
        }
        let load = self.services.load(Surface::Permissions, self.request());
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(panel) => {
                    for row in panel.rows.iter() {
                        let Some(permission) = [
                            Permission::Microphone,
                            Permission::SystemAudio,
                            Permission::Accessibility,
                            Permission::Calendar,
                        ]
                        .into_iter()
                        .find(|permission| permission.id() == &*row.id) else {
                            continue;
                        };
                        let access = if [PERMISSION_ALLOWED, PERMISSION_NOT_REQUIRED]
                            .contains(&&*row.detail)
                        {
                            Access::Authorized
                        } else if this.requested.contains(&permission) {
                            Access::Denied
                        } else {
                            Access::NeverRequested
                        };
                        let prev = *this.access_mut(permission);
                        *this.access_mut(permission) = access;
                        if prev != access && this.requested.contains(&permission) {
                            crate::telemetry::track(
                                "permission_resolved",
                                &[
                                    ("permission", serde_json::json!(permission.id())),
                                    ("status", serde_json::json!(Self::access_status(access))),
                                    ("entry_point", serde_json::json!("onboarding")),
                                ],
                            );
                        }
                    }
                    this.after_change(cx);
                    cx.notify();
                }
                Err(error) => this.fail(error, cx),
            });
        })
        .detach();
    }

    fn access_mut(&mut self, permission: Permission) -> &mut Access {
        match permission {
            Permission::Microphone => &mut self.state.microphone,
            Permission::SystemAudio => &mut self.state.system_audio,
            Permission::Accessibility => &mut self.state.accessibility,
            Permission::Calendar => &mut self.state.calendar,
        }
    }

    fn act_on_permission(&mut self, permission: Permission, cx: &mut Context<Self>) {
        let access = *self.access_mut(permission);
        if !self.live || self.state.pending.is_some() || access == Access::Authorized {
            return;
        }
        let action = match permission_action(permission, access, cfg!(target_os = "macos")) {
            PermissionAction::Request => Action::RequestPermission,
            PermissionAction::OpenSettings => Action::OpenPermissionSettings,
        };
        let action_name = match action {
            Action::RequestPermission => "request",
            _ => "open_settings",
        };
        crate::telemetry::track(
            "permission_requested",
            &[
                ("permission", serde_json::json!(permission.id())),
                (
                    "previous_status",
                    serde_json::json!(Self::access_status(access)),
                ),
                ("entry_point", serde_json::json!("onboarding")),
                ("action", serde_json::json!(action_name)),
            ],
        );
        self.requested.insert(permission);
        self.state.pending = Some(permission);
        let job = self.perform(
            Surface::Permissions,
            action.clone(),
            Some(permission.id()),
            &[],
        );
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.state.pending = None;
                // A refused request is reported as an error; only a failure to open
                // System Settings is unexpected.
                if let Err(error) = result
                    && action == Action::OpenPermissionSettings
                {
                    this.fail(error, cx);
                }
                this.refresh_permissions(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn watch_identity(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = self.cloud.clone() else {
            return;
        };
        let mut identities = cloud.auth_provider().identities();
        cx.spawn(async move |this, cx| {
            while identities.changed().await.is_ok() {
                let account_id = identities.borrow_and_update().account_id.clone();
                let alive = this.update(cx, |this, cx| {
                    if this.account_id != account_id {
                        this.trial_generation += 1;
                        this.account_id = account_id.clone();
                        this.checked_account_id = None;
                        this.state.signed_in = account_id.is_some();
                        this.state.trial = None;
                        this.state.switching_account = false;
                        this.state.switch_failed = false;
                        this.kept_personal = false;
                        this.after_change(cx);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn watch_usage(&self, cx: &mut Context<Self>) -> Task<()> {
        let reply = settings::watch(&self.runtime);
        cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                return;
            };
            while watch.terminal_error().is_none() {
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let usage = cx
                    .background_executor()
                    .spawn(async move { settings::decode(&rows).ok()?.remove("telemetry_consent") })
                    .await;
                if this
                    .update(cx, |this, cx| this.show_usage(usage, cx))
                    .is_err()
                    || watch.snapshots.changed().await.is_err()
                {
                    break;
                }
            }
        })
    }

    fn show_usage(&mut self, usage: Option<Setting>, cx: &mut Context<Self>) {
        if let Some(setting) = &usage {
            self.state.usage_sharing_off = setting.value == Value::Bool(false);
            self.state.usage_sharing_locked = setting.source == "Managed";
        }
        self.usage = usage;
        cx.notify();
    }

    /// Writes `telemetry_consent` the way Settings → Privacy does.
    pub(super) fn toggle_usage_sharing(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.usage_saving || self.state.usage_sharing_locked {
            return;
        }
        let Some(base) = self.usage.clone() else {
            return;
        };
        let share = self.state.usage_sharing_off;
        let reply = settings::save(
            &self.runtime,
            "telemetry_consent".into(),
            base,
            Value::Bool(share),
        );
        self.usage_saving = true;
        self.state.usage_sharing_off = !share;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.usage_saving = false;
                match result {
                    Ok(setting) => this.show_usage(Some(setting), cx),
                    Err(error) => {
                        this.show_usage(this.usage.clone(), cx);
                        this.fail(error, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.state.signing_in {
            return;
        }
        crate::telemetry::track(
            "auth_started",
            &[
                ("entry_point", serde_json::json!("desktop_onboarding")),
                ("method", serde_json::json!("browser_handoff")),
            ],
        );
        self.state.signing_in = true;
        self.state.switch_failed = false;
        let job = self.perform(Surface::Account, Action::SignIn, None, &[]);
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.state.signing_in = false;
                if let Err(error) = result {
                    if !matches!(error, ServiceError::Cancelled) {
                        let [failure_stage, error_code, retryable, attempt] =
                            crate::telemetry::failure_properties(&error, "open_browser");
                        crate::telemetry::track(
                            "auth_failed",
                            &[
                                ("entry_point", serde_json::json!("desktop_onboarding")),
                                ("method", serde_json::json!("browser_handoff")),
                                failure_stage,
                                error_code,
                                retryable,
                                attempt,
                            ],
                        );
                    }
                    this.fail(error, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `useTrialFlow`: report the account's plan, offer work-email switching for new
    /// personal-email accounts, or start its trial, then continue.
    fn start_trial(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = self.cloud.clone() else {
            return;
        };
        if self.account().is_none() {
            return;
        }
        self.trial_generation += 1;
        let generation = self.trial_generation;
        let kept_personal = self.kept_personal;
        self.state.trial = Some(TrialPhase::Checking);
        cx.spawn(async move |this, cx| {
            let (checked_account, phase) = match cloud.trial_check().await {
                Ok(check) => {
                    let switchable =
                        is_switchable_account(&check.account_id, check.created_at.as_deref());
                    let phase = trial_decision(
                        check.billing,
                        check.eligibility,
                        switchable,
                        kept_personal,
                        check.email,
                    );
                    (Some(check.account_id), phase)
                }
                Err(error) => {
                    if !matches!(error, ServiceError::Cancelled) {
                        let [failure_stage, error_code, retryable, attempt] =
                            crate::telemetry::failure_properties(&error, "decision");
                        crate::telemetry::track(
                            "trial_flow_client_error",
                            &[failure_stage, error_code, retryable, attempt],
                        );
                        crate::telemetry::capture_operational_error(
                            "onboarding_trial",
                            Some("decision"),
                            &error.to_string(),
                            Some("anarlog"),
                            None,
                        );
                    }
                    (None, TrialPhase::Failed)
                }
            };
            match &phase {
                TrialPhase::AlreadyPaid => {
                    crate::telemetry::track(
                        "trial_flow_skipped",
                        &[("reason", serde_json::json!("already_paid"))],
                    );
                }
                TrialPhase::AlreadyTrialing => {
                    crate::telemetry::track(
                        "trial_flow_skipped",
                        &[("reason", serde_json::json!("already_trialing"))],
                    );
                }
                _ => {}
            }
            let current = this
                .update(cx, |this, cx| {
                    if this.trial_generation != generation {
                        return false;
                    }
                    this.checked_account_id = checked_account.clone();
                    this.state.trial = Some(phase.clone());
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            if phase == TrialPhase::Starting
                && let Some(account_id) = checked_account
            {
                let _ = this.update(cx, |this, cx| {
                    this.begin_trial_start(generation, account_id, cx)
                });
                return;
            }
            if let Some(delay) = phase.continue_after_ms() {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.trial_generation == generation && this.current == Step::Login {
                        this.advance(cx);
                    }
                });
            }
        })
        .detach();
    }

    fn begin_trial_start(&mut self, generation: u64, account_id: Arc<str>, cx: &mut Context<Self>) {
        let Some(cloud) = self.cloud.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let phase = match cloud.start_onboarding_trial(account_id).await {
                Ok(TrialStartOutcome::Started { trial_days, .. }) => {
                    TrialPhase::Started { days: trial_days }
                }
                Ok(TrialStartOutcome::NotEligible) => TrialPhase::NotEligible,
                Err(error) => {
                    if !matches!(error, ServiceError::Cancelled) {
                        let [failure_stage, error_code, retryable, attempt] =
                            crate::telemetry::failure_properties(&error, "start_trial");
                        crate::telemetry::track(
                            "trial_flow_client_error",
                            &[failure_stage, error_code, retryable, attempt],
                        );
                        crate::telemetry::capture_operational_error(
                            "onboarding_trial",
                            Some("start_trial"),
                            &error.to_string(),
                            Some("anarlog"),
                            None,
                        );
                    }
                    TrialPhase::Failed
                }
            };
            let current = this
                .update(cx, |this, cx| {
                    if this.trial_generation != generation {
                        return false;
                    }
                    if matches!(phase, TrialPhase::Started { .. }) {
                        cloud.publish_account(cx);
                    }
                    this.state.trial = Some(phase.clone());
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            if let Some(delay) = phase.continue_after_ms() {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.trial_generation == generation && this.current == Step::Login {
                        this.advance(cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn keep_personal_trial(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.state.switching_account {
            return;
        }
        let Some(account_id) = self.checked_account_id.clone().or_else(|| self.account()) else {
            return;
        };
        crate::telemetry::track("trial_offer_kept_personal_email", &[]);
        self.kept_personal = true;
        self.state.switch_failed = false;
        self.trial_generation += 1;
        let generation = self.trial_generation;
        self.state.trial = Some(TrialPhase::Starting);
        cx.notify();
        self.begin_trial_start(generation, account_id, cx);
    }

    pub(super) fn switch_to_work_email(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.state.switching_account {
            return;
        }
        let Some(cloud) = self.cloud.clone() else {
            return;
        };
        crate::telemetry::track("trial_offer_switch_to_work_email", &[]);
        self.state.switching_account = true;
        self.state.switch_failed = false;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cloud.switch_to_work_email().await;
            let _ = this.update(cx, |this, cx| {
                this.state.switching_account = false;
                if let Err(error) = result {
                    if !matches!(error, ServiceError::Cancelled) {
                        crate::telemetry::capture_operational_error(
                            "onboarding_trial",
                            Some("switch_to_work_email"),
                            &error.to_string(),
                            Some("anarlog"),
                            None,
                        );
                    }
                    this.state.switch_failed = true;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_calendars(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        let reply = self
            .runtime
            .read(CancellationToken::new(), |services| async move {
                services
                    .executor
                    .execute(calendar_sidebar::CALENDAR_QUERY.into(), vec![])
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            });
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(rows) => {
                    let calendars = calendar_sidebar::rows(&rows);
                    this.state.enabled_calendars =
                        calendars.iter().filter(|row| row.enabled).count();
                    let has = |name: &str| calendars.iter().any(|row| &*row.provider == name);
                    this.state.google_connected = has("google");
                    this.state.outlook_connected = has("outlook");
                    this.state.calendars = calendars;
                    cx.notify();
                }
                Err(error) => this.fail(error, cx),
            });
        })
        .detach();
    }

    /// `CalendarSelection`'s toggle, as in the calendar sidebar.
    pub(super) fn toggle_calendar(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        let Some(row) = self.state.calendars.iter_mut().find(|row| row.id == id) else {
            return;
        };
        row.enabled = !row.enabled;
        let enabled = row.enabled;
        self.state.enabled_calendars = self
            .state
            .calendars
            .iter()
            .filter(|row| row.enabled)
            .count();
        cx.notify();
        let reply = calendar_sidebar::set_enabled(&self.runtime, id, enabled);
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_calendars(cx);
                if let Err(error) = result {
                    this.fail(error, cx);
                }
            });
        })
        .detach();
    }

    fn connect_apple(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.state.pending.is_some() {
            return;
        }
        if self.state.calendar == Access::Authorized {
            let job = self.perform(
                Surface::Permissions,
                Action::OpenPermissionSettings,
                Some(Permission::Calendar.id()),
                &[],
            );
            cx.spawn(async move |this, cx| {
                if let Err(error) = job.await {
                    let _ = this.update(cx, |this, cx| this.fail(error, cx));
                }
            })
            .detach();
            return;
        }
        self.state.troubleshooting = true;
        self.request_calendar(cx);
    }

    fn request_calendar(&mut self, cx: &mut Context<Self>) {
        self.requested.insert(Permission::Calendar);
        self.state.pending = Some(Permission::Calendar);
        let job = self.perform(
            Surface::Calendar,
            Action::ConnectCalendar,
            Some("apple"),
            &[],
        );
        cx.spawn(async move |this, cx| {
            let _ = job.await;
            let _ = this.update(cx, |this, cx| {
                this.state.pending = None;
                this.refresh_permissions(cx);
                this.refresh_calendars(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_calendar_settings(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        let job = self.perform(
            Surface::Permissions,
            Action::OpenPermissionSettings,
            Some(Permission::Calendar.id()),
            &[],
        );
        cx.spawn(async move |this, cx| {
            if let Err(error) = job.await {
                let _ = this.update(cx, |this, cx| this.fail(error, cx));
            }
        })
        .detach();
    }

    fn connect_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        match connect_action(self.state.signed_in, self.state.calendar_opening.is_some()) {
            ConnectAction::SignIn => {
                self.go_to(Step::Login, cx);
                self.sign_in(cx);
            }
            ConnectAction::Ignore => {}
            ConnectAction::Connect => {
                self.state.calendar_opening = Some(provider);
                let job = self.perform(
                    Surface::Calendar,
                    Action::ConnectCalendar,
                    Some(provider),
                    &[],
                );
                cx.spawn(async move |this, cx| {
                    let result = job.await;
                    let _ = this.update(cx, |this, cx| {
                        this.state.calendar_opening = None;
                        if let Err(error) = result {
                            this.fail(error, cx);
                        }
                        this.refresh_calendars(cx);
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    fn connect_import(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        if !self.state.signed_in {
            self.sign_in(cx);
            return;
        }
        let job = self.perform(
            Surface::Imports,
            Action::ConnectImport,
            Some("google-meet"),
            &[],
        );
        cx.spawn(async move |this, cx| {
            if let Err(error) = job.await {
                let _ = this.update(cx, |this, cx| this.fail(error, cx));
            }
        })
        .detach();
    }

    fn import_files(&mut self, cx: &mut Context<Self>) {
        self.import_menu = false;
        if !self.live || self.state.importing {
            cx.notify();
            return;
        }
        self.state.importing = true;
        let job = self.perform(Surface::Imports, Action::ImportFiles, None, &[]);
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.state.importing = false;
                match result {
                    Ok(_) => {
                        this.imports_open = true;
                        this.state.imported = Some("Meetings imported".into());
                    }
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => this.fail(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `finishOnboarding`: stop the music, mark onboarding done with the welcome note, open it.
    fn finish(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.state.finishing {
            return;
        }
        self.state.finishing = true;
        self.state.finish_failed = false;
        self.bgm = None;
        let job = self.perform(Surface::Onboarding, Action::CompleteOnboarding, None, &[]);
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.state.finishing = false;
                match result {
                    Ok(Outcome::OpenSession(session)) => {
                        Self::track_step_event("onboarding_step_completed", Step::Final);
                        crate::telemetry::track("onboarding_completed", &[]);
                        cx.emit(ProductEvent::OpenSession(session))
                    }
                    _ => this.state.finish_failed = true,
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn mutation(action: Action, target: Option<&str>, fields: &[(&str, &str)]) -> Mutation {
    Mutation {
        operation: Operation {
            id: format!("onboarding-{action:?}").into(),
            label: "".into(),
            action,
            target_id: target.map(Into::into),
            disabled_reason: None,
            confirmation: None,
        },
        fields: fields
            .iter()
            .map(|(key, value)| (Arc::from(*key), Arc::from(*value)))
            .collect(),
    }
}
