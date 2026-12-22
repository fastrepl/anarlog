pub mod controller;
pub mod insertion;
pub mod overlay;
mod preview;
pub mod recorder;
pub mod shortcut;
pub(crate) mod transcribe;
mod window;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anlg_audio::AudioProvider;
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use futures::{StreamExt, channel::mpsc::UnboundedReceiver, future::BoxFuture};
use gpui::{
    AnyWindowHandle, App, AppContext, Context, Entity, EventEmitter, Global, SharedString,
    Subscription, Task, WeakFocusHandle, WindowHandle,
};

use crate::{
    meeting::config::ProviderServices, meeting::live::LiveState,
    platform::shortcuts::PortalBindingOutcome, product::settings, ui::input::TypeDictation,
};
use controller::{Controller, Effect, MAX_RECORDING, Phase};
use insertion::Insertion;
use overlay::{BarEvent, DictationBar, Panel};
use recorder::{Recorder, Update};
use shortcut::{ConfigureOutcome, ShortcutEvent, Shortcuts};

const OVERLAY_ERROR_VISIBLE: std::time::Duration = std::time::Duration::from_secs(4);
const MISSING_PORTAL_TRIGGER_ERROR: &str = "Your desktop did not assign a key for the dictation shortcut. Retry setup and approve it in the system prompt.";

#[derive(Default)]
pub struct DictationStatus {
    pub phase: Phase,
    pub ready: bool,
    pub assigned_shortcut: Option<SharedString>,
    pub cancel_shortcut_unavailable: bool,
    pub error: Option<SharedString>,
    pub last_transcript: SharedString,
    pub capturing_shortcut: bool,
}

pub enum StatusRequest {
    Retry,
    Cancel,
}

impl EventEmitter<StatusRequest> for DictationStatus {}

struct StatusGlobal(Entity<DictationStatus>);
impl Global for StatusGlobal {}

impl DictationStatus {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<StatusGlobal>()
            .map(|global| global.0.clone())
    }

    pub fn install(cx: &mut App) -> Entity<Self> {
        let status = cx.new(|_| Self::default());
        cx.set_global(StatusGlobal(status.clone()));
        status
    }

    pub fn set_capturing_shortcut(&mut self, capturing: bool, cx: &mut Context<Self>) {
        if self.capturing_shortcut != capturing {
            self.capturing_shortcut = capturing;
            cx.notify();
        }
    }

    pub fn retry(&mut self, cx: &mut Context<Self>) {
        cx.emit(StatusRequest::Retry);
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        cx.emit(StatusRequest::Cancel);
    }
}

pub struct DictationFailed(pub SharedString);

pub fn armed(pro: bool, enabled: bool, meeting: bool, capturing_shortcut: bool) -> bool {
    pro && enabled && !meeting && !capturing_shortcut
}

type AuthorizeMicrophone = Arc<dyn Fn() -> Result<()> + Send + Sync>;
type TranscribeAudio = Arc<
    dyn Fn(
            ProviderServices,
            Arc<transcribe::Request>,
            String,
            std::path::PathBuf,
            CancellationToken,
        ) -> BoxFuture<'static, Result<String>>
        + Send
        + Sync,
>;
type OverlayOpener = Box<
    dyn FnMut(Panel, &mut Context<Dictation>) -> Option<(WindowHandle<DictationBar>, Subscription)>,
>;

struct Services {
    runtime: tokio::runtime::Runtime,
    recorder: Arc<Recorder>,
    releasing: Arc<tokio::sync::watch::Sender<usize>>,
    audio: Arc<dyn AudioProvider>,
    insertion: Arc<dyn Insertion>,
    authorize_microphone: AuthorizeMicrophone,
    transcribe: TranscribeAudio,
}

struct ReleaseGuard(Arc<tokio::sync::watch::Sender<usize>>);

impl ReleaseGuard {
    fn acquire(releasing: &Arc<tokio::sync::watch::Sender<usize>>) -> Self {
        releasing.send_modify(|count| *count += 1);
        Self(releasing.clone())
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

fn default_transcribe() -> TranscribeAudio {
    Arc::new(|providers, request, owner, path, cancellation| {
        Box::pin(async move {
            transcribe::transcribe(&providers, &request, &owner, &path, cancellation).await
        })
    })
}

fn open_overlay_window(
    panel: Panel,
    cx: &mut Context<Dictation>,
) -> Option<(WindowHandle<DictationBar>, Subscription)> {
    let size = overlay::size(&panel, cx);
    let options = window::options(crate::zoom::window_size(size, cx), cx);
    let opened = cx.open_window(options, |window, cx| {
        crate::platform::windows::configure_floating_panel(window);
        window::keep_focus_elsewhere(window);
        cx.new(|_| DictationBar::new(panel))
    });
    let (handle, bar) = opened
        .ok()
        .and_then(|handle| Some((handle, handle.entity(cx).ok()?)))?;
    let subscription = cx.subscribe(&bar, |this, _, event, cx| this.bar_event(event, cx));
    Some((handle, subscription))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Configured {
    shortcut: String,
    retry: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BindingState {
    None,
    Pending {
        request_id: u64,
        binding_id: Arc<str>,
    },
    Confirmed {
        binding_id: Option<Arc<str>>,
    },
    Unbound {
        binding_id: Arc<str>,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DictationAccess {
    Disabled { next_epoch: u64 },
    Enabled { epoch: u64 },
}

impl DictationAccess {
    fn new() -> Self {
        Self::Disabled { next_epoch: 1 }
    }

    fn epoch(self) -> Option<u64> {
        match self {
            Self::Enabled { epoch } => Some(epoch),
            Self::Disabled { .. } => None,
        }
    }

    fn enable(&mut self) -> u64 {
        match *self {
            Self::Enabled { epoch } => epoch,
            Self::Disabled { next_epoch } => {
                *self = Self::Enabled { epoch: next_epoch };
                next_epoch
            }
        }
    }

    fn disable(&mut self) {
        if let Self::Enabled { epoch } = *self {
            *self = Self::Disabled {
                next_epoch: epoch.saturating_add(1),
            };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suspension {
    Active,
    Suspended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArmingState {
    Disarmed,
    Configured {
        config: Configured,
        binding: BindingState,
        suspension: Suspension,
    },
}

enum OverlayState {
    Closed,
    Open {
        panel: Panel,
        window: WindowHandle<DictationBar>,
        _subscription: Subscription,
    },
}

#[derive(Clone)]
enum Target {
    Platform(String),
    InApp {
        window: AnyWindowHandle,
        focus: WeakFocusHandle,
        left: Arc<AtomicBool>,
    },
}

struct Started {
    target: Target,
    request: Arc<transcribe::Request>,
    preview: bool,
}

struct Run {
    owner: String,
    access_epoch: u64,
    cancellation: CancellationToken,
    live_preview: bool,
    started: Option<Started>,
    starting: Option<tokio::sync::oneshot::Receiver<bool>>,
    _start: Task<()>,
    _updates: Task<()>,
    _focus_watch: Option<Subscription>,
}

pub struct Dictation {
    services: Arc<Services>,
    shortcuts: Box<dyn Shortcuts>,
    overlay_opener: OverlayOpener,
    controller: Controller,
    access: DictationAccess,
    arming: ArmingState,
    retry: u64,
    preferences: Option<Arc<settings::Snapshot>>,
    status: Entity<DictationStatus>,
    run: Option<Run>,
    overlay: OverlayState,
    overlay_error: Option<String>,
    overlay_hide: Option<Task<()>>,
    timer: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
    #[cfg(test)]
    finish_worker_done: Option<std::sync::mpsc::Sender<bool>>,
}

impl EventEmitter<DictationFailed> for Dictation {}

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

fn message(error: &ServiceError) -> SharedString {
    match error {
        ServiceError::Failed(message) | ServiceError::Unsupported(message) => {
            message.to_string().into()
        }
        error => error.to_string().into(),
    }
}

impl Dictation {
    pub fn install(runtime: RuntimeHandle, cx: &mut App) -> Result<Entity<Self>> {
        let (shortcuts, events, portal_outcomes): (Box<dyn Shortcuts>, _, _) =
            match cx.has_global::<shortcut::NativeHotkeys>() {
                true => {
                    let (port, events, portal_outcomes) =
                        shortcut::NativePort::new(cx.remove_global::<shortcut::NativeHotkeys>());
                    (Box::new(port), Some(events), portal_outcomes)
                }
                false => (Box::new(shortcut::UnavailableShortcuts), None, None),
            };
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("dictation")
            .enable_all()
            .build()
            .map_err(|error| failed(error.to_string()))?;
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_actual::ActualAudio),
            insertion: Arc::new(insertion::NativeInsertion),
            authorize_microphone: Arc::new(microphone_authorized),
            transcribe: default_transcribe(),
        });
        let status = DictationStatus::install(cx);
        Ok(cx.new(|cx| {
            Self::new(
                runtime,
                services,
                shortcuts,
                events,
                portal_outcomes,
                status,
                cx,
            )
        }))
    }

    fn new(
        runtime: RuntimeHandle,
        services: Arc<Services>,
        shortcuts: Box<dyn Shortcuts>,
        events: Option<UnboundedReceiver<ShortcutEvent>>,
        portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
        status: Entity<DictationStatus>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_overlay(
            runtime,
            services,
            shortcuts,
            Box::new(open_overlay_window),
            events,
            portal_outcomes,
            status,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_overlay(
        runtime: RuntimeHandle,
        services: Arc<Services>,
        shortcuts: Box<dyn Shortcuts>,
        overlay_opener: OverlayOpener,
        events: Option<UnboundedReceiver<ShortcutEvent>>,
        portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
        status: Entity<DictationStatus>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            cx.observe_global::<crate::product::account::Account>(|this, cx| this.sync(cx)),
            cx.observe(&status, |this, _, cx| this.sync(cx)),
            cx.subscribe(&status, |this, _, request, cx| match request {
                StatusRequest::Retry => {
                    this.retry += 1;
                    this.sync(cx);
                }
                StatusRequest::Cancel => this.cancel(cx),
            }),
        ];
        if let Some(live) = LiveState::global(cx) {
            subscriptions.push(cx.observe(&live, |this, _, cx| this.sync(cx)));
        }
        let mut tasks = vec![Self::watch_preferences(runtime, cx)];
        if let Some(mut events) = events {
            tasks.push(cx.spawn(async move |this, cx| {
                while let Some(event) = events.next().await {
                    if this
                        .update(cx, |this, cx| this.shortcut(event, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        if let Some(mut outcomes) = portal_outcomes {
            tasks.push(cx.spawn(async move |this, cx| {
                while let Some(outcome) = outcomes.next().await {
                    if this
                        .update(cx, |this, cx| this.portal_outcome(outcome, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        Self {
            services,
            shortcuts,
            overlay_opener,
            controller: Controller::default(),
            access: DictationAccess::new(),
            arming: ArmingState::Disarmed,
            retry: 0,
            preferences: None,
            status,
            run: None,
            overlay: OverlayState::Closed,
            overlay_error: None,
            overlay_hide: None,
            timer: None,
            _subscriptions: subscriptions,
            _tasks: tasks,
            #[cfg(test)]
            finish_worker_done: None,
        }
    }

    fn watch_preferences(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Task<()> {
        let reply = settings::watch(&runtime);
        cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                return;
            };
            loop {
                if watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok())
                    .is_some()
                {
                    break;
                }
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let snapshot = settings::decode(&rows).ok().map(Arc::new);
                if this
                    .update(cx, |this, cx| {
                        this.preferences = snapshot;
                        this.sync(cx);
                    })
                    .is_err()
                    || watch.snapshots.changed().await.is_err()
                {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        })
    }

    fn flag(&self, key: &str) -> bool {
        self.preferences
            .as_ref()
            .and_then(|preferences| preferences.get(key))
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(false)
    }

    fn text(&self, key: &str) -> String {
        self.preferences
            .as_ref()
            .and_then(|preferences| preferences.get(key))
            .and_then(|setting| setting.value.as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn update_status(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut DictationStatus)) {
        let recovered = self.status.update(cx, |status, cx| {
            let failing = status.error.is_some();
            f(status);
            cx.notify();
            failing && status.error.is_none()
        });
        if recovered {
            crate::shortcut_failures::recovered(crate::shortcut_failures::Source::Dictation, cx);
        }
    }

    fn fail(&mut self, error: &ServiceError, cx: &mut Context<Self>) {
        if matches!(error, ServiceError::Cancelled) {
            return;
        }
        let message = message(error);
        if self.controller.phase() != Phase::Idle
            && matches!(self.overlay, OverlayState::Open { .. })
        {
            self.overlay_error = Some(message.to_string());
        }
        self.update_status(cx, |status| status.error = Some(message.clone()));
        cx.emit(DictationFailed(message));
    }

    fn fail_registration(&mut self, error: &ServiceError, cx: &mut Context<Self>) {
        if matches!(error, ServiceError::Cancelled) {
            return;
        }
        let message = message(error);
        self.update_status(cx, |status| status.error = Some(message.clone()));
        crate::shortcut_failures::failed(crate::shortcut_failures::Source::Dictation, message, cx);
    }

    fn binding(&self) -> Option<&BindingState> {
        match &self.arming {
            ArmingState::Configured { binding, .. } => Some(binding),
            ArmingState::Disarmed => None,
        }
    }

    fn set_binding(&mut self, next: BindingState) {
        if let ArmingState::Configured { binding, .. } = &mut self.arming {
            *binding = next;
        }
    }

    fn is_suspended(&self) -> bool {
        matches!(
            self.arming,
            ArmingState::Configured {
                suspension: Suspension::Suspended,
                ..
            }
        )
    }

    fn is_armed(&self) -> bool {
        self.access.epoch().is_some()
            && matches!(
                self.arming,
                ArmingState::Configured {
                    binding: BindingState::Confirmed { .. },
                    suspension: Suspension::Active,
                    ..
                }
            )
    }

    fn is_current_run(&self, owner: &str, access_epoch: u64) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.owner == owner && run.access_epoch == access_epoch)
    }

    fn can_deliver_run(&self, owner: &str, access_epoch: u64, cx: &App) -> bool {
        matches!(
            self.arming,
            ArmingState::Configured {
                suspension: Suspension::Active,
                ..
            }
        ) && self.access.epoch() == Some(access_epoch)
            && crate::product::account::is_pro(cx)
            && self.flag("dictation_enabled")
            && self.is_current_run(owner, access_epoch)
            && !self.controller.cancelled()
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.preferences.is_none() {
            return;
        }
        let pro = crate::product::account::is_pro(cx);
        let enabled = self.flag("dictation_enabled");
        let meeting = LiveState::global(cx).is_some_and(|live| live.read(cx).current().is_some());
        let capturing = self.status.read(cx).capturing_shortcut;
        if !(pro && enabled) && !self.status.read(cx).last_transcript.is_empty() {
            self.update_status(cx, |status| {
                status.last_transcript = SharedString::default()
            });
        }
        self.controller
            .set_hands_free(self.flag("dictation_hands_free"));

        if !(pro && enabled) {
            self.access.disable();
            self.disarm(cx);
            return;
        }
        self.access.enable();

        let desired = Configured {
            shortcut: self.text("dictation_shortcut"),
            retry: self.retry,
        };
        let suspended = !armed(pro, enabled, meeting, capturing);
        if matches!(self.arming, ArmingState::Disarmed) && suspended {
            return;
        }
        if suspended {
            self.set_suspended(true, cx);
            return;
        }
        if let ArmingState::Configured {
            config,
            binding,
            suspension,
        } = &self.arming
        {
            let retry_failed_native_on_resume = *suspension == Suspension::Suspended
                && !self.shortcuts.uses_portal()
                && !matches!(binding, BindingState::Confirmed { .. });
            if *config == desired && !retry_failed_native_on_resume {
                if *suspension == Suspension::Suspended {
                    self.set_suspended(false, cx);
                }
                return;
            }
        }

        let force = matches!(
            &self.arming,
            ArmingState::Configured { config, .. } if config.retry != desired.retry
        );
        self.abort_active_run(cx);
        let _ = self.shortcuts.set_suspended(false);
        self.shortcuts.set_portal_confirmed(false);
        self.shortcuts.set_portal_cancel_confirmed(false);
        self.arming = ArmingState::Configured {
            config: desired.clone(),
            binding: BindingState::None,
            suspension: Suspension::Active,
        };

        match self.shortcuts.configure(Some(&desired.shortcut), force) {
            Ok(ConfigureOutcome::Ready {
                assigned,
                cancel_assigned,
            }) => {
                let uses_portal = self.shortcuts.uses_portal();
                let binding_id = uses_portal
                    .then(|| shortcut::portal_dictation_id(&desired.shortcut).ok())
                    .flatten()
                    .map(Into::into);
                let cancel_unavailable = uses_portal && cancel_assigned.is_none();
                self.set_binding(BindingState::Confirmed { binding_id });
                self.shortcuts.set_portal_confirmed(true);
                self.shortcuts
                    .set_portal_cancel_confirmed(uses_portal && cancel_assigned.is_some());
                self.update_status(cx, |status| {
                    status.ready = true;
                    status.assigned_shortcut = assigned.map(Into::into);
                    status.cancel_shortcut_unavailable = cancel_unavailable;
                    status.error = None;
                });
            }
            Ok(ConfigureOutcome::Pending {
                request_id,
                binding_id,
            }) => {
                self.set_binding(BindingState::Pending {
                    request_id,
                    binding_id,
                });
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.cancel_shortcut_unavailable = false;
                    status.error = None;
                });
            }
            Ok(ConfigureOutcome::Unbound { binding_id }) => {
                self.set_binding(BindingState::Unbound { binding_id });
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.cancel_shortcut_unavailable = false;
                });
                self.fail_registration(&failed(MISSING_PORTAL_TRIGGER_ERROR), cx);
            }
            Ok(ConfigureOutcome::Declined { message }) => {
                self.set_binding(BindingState::Failed);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.cancel_shortcut_unavailable = false;
                });
                self.fail_registration(&failed(message), cx);
            }
            Err(error) => {
                self.set_binding(BindingState::Failed);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.cancel_shortcut_unavailable = false;
                });
                self.fail_registration(&error, cx);
            }
        }
    }

    fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        let target = if suspended {
            Suspension::Suspended
        } else {
            Suspension::Active
        };
        let Some(confirmed) = (match &mut self.arming {
            ArmingState::Configured {
                binding,
                suspension,
                ..
            } => {
                if *suspension == target {
                    return;
                }
                *suspension = target;
                Some(matches!(binding, BindingState::Confirmed { .. }))
            }
            ArmingState::Disarmed => None,
        }) else {
            return;
        };
        if suspended {
            self.abort_active_run(cx);
            self.update_status(cx, |status| {
                status.ready = false;
            });
            if let Err(error) = self
                .shortcuts
                .set_active(false)
                .and_then(|()| self.shortcuts.set_suspended(true))
            {
                tracing::warn!(%error, "dictation shortcut pause failed");
            }
        } else {
            match self.shortcuts.set_suspended(false) {
                Ok(()) => {
                    self.update_status(cx, |status| {
                        status.ready = confirmed;
                        if confirmed {
                            status.error = None;
                        }
                    });
                }
                Err(error) => {
                    self.set_binding(BindingState::Failed);
                    self.update_status(cx, |status| status.ready = false);
                    self.fail_registration(&error, cx);
                }
            }
        }
    }

    fn portal_outcome(&mut self, outcome: PortalBindingOutcome, cx: &mut Context<Self>) {
        if matches!(self.arming, ArmingState::Disarmed) {
            return;
        }
        match outcome {
            PortalBindingOutcome::Bound {
                request_id,
                shortcuts,
            } => {
                let binding_id = match self.binding() {
                    Some(BindingState::Pending {
                        request_id: expected_id,
                        binding_id,
                    }) if request_id >= *expected_id => binding_id.clone(),
                    Some(
                        BindingState::Confirmed {
                            binding_id: Some(id),
                        }
                        | BindingState::Unbound { binding_id: id },
                    ) => id.clone(),
                    Some(BindingState::Failed) => {
                        let configured = match &self.arming {
                            ArmingState::Configured { config, .. } => config.shortcut.clone(),
                            ArmingState::Disarmed => return,
                        };
                        let Ok(id) = shortcut::portal_dictation_id(&configured) else {
                            return;
                        };
                        if shortcut::assigned_trigger(&shortcuts, &id).is_none() {
                            return;
                        }
                        id.into()
                    }
                    _ => return,
                };
                if let Some(trigger) = shortcut::assigned_trigger(&shortcuts, &binding_id) {
                    let cancel_bound =
                        shortcut::assigned_trigger(&shortcuts, shortcut::CANCEL_ID).is_some();
                    self.set_binding(BindingState::Confirmed {
                        binding_id: Some(binding_id),
                    });
                    self.shortcuts.set_portal_confirmed(true);
                    self.shortcuts.set_portal_cancel_confirmed(cancel_bound);
                    let ready = !self.is_suspended();
                    self.update_status(cx, |status| {
                        status.ready = ready;
                        status.assigned_shortcut = Some(trigger.into());
                        status.cancel_shortcut_unavailable = !cancel_bound;
                        status.error = None;
                    });
                } else {
                    self.invalidate_portal_binding(
                        BindingState::Unbound { binding_id },
                        &failed(MISSING_PORTAL_TRIGGER_ERROR),
                        cx,
                    );
                }
            }
            PortalBindingOutcome::Declined {
                request_id,
                message,
                session_closed,
            }
            | PortalBindingOutcome::Failed {
                request_id,
                message,
                session_closed,
            } => {
                let applies = match self.binding() {
                    Some(BindingState::Pending {
                        request_id: expected_id,
                        ..
                    }) => request_id >= *expected_id,
                    Some(BindingState::Confirmed { .. } | BindingState::Unbound { .. }) => {
                        session_closed
                    }
                    _ => false,
                };
                if !applies {
                    return;
                }
                self.invalidate_portal_binding(BindingState::Failed, &failed(message), cx);
            }
            PortalBindingOutcome::Changed { shortcuts } => {
                let binding_id = match self.binding() {
                    Some(
                        BindingState::Confirmed {
                            binding_id: Some(id),
                        }
                        | BindingState::Unbound { binding_id: id },
                    ) => id.clone(),
                    _ => return,
                };
                if let Some(trigger) = shortcut::assigned_trigger(&shortcuts, &binding_id) {
                    let cancel_bound =
                        shortcut::assigned_trigger(&shortcuts, shortcut::CANCEL_ID).is_some();
                    self.set_binding(BindingState::Confirmed {
                        binding_id: Some(binding_id),
                    });
                    self.shortcuts.set_portal_confirmed(true);
                    self.shortcuts.set_portal_cancel_confirmed(cancel_bound);
                    let ready = !self.is_suspended();
                    self.update_status(cx, |status| {
                        status.ready = ready;
                        status.assigned_shortcut = Some(trigger.into());
                        status.cancel_shortcut_unavailable = !cancel_bound;
                        status.error = None;
                    });
                } else {
                    self.invalidate_portal_binding(
                        BindingState::Unbound { binding_id },
                        &failed(MISSING_PORTAL_TRIGGER_ERROR),
                        cx,
                    );
                }
            }
            PortalBindingOutcome::SessionClosed => {
                if matches!(self.binding(), Some(BindingState::Pending { .. })) {
                    return;
                }
                self.invalidate_portal_binding(
                    BindingState::Failed,
                    &failed(
                        "Your desktop closed the global shortcut session. Retry setup to reconnect.",
                    ),
                    cx,
                );
            }
        }
    }

    fn invalidate_portal_binding(
        &mut self,
        next: BindingState,
        error: &ServiceError,
        cx: &mut Context<Self>,
    ) {
        self.set_binding(next);
        self.shortcuts.set_portal_confirmed(false);
        self.shortcuts.set_portal_cancel_confirmed(false);
        self.update_status(cx, |status| {
            status.ready = false;
            status.assigned_shortcut = None;
            status.cancel_shortcut_unavailable = false;
        });
        let effect = self.controller.release(false);
        self.after(effect, cx);
        self.fail_registration(error, cx);
    }

    fn disarm(&mut self, cx: &mut Context<Self>) {
        if matches!(self.arming, ArmingState::Disarmed) {
            self.abort_active_run(cx);
            return;
        }
        self.arming = ArmingState::Disarmed;
        self.abort_active_run(cx);
        self.shortcuts.set_portal_confirmed(false);
        self.shortcuts.set_portal_cancel_confirmed(false);
        self.update_status(cx, |status| {
            status.ready = false;
            status.assigned_shortcut = None;
            status.cancel_shortcut_unavailable = false;
            status.error = None;
        });
        if let Err(error) = self
            .shortcuts
            .set_active(false)
            .and_then(|()| self.shortcuts.set_suspended(false))
            .and_then(|()| self.shortcuts.configure(None, false).map(|_| ()))
        {
            tracing::warn!(%error, "dictation shortcut release failed");
        }
    }

    fn shortcut(&mut self, event: ShortcutEvent, cx: &mut Context<Self>) {
        if !self.is_armed() || self.status.read(cx).capturing_shortcut {
            return;
        }
        let effect = match event {
            ShortcutEvent::Pressed => self.controller.press(),
            ShortcutEvent::Released => self.controller.release(false),
            ShortcutEvent::Cancelled => return self.cancel(cx),
        };
        self.after(effect, cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &self.run {
            run.cancellation.cancel();
        }
        let effect = self.controller.cancel();
        self.after(effect, cx);
    }

    fn abort_active_run(&mut self, cx: &mut Context<Self>) {
        let phase = self.controller.phase();
        let releasing = self.controller.is_releasing();
        if let Some(mut run) = self.run.take() {
            run.cancellation.cancel();
            if !releasing {
                if let Some(start_done) = run.starting.take() {
                    self.release_when(run.owner, Some(start_done), cx);
                } else if phase == Phase::Recording {
                    self.release(run.owner, cx);
                }
            }
        }
        self.controller.reset();
        self.overlay_error = None;
        self.sync_phase(cx);
    }

    fn finish_now(&mut self, cx: &mut Context<Self>) {
        let effect = self.controller.release(true);
        self.after(effect, cx);
    }

    fn after(&mut self, effect: Option<Effect>, cx: &mut Context<Self>) {
        match effect {
            Some(Effect::Start) => self.start(cx),
            Some(Effect::Finish) => self.finish(cx),
            Some(Effect::Cancel) => self.release_microphone(cx),
            None => {}
        }
        self.sync_phase(cx);
    }

    fn sync_phase(&mut self, cx: &mut Context<Self>) {
        let phase = self.controller.phase();
        if self.status.read(cx).phase != phase {
            self.update_status(cx, |status| status.phase = phase);
            if self.is_armed()
                && let Err(error) = self.shortcuts.set_active(phase != Phase::Idle)
            {
                self.fail(&error, cx);
            }
        }
        if phase == Phase::Idle {
            self.run = None;
            self.timer = None;
            match self.overlay_error.take() {
                Some(error) => self.show_overlay_error(error, cx),
                None => self.close_overlay(cx),
            }
        } else {
            self.update_overlay(cx, |panel| panel.phase = phase);
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(access_epoch) = self.access.epoch() else {
            self.controller.reset();
            return;
        };
        let owner = format!("system-dictation:{}", uuid::Uuid::new_v4());
        let live_preview = self.flag("dictation_live_preview");
        let microphone = self.text("microphone_device");
        self.overlay_error = None;
        let panel = Panel {
            owner: owner.clone(),
            phase: Phase::Starting,
            microphone: if microphone.is_empty() {
                "Default microphone".into()
            } else {
                microphone.clone()
            },
            preview_enabled: live_preview,
            preview_unavailable: live_preview
                && (self.text("current_stt_provider").is_empty()
                    || self.text("current_stt_model").is_empty()),
            shortcut: self.shortcut_label(cx),
            hands_free: self.flag("dictation_hands_free"),
            ..Panel::default()
        };
        self.update_status(cx, |status| status.error = None);
        let (in_app, focus_watch) = match in_app_target(cx) {
            InApp::Other => (None, None),
            InApp::Field(target, watch) => (Some(target), Some(watch)),
            InApp::NoField => {
                self.fail(&failed(NO_FIELD_ERROR), cx);
                let effect = self.controller.started(false);
                debug_assert!(effect.is_none());
                return;
            }
        };

        if !self.open_overlay(panel, cx) {
            self.fail(
                &failed("Could not open the dictation panel. Please try again."),
                cx,
            );
            let effect = self.controller.started(false);
            debug_assert!(effect.is_none());
            return;
        }

        let cancellation = CancellationToken::new();
        let (sender, mut updates) = futures::channel::mpsc::unbounded();
        let updates_task = {
            let owner = owner.clone();
            cx.spawn(async move |this, cx| {
                while let Some(update) = updates.next().await {
                    if this
                        .update(cx, |this, cx| {
                            this.recording_update(&owner, access_epoch, update, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };
        let (start_done_tx, start_done_rx) = tokio::sync::oneshot::channel();
        let meeting = LiveState::global(cx).is_some_and(|live| live.read(cx).current().is_some());
        let providers = cx.try_global::<ProviderServices>().cloned();
        let services = self.services.clone();
        let work = {
            let owner = owner.clone();
            let cancellation = cancellation.clone();
            let services = services.clone();
            let mut releasing = services.releasing.subscribe();
            async move {
                (services.authorize_microphone)()?;
                if meeting {
                    return Err(failed(
                        "Dictation is unavailable while Anarlog is recording a meeting.",
                    ));
                }
                if cancellation.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let target = match in_app {
                    Some(target) => target,
                    None => {
                        let insertion = services.insertion.clone();
                        Target::Platform(
                            tokio::task::spawn_blocking(move || insertion.capture())
                                .await
                                .map_err(|error| failed(error.to_string()))??,
                        )
                    }
                };
                if cancellation.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let providers = providers
                    .ok_or_else(|| failed("Speech-to-text is still starting. Try again."))?;
                let preferences = cancellation
                    .run_until_cancelled(crate::meeting::config::preferences(&providers.runtime))
                    .await
                    .ok_or(ServiceError::Cancelled)??;
                let request = Arc::new(transcribe::Request { preferences });
                let preview = match live_preview {
                    true => cancellation
                        .run_until_cancelled(transcribe::preview(&providers, &request))
                        .await
                        .ok_or(ServiceError::Cancelled)?,
                    false => None,
                };
                let has_preview = preview.is_some();
                let released = async { releasing.wait_for(|count| *count == 0).await.is_ok() };
                cancellation
                    .run_until_cancelled(released)
                    .await
                    .ok_or(ServiceError::Cancelled)?;
                if cancellation.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let recorder = services.recorder.clone();
                let audio = services.audio.clone();
                let microphone = Some(microphone).filter(|name| !name.is_empty());
                let updates: recorder::Updates = Arc::new(move |update| {
                    let _ = sender.unbounded_send(update);
                });
                let start_owner = owner.clone();
                tokio::task::spawn_blocking(move || {
                    recorder.start(audio, microphone, start_owner, preview, Some(updates))
                })
                .await
                .map_err(|error| failed(error.to_string()))??;
                if cancellation.is_cancelled() {
                    let _guard = ReleaseGuard::acquire(&services.releasing);
                    let _ = services.recorder.cancel(&owner).await;
                    return Err(ServiceError::Cancelled);
                }
                Ok(Started {
                    target,
                    request,
                    preview: has_preview,
                })
            }
        };
        let task = services.runtime.spawn(async move {
            let result = work.await;
            let _ = start_done_tx.send(result.is_ok());
            result
        });
        let start_owner = owner.clone();
        let start_task = cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|error| Err(failed(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                this.started(start_owner, access_epoch, result, cx)
            });
        });
        self.run = Some(Run {
            owner,
            access_epoch,
            cancellation,
            live_preview,
            started: None,
            starting: Some(start_done_rx),
            _start: start_task,
            _updates: updates_task,
            _focus_watch: focus_watch,
        });
    }

    fn started(
        &mut self,
        owner: String,
        access_epoch: u64,
        result: Result<Started>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_current_run(&owner, access_epoch) {
            if result.is_ok() {
                self.release(owner, cx);
            }
            return;
        }
        if let Some(run) = &mut self.run {
            run.starting = None;
        }
        match result {
            Ok(started) => {
                let has_preview = started.preview;
                self.update_overlay(cx, |panel| {
                    panel.preview_unavailable =
                        panel.preview_unavailable || (panel.preview_enabled && !has_preview);
                });
                if let Some(run) = &mut self.run {
                    run.started = Some(started);
                }
                let effect = self.controller.started(true);
                if self.controller.phase() == Phase::Recording {
                    let recording = self.controller.recording();
                    let run_owner = owner.clone();
                    self.timer = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(MAX_RECORDING).await;
                        let _ = this.update(cx, |this, cx| {
                            if !this.is_current_run(&run_owner, access_epoch) {
                                return;
                            }
                            let effect = this.controller.timeout(recording);
                            this.after(effect, cx);
                        });
                    }));
                }
                self.after(effect, cx);
            }
            Err(error) => {
                if !self.controller.cancelled() {
                    self.fail(&error, cx);
                }
                let effect = self.controller.started(false);
                self.after(effect, cx);
            }
        }
    }

    fn recording_update(
        &mut self,
        owner: &str,
        access_epoch: u64,
        update: Update,
        cx: &mut Context<Self>,
    ) {
        if !self.is_current_run(owner, access_epoch) {
            return;
        }
        if !matches!(self.controller.phase(), Phase::Starting | Phase::Recording) {
            return;
        }
        let live_preview = self.run.as_ref().is_some_and(|run| run.live_preview);
        self.update_overlay(cx, |panel| match update {
            Update::Amplitude(amplitude) => panel.amplitude = amplitude,
            _ if !live_preview => {}
            Update::Transcript { text, partial } => {
                panel.text = text;
                panel.partial = partial;
            }
            Update::PreviewUnavailable => {
                panel.preview_unavailable = true;
                panel.partial.clear();
            }
        });
    }

    fn release(&self, owner: String, cx: &mut Context<Self>) {
        self.release_when(owner, None, cx);
    }

    fn release_when(
        &self,
        owner: String,
        wait: Option<tokio::sync::oneshot::Receiver<bool>>,
        cx: &mut Context<Self>,
    ) {
        let recorder = self.services.recorder.clone();
        let guard = ReleaseGuard::acquire(&self.services.releasing);
        let task = self.services.runtime.spawn(async move {
            let _guard = guard;
            let needs_cancel = match wait {
                Some(wait) => wait.await.unwrap_or(true),
                None => true,
            };
            if needs_cancel {
                recorder.cancel(&owner).await
            } else {
                Ok(())
            }
        });
        cx.background_executor()
            .spawn(async move {
                if let Ok(Err(error)) = task.await {
                    tracing::warn!(%error, "abandoned dictation recording could not be released");
                }
            })
            .detach();
    }

    fn release_microphone(&mut self, cx: &mut Context<Self>) {
        let Some((owner, access_epoch)) = self
            .run
            .as_ref()
            .map(|run| (run.owner.clone(), run.access_epoch))
        else {
            self.controller.released();
            return;
        };
        let run_owner = owner.clone();
        let recorder = self.services.recorder.clone();
        let guard = ReleaseGuard::acquire(&self.services.releasing);
        let task = self.services.runtime.spawn(async move {
            let _guard = guard;
            recorder.cancel(&owner).await
        });
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|error| Err(failed(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                if !this.is_current_run(&run_owner, access_epoch) {
                    if let Err(error) = result {
                        tracing::warn!(
                            %error,
                            "abandoned dictation recording could not be released"
                        );
                    }
                    return;
                }
                if let Err(error) = result {
                    this.fail(&error, cx);
                }
                this.controller.released();
                this.sync_phase(cx);
            });
        })
        .detach();
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.run else {
            self.controller.finished();
            return;
        };
        let Some(started) = &run.started else {
            self.controller.finished();
            return;
        };
        self.timer = None;
        let owner = run.owner.clone();
        let run_owner = owner.clone();
        let run_epoch = run.access_epoch;
        let cancellation = run.cancellation.clone();
        let target = started.target.clone();
        let request = started.request.clone();
        let services = self.services.clone();
        let providers = cx.try_global::<ProviderServices>().cloned();
        let stop_guard = ReleaseGuard::acquire(&self.services.releasing);
        #[cfg(test)]
        let finish_worker_done = self.finish_worker_done.clone();
        let task = self.services.runtime.spawn(async move {
            let stop_started = std::time::Instant::now();
            let recorded = {
                let _guard = stop_guard;
                services.recorder.stop(&owner).await?
            };
            let path = recorded.path.clone();
            let result = async {
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                let (text, source, transcript_ms) = match recorded.transcript {
                    Some(text) => (text, "live", stop_started.elapsed().as_millis() as u64),
                    None => {
                        let providers =
                            providers.ok_or_else(|| failed("Speech-to-text is still starting."))?;
                        let tx_started = std::time::Instant::now();
                        let text = (services.transcribe)(
                            providers,
                            request,
                            owner,
                            path.clone(),
                            cancellation.clone(),
                        )
                        .await?;
                        (text, "batch", tx_started.elapsed().as_millis() as u64)
                    }
                };
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return Err(failed("No speech detected. Please try again."));
                }
                let stop_to_text_ms = stop_started.elapsed().as_millis() as u64;
                Ok(Some((text, source, stop_to_text_ms, transcript_ms)))
            }
            .await;
            #[cfg(test)]
            if let Some(done) = finish_worker_done {
                let _ = done.send(matches!(result, Ok(Some(_))));
            }
            Ok::<_, ServiceError>((result, path))
        });
        cx.spawn(async move |this, cx| {
            let outcome = task
                .await
                .unwrap_or_else(|error| Err(failed(error.to_string())));
            let (result, path) = match outcome {
                Ok((result, path)) => (result, Some(path)),
                Err(error) => (Err(error), None),
            };
            let (inserted, completed_metrics) = match result {
                Ok(Some((text, source, stop_to_text_ms, transcript_ms))) => {
                    let insert = this.update(cx, |this, cx| {
                        if !this.can_deliver_run(&run_owner, run_epoch, cx) {
                            return None;
                        }
                        this.update_status(cx, |status| {
                            status.last_transcript = text.clone().into();
                        });
                        Some(match target {
                            Target::Platform(target) => {
                                let insertion = this.services.insertion.clone();
                                this.services
                                    .runtime
                                    .spawn_blocking(move || insertion.insert(&target, &text))
                            }
                            Target::InApp {
                                window,
                                focus,
                                left,
                                ..
                            } => {
                                let overlay = match &this.overlay {
                                    OverlayState::Open { window, .. } => Some((*window).into()),
                                    OverlayState::Closed => None,
                                };
                                let inserted =
                                    insert_in_app(window, &focus, &left, overlay, &text, cx);
                                this.services.runtime.spawn(async move { inserted })
                            }
                        })
                    });
                    match insert {
                        Ok(Some(task)) => {
                            let insert_start = std::time::Instant::now();
                            let outcome = task
                                .await
                                .unwrap_or_else(|error| Err(failed(error.to_string())));
                            let insert_ms = insert_start.elapsed().as_millis() as u64;
                            (
                                outcome,
                                Some((source, stop_to_text_ms, transcript_ms, insert_ms)),
                            )
                        }
                        _ => (Ok(()), None),
                    }
                }
                Ok(None) => (Ok(()), None),
                Err(error) => (Err(error), None),
            };
            let _ = this.update(cx, |this, cx| {
                let current = this.is_current_run(&run_owner, run_epoch);
                let deliverable = this.can_deliver_run(&run_owner, run_epoch, cx);
                if inserted.is_ok()
                    && deliverable
                    && let Some((source, stop_to_text_ms, transcript_ms, insert_ms)) =
                        completed_metrics
                {
                    crate::telemetry::track(
                        "dictation_completed",
                        &[
                            ("surface", serde_json::json!("system")),
                            ("source", serde_json::json!(source)),
                            ("refined", serde_json::json!(false)),
                            ("delivery", serde_json::json!("insert")),
                            ("stop_to_text_ms", serde_json::json!(stop_to_text_ms)),
                            ("transcript_ms", serde_json::json!(transcript_ms)),
                            ("refine_ms", serde_json::json!(0)),
                            ("insert_ms", serde_json::json!(insert_ms)),
                        ],
                    );
                }
                if let Err(error) = inserted
                    && deliverable
                {
                    this.fail(&error, cx);
                }
                if let Some(path) = path
                    && let Err(error) = this.services.recorder.discard(&path)
                {
                    if deliverable {
                        this.fail(&error, cx);
                    } else {
                        tracing::warn!(%error, "stale dictation recording could not be discarded");
                    }
                }
                if current {
                    this.controller.finished();
                    this.sync_phase(cx);
                }
            });
        })
        .detach();
    }

    fn shortcut_label(&self, cx: &App) -> String {
        let labels = match &self.status.read(cx).assigned_shortcut {
            Some(trigger) => crate::product::dictation_shortcut::portal_labels(trigger),
            None => crate::product::dictation_shortcut::labels(&self.text("dictation_shortcut")),
        };
        labels.join(if cfg!(target_os = "macos") { "" } else { "+" })
    }

    fn bar_event(&mut self, event: &BarEvent, cx: &mut Context<Self>) {
        match event {
            BarEvent::Cancel if self.controller.phase() == Phase::Idle => self.close_overlay(cx),
            BarEvent::Cancel => self.cancel(cx),
            BarEvent::Finish => self.finish_now(cx),
            BarEvent::ToggleExpanded => {
                self.update_overlay(cx, |panel| panel.expanded = !panel.expanded);
            }
        }
    }

    fn show_overlay_error(&mut self, error: String, cx: &mut Context<Self>) {
        let OverlayState::Open { panel, .. } = &self.overlay else {
            return;
        };
        let owner = panel.owner.clone();
        self.update_overlay(cx, |panel| panel.error = Some(error));
        self.overlay_hide = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OVERLAY_ERROR_VISIBLE).await;
            let _ = this.update(cx, |this, cx| {
                let showing = matches!(
                    &this.overlay,
                    OverlayState::Open { panel, .. }
                        if panel.owner == owner && panel.error.is_some()
                );
                if showing && this.controller.phase() == Phase::Idle {
                    this.close_overlay(cx);
                }
            });
        }));
    }

    fn open_overlay(&mut self, panel: Panel, cx: &mut Context<Self>) -> bool {
        self.overlay_hide = None;
        match &mut self.overlay {
            OverlayState::Open {
                panel: current,
                window,
                ..
            } => {
                *current = panel.clone();
                let _ = window.update(cx, |bar, _, cx| bar.set(panel, cx));
                true
            }
            OverlayState::Closed => match (self.overlay_opener)(panel.clone(), cx) {
                Some((window, subscription)) => {
                    self.overlay = OverlayState::Open {
                        panel,
                        window,
                        _subscription: subscription,
                    };
                    true
                }
                None => {
                    tracing::warn!("dictation panel could not open");
                    false
                }
            },
        }
    }

    fn update_overlay(&mut self, cx: &mut Context<Self>, update: impl FnOnce(&mut Panel)) {
        if let OverlayState::Open { panel, window, .. } = &mut self.overlay {
            update(panel);
            let next = panel.clone();
            let _ = window.update(cx, |bar, _, cx| bar.set(next, cx));
        }
    }

    fn close_overlay(&mut self, cx: &mut Context<Self>) {
        self.overlay_hide = None;
        if let OverlayState::Open { window, .. } =
            std::mem::replace(&mut self.overlay, OverlayState::Closed)
        {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    }
}

impl Dictation {
    pub fn voice(&self, providers: ProviderServices) -> crate::chat::voice::Voice {
        crate::chat::voice::Voice(Arc::new(ChatVoice {
            services: self.services.clone(),
            providers,
        }))
    }
}

struct ChatVoice {
    services: Arc<Services>,
    providers: ProviderServices,
}

impl ChatVoice {
    fn record(
        &self,
        microphone: BoxFuture<'static, Result<Option<String>>>,
    ) -> (ChatRecording, BoxFuture<'static, Result<()>>) {
        let owner = format!("chat:{}", uuid::Uuid::new_v4());
        let cancellation = CancellationToken::new();
        let (sender, receiver) = futures::channel::oneshot::channel();
        let opening = {
            let (services, owner, cancellation) =
                (self.services.clone(), owner.clone(), cancellation.clone());
            let mut releasing = self.services.releasing.subscribe();
            self.services.runtime.spawn(async move {
                let result = async {
                    let released = async { releasing.wait_for(|count| *count == 0).await.is_ok() };
                    cancellation
                        .run_until_cancelled(released)
                        .await
                        .ok_or(ServiceError::Cancelled)?;
                    let microphone = cancellation
                        .run_until_cancelled(microphone)
                        .await
                        .ok_or(ServiceError::Cancelled)??;
                    let (recorder, audio) = (services.recorder.clone(), services.audio.clone());
                    tokio::task::spawn_blocking(move || {
                        recorder.start(audio, microphone, owner, None, None)
                    })
                    .await
                    .map_err(|error| failed(error.to_string()))?
                }
                .await;
                let _ = sender.send(result);
            })
        };
        let recording = ChatRecording {
            services: self.services.clone(),
            providers: self.providers.clone(),
            owner,
            cancellation,
            opening: Some(opening),
        };
        let started =
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) });
        (recording, started)
    }
}

impl crate::chat::voice::VoiceInput for ChatVoice {
    fn start(
        &self,
    ) -> (
        Box<dyn crate::chat::voice::VoiceRecording>,
        BoxFuture<'static, Result<()>>,
    ) {
        let runtime = self.providers.runtime.clone();
        let (recording, started) = self.record(Box::pin(async move {
            microphone_authorized()?;
            let preferences = crate::meeting::config::preferences(&runtime).await?;
            Ok(Some(preferences.text("microphone_device")).filter(|name| !name.is_empty()))
        }));
        (Box::new(recording), started)
    }
}

struct ChatRecording {
    services: Arc<Services>,
    providers: ProviderServices,
    owner: String,
    cancellation: CancellationToken,
    opening: Option<tokio::task::JoinHandle<()>>,
}

impl crate::chat::voice::VoiceRecording for ChatRecording {
    fn stop(mut self: Box<Self>) -> BoxFuture<'static, Result<String>> {
        let opening = self.opening.take();
        let (services, providers, owner) = (
            self.services.clone(),
            self.providers.clone(),
            self.owner.clone(),
        );
        let task = self.services.runtime.spawn(async move {
            if let Some(opening) = opening {
                let _ = opening.await;
            }
            let recorded = services.recorder.stop(&owner).await?;
            let result = async {
                let request = transcribe::Request {
                    preferences: crate::meeting::config::preferences(&providers.runtime).await?,
                };
                (services.transcribe)(
                    providers,
                    Arc::new(request),
                    owner,
                    recorded.path.clone(),
                    CancellationToken::new(),
                )
                .await
            }
            .await;
            let _ = services.recorder.discard(&recorded.path);
            result
        });
        Box::pin(async move { task.await.map_err(|error| failed(error.to_string()))? })
    }
}

impl Drop for ChatRecording {
    fn drop(&mut self) {
        let Some(opening) = self.opening.take() else {
            return;
        };
        self.cancellation.cancel();
        let guard = ReleaseGuard::acquire(&self.services.releasing);
        let (recorder, owner) = (
            self.services.recorder.clone(),
            std::mem::take(&mut self.owner),
        );
        self.services.runtime.spawn(async move {
            let _guard = guard;
            let _ = opening.await;
            if let Err(error) = recorder.cancel(&owner).await {
                tracing::warn!(%error, "chat voice recording could not be released");
            }
        });
    }
}

const NO_FIELD_ERROR: &str = "Click into a text field, then start dictation again.";

enum InApp {
    Other,
    Field(Target, Subscription),
    NoField,
}

fn in_app_target(cx: &mut App) -> InApp {
    let Some(handle) = cx.active_window() else {
        return InApp::Other;
    };
    let target = handle.update(cx, |_, window, cx| {
        window.is_window_active().then(|| {
            let focus = window
                .focused(cx)
                .filter(|focus| TypeDictation::send(None, focus, window, cx))?;
            let left = Arc::new(AtomicBool::new(false));
            let watch = window.on_focus_out(&focus, cx, {
                let left = left.clone();
                move |_, window, _| {
                    if window.is_window_active() {
                        left.store(true, Ordering::SeqCst)
                    }
                }
            });
            Some((
                Target::InApp {
                    window: handle,
                    focus: focus.downgrade(),
                    left,
                },
                watch,
            ))
        })
    });
    match target {
        Ok(Some(Some((target, watch)))) => InApp::Field(target, watch),
        Ok(Some(None)) => InApp::NoField,
        _ => InApp::Other,
    }
}

fn insert_in_app(
    window: AnyWindowHandle,
    focus: &WeakFocusHandle,
    left: &AtomicBool,
    overlay: Option<AnyWindowHandle>,
    text: &str,
    cx: &mut App,
) -> Result<()> {
    insertion::validate(text)?;
    let typed = window.update(cx, |_, window, cx| {
        let active = window.is_window_active()
            || overlay.is_some_and(|overlay| cx.active_window() == Some(overlay));
        let focus = focus
            .upgrade()
            .filter(|focus| !left.load(Ordering::SeqCst) && active && focus.is_focused(window))?;
        Some(TypeDictation::send(
            Some(text.to_owned()),
            &focus,
            window,
            cx,
        ))
    });
    match typed {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => Err(failed(
            "This field can't take dictation right now. Copy your last dictation from Settings > Dictation.",
        )),
        _ => Err(failed(
            "The focused field changed. Copy your last dictation from Settings > Dictation.",
        )),
    }
}

#[cfg(target_os = "macos")]
fn microphone_authorized() -> Result<()> {
    use crate::platform::permissions::{NativePermissions, Permission, Status};
    match NativePermissions::new(Arc::new(anlg_audio_actual::ActualAudio))
        .check(Permission::Microphone)
    {
        Status::Granted | Status::NotRequired => Ok(()),
        Status::Denied(_) => Err(failed(
            "Enable microphone permission in Settings > Privacy and data > System permissions before dictating.",
        )),
    }
}

#[cfg(not(target_os = "macos"))]
fn microphone_authorized() -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoInsertion;

    impl Insertion for NoInsertion {
        fn capture(&self) -> Result<String> {
            Ok(String::new())
        }

        fn insert(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_dropped_chat_recording_frees_the_microphone_for_the_next_one() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(NoInsertion),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: default_transcribe(),
        });
        let offline = || failed("offline in tests");
        let voice = ChatVoice {
            services,
            providers: ProviderServices {
                runtime: runtime.clone(),
                api_url: String::new(),
                cloud: Arc::new(move || Box::pin(async move { Err(offline()) })),
                local: Arc::new(move |_| Box::pin(async move { Err(offline()) })),
                on_device: Arc::new(|| Box::pin(async { Default::default() })),
                secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
                secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                subscription_coordinator: Default::default(),
                antigravity: None,
            },
        };
        let default_microphone =
            || -> BoxFuture<'static, Result<Option<String>>> { Box::pin(async { Ok(None) }) };
        let (recording, _) = voice.record(default_microphone());
        drop(recording);
        let (recording, started) = voice.record(default_microphone());
        futures::executor::block_on(started).unwrap();
        drop(recording);
        let (recording, started) = voice.record(default_microphone());
        futures::executor::block_on(started).unwrap();
        drop(recording);
        let mut releasing = voice.services.releasing.subscribe();
        futures::executor::block_on(releasing.wait_for(|count| *count == 0)).unwrap();
        drop(voice);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn dictation_listens_only_for_enabled_pro_accounts_outside_meetings() {
        assert!(armed(true, true, false, false));
        assert!(!armed(false, true, false, false));
        assert!(!armed(true, false, false, false));
        assert!(!armed(true, true, true, false));
        assert!(!armed(true, true, false, true));
    }

    #[gpui::test]
    fn wayland_portal_dictation_waits_for_confirmation_and_keeps_bindings_across_temporary_disarm(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use crate::platform::shortcuts::BoundShortcut;
        use crate::product::account::{self, Account, Claims, User};

        type ConfigureCalls = Arc<Mutex<Vec<(Option<String>, bool)>>>;

        #[derive(Clone, Default)]
        struct PortalSpy {
            configure_calls: ConfigureCalls,
            suspended: Arc<Mutex<Vec<bool>>>,
            confirmed: Arc<Mutex<Vec<bool>>>,
            cancel_confirmed: Arc<Mutex<Vec<bool>>>,
            next_req: Arc<std::sync::atomic::AtomicU64>,
        }

        impl Shortcuts for PortalSpy {
            fn configure(
                &mut self,
                shortcut: Option<&str>,
                force: bool,
            ) -> Result<ConfigureOutcome> {
                self.configure_calls
                    .lock()
                    .unwrap()
                    .push((shortcut.map(str::to_owned), force));
                match shortcut {
                    None => Ok(ConfigureOutcome::Ready {
                        assigned: None,
                        cancel_assigned: None,
                    }),
                    Some(shortcut) => {
                        let req = self
                            .next_req
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                            + 1;
                        Ok(ConfigureOutcome::Pending {
                            request_id: req,
                            binding_id: shortcut::portal_dictation_id(shortcut)?.into(),
                        })
                    }
                }
            }

            fn set_active(&mut self, _: bool) -> Result<()> {
                Ok(())
            }

            fn set_suspended(&mut self, suspended: bool) -> Result<()> {
                self.suspended.lock().unwrap().push(suspended);
                Ok(())
            }

            fn set_portal_confirmed(&mut self, confirmed: bool) {
                self.confirmed.lock().unwrap().push(confirmed);
            }

            fn set_portal_cancel_confirmed(&mut self, confirmed: bool) {
                self.cancel_confirmed.lock().unwrap().push(confirmed);
            }

            fn uses_portal(&self) -> bool {
                true
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(NoInsertion),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: default_transcribe(),
        });

        let spy = PortalSpy::default();
        let (outcome_tx, outcome_rx) = futures::channel::mpsc::unbounded();
        let status = cx.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user-1".into(),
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
            DictationStatus::install(cx)
        });
        let initial = futures::executor::block_on(async {
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            snapshot
        });
        futures::executor::block_on(
            settings::save(
                &runtime,
                "dictation_enabled".into(),
                initial["dictation_enabled"].clone(),
                serde_json::json!(true),
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        futures::executor::block_on(
            settings::save(
                &runtime,
                "dictation_shortcut".into(),
                initial["dictation_shortcut"].clone(),
                serde_json::json!("Control+Alt+Space"),
            )
            .unwrap()
            .receive(),
        )
        .unwrap();

        let dictation = cx.new(|cx| {
            Dictation::new(
                runtime.clone(),
                services,
                Box::new(spy.clone()),
                None,
                Some(outcome_rx),
                status.clone(),
                cx,
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while spy.configure_calls.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "dictation did not submit initial shortcut configuration"
            );
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        status.read_with(cx, |status, _| {
            assert!(
                !status.ready,
                "pending portal request must not report ready"
            );
            assert_eq!(status.error, None);
        });

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 1,
                shortcuts: vec![BoundShortcut {
                    id: "record".into(),
                    trigger_description: "Ctrl+Shift+R".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
            assert!(status.error.is_some());
            assert_eq!(status.assigned_shortcut, None);
        });

        status.update(cx, |status, cx| status.retry(cx));
        cx.run_until_parked();
        let binding_id = shortcut::portal_dictation_id("Control+Alt+Space").unwrap();
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 2,
                shortcuts: vec![BoundShortcut {
                    id: binding_id.clone().into(),
                    trigger_description: "Meta+Shift+D".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.error, None);
            assert_eq!(status.assigned_shortcut.as_deref(), Some("Meta+Shift+D"));
            assert!(
                status.cancel_shortcut_unavailable,
                "missing dictation-cancel must surface unavailability"
            );
        });
        assert_eq!(spy.cancel_confirmed.lock().unwrap().last(), Some(&false));

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Changed {
                shortcuts: vec![
                    BoundShortcut {
                        id: binding_id.clone().into(),
                        trigger_description: "Meta+Shift+D".into(),
                    },
                    BoundShortcut {
                        id: shortcut::CANCEL_ID.into(),
                        trigger_description: "Ctrl+Alt+Escape".into(),
                    },
                ],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert!(!status.cancel_shortcut_unavailable);
        });
        assert_eq!(spy.cancel_confirmed.lock().unwrap().last(), Some(&true));

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Changed {
                shortcuts: vec![BoundShortcut {
                    id: binding_id.clone().into(),
                    trigger_description: "Meta+Shift+D".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert!(status.cancel_shortcut_unavailable);
        });
        assert_eq!(spy.cancel_confirmed.lock().unwrap().last(), Some(&false));

        let calls_before = spy.configure_calls.lock().unwrap().len();
        status.update(cx, |status, cx| status.set_capturing_shortcut(true, cx));
        cx.run_until_parked();
        status.read_with(cx, |status, _| assert!(!status.ready));
        status.update(cx, |status, cx| status.set_capturing_shortcut(false, cx));
        cx.run_until_parked();
        status.read_with(cx, |status, _| assert!(status.ready));
        assert_eq!(
            spy.configure_calls.lock().unwrap().len(),
            calls_before,
            "temporary disarm must keep approved Wayland portal bindings"
        );

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 9,
                message: "declined".into(),
                session_closed: false,
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.error, None);
        });

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 10,
                message: "declined".into(),
                session_closed: true,
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
            assert_eq!(status.assigned_shortcut, None);
            assert_eq!(status.error.as_deref(), Some("declined"));
        });
        assert_eq!(spy.confirmed.lock().unwrap().last(), Some(&false));

        status.update(cx, |status, cx| status.retry(cx));
        cx.run_until_parked();
        assert_eq!(
            spy.configure_calls.lock().unwrap().last(),
            Some(&(Some("Control+Alt+Space".to_owned()), true))
        );
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 3,
                shortcuts: vec![BoundShortcut {
                    id: binding_id.into(),
                    trigger_description: "Meta+Shift+D".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.error, None);
            assert_eq!(status.assigned_shortcut.as_deref(), Some("Meta+Shift+D"));
        });

        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn failed_native_registration_settles_without_looping_and_retries_once_on_resume(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use crate::product::account::{self, Account, Claims, User};

        #[derive(Clone)]
        struct FailingNativeSpy {
            should_fail: Arc<AtomicBool>,
            configure_calls: Arc<AtomicUsize>,
        }

        impl Shortcuts for FailingNativeSpy {
            fn configure(
                &mut self,
                shortcut: Option<&str>,
                _force: bool,
            ) -> Result<ConfigureOutcome> {
                if shortcut.is_some() {
                    let calls = self.configure_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(
                        calls <= 10,
                        "native shortcut registration retried unexpectedly ({calls} attempts)"
                    );
                    if self.should_fail.load(Ordering::SeqCst) {
                        return Err(failed("Shortcut is already registered by another app."));
                    }
                }
                Ok(ConfigureOutcome::Ready {
                    assigned: None,
                    cancel_assigned: None,
                })
            }

            fn set_active(&mut self, _active: bool) -> Result<()> {
                Ok(())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(NoInsertion),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: default_transcribe(),
        });

        let spy = FailingNativeSpy {
            should_fail: Arc::new(AtomicBool::new(true)),
            configure_calls: Arc::new(AtomicUsize::new(0)),
        };
        let status = cx.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user-1".into(),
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
            DictationStatus::install(cx)
        });
        let initial = futures::executor::block_on(async {
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            snapshot
        });
        futures::executor::block_on(
            settings::save(
                &runtime,
                "dictation_enabled".into(),
                initial["dictation_enabled"].clone(),
                serde_json::json!(true),
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        futures::executor::block_on(
            settings::save(
                &runtime,
                "dictation_shortcut".into(),
                initial["dictation_shortcut"].clone(),
                serde_json::json!("Control+Alt+Space"),
            )
            .unwrap()
            .receive(),
        )
        .unwrap();

        let dictation = cx.new(|cx| {
            Dictation::new(
                runtime.clone(),
                services,
                Box::new(spy.clone()),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while spy.configure_calls.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "dictation did not attempt initial native shortcut registration"
            );
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert_eq!(
            spy.configure_calls.load(Ordering::SeqCst),
            1,
            "failed native registration must settle without retrying on status notifications"
        );
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
            assert!(status.error.is_some());
        });

        status.update(cx, |status, cx| status.set_capturing_shortcut(true, cx));
        cx.run_until_parked();
        status.update(cx, |status, cx| status.set_capturing_shortcut(false, cx));
        cx.run_until_parked();
        assert_eq!(spy.configure_calls.load(Ordering::SeqCst), 2);
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
            assert!(status.error.is_some());
        });

        spy.should_fail.store(false, Ordering::SeqCst);
        status.update(cx, |status, cx| status.set_capturing_shortcut(true, cx));
        cx.run_until_parked();
        status.update(cx, |status, cx| status.set_capturing_shortcut(false, cx));
        cx.run_until_parked();
        assert_eq!(spy.configure_calls.load(Ordering::SeqCst), 3);
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.error, None);
        });

        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn pro_account() -> crate::product::account::Account {
        use crate::product::account::{Account, Claims, User};
        Account {
            user: Some(User {
                id: "user-1".into(),
                email: None,
                created_at: None,
            }),
            claims: Some(Claims {
                entitlements: vec!["hyprnote_pro".into()],
                subscription_status: Some("active".into()),
                ..Claims::default()
            }),
            ..Account::default()
        }
    }

    fn test_providers(runtime: RuntimeHandle) -> ProviderServices {
        let offline = || failed("offline in tests");
        ProviderServices {
            runtime,
            api_url: String::new(),
            cloud: Arc::new(move || Box::pin(async move { Err(offline()) })),
            local: Arc::new(move |_| Box::pin(async move { Err(offline()) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        }
    }

    struct ReadyShortcuts;

    impl Shortcuts for ReadyShortcuts {
        fn configure(&mut self, _: Option<&str>, _: bool) -> Result<ConfigureOutcome> {
            Ok(ConfigureOutcome::Ready {
                assigned: None,
                cancel_assigned: None,
            })
        }

        fn set_active(&mut self, _: bool) -> Result<()> {
            Ok(())
        }
    }

    fn test_overlay_opener(allow_open: Arc<std::sync::atomic::AtomicBool>) -> OverlayOpener {
        Box::new(move |panel, cx| {
            if !allow_open.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            let handle = cx
                .open_window(gpui::WindowOptions::default(), |_, cx| {
                    cx.new(|_| DictationBar::new(panel))
                })
                .ok()?;
            let bar = handle.entity(cx).ok()?;
            let subscription = cx.subscribe(&bar, |this, _, event, cx| this.bar_event(event, cx));
            Some((handle, subscription))
        })
    }

    fn save_setting(runtime: &RuntimeHandle, key: &str, value: serde_json::Value) {
        let snapshot = futures::executor::block_on(async {
            let watch = settings::watch(runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            snapshot
        });
        futures::executor::block_on(
            settings::save(runtime, key.into(), snapshot[key].clone(), value)
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn settle_until(
        cx: &mut gpui::TestAppContext,
        message: &str,
        done: impl Fn(&mut gpui::TestAppContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done(cx) {
            assert!(std::time::Instant::now() < deadline, "{message}");
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn failed_overlay_open_cancels_controller_without_spawning_capture_work(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct CountingInsertion {
            captures: Arc<AtomicUsize>,
        }

        impl Insertion for CountingInsertion {
            fn capture(&self) -> Result<String> {
                self.captures.fetch_add(1, Ordering::SeqCst);
                Ok("field".into())
            }

            fn insert(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );

        let captures = Arc::new(AtomicUsize::new(0));
        let allow_open = Arc::new(AtomicBool::new(false));
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(CountingInsertion {
                captures: captures.clone(),
            }),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: default_transcribe(),
        });

        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(ReadyShortcuts),
                test_overlay_opener(allow_open.clone()),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Idle);
            assert_eq!(status.read(cx).phase, Phase::Idle);
            assert!(matches!(this.overlay, OverlayState::Closed));
            assert!(this.run.is_none());
            assert!(
                status
                    .read(cx)
                    .error
                    .as_deref()
                    .is_some_and(|msg| msg.contains("dictation panel"))
            );
        });
        assert_eq!(captures.load(Ordering::SeqCst), 0);

        allow_open.store(true, Ordering::SeqCst);
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(
            cx,
            "dictation did not reach Recording after recovery",
            |cx| status.read_with(cx, |status, _| status.phase == Phase::Recording),
        );
        assert_eq!(captures.load(Ordering::SeqCst), 1);
        dictation.read_with(cx, |this, _| {
            assert_eq!(this.controller.phase(), Phase::Recording);
            assert!(matches!(this.overlay, OverlayState::Open { .. }));
        });

        dictation.update(cx, |this, cx| this.cancel(cx));
        settle_until(cx, "dictation did not settle back to Idle", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });
        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn suspend_and_disarm_reset_controller_in_lockstep_so_subsequent_shortcut_press_works(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Mutex, atomic::AtomicBool};

        struct RecordingInsertion {
            captured: std::sync::mpsc::Sender<()>,
            inserted: Arc<Mutex<Vec<String>>>,
        }

        impl Insertion for RecordingInsertion {
            fn capture(&self) -> Result<String> {
                let _ = self.captured.send(());
                Ok("field".into())
            }

            fn insert(&self, _: &str, text: &str) -> Result<()> {
                self.inserted.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }

        struct GatedOpenMicAudio {
            inner: anlg_audio_mock::MockAudio,
            entered: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
            release: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        }

        impl AudioProvider for GatedOpenMicAudio {
            fn open_capture(
                &self,
                config: anlg_audio::CaptureConfig,
            ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
                self.inner.open_capture(config)
            }

            fn open_speaker_capture(
                &self,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
                self.inner.open_speaker_capture(sample_rate, chunk_size)
            }

            fn open_mic_capture(
                &self,
                device: Option<String>,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                if let Some(release) = self.release.lock().unwrap().take() {
                    let _ = release.recv();
                }
                self.inner.open_mic_capture(device, sample_rate, chunk_size)
            }

            fn default_device_name(&self) -> String {
                self.inner.default_device_name()
            }

            fn list_mic_devices(&self) -> Vec<String> {
                self.inner.list_mic_devices()
            }

            fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
                self.inner.play_silence()
            }

            fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
                self.inner.play_bytes(bytes)
            }

            fn probe_mic(
                &self,
                device: Option<String>,
            ) -> std::result::Result<(), anlg_audio::Error> {
                self.inner.probe_mic(device)
            }

            fn probe_speaker(&self) -> std::result::Result<(), anlg_audio::Error> {
                self.inner.probe_speaker()
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(&runtime, "dictation_hands_free", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );

        let (captured_tx, captured_rx) = std::sync::mpsc::channel();
        let (mic_entered_tx, mic_entered_rx) = std::sync::mpsc::channel();
        let (mic_release_tx, mic_release_rx) = std::sync::mpsc::channel();
        let inserted = Arc::new(Mutex::new(Vec::<String>::new()));

        let transcribe_entered: Arc<Mutex<Vec<tokio::sync::oneshot::Sender<()>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let transcribe_releases: Arc<Mutex<Vec<tokio::sync::oneshot::Receiver<String>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let (tx1_entered_tx, tx1_entered_rx) = tokio::sync::oneshot::channel();
        let (tx1_release_tx, tx1_release_rx) = tokio::sync::oneshot::channel();
        let (tx2_entered_tx, tx2_entered_rx) = tokio::sync::oneshot::channel();
        let (tx2_release_tx, tx2_release_rx) = tokio::sync::oneshot::channel();
        transcribe_entered
            .lock()
            .unwrap()
            .extend([tx2_entered_tx, tx1_entered_tx]);
        transcribe_releases
            .lock()
            .unwrap()
            .extend([tx2_release_rx, tx1_release_rx]);

        let transcribe_fn: TranscribeAudio = {
            let entered = transcribe_entered.clone();
            let releases = transcribe_releases.clone();
            Arc::new(move |_, _, _, _, _| {
                let entered = entered.lock().unwrap().pop();
                let release = releases.lock().unwrap().pop();
                Box::pin(async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    match release {
                        Some(rx) => Ok(rx.await.unwrap_or_default()),
                        None => Ok("unexpected".into()),
                    }
                })
            })
        };

        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(GatedOpenMicAudio {
                inner: anlg_audio_mock::MockAudio::new(1),
                entered: Arc::new(Mutex::new(Some(mic_entered_tx))),
                release: Arc::new(Mutex::new(Some(mic_release_rx))),
            }),
            insertion: Arc::new(RecordingInsertion {
                captured: captured_tx,
                inserted: inserted.clone(),
            }),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: transcribe_fn,
        });

        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(ReadyShortcuts),
                test_overlay_opener(Arc::new(AtomicBool::new(true))),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        captured_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        mic_entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Starting);
            assert_eq!(status.read(cx).phase, Phase::Starting);
        });
        status.update(cx, |status, cx| status.set_capturing_shortcut(true, cx));
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Idle);
            assert_eq!(status.read(cx).phase, Phase::Idle);
            assert!(matches!(this.overlay, OverlayState::Closed));
            assert!(this.run.is_none());
        });
        status.update(cx, |status, cx| status.set_capturing_shortcut(false, cx));
        settle_until(cx, "dictation did not resume", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        captured_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert_eq!(status.phase, Phase::Starting);
            assert_eq!(status.error, None);
        });
        let _ = mic_release_tx.send(());
        settle_until(
            cx,
            "fresh run after Starting suspend did not record",
            |cx| status.read_with(cx, |status, _| status.phase == Phase::Recording),
        );
        status.read_with(cx, |status, _| assert_eq!(status.error, None));

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        futures::executor::block_on(tx1_entered_rx).unwrap();
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Transcribing);
            assert_eq!(status.read(cx).phase, Phase::Transcribing);
        });
        status.update(cx, |status, cx| status.set_capturing_shortcut(true, cx));
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Idle);
            assert_eq!(status.read(cx).phase, Phase::Idle);
            assert!(matches!(this.overlay, OverlayState::Closed));
        });
        status.update(cx, |status, cx| status.set_capturing_shortcut(false, cx));
        settle_until(
            cx,
            "dictation did not resume after Transcribing suspend",
            |cx| status.read_with(cx, |status, _| status.ready),
        );
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(
            cx,
            "fresh run after Transcribing suspend did not record",
            |cx| status.read_with(cx, |status, _| status.phase == Phase::Recording),
        );
        let _ = tx1_release_tx.send("stale suspended transcript".into());
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Recording);
            assert_eq!(status.read(cx).phase, Phase::Recording);
            assert!(status.read(cx).last_transcript.is_empty());
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        futures::executor::block_on(tx2_entered_rx).unwrap();
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Transcribing);
            assert_eq!(status.read(cx).phase, Phase::Transcribing);
        });
        cx.update(|cx| {
            crate::product::account::set(crate::product::account::Account::default(), cx)
        });
        cx.run_until_parked();
        dictation.read_with(cx, |this, cx| {
            assert_eq!(this.controller.phase(), Phase::Idle);
            assert_eq!(status.read(cx).phase, Phase::Idle);
            assert!(matches!(this.overlay, OverlayState::Closed));
        });
        let _ = tx2_release_tx.send("stale disarmed transcript".into());
        cx.update(|cx| crate::product::account::set(pro_account(), cx));
        settle_until(cx, "dictation did not re-arm after Pro restore", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "fresh run after disarm did not record", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Recording)
        });

        assert!(inserted.lock().unwrap().is_empty());
        dictation.update(cx, |this, cx| this.cancel(cx));
        settle_until(cx, "dictation did not settle back to Idle", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });
        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn dictate_into_anarlog_field(
        cx: &mut gpui::TestAppContext,
        field: impl FnOnce(&mut Context<crate::ui::input::TextInput>) -> crate::ui::input::TextInput
        + 'static,
        while_held: impl FnOnce(
            &mut gpui::TestAppContext,
            AnyWindowHandle,
            &gpui::FocusHandle,
            Option<AnyWindowHandle>,
        ),
    ) -> (String, Option<SharedString>, usize) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct PlatformInsertion {
            calls: Arc<AtomicUsize>,
        }

        impl Insertion for PlatformInsertion {
            fn capture(&self) -> Result<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok("field".into())
            }

            fn insert(&self, _: &str, _: &str) -> Result<()> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );

        let platform_calls = Arc::new(AtomicUsize::new(0));
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(PlatformInsertion {
                calls: platform_calls.clone(),
            }),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: Arc::new(|_, _, _, _, _| {
                Box::pin(async { Ok("Hello from dictation".to_owned()) })
            }),
        });

        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(ReadyShortcuts),
                test_overlay_opener(Arc::new(AtomicBool::new(true))),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        let field = cx.add_window(|_, cx| field(cx));
        let input = field.root(cx).unwrap();
        let focus = cx.read(|cx| gpui::Focusable::focus_handle(input.read(cx), cx));
        cx.update(|cx| {
            cx.update_window(field.into(), |_, window, cx| {
                window.activate_window();
                focus.focus(window, cx);
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update(|cx| {
            cx.update_window(field.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "dictation did not reach Recording or fail", |cx| {
            status.read_with(cx, |status, _| {
                status.phase == Phase::Recording || status.error.is_some()
            })
        });
        let overlay = dictation.read_with(cx, |this, _| match &this.overlay {
            OverlayState::Open { window, .. } => Some((*window).into()),
            OverlayState::Closed => None,
        });
        while_held(cx, field.into(), &focus, overlay);
        cx.run_until_parked();
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Released, cx));
        settle_until(cx, "dictation did not settle back to Idle", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });

        let typed = cx.read(|cx| input.read(cx).buffer.text.clone());
        let error = status.read_with(cx, |status, _| status.error.clone());
        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
        (typed, error, platform_calls.load(Ordering::SeqCst))
    }

    #[gpui::test]
    fn dictating_into_a_focused_anarlog_field_types_there_without_the_platform_capture(
        cx: &mut gpui::TestAppContext,
    ) {
        let (typed, error, platform_calls) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |_, _, _, _| {},
        );
        assert_eq!(typed, "Hello from dictation");
        assert_eq!(error, None);
        assert_eq!(platform_calls, 0);
    }

    #[gpui::test]
    fn a_focused_secret_anarlog_field_is_never_dictated_into(cx: &mut gpui::TestAppContext) {
        let (typed, error, platform_calls) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx).secret(),
            |_, _, _, _| {},
        );
        assert_eq!(typed, "");
        assert_eq!(error.as_deref(), Some(NO_FIELD_ERROR));
        assert_eq!(platform_calls, 0);
    }

    #[gpui::test]
    fn a_field_focus_left_during_dictation_is_not_typed_into_when_it_comes_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |cx, window, focus, _| {
                cx.update(|cx| {
                    cx.update_window(window, |_, window, cx| window.blur(cx))
                        .unwrap()
                });
                cx.run_until_parked();
                cx.update(|cx| {
                    cx.update_window(window, |_, window, cx| focus.focus(window, cx))
                        .unwrap()
                });
            },
        );
        assert_eq!(typed, "");
        assert!(error.is_some_and(|error| error.contains("focused field changed")));
    }

    #[gpui::test]
    fn a_field_whose_window_was_inactive_for_a_while_during_dictation_is_still_typed_into(
        cx: &mut gpui::TestAppContext,
    ) {
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |cx, window, _, _| {
                let other = cx.add_window(|_, cx| crate::ui::input::TextInput::new("", cx));
                cx.update(|cx| {
                    cx.update_window(other.into(), |_, window, _| window.activate_window())
                        .unwrap()
                });
                cx.run_until_parked();
                cx.update(|cx| {
                    cx.update_window(window, |_, window, _| window.activate_window())
                        .unwrap()
                });
            },
        );
        assert_eq!(error, None);
        assert_eq!(typed, "Hello from dictation");
    }

    #[gpui::test]
    fn a_field_is_typed_into_when_the_compositor_activates_the_dictation_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |cx, _, _, overlay| {
                let overlay = overlay.expect("the dictation panel is open while recording");
                cx.update(|cx| {
                    cx.update_window(overlay, |_, window, _| window.activate_window())
                        .unwrap()
                });
            },
        );
        assert_eq!(error, None);
        assert_eq!(typed, "Hello from dictation");
    }

    #[gpui::test]
    fn clicking_stop_on_the_bar_types_into_the_field_that_kept_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |cx, field, focus, overlay| {
                let overlay = overlay.expect("the dictation panel is open while recording");
                for _ in 0..2 {
                    cx.update(|cx| {
                        cx.update_window(overlay, |_, window, cx| window.draw(cx).clear(cx))
                            .unwrap()
                    });
                    cx.run_until_parked();
                }
                let stop = cx.update(|cx| {
                    cx.update_window(overlay, |_, window, _| {
                        let size = window.viewport_size();
                        gpui::point(
                            size.width / 2. + gpui::px(overlay::BAR_WIDTH / 2. - 32.),
                            size.height
                                - gpui::px(overlay::SHADOW_BOTTOM + overlay::BAR_HEIGHT / 2.),
                        )
                    })
                    .unwrap()
                });
                cx.update(|cx| {
                    cx.update_window(overlay, |_, window, cx| {
                        window.dispatch_event(
                            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                position: stop,
                                pressed_button: None,
                                modifiers: gpui::Modifiers::default(),
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                button: gpui::MouseButton::Left,
                                position: stop,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                button: gpui::MouseButton::Left,
                                position: stop,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                            }),
                            cx,
                        );
                    })
                    .unwrap()
                });
                settle_until(
                    cx,
                    "clicking stop on the bar did not finish dictation",
                    |cx| {
                        cx.read(|cx| {
                            DictationStatus::global(cx)
                                .is_some_and(|status| status.read(cx).phase != Phase::Recording)
                        })
                    },
                );
                let focused = cx.update(|cx| {
                    cx.update_window(field, |_, window, _| focus.is_focused(window))
                        .unwrap()
                });
                assert!(focused, "the field lost focus to the dictation bar");
            },
        );
        assert_eq!(error, None);
        assert_eq!(typed, "Hello from dictation");
    }

    #[gpui::test]
    fn a_failed_dictation_shows_on_the_bar_until_it_hides_without_touching_the_next_one(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::AtomicBool;

        struct PlatformInsertion;

        impl Insertion for PlatformInsertion {
            fn capture(&self) -> Result<String> {
                Ok("field".into())
            }

            fn insert(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(PlatformInsertion),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: Arc::new(|_, _, _, _, _| Box::pin(async { Ok(String::new()) })),
        });
        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(ReadyShortcuts),
                test_overlay_opener(Arc::new(AtomicBool::new(true))),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });
        let shown = |cx: &mut gpui::TestAppContext| {
            dictation.read_with(cx, |this, _| match &this.overlay {
                OverlayState::Open { panel, .. } => {
                    Some((panel.owner.clone(), panel.error.clone()))
                }
                OverlayState::Closed => None,
            })
        };
        let fail_once = |cx: &mut gpui::TestAppContext| {
            dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
            settle_until(cx, "dictation did not reach Recording", |cx| {
                status.read_with(cx, |status, _| status.phase == Phase::Recording)
            });
            dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Released, cx));
            settle_until(cx, "the empty dictation did not settle", |cx| {
                status.read_with(cx, |status, _| status.phase == Phase::Idle)
            });
        };
        let no_speech = Some("No speech detected. Please try again.".to_owned());

        fail_once(cx);
        assert_eq!(shown(cx).map(|(_, error)| error), Some(no_speech.clone()));
        assert_eq!(
            status
                .read_with(cx, |status, _| status.error.clone())
                .as_deref(),
            no_speech.as_deref()
        );
        cx.executor().advance_clock(OVERLAY_ERROR_VISIBLE);
        cx.run_until_parked();
        assert_eq!(shown(cx), None);

        fail_once(cx);
        let (failed_owner, _) = shown(cx).expect("the failure stays on the bar");
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "the next dictation did not reach Recording", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Recording)
        });
        let (owner, error) = shown(cx).expect("the next dictation has the bar");
        assert_ne!(owner, failed_owner);
        assert_eq!(error, None);
        cx.executor().advance_clock(OVERLAY_ERROR_VISIBLE * 2);
        cx.run_until_parked();
        assert_eq!(shown(cx), Some((owner, None)));
        assert_eq!(
            status.read_with(cx, |status, _| status.phase),
            Phase::Recording
        );

        dictation.update(cx, |this, cx| this.bar_event(&BarEvent::Cancel, cx));
        settle_until(cx, "cancelling from the bar did not settle", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });
        assert_eq!(shown(cx), None);

        fail_once(cx);
        assert!(shown(cx).is_some_and(|(_, error)| error.is_some()));
        dictation.update(cx, |this, cx| this.bar_event(&BarEvent::Cancel, cx));
        assert_eq!(shown(cx), None);

        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_field_that_rejects_the_transcript_reports_it_was_not_typed(cx: &mut gpui::TestAppContext) {
        let full = "x".repeat(4096);
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            {
                let full = full.clone();
                move |cx| {
                    let mut input = crate::ui::input::TextInput::new("", cx);
                    input.set_text(full, cx);
                    input
                }
            },
            |_, _, _, _| {},
        );
        assert_eq!(typed, full);
        assert!(error.is_some_and(|error| error.contains("can't take dictation")));
    }

    #[gpui::test]
    fn a_field_whose_window_stops_taking_input_during_dictation_is_not_typed_into(
        cx: &mut gpui::TestAppContext,
    ) {
        let (typed, error, _) = dictate_into_anarlog_field(
            cx,
            |cx| crate::ui::input::TextInput::new("", cx),
            |cx, window, _, _| {
                cx.update(|cx| crate::ui::a11y::set_window_input_blocked(window, true, cx))
            },
        );
        assert_eq!(typed, "");
        assert!(error.is_some_and(|error| error.contains("can't take dictation")));
    }

    #[gpui::test]
    fn late_finish_after_disable_or_pro_expiry_never_writes_last_transcript_or_inserts(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Mutex, atomic::AtomicBool};

        struct RecordingInsertion {
            inserted: Arc<Mutex<Vec<String>>>,
        }

        impl Insertion for RecordingInsertion {
            fn capture(&self) -> Result<String> {
                Ok("field".into())
            }

            fn insert(&self, _: &str, text: &str) -> Result<()> {
                self.inserted.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );

        let inserted = Arc::new(Mutex::new(Vec::<String>::new()));
        let (finished_tx, finished_rx) = std::sync::mpsc::channel::<std::path::PathBuf>();
        let next_transcript = Arc::new(Mutex::new("pro expired secret".to_owned()));
        let transcribe_fn: TranscribeAudio = {
            let next_transcript = next_transcript.clone();
            Arc::new(move |_, _, _, path, _| {
                let text = next_transcript.lock().unwrap().clone();
                let finished_tx = finished_tx.clone();
                Box::pin(async move {
                    let _ = finished_tx.send(path);
                    Ok(text)
                })
            })
        };

        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(RecordingInsertion {
                inserted: inserted.clone(),
            }),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: transcribe_fn,
        });

        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(ReadyShortcuts),
                test_overlay_opener(Arc::new(AtomicBool::new(true))),
                None,
                None,
                status.clone(),
                cx,
            )
        });
        let (worker_done_tx, worker_done_rx) = std::sync::mpsc::channel::<bool>();
        dictation.update(cx, |this, _| {
            this.finish_worker_done = Some(worker_done_tx);
        });
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "dictation did not reach Recording", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Recording)
        });
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Released, cx));
        let wav_path = finished_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            worker_done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            "finish worker must produce a non-empty transcript rather than early cancellation"
        );
        cx.update(|cx| {
            crate::product::account::set(crate::product::account::Account::default(), cx);
            dictation.update(cx, |this, cx| this.sync(cx));
        });
        assert!(
            wav_path.exists(),
            "GPUI delivery must still be pending after Pro expiry so can_deliver_run is exercised"
        );
        settle_until(
            cx,
            "late finish did not discard wav after Pro expiry",
            |_| !wav_path.exists(),
        );
        status.read_with(cx, |status, _| {
            assert!(status.last_transcript.is_empty());
            assert_eq!(status.phase, Phase::Idle);
        });
        assert!(inserted.lock().unwrap().is_empty());

        *next_transcript.lock().unwrap() = "pre-disable secret".into();
        cx.update(|cx| crate::product::account::set(pro_account(), cx));
        settle_until(cx, "dictation did not re-arm", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(
            cx,
            "dictation did not reach Recording for epoch test",
            |cx| status.read_with(cx, |status, _| status.phase == Phase::Recording),
        );
        let epoch_before = dictation.read_with(cx, |this, _| this.access.epoch().unwrap());
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Released, cx));
        let wav_path = finished_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            worker_done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            "finish worker must produce a non-empty transcript before disable/re-enable"
        );
        let disabled_snapshot = {
            let mut snapshot =
                dictation.read_with(cx, |this, _| (**this.preferences.as_ref().unwrap()).clone());
            snapshot.get_mut("dictation_enabled").unwrap().value = serde_json::json!(false);
            Arc::new(snapshot)
        };
        let enabled_snapshot = {
            let mut snapshot = (*disabled_snapshot).clone();
            snapshot.get_mut("dictation_enabled").unwrap().value = serde_json::json!(true);
            Arc::new(snapshot)
        };
        dictation.update(cx, |this, cx| {
            this.preferences = Some(disabled_snapshot);
            this.sync(cx);
            assert!(this.access.epoch().is_none());
            this.preferences = Some(enabled_snapshot);
            this.sync(cx);
            assert_eq!(this.access.epoch(), Some(epoch_before + 1));
        });
        assert!(
            wav_path.exists(),
            "GPUI delivery must still be pending after disable/re-enable so can_deliver_run is exercised"
        );
        settle_until(
            cx,
            "late finish did not discard wav after disable/re-enable",
            |_| !wav_path.exists(),
        );
        status.read_with(cx, |status, _| {
            assert!(status.last_transcript.is_empty());
            assert_eq!(status.phase, Phase::Idle);
        });
        assert!(inserted.lock().unwrap().is_empty());

        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn wayland_shortcut_decline_preserves_active_hands_free_dictation_run(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };

        use crate::platform::shortcuts::BoundShortcut;

        #[derive(Clone, Default)]
        struct PortalGateSpy {
            next_req: Arc<AtomicU64>,
            confirmed: Arc<Mutex<Vec<bool>>>,
            cancel_confirmed: Arc<Mutex<Vec<bool>>>,
        }

        impl Shortcuts for PortalGateSpy {
            fn configure(
                &mut self,
                shortcut: Option<&str>,
                _force: bool,
            ) -> Result<ConfigureOutcome> {
                match shortcut {
                    None => Ok(ConfigureOutcome::Ready {
                        assigned: None,
                        cancel_assigned: None,
                    }),
                    Some(shortcut) => {
                        let req = self.next_req.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(ConfigureOutcome::Pending {
                            request_id: req,
                            binding_id: shortcut::portal_dictation_id(shortcut)?.into(),
                        })
                    }
                }
            }

            fn set_active(&mut self, _: bool) -> Result<()> {
                Ok(())
            }

            fn set_suspended(&mut self, _: bool) -> Result<()> {
                Ok(())
            }

            fn set_portal_confirmed(&mut self, confirmed: bool) {
                self.confirmed.lock().unwrap().push(confirmed);
            }

            fn set_portal_cancel_confirmed(&mut self, confirmed: bool) {
                self.cancel_confirmed.lock().unwrap().push(confirmed);
            }

            fn uses_portal(&self) -> bool {
                true
            }
        }

        struct RecordingInsertion {
            inserted: Arc<Mutex<Vec<String>>>,
        }

        impl Insertion for RecordingInsertion {
            fn capture(&self) -> Result<String> {
                Ok("field".into())
            }

            fn insert(&self, _: &str, text: &str) -> Result<()> {
                self.inserted.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        save_setting(&runtime, "dictation_enabled", serde_json::json!(true));
        save_setting(&runtime, "dictation_hands_free", serde_json::json!(true));
        save_setting(
            &runtime,
            "dictation_shortcut",
            serde_json::json!("Control+Alt+Space"),
        );

        let inserted = Arc::new(Mutex::new(Vec::<String>::new()));
        let transcribe_fn: TranscribeAudio =
            Arc::new(|_, _, _, _, _| Box::pin(async { Ok("hands free survived".to_owned()) }));
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services = Arc::new(Services {
            recorder: Arc::new(Recorder::new(tokio.handle().clone())),
            releasing: Arc::new(tokio::sync::watch::channel(0).0),
            runtime: tokio,
            audio: Arc::new(anlg_audio_mock::MockAudio::new(1)),
            insertion: Arc::new(RecordingInsertion {
                inserted: inserted.clone(),
            }),
            authorize_microphone: Arc::new(|| Ok(())),
            transcribe: transcribe_fn,
        });

        let spy = PortalGateSpy::default();
        let (outcome_tx, outcome_rx) = futures::channel::mpsc::unbounded();
        let status = cx.update(|cx| {
            crate::product::account::set(pro_account(), cx);
            cx.set_global(test_providers(runtime.clone()));
            DictationStatus::install(cx)
        });
        let dictation = cx.new(|cx| {
            Dictation::new_with_overlay(
                runtime.clone(),
                services,
                Box::new(spy.clone()),
                test_overlay_opener(Arc::new(AtomicBool::new(true))),
                None,
                Some(outcome_rx),
                status.clone(),
                cx,
            )
        });
        settle_until(cx, "dictation did not request portal binding", |_| {
            spy.next_req.load(Ordering::SeqCst) >= 1
        });

        let binding_id = shortcut::portal_dictation_id("Control+Alt+Space").unwrap();
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 1,
                shortcuts: vec![
                    BoundShortcut {
                        id: binding_id.into(),
                        trigger_description: "Meta+Shift+D".into(),
                    },
                    BoundShortcut {
                        id: shortcut::CANCEL_ID.into(),
                        trigger_description: "Ctrl+Alt+Escape".into(),
                    },
                ],
            })
            .unwrap();
        settle_until(cx, "dictation did not become ready", |cx| {
            status.read_with(cx, |status, _| status.ready)
        });

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "hands-free dictation did not reach Recording", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Recording)
        });
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Released, cx));
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert_eq!(status.phase, Phase::Recording);
        });

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 2,
                message: "declined".into(),
                session_closed: true,
            })
            .unwrap();
        settle_until(cx, "portal decline did not clear readiness", |cx| {
            status.read_with(cx, |status, _| !status.ready)
        });
        status.read_with(cx, |status, _| {
            assert_eq!(status.phase, Phase::Recording);
            assert_eq!(status.assigned_shortcut, None);
            assert_eq!(status.error.as_deref(), Some("declined"));
        });
        assert_eq!(spy.confirmed.lock().unwrap().last(), Some(&false));
        assert_eq!(spy.cancel_confirmed.lock().unwrap().last(), Some(&false));

        dictation.update(cx, |this, cx| this.finish_now(cx));
        settle_until(cx, "hands-free dictation did not finish", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });
        status.read_with(cx, |status, _| {
            assert_eq!(status.last_transcript.as_ref(), "hands free survived");
            assert!(!status.ready);
        });
        assert_eq!(
            inserted.lock().unwrap().as_slice(),
            &["hands free survived".to_owned()]
        );

        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert_eq!(status.phase, Phase::Idle);
        });

        save_setting(&runtime, "dictation_hands_free", serde_json::json!(false));
        settle_until(cx, "dictation_hands_free=false did not propagate", |cx| {
            dictation.read_with(cx, |this, _| !this.flag("dictation_hands_free"))
        });
        status.update(cx, |status, cx| status.retry(cx));
        settle_until(cx, "dictation did not submit retry request", |_| {
            spy.next_req.load(Ordering::SeqCst) >= 2
        });
        let binding_id = shortcut::portal_dictation_id("Control+Alt+Space").unwrap();
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 2,
                shortcuts: vec![BoundShortcut {
                    id: binding_id.into(),
                    trigger_description: "Meta+Shift+D".into(),
                }],
            })
            .unwrap();
        settle_until(
            cx,
            "dictation did not become ready for push-to-talk",
            |cx| status.read_with(cx, |status, _| status.ready),
        );
        dictation.update(cx, |this, cx| this.shortcut(ShortcutEvent::Pressed, cx));
        settle_until(cx, "push-to-talk dictation did not reach Recording", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Recording)
        });
        save_setting(&runtime, "dictation_hands_free", serde_json::json!(true));
        settle_until(cx, "dictation_hands_free=true did not propagate", |cx| {
            dictation.read_with(cx, |this, _| this.flag("dictation_hands_free"))
        });
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Changed {
                shortcuts: Vec::new(),
            })
            .unwrap();
        settle_until(
            cx,
            "push-to-talk did not stop recording after portal binding loss",
            |cx| {
                status.read_with(cx, |status, _| {
                    !status.ready && status.phase != Phase::Recording
                })
            },
        );
        settle_until(cx, "stopped push-to-talk run did not finish", |cx| {
            status.read_with(cx, |status, _| status.phase == Phase::Idle)
        });
        assert_eq!(
            inserted.lock().unwrap().len(),
            2,
            "stopped push-to-talk run finishes cleanly without staying stuck in Recording"
        );

        drop(dictation);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
