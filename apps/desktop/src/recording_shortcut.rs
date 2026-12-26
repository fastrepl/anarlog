use std::{
    cell::RefCell,
    rc::Rc,
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use futures::{StreamExt, channel::mpsc::UnboundedReceiver};
use global_hotkey::hotkey::{Code, HotKey};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, Global, SharedString, Subscription, Task,
};

use crate::{
    dictation::shortcut::{
        assigned_trigger, bindings as dictation_bindings, native_only,
        portal_bindings as dictation_portal_bindings,
    },
    platform::shortcuts::{
        NativeShortcuts, PortalBindingOutcome, ReplaceOutcome, Shortcut, has_bound_trigger,
        portal_trigger, uses_portal,
    },
    product::settings,
};

pub const RECORD_SHORTCUT_ID: &str = "record";
const PORTAL_RECORD_PREFIX: &str = "record-trigger-";
const PORTAL_RETRY_MAX_ATTEMPTS: u32 = 4;
const PORTAL_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(2);
const MISSING_PORTAL_TRIGGER_ERROR: &str = "Your desktop did not assign a key for the recording shortcut. Retry setup and approve it in the system prompt.";

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

fn error_message(error: &ServiceError) -> SharedString {
    match error {
        ServiceError::Failed(message) | ServiceError::Unsupported(message) => {
            message.to_string().into()
        }
        error => error.to_string().into(),
    }
}

fn parse_recording_hotkey(shortcut: &str) -> Result<HotKey> {
    let key = HotKey::from_str(shortcut).map_err(|error| {
        failed(crate::i18n::source_message(
            crate::i18n::INVALID_RECORDING_SHORTCUT,
            &[("error", &error.to_string())],
        ))
    })?;
    if key.mods.is_empty() {
        return Err(failed(
            "Choose a shortcut with Control, Alt, Shift, or Command.",
        ));
    }
    if key.key == Code::Escape {
        return Err(failed(
            "Escape cannot be used as a recording shortcut. Choose another key.",
        ));
    }
    Ok(key)
}

pub fn validate(shortcut: &str) -> Result<()> {
    let key = parse_recording_hotkey(shortcut)?;
    if uses_portal() {
        portal_trigger(key)?;
    }
    Ok(())
}

pub fn hotkeys_conflict(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() || native_only(a) || native_only(b) {
        return false;
    }
    match (HotKey::from_str(a), HotKey::from_str(b)) {
        (Ok(first), Ok(second)) => first.id() == second.id(),
        _ => false,
    }
}

pub(crate) fn portal_record_id(shortcut: &str) -> Result<String> {
    let trigger = portal_trigger(parse_recording_hotkey(shortcut)?)?;
    Ok(format!(
        "{PORTAL_RECORD_PREFIX}{}",
        trigger.replace('+', "-")
    ))
}

pub trait ShortcutBackend {
    fn replace_with_outcome(
        &mut self,
        bindings: &[Shortcut],
        force: bool,
    ) -> Result<ReplaceOutcome>;
    fn uses_portal(&self) -> bool;
}

impl ShortcutBackend for NativeShortcuts {
    fn replace_with_outcome(
        &mut self,
        bindings: &[Shortcut],
        force: bool,
    ) -> Result<ReplaceOutcome> {
        NativeShortcuts::replace_with_outcome(self, bindings, force)
    }

    fn uses_portal(&self) -> bool {
        NativeShortcuts::uses_portal(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingConfigureOutcome {
    Disabled,
    Ready {
        assigned: Option<String>,
    },
    Pending {
        request_id: u64,
        binding_id: Arc<str>,
    },
    Unbound {
        binding_id: Arc<str>,
    },
    Declined {
        message: String,
    },
}

pub struct ShortcutHub<B> {
    backend: B,
    recording_shortcut: Option<String>,
    recording_suspended: bool,
    recording_portal_confirmed: bool,
    record_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    dictation_shortcut: Option<String>,
    dictation_active: bool,
    dictation_configured: Option<Arc<AtomicBool>>,
}

impl<B: ShortcutBackend> ShortcutHub<B> {
    pub fn new(
        backend: B,
        record_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
        dictation_configured: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            backend,
            recording_shortcut: None,
            recording_suspended: false,
            recording_portal_confirmed: false,
            record_gate,
            dictation_shortcut: None,
            dictation_active: false,
            dictation_configured,
        }
    }

    pub fn uses_portal(&self) -> bool {
        self.backend.uses_portal()
    }

    pub fn dictation_configured(&self) -> bool {
        self.dictation_configured
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub fn desired_bindings(&self) -> Result<Vec<Shortcut>> {
        let mut all = Vec::new();
        if self.backend.uses_portal() {
            if let Some(record) = self.recording_shortcut.as_deref() {
                all.push(Shortcut {
                    id: portal_record_id(record)?.into(),
                    accelerator: record.into(),
                    active_during_capture_only: false,
                });
            }
            all.extend(dictation_portal_bindings(
                self.dictation_shortcut.as_deref(),
            )?);
        } else {
            if !self.recording_suspended
                && let Some(record) = self.recording_shortcut.as_deref()
            {
                all.push(Shortcut {
                    id: RECORD_SHORTCUT_ID.into(),
                    accelerator: record.into(),
                    active_during_capture_only: false,
                });
            }
            all.extend(dictation_bindings(
                self.dictation_shortcut.as_deref(),
                self.dictation_active,
            ));
        }
        Ok(all)
    }

    pub fn recording_conflicts_with(&self, shortcut: &str) -> bool {
        self.recording_shortcut
            .as_deref()
            .is_some_and(|record| hotkeys_conflict(record, shortcut))
    }

    pub fn dictation_conflicts_with(&self, shortcut: &str) -> bool {
        self.dictation_shortcut
            .as_deref()
            .is_some_and(|dictation| hotkeys_conflict(dictation, shortcut))
    }

    fn sync_record_gate(&self) {
        if let Some(gate) = &self.record_gate {
            let active_id = if self.recording_portal_confirmed && !self.recording_suspended {
                self.recording_shortcut
                    .as_deref()
                    .and_then(|shortcut| portal_record_id(shortcut).ok())
                    .map(Arc::<str>::from)
            } else {
                None
            };
            *gate.lock().unwrap_or_else(|e| e.into_inner()) = active_id;
        }
    }

    pub fn configure_recording(
        &mut self,
        shortcut: Option<&str>,
        force: bool,
    ) -> Result<RecordingConfigureOutcome> {
        let shortcut = shortcut.map(str::trim).filter(|value| !value.is_empty());

        if self.backend.uses_portal() {
            if let Some(shortcut) = shortcut {
                validate(shortcut)?;
                if self.dictation_conflicts_with(shortcut) {
                    return Err(failed(
                        "This shortcut is already used for dictation. Choose another shortcut.",
                    ));
                }
            }
            let previous = self.recording_shortcut.take();
            self.recording_portal_confirmed = false;
            self.sync_record_gate();
            self.recording_shortcut = shortcut.map(str::to_owned);
            let all = self.desired_bindings()?;
            let outcome = self
                .backend
                .replace_with_outcome(&all, force)
                .map_err(|error| {
                    self.recording_shortcut = previous;
                    failed(crate::i18n::source_message(
                        crate::i18n::RECORDING_SHORTCUT_UNAVAILABLE,
                        &[("error", &error.to_string())],
                    ))
                })?;
            return match (shortcut, outcome) {
                (None, _) => Ok(RecordingConfigureOutcome::Disabled),
                (Some(shortcut), ReplaceOutcome::Pending { request_id }) => {
                    Ok(RecordingConfigureOutcome::Pending {
                        request_id,
                        binding_id: portal_record_id(shortcut)?.into(),
                    })
                }
                (Some(shortcut), ReplaceOutcome::Applied { confirmed }) => {
                    let binding_id: Arc<str> = portal_record_id(shortcut)?.into();
                    if let Some(trigger) = confirmed
                        .as_deref()
                        .and_then(|list| assigned_trigger(list, &binding_id))
                    {
                        self.recording_portal_confirmed = true;
                        self.sync_record_gate();
                        Ok(RecordingConfigureOutcome::Ready {
                            assigned: Some(trigger),
                        })
                    } else {
                        Ok(RecordingConfigureOutcome::Unbound { binding_id })
                    }
                }
                (Some(_), ReplaceOutcome::Declined { message }) => {
                    self.recording_shortcut = None;
                    self.sync_record_gate();
                    Ok(RecordingConfigureOutcome::Declined { message })
                }
            };
        }

        self.recording_shortcut = None;
        let without_record = self.desired_bindings()?;
        self.backend.replace_with_outcome(&without_record, false)?;
        let Some(shortcut) = shortcut else {
            return Ok(RecordingConfigureOutcome::Disabled);
        };
        validate(shortcut)?;
        if self.dictation_conflicts_with(shortcut) {
            return Err(failed(
                "This shortcut is already used for dictation. Choose another shortcut.",
            ));
        }
        if self.recording_suspended {
            self.recording_shortcut = Some(shortcut.to_owned());
            return Ok(RecordingConfigureOutcome::Ready { assigned: None });
        }
        self.recording_shortcut = Some(shortcut.to_owned());
        let all = self.desired_bindings()?;
        if let Err(error) = self.backend.replace_with_outcome(&all, false) {
            self.recording_shortcut = None;
            return Err(failed(crate::i18n::source_message(
                crate::i18n::RECORDING_SHORTCUT_UNAVAILABLE,
                &[("error", &error.to_string())],
            )));
        }
        Ok(RecordingConfigureOutcome::Ready { assigned: None })
    }

    pub fn set_recording_suspended(&mut self, suspended: bool) -> Result<()> {
        if self.recording_suspended == suspended {
            return Ok(());
        }
        self.recording_suspended = suspended;
        if self.backend.uses_portal() {
            self.sync_record_gate();
            return Ok(());
        }
        if suspended {
            let all = self.desired_bindings()?;
            return self.backend.replace_with_outcome(&all, false).map(|_| ());
        }
        if self.recording_shortcut.is_none() {
            return Ok(());
        }
        let all = self.desired_bindings()?;
        self.backend
            .replace_with_outcome(&all, false)
            .map(|_| ())
            .map_err(|error| {
                self.recording_shortcut = None;
                failed(crate::i18n::source_message(
                    crate::i18n::RECORDING_SHORTCUT_UNAVAILABLE,
                    &[("error", &error.to_string())],
                ))
            })
    }

    pub fn set_recording_portal_confirmed(&mut self, confirmed: bool) {
        self.recording_portal_confirmed = confirmed;
        self.sync_record_gate();
    }

    pub fn confirm_recording_portal_binding(&mut self, shortcut: &str) {
        let shortcut = shortcut.trim();
        if !shortcut.is_empty() {
            self.recording_shortcut = Some(shortcut.to_owned());
        }
        self.recording_portal_confirmed = true;
        self.sync_record_gate();
    }

    pub fn clear_recording_portal_binding(&mut self) {
        self.recording_portal_confirmed = false;
        self.recording_shortcut = None;
        self.sync_record_gate();
    }

    pub fn apply_dictation_native(&mut self, shortcut: Option<&str>, active: bool) -> Result<()> {
        if let Some(shortcut) = shortcut.filter(|s| !native_only(s))
            && self.recording_conflicts_with(shortcut)
        {
            return Err(failed(
                "This shortcut is already used for meeting recording. Choose another shortcut.",
            ));
        }
        let prev_shortcut = self.dictation_shortcut.clone();
        let prev_active = self.dictation_active;
        self.dictation_shortcut = shortcut.map(str::to_owned);
        self.dictation_active = active;
        let all = self.desired_bindings()?;
        match self.backend.replace_with_outcome(&all, false) {
            Ok(_) => Ok(()),
            Err(error) => {
                self.dictation_shortcut = prev_shortcut;
                self.dictation_active = prev_active;
                Err(error)
            }
        }
    }

    pub fn configure_dictation_portal(
        &mut self,
        shortcut: Option<&str>,
        force: bool,
    ) -> Result<ReplaceOutcome> {
        if let Some(shortcut) = shortcut.filter(|s| !native_only(s))
            && self.recording_conflicts_with(shortcut)
        {
            return Err(failed(
                "This shortcut is already used for meeting recording. Choose another shortcut.",
            ));
        }
        let prev_shortcut = self.dictation_shortcut.clone();
        self.dictation_shortcut = shortcut.map(str::to_owned);
        if let Some(configured) = &self.dictation_configured {
            configured.store(shortcut.is_some(), Ordering::SeqCst);
        }
        let all = self.desired_bindings()?;
        match self.backend.replace_with_outcome(&all, force) {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                self.dictation_shortcut = prev_shortcut;
                if let Some(configured) = &self.dictation_configured {
                    configured.store(self.dictation_shortcut.is_some(), Ordering::SeqCst);
                }
                Err(failed(crate::i18n::source_message(
                    crate::i18n::DICTATION_SHORTCUT_UNAVAILABLE,
                    &[("error", &error.to_string())],
                )))
            }
        }
    }
}

pub struct RecordingHotkeys {
    pub hub: Rc<RefCell<ShortcutHub<NativeShortcuts>>>,
    pub portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
}

impl Global for RecordingHotkeys {}

pub trait RecordingShortcuts {
    fn configure(
        &mut self,
        shortcut: Option<&str>,
        force: bool,
    ) -> Result<RecordingConfigureOutcome>;
    fn set_suspended(&mut self, suspended: bool) -> Result<()>;
    fn set_portal_confirmed(&mut self, confirmed: bool);
    fn confirm_portal_binding(&mut self, shortcut: &str);
    fn clear_portal_binding(&mut self);
    fn uses_portal(&self) -> bool {
        false
    }
    fn dictation_configured(&self) -> bool {
        false
    }
}

pub struct RecordingPort<B> {
    hub: Rc<RefCell<ShortcutHub<B>>>,
}

impl<B> RecordingPort<B> {
    pub fn new(hub: Rc<RefCell<ShortcutHub<B>>>) -> Self {
        Self { hub }
    }
}

impl<B: ShortcutBackend> RecordingShortcuts for RecordingPort<B> {
    fn configure(
        &mut self,
        shortcut: Option<&str>,
        force: bool,
    ) -> Result<RecordingConfigureOutcome> {
        self.hub.borrow_mut().configure_recording(shortcut, force)
    }

    fn set_suspended(&mut self, suspended: bool) -> Result<()> {
        self.hub.borrow_mut().set_recording_suspended(suspended)
    }

    fn set_portal_confirmed(&mut self, confirmed: bool) {
        self.hub
            .borrow_mut()
            .set_recording_portal_confirmed(confirmed);
    }

    fn confirm_portal_binding(&mut self, shortcut: &str) {
        self.hub
            .borrow_mut()
            .confirm_recording_portal_binding(shortcut);
    }

    fn clear_portal_binding(&mut self) {
        self.hub.borrow_mut().clear_recording_portal_binding();
    }

    fn uses_portal(&self) -> bool {
        self.hub.borrow().uses_portal()
    }

    fn dictation_configured(&self) -> bool {
        self.hub.borrow().dictation_configured()
    }
}

struct UnavailableRecordingShortcuts;

impl RecordingShortcuts for UnavailableRecordingShortcuts {
    fn configure(&mut self, shortcut: Option<&str>, _: bool) -> Result<RecordingConfigureOutcome> {
        match shortcut.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(RecordingConfigureOutcome::Disabled),
            Some(_) => Err(failed(
                "Global shortcuts are unavailable in this desktop session.",
            )),
        }
    }

    fn set_suspended(&mut self, _: bool) -> Result<()> {
        Ok(())
    }

    fn set_portal_confirmed(&mut self, _: bool) {}

    fn confirm_portal_binding(&mut self, _: &str) {}

    fn clear_portal_binding(&mut self) {}
}

#[derive(Default)]
pub struct RecordingShortcutStatus {
    pub ready: bool,
    pub assigned_shortcut: Option<SharedString>,
    pub error: Option<SharedString>,
    pub capturing_shortcut: bool,
}

pub enum RecordingStatusRequest {
    Retry,
}

impl EventEmitter<RecordingStatusRequest> for RecordingShortcutStatus {}

struct StatusGlobal(Entity<RecordingShortcutStatus>);
impl Global for StatusGlobal {}

impl RecordingShortcutStatus {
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
        cx.emit(RecordingStatusRequest::Retry);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PortalRetryAction {
    None,
    ScheduleRetry { delay: Duration },
    Exhausted { message: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryPhase {
    Idle { attempts: u32 },
    Scheduled { attempts: u32 },
    Declined,
    Confirmed,
}

enum RetryEvent {
    Reset,
    Confirm,
    Ready,
    Unconfirm,
    Decline,
    Fail(String),
    RetryFired,
}

struct PortalRetry {
    max_attempts: u32,
    base_delay: Duration,
    phase: RetryPhase,
}

impl PortalRetry {
    fn new(max_attempts: u32, base_delay: Duration) -> Self {
        Self {
            max_attempts,
            base_delay,
            phase: RetryPhase::Idle { attempts: 0 },
        }
    }

    fn transition(&mut self, event: RetryEvent) -> PortalRetryAction {
        use RetryPhase::*;
        let (phase, action) = match (self.phase, event) {
            (_, RetryEvent::Reset) => (Idle { attempts: 0 }, PortalRetryAction::None),
            (Declined, RetryEvent::Ready) => (Declined, PortalRetryAction::None),
            (_, RetryEvent::Confirm | RetryEvent::Ready) => (Confirmed, PortalRetryAction::None),
            (Confirmed, RetryEvent::Unconfirm) => (Idle { attempts: 0 }, PortalRetryAction::None),
            (_, RetryEvent::Decline) => (Declined, PortalRetryAction::None),
            (Confirmed, RetryEvent::Fail(message)) => {
                self.phase = Idle { attempts: 0 };
                return self.transition(RetryEvent::Fail(message));
            }
            (Idle { attempts }, RetryEvent::Fail(message)) if attempts >= self.max_attempts => {
                (Idle { attempts }, PortalRetryAction::Exhausted { message })
            }
            (Idle { attempts }, RetryEvent::Fail(_)) => {
                let delay = self.base_delay.saturating_mul(1u32 << attempts.min(10));
                let attempts = attempts + 1;
                let action = PortalRetryAction::ScheduleRetry { delay };
                (Scheduled { attempts }, action)
            }
            (Scheduled { attempts }, RetryEvent::RetryFired) => {
                (Idle { attempts }, PortalRetryAction::None)
            }
            (phase, _) => (phase, PortalRetryAction::None),
        };
        self.phase = phase;
        action
    }

    fn on_outcome(
        &mut self,
        outcome: &PortalBindingOutcome,
        dictation_configured: bool,
        record_id: Option<&str>,
    ) -> PortalRetryAction {
        let Some(record_id) = record_id else {
            return self.transition(RetryEvent::Reset);
        };
        let declined = self.phase == RetryPhase::Declined;
        let event = match outcome {
            PortalBindingOutcome::Bound { shortcuts, .. }
            | PortalBindingOutcome::Changed { shortcuts }
                if has_bound_trigger(shortcuts, record_id) =>
            {
                RetryEvent::Confirm
            }
            PortalBindingOutcome::Bound { .. } => {
                if !dictation_configured {
                    tracing::warn!(
                        "Desktop portal did not assign a trigger for the meeting recording shortcut"
                    );
                }
                RetryEvent::Reset
            }
            PortalBindingOutcome::Changed { .. } => RetryEvent::Unconfirm,
            PortalBindingOutcome::SessionClosed if dictation_configured => RetryEvent::Unconfirm,
            _ if dictation_configured => return PortalRetryAction::None,
            PortalBindingOutcome::Declined { message, .. } => {
                tracing::warn!(
                    %message,
                    "Meeting recording global shortcut approval was declined; not retrying automatically"
                );
                RetryEvent::Decline
            }
            PortalBindingOutcome::Failed { message, .. } => {
                if !declined {
                    tracing::warn!(%message, "Meeting recording global shortcut registration failed");
                }
                RetryEvent::Fail(message.clone())
            }
            PortalBindingOutcome::SessionClosed => {
                if !declined {
                    tracing::warn!("Wayland global shortcut portal session closed while idle");
                }
                RetryEvent::Fail("Desktop closed the global shortcut session.".into())
            }
        };
        self.transition(event)
    }

    fn take_retry_due(&mut self, dictation_configured: bool) -> bool {
        let due = !matches!(self.phase, RetryPhase::Declined | RetryPhase::Confirmed);
        self.transition(RetryEvent::RetryFired);
        due && !dictation_configured
    }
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

pub struct RecordingShortcut {
    shortcuts: Box<dyn RecordingShortcuts>,
    status: Entity<RecordingShortcutStatus>,
    preferences: Option<Arc<settings::Snapshot>>,
    arming: ArmingState,
    retry: u64,
    portal_retry: PortalRetry,
    retry_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl RecordingShortcut {
    pub fn install(runtime: RuntimeHandle, cx: &mut App) -> Entity<Self> {
        let (shortcuts, portal_outcomes): (Box<dyn RecordingShortcuts>, _) =
            match cx.has_global::<RecordingHotkeys>() {
                true => {
                    let hotkeys = cx.remove_global::<RecordingHotkeys>();
                    (
                        Box::new(RecordingPort::new(hotkeys.hub)),
                        hotkeys.portal_outcomes,
                    )
                }
                false => (Box::new(UnavailableRecordingShortcuts), None),
            };
        let status = RecordingShortcutStatus::install(cx);
        cx.new(|cx| Self::new(runtime, shortcuts, portal_outcomes, status, cx))
    }

    pub fn new(
        runtime: RuntimeHandle,
        shortcuts: Box<dyn RecordingShortcuts>,
        portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
        status: Entity<RecordingShortcutStatus>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&status, |this, _, cx| this.sync(cx)),
            cx.subscribe(&status, |this, _, request, cx| match request {
                RecordingStatusRequest::Retry => {
                    this.retry += 1;
                    this.sync(cx);
                }
            }),
        ];
        let mut tasks = vec![Self::watch_preferences(runtime, cx)];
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
            shortcuts,
            status,
            preferences: None,
            arming: ArmingState::Disarmed,
            retry: 0,
            portal_retry: PortalRetry::new(PORTAL_RETRY_MAX_ATTEMPTS, PORTAL_RETRY_INITIAL_DELAY),
            retry_task: None,
            _subscriptions: subscriptions,
            _tasks: tasks,
        }
    }

    fn watch_preferences(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            if !crate::runtime_bridge::ready(&runtime).await {
                return;
            }
            let Ok(mut watch) = async { settings::watch(&runtime)?.receive().await }.await else {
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

    fn text(&self, key: &str) -> String {
        self.preferences
            .as_ref()
            .and_then(|preferences| preferences.get(key))
            .and_then(|setting| setting.value.as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn update_status(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut RecordingShortcutStatus)) {
        let recovered = self.status.update(cx, |status, cx| {
            let failing = status.error.is_some();
            f(status);
            cx.notify();
            failing && status.error.is_none()
        });
        if recovered {
            crate::shortcut_failures::recovered(crate::shortcut_failures::Source::Recording, cx);
        }
    }

    fn report_failure(&self, cx: &mut Context<Self>) {
        if let Some(message) = self.status.read(cx).error.clone() {
            crate::shortcut_failures::failed(
                crate::shortcut_failures::Source::Recording,
                message,
                cx,
            );
        }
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

    fn active_binding_id(&self) -> Option<Arc<str>> {
        match &self.arming {
            ArmingState::Configured { binding, .. } => match binding {
                BindingState::Pending { binding_id, .. } | BindingState::Unbound { binding_id } => {
                    Some(binding_id.clone())
                }
                BindingState::Confirmed { binding_id } => binding_id.clone(),
                BindingState::None | BindingState::Failed => None,
            },
            ArmingState::Disarmed => None,
        }
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.preferences.is_none() {
            return;
        }
        let raw = self.text("recording_shortcut");
        let desired_shortcut = raw.trim();
        let capturing = self.status.read(cx).capturing_shortcut;

        if desired_shortcut.is_empty() {
            self.disarm(cx);
            return;
        }

        let desired = Configured {
            shortcut: desired_shortcut.to_owned(),
            retry: self.retry,
        };
        if capturing {
            if matches!(self.arming, ArmingState::Configured { .. }) {
                self.set_suspended(true, cx);
            }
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
        let changed_shortcut = !matches!(
            &self.arming,
            ArmingState::Configured { config, .. } if config.shortcut == desired.shortcut
        );
        if changed_shortcut || force {
            self.portal_retry.transition(RetryEvent::Reset);
        }
        self.retry_task = None;
        let _ = self.shortcuts.set_suspended(false);
        self.shortcuts.set_portal_confirmed(false);
        self.arming = ArmingState::Configured {
            config: desired.clone(),
            binding: BindingState::None,
            suspension: Suspension::Active,
        };
        self.apply_configure(&desired.shortcut, force, cx);
    }

    fn apply_configure(&mut self, shortcut: &str, force: bool, cx: &mut Context<Self>) {
        match self.shortcuts.configure(Some(shortcut), force) {
            Ok(RecordingConfigureOutcome::Disabled) => {
                self.arming = ArmingState::Disarmed;
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = None;
                });
            }
            Ok(RecordingConfigureOutcome::Ready { assigned }) => {
                let binding_id = self
                    .shortcuts
                    .uses_portal()
                    .then(|| portal_record_id(shortcut).ok())
                    .flatten()
                    .map(Into::into);
                self.set_binding(BindingState::Confirmed { binding_id });
                self.shortcuts.set_portal_confirmed(true);
                self.portal_retry.transition(RetryEvent::Ready);
                self.update_status(cx, |status| {
                    status.ready = true;
                    status.assigned_shortcut = assigned.map(Into::into);
                    status.error = None;
                });
            }
            Ok(RecordingConfigureOutcome::Pending {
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
                    status.error = None;
                });
            }
            Ok(RecordingConfigureOutcome::Unbound { binding_id }) => {
                self.set_binding(BindingState::Unbound { binding_id });
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(MISSING_PORTAL_TRIGGER_ERROR.into());
                });
                self.report_failure(cx);
            }
            Ok(RecordingConfigureOutcome::Declined { message }) => {
                self.set_binding(BindingState::Failed);
                self.portal_retry.transition(RetryEvent::Decline);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(message.into());
                });
                self.report_failure(cx);
            }
            Err(error) => {
                self.set_binding(BindingState::Failed);
                let message = error_message(&error);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(message);
                });
                self.report_failure(cx);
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
            self.update_status(cx, |status| status.ready = false);
            if let Err(error) = self.shortcuts.set_suspended(true) {
                tracing::warn!(%error, "recording shortcut pause failed");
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
                    let message = error_message(&error);
                    self.update_status(cx, |status| {
                        status.ready = false;
                        status.error = Some(message);
                    });
                    self.report_failure(cx);
                }
            }
        }
    }

    fn disarm(&mut self, cx: &mut Context<Self>) {
        self.retry_task = None;
        self.portal_retry.transition(RetryEvent::Reset);
        if matches!(self.arming, ArmingState::Disarmed) {
            return;
        }
        self.arming = ArmingState::Disarmed;
        self.shortcuts.set_portal_confirmed(false);
        self.update_status(cx, |status| {
            status.ready = false;
            status.assigned_shortcut = None;
            status.error = None;
        });
        if let Err(error) = self
            .shortcuts
            .set_suspended(false)
            .and_then(|()| self.shortcuts.configure(None, false).map(|_| ()))
        {
            tracing::warn!(%error, "recording shortcut release failed");
        }
    }

    fn schedule_portal_retry(&mut self, action: PortalRetryAction, cx: &mut Context<Self>) {
        match action {
            PortalRetryAction::None => {}
            PortalRetryAction::ScheduleRetry { delay } => {
                self.retry_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        let dictation_active = this.shortcuts.dictation_configured();
                        if !this.portal_retry.take_retry_due(dictation_active) {
                            return;
                        }
                        let shortcut = match &this.arming {
                            ArmingState::Configured { config, .. } => config.shortcut.clone(),
                            ArmingState::Disarmed => return,
                        };
                        this.apply_configure(&shortcut, false, cx);
                    });
                }));
            }
            PortalRetryAction::Exhausted { message } => {
                tracing::warn!(
                    %message,
                    "Meeting recording global shortcut failed after bounded retries"
                );
            }
        }
    }

    fn portal_outcome(&mut self, outcome: PortalBindingOutcome, cx: &mut Context<Self>) {
        if matches!(self.arming, ArmingState::Disarmed) {
            return;
        }
        let configured_shortcut = match &self.arming {
            ArmingState::Configured { config, .. } => config.shortcut.clone(),
            ArmingState::Disarmed => return,
        };
        let active_id = self
            .active_binding_id()
            .or_else(|| portal_record_id(&configured_shortcut).ok().map(Into::into));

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
                        let Ok(id) = portal_record_id(&configured_shortcut) else {
                            return;
                        };
                        if assigned_trigger(&shortcuts, &id).is_none() {
                            return;
                        }
                        id.into()
                    }
                    _ => return,
                };
                let retry_action = self.portal_retry.on_outcome(
                    &PortalBindingOutcome::Bound {
                        request_id,
                        shortcuts: shortcuts.clone(),
                    },
                    self.shortcuts.dictation_configured(),
                    Some(binding_id.as_ref()),
                );
                if let Some(trigger) = assigned_trigger(&shortcuts, &binding_id) {
                    self.set_binding(BindingState::Confirmed {
                        binding_id: Some(binding_id),
                    });
                    self.shortcuts.confirm_portal_binding(&configured_shortcut);
                    let ready = !self.is_suspended();
                    self.update_status(cx, |status| {
                        status.ready = ready;
                        status.assigned_shortcut = Some(trigger.into());
                        status.error = None;
                    });
                } else {
                    self.set_binding(BindingState::Unbound { binding_id });
                    self.shortcuts.set_portal_confirmed(false);
                    self.update_status(cx, |status| {
                        status.ready = false;
                        status.assigned_shortcut = None;
                        status.error = Some(MISSING_PORTAL_TRIGGER_ERROR.into());
                    });
                    self.report_failure(cx);
                }
                self.schedule_portal_retry(retry_action, cx);
            }
            PortalBindingOutcome::Declined {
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
                let retry_action = self.portal_retry.on_outcome(
                    &PortalBindingOutcome::Declined {
                        request_id,
                        message: message.clone(),
                        session_closed,
                    },
                    self.shortcuts.dictation_configured(),
                    active_id.as_deref(),
                );
                self.set_binding(BindingState::Failed);
                self.shortcuts.clear_portal_binding();
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(message.into());
                });
                self.report_failure(cx);
                self.schedule_portal_retry(retry_action, cx);
            }
            PortalBindingOutcome::Failed {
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
                let retry_action = self.portal_retry.on_outcome(
                    &PortalBindingOutcome::Failed {
                        request_id,
                        message: message.clone(),
                        session_closed,
                    },
                    self.shortcuts.dictation_configured(),
                    active_id.as_deref(),
                );
                self.set_binding(BindingState::Failed);
                self.shortcuts.set_portal_confirmed(false);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(message.into());
                });
                self.report_failure(cx);
                self.schedule_portal_retry(retry_action, cx);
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
                let retry_action = self.portal_retry.on_outcome(
                    &PortalBindingOutcome::Changed {
                        shortcuts: shortcuts.clone(),
                    },
                    self.shortcuts.dictation_configured(),
                    Some(binding_id.as_ref()),
                );
                if let Some(trigger) = assigned_trigger(&shortcuts, &binding_id) {
                    self.set_binding(BindingState::Confirmed {
                        binding_id: Some(binding_id),
                    });
                    self.shortcuts.confirm_portal_binding(&configured_shortcut);
                    let ready = !self.is_suspended();
                    self.update_status(cx, |status| {
                        status.ready = ready;
                        status.assigned_shortcut = Some(trigger.into());
                        status.error = None;
                    });
                } else {
                    self.set_binding(BindingState::Unbound { binding_id });
                    self.shortcuts.set_portal_confirmed(false);
                    self.update_status(cx, |status| {
                        status.ready = false;
                        status.assigned_shortcut = None;
                        status.error = Some(MISSING_PORTAL_TRIGGER_ERROR.into());
                    });
                    self.report_failure(cx);
                }
                self.schedule_portal_retry(retry_action, cx);
            }
            PortalBindingOutcome::SessionClosed => {
                if matches!(self.binding(), Some(BindingState::Pending { .. })) {
                    return;
                }
                let retry_action = self.portal_retry.on_outcome(
                    &PortalBindingOutcome::SessionClosed,
                    self.shortcuts.dictation_configured(),
                    active_id.as_deref(),
                );
                self.set_binding(BindingState::Failed);
                self.shortcuts.set_portal_confirmed(false);
                self.update_status(cx, |status| {
                    status.ready = false;
                    status.assigned_shortcut = None;
                    status.error = Some(
                        "Your desktop closed the global shortcut session. Retry setup to reconnect."
                            .into(),
                    );
                });
                self.report_failure(cx);
                self.schedule_portal_retry(retry_action, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use desktop_runtime::Profile;
    use gpui::TestAppContext;

    use super::*;
    use crate::platform::shortcuts::BoundShortcut;
    use crate::test_support::wait_until;

    type RecordedBindings = Vec<(String, String)>;

    #[derive(Clone, Default)]
    struct FakeBackend {
        portal: bool,
        calls: Arc<Mutex<Vec<RecordedBindings>>>,
        force_calls: Arc<Mutex<Vec<bool>>>,
        fail_accelerator: Arc<Mutex<Option<String>>>,
    }

    impl FakeBackend {
        fn last(&self) -> Option<RecordedBindings> {
            self.calls.lock().unwrap().last().cloned()
        }
    }

    impl ShortcutBackend for FakeBackend {
        fn replace_with_outcome(
            &mut self,
            bindings: &[Shortcut],
            force: bool,
        ) -> Result<ReplaceOutcome> {
            let pairs: Vec<(String, String)> = bindings
                .iter()
                .map(|b| (b.id.to_string(), b.accelerator.to_string()))
                .collect();
            if let Some(fail) = self.fail_accelerator.lock().unwrap().as_deref()
                && pairs.iter().any(|(_, acc)| acc == fail)
            {
                return Err(failed("already registered by another app"));
            }
            self.calls.lock().unwrap().push(pairs);
            self.force_calls.lock().unwrap().push(force);
            if self.portal {
                Ok(ReplaceOutcome::Pending {
                    request_id: self.calls.lock().unwrap().len() as u64,
                })
            } else {
                Ok(ReplaceOutcome::Applied { confirmed: None })
            }
        }

        fn uses_portal(&self) -> bool {
            self.portal
        }
    }

    #[test]
    fn shortcut_hub_registers_rebinds_and_clears_recording_shortcut_without_dropping_dictation() {
        for invalid in ["", "KeyR", "Escape", "Control+Escape", "Fn", "not-a-key"] {
            assert!(validate(invalid).is_err(), "expected invalid: {invalid}");
        }
        assert!(validate("Control+Alt+KeyR").is_ok());
        assert!(validate("CommandOrControl+Shift+KeyR").is_ok());
        let platform_equiv = if cfg!(target_os = "macos") {
            "Shift+Super+KeyR"
        } else {
            "Control+Shift+KeyR"
        };
        assert!(hotkeys_conflict(
            "CommandOrControl+Shift+KeyR",
            platform_equiv
        ));
        assert!(!hotkeys_conflict("Control+Alt+KeyR", ""));

        let backend = FakeBackend::default();
        let mut hub = ShortcutHub::new(backend.clone(), None, None);

        assert!(hub.desired_bindings().unwrap().is_empty());

        assert_eq!(
            hub.configure_recording(Some("Control+Alt+KeyR"), false)
                .unwrap(),
            RecordingConfigureOutcome::Ready { assigned: None }
        );
        assert_eq!(
            backend.last().unwrap(),
            vec![("record".into(), "Control+Alt+KeyR".into())]
        );

        hub.apply_dictation_native(Some("Control+Alt+Space"), false)
            .unwrap();
        assert_eq!(
            backend.last().unwrap(),
            vec![
                ("record".into(), "Control+Alt+KeyR".into()),
                ("dictation".into(), "Control+Alt+Space".into()),
            ]
        );

        hub.apply_dictation_native(Some("Control+Alt+Space"), true)
            .unwrap();
        assert_eq!(
            backend.last().unwrap(),
            vec![
                ("record".into(), "Control+Alt+KeyR".into()),
                ("dictation".into(), "Control+Alt+Space".into()),
                ("dictation-cancel".into(), "Escape".into()),
                (
                    "dictation-cancel-modified".into(),
                    "Control+Alt+Escape".into()
                ),
            ]
        );
        hub.apply_dictation_native(Some("Control+Alt+Space"), false)
            .unwrap();

        hub.configure_recording(Some("Shift+Super+KeyM"), false)
            .unwrap();
        assert_eq!(
            backend.last().unwrap(),
            vec![
                ("record".into(), "Shift+Super+KeyM".into()),
                ("dictation".into(), "Control+Alt+Space".into()),
            ]
        );

        hub.set_recording_suspended(true).unwrap();
        assert_eq!(
            backend.last().unwrap(),
            vec![("dictation".into(), "Control+Alt+Space".into())]
        );
        hub.set_recording_suspended(false).unwrap();
        assert_eq!(
            backend.last().unwrap(),
            vec![
                ("record".into(), "Shift+Super+KeyM".into()),
                ("dictation".into(), "Control+Alt+Space".into()),
            ]
        );

        assert!(
            hub.configure_recording(Some("Control+Alt+Space"), false)
                .is_err()
        );
        assert_eq!(
            backend.last().unwrap(),
            vec![("dictation".into(), "Control+Alt+Space".into())]
        );

        *backend.fail_accelerator.lock().unwrap() = Some("Control+Alt+KeyX".into());
        assert!(
            hub.configure_recording(Some("Control+Alt+KeyX"), false)
                .is_err()
        );
        assert!(
            hub.desired_bindings()
                .unwrap()
                .iter()
                .all(|b| b.id.as_ref() != "record")
        );

        *backend.fail_accelerator.lock().unwrap() = None;
        hub.configure_recording(Some("Control+Alt+KeyR"), false)
            .unwrap();
        assert_eq!(
            hub.configure_recording(None, false).unwrap(),
            RecordingConfigureOutcome::Disabled
        );
        assert_eq!(
            backend.last().unwrap(),
            vec![("dictation".into(), "Control+Alt+Space".into())]
        );
    }

    #[test]
    fn portal_retry_backs_off_transient_failures_skips_when_disabled_and_never_retries_declines() {
        let mut monitor = PortalRetry::new(2, Duration::from_secs(1));
        let record_id = Some("record-trigger-CTRL-ALT-R");

        assert_eq!(
            monitor.on_outcome(&PortalBindingOutcome::SessionClosed, false, None),
            PortalRetryAction::None
        );

        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 1,
                    message: "portal starting".into(),
                    session_closed: false,
                },
                false,
                record_id,
            ),
            PortalRetryAction::ScheduleRetry {
                delay: Duration::from_secs(1),
            }
        );
        assert!(monitor.take_retry_due(false));
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 2,
                    message: "still starting".into(),
                    session_closed: false,
                },
                false,
                record_id,
            ),
            PortalRetryAction::ScheduleRetry {
                delay: Duration::from_secs(2),
            }
        );
        assert!(monitor.take_retry_due(false));
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 3,
                    message: "unavailable".into(),
                    session_closed: false,
                },
                false,
                record_id,
            ),
            PortalRetryAction::Exhausted {
                message: "unavailable".into(),
            }
        );

        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Bound {
                    request_id: 4,
                    shortcuts: vec![BoundShortcut {
                        id: "record-trigger-CTRL-ALT-R".into(),
                        trigger_description: "Ctrl+Alt+R".into(),
                    }],
                },
                false,
                record_id,
            ),
            PortalRetryAction::None
        );
        assert_eq!(
            monitor.on_outcome(&PortalBindingOutcome::SessionClosed, false, record_id),
            PortalRetryAction::ScheduleRetry {
                delay: Duration::from_secs(1),
            }
        );
        assert!(!monitor.take_retry_due(true));

        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Declined {
                    request_id: 5,
                    message: "user declined".into(),
                    session_closed: false,
                },
                false,
                record_id,
            ),
            PortalRetryAction::None
        );
        assert_eq!(
            monitor.on_outcome(&PortalBindingOutcome::SessionClosed, false, record_id),
            PortalRetryAction::None
        );
        assert!(!monitor.take_retry_due(false));
    }

    #[test]
    fn portal_retry_phase_table_keeps_declines_sticky_and_bounds_backoff() {
        enum Step {
            Outcome(PortalBindingOutcome, bool, PortalRetryAction),
            Event(RetryEvent),
            Due(bool, bool),
        }
        let record_id = "record-trigger-CTRL-ALT-R";
        let none = || PortalRetryAction::None;
        let retry_in = |secs| PortalRetryAction::ScheduleRetry {
            delay: Duration::from_secs(secs),
        };
        let failed = || PortalBindingOutcome::Failed {
            request_id: 1,
            message: "portal unavailable".into(),
            session_closed: false,
        };
        let declined = || PortalBindingOutcome::Declined {
            request_id: 1,
            message: "user declined".into(),
            session_closed: false,
        };
        let bound = || PortalBindingOutcome::Bound {
            request_id: 1,
            shortcuts: vec![BoundShortcut {
                id: record_id.into(),
                trigger_description: "Ctrl+Alt+R".into(),
            }],
        };
        let exhausted = || PortalRetryAction::Exhausted {
            message: "portal unavailable".into(),
        };
        let rows = [
            (
                "backoff doubles then stops at the attempt limit",
                vec![
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Due(false, true),
                    Step::Outcome(failed(), false, retry_in(2)),
                    Step::Due(false, true),
                    Step::Outcome(failed(), false, exhausted()),
                    Step::Outcome(failed(), false, exhausted()),
                ],
            ),
            (
                "a pending retry is not scheduled twice",
                vec![
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Outcome(PortalBindingOutcome::SessionClosed, false, none()),
                    Step::Due(false, true),
                    Step::Outcome(failed(), false, retry_in(2)),
                ],
            ),
            (
                "confirmation cancels the due retry and restarts backoff",
                vec![
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Due(false, true),
                    Step::Outcome(failed(), false, retry_in(2)),
                    Step::Outcome(bound(), false, none()),
                    Step::Due(false, false),
                    Step::Outcome(PortalBindingOutcome::SessionClosed, false, retry_in(1)),
                ],
            ),
            (
                "losing the trigger after confirmation retries from the first delay",
                vec![
                    Step::Outcome(bound(), false, none()),
                    Step::Outcome(
                        PortalBindingOutcome::Changed { shortcuts: vec![] },
                        false,
                        none(),
                    ),
                    Step::Due(false, true),
                    Step::Outcome(failed(), false, retry_in(1)),
                ],
            ),
            (
                "a decline survives failures, the timer and a ready configure",
                vec![
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Outcome(declined(), false, none()),
                    Step::Due(false, false),
                    Step::Outcome(failed(), false, none()),
                    Step::Outcome(PortalBindingOutcome::SessionClosed, false, none()),
                    Step::Event(RetryEvent::Ready),
                    Step::Outcome(failed(), false, none()),
                ],
            ),
            (
                "a portal confirmation or reset lifts a decline",
                vec![
                    Step::Outcome(declined(), false, none()),
                    Step::Outcome(bound(), false, none()),
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Outcome(declined(), false, none()),
                    Step::Event(RetryEvent::Reset),
                    Step::Outcome(failed(), false, retry_in(1)),
                ],
            ),
            (
                "a ready configure confirms and restarts backoff",
                vec![
                    Step::Outcome(failed(), false, retry_in(1)),
                    Step::Due(false, true),
                    Step::Event(RetryEvent::Ready),
                    Step::Due(false, false),
                    Step::Outcome(failed(), false, retry_in(1)),
                ],
            ),
            (
                "dictation-owned portal failures never schedule a retry",
                vec![
                    Step::Outcome(bound(), false, none()),
                    Step::Outcome(failed(), true, none()),
                    Step::Outcome(declined(), true, none()),
                    Step::Outcome(PortalBindingOutcome::SessionClosed, true, none()),
                    Step::Due(true, false),
                    Step::Outcome(failed(), false, retry_in(1)),
                ],
            ),
        ];
        for (name, steps) in rows {
            let mut retry = PortalRetry::new(2, Duration::from_secs(1));
            for (index, step) in steps.into_iter().enumerate() {
                match step {
                    Step::Outcome(outcome, dictation, action) => assert_eq!(
                        retry.on_outcome(&outcome, dictation, Some(record_id)),
                        action,
                        "{name}: step {index}"
                    ),
                    Step::Event(event) => {
                        retry.transition(event);
                    }
                    Step::Due(dictation, due) => {
                        assert_eq!(retry.take_retry_due(dictation), due, "{name}: step {index}")
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn recording_shortcut_persists_round_trip_and_syncs_rebind_and_clear_live(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("library.sqlite");
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: db_path.clone(),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let save_recording_shortcut = |runtime: &RuntimeHandle, value: &str| {
            futures::executor::block_on(async {
                let watch = settings::watch(runtime).unwrap().receive().await.unwrap();
                let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
                let _ = watch.unsubscribe().await;
                settings::save(
                    runtime,
                    "recording_shortcut".into(),
                    snapshot["recording_shortcut"].clone(),
                    serde_json::json!(value),
                )
                .unwrap()
                .receive()
                .await
                .unwrap();
            });
        };

        let backend = FakeBackend::default();
        let hub = Rc::new(RefCell::new(ShortcutHub::new(backend.clone(), None, None)));
        let status = cx.update(RecordingShortcutStatus::install);
        let controller = cx.new(|cx| {
            RecordingShortcut::new(
                runtime.clone(),
                Box::new(RecordingPort::new(hub)),
                None,
                status.clone(),
                cx,
            )
        });
        wait_until(cx.executor(), "the shortcut preferences load", || {
            controller.read_with(cx, |ctrl, _| ctrl.preferences.is_some())
        });

        assert_eq!(backend.last(), None);
        assert!(!status.read_with(cx, |status, _| status.ready));

        save_recording_shortcut(&runtime, "Control+Alt+KeyR");
        wait_until(cx.executor(), "Control+Alt+KeyR registered", || {
            backend.last().as_deref()
                == Some(&[("record".to_owned(), "Control+Alt+KeyR".to_owned())])
        });
        assert!(status.read_with(cx, |status, _| status.ready && status.error.is_none()));

        save_recording_shortcut(&runtime, "");
        wait_until(cx.executor(), "the record shortcut unregistered", || {
            backend.last().as_deref() == Some(&[])
        });
        assert!(!status.read_with(cx, |status, _| status.ready));

        save_recording_shortcut(&runtime, "Shift+Super+KeyM");
        wait_until(cx.executor(), "Shift+Super+KeyM registered", || {
            backend.last().as_deref()
                == Some(&[("record".to_owned(), "Shift+Super+KeyM".to_owned())])
        });
        drop(controller);
        futures::executor::block_on(runtime.shutdown()).unwrap();

        let (reopened_runtime, reopened_ready) =
            RuntimeHandle::start(Profile { database: db_path }).unwrap();
        futures::executor::block_on(reopened_ready.receive()).unwrap();
        let reopened_backend = FakeBackend::default();
        let reopened_hub = Rc::new(RefCell::new(ShortcutHub::new(
            reopened_backend.clone(),
            None,
            None,
        )));
        let reopened_status = cx.update(RecordingShortcutStatus::install);
        let reopened_controller = cx.new(|cx| {
            RecordingShortcut::new(
                reopened_runtime.clone(),
                Box::new(RecordingPort::new(reopened_hub)),
                None,
                reopened_status.clone(),
                cx,
            )
        });
        wait_until(cx.executor(), "Shift+Super+KeyM reopened", || {
            reopened_backend.last().as_deref()
                == Some(&[("record".to_owned(), "Shift+Super+KeyM".to_owned())])
        });
        assert!(reopened_status.read_with(cx, |status, _| status.ready));

        drop(reopened_controller);
        futures::executor::block_on(reopened_runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn recording_shortcut_waits_for_runtime_ready_before_subscribing_to_settings(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("library.sqlite");

        let save_recording_shortcut = |runtime: &RuntimeHandle, value: &str| {
            futures::executor::block_on(async {
                let watch = settings::watch(runtime).unwrap().receive().await.unwrap();
                let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
                let _ = watch.unsubscribe().await;
                settings::save(
                    runtime,
                    "recording_shortcut".into(),
                    snapshot["recording_shortcut"].clone(),
                    serde_json::json!(value),
                )
                .unwrap()
                .receive()
                .await
                .unwrap();
            });
        };

        let (seed_runtime, seed_ready) = RuntimeHandle::start(Profile {
            database: db_path.clone(),
        })
        .unwrap();
        futures::executor::block_on(seed_ready.receive()).unwrap();
        save_recording_shortcut(&seed_runtime, "Control+Alt+KeyR");
        futures::executor::block_on(seed_runtime.shutdown()).unwrap();

        let held =
            std::fs::File::create(directory.path().join("com.hyprnote.staging.running.lock"))
                .unwrap();
        held.try_lock().unwrap();
        let (runtime, _ready) = RuntimeHandle::start_with(
            Profile { database: db_path },
            desktop_runtime::Startup {
                lock_wait: Duration::from_secs(30),
                ..desktop_runtime::Startup::shipping(
                    directory.path().to_path_buf(),
                    "com.hyprnote.staging",
                )
            },
        )
        .unwrap();
        let mut startup = runtime.startup();
        wait_until(cx.executor(), "the runtime wait for its lock", || {
            *startup.borrow_and_update() == desktop_runtime::StartupStatus::WaitingForLock
        });
        assert_eq!(
            *startup.borrow(),
            desktop_runtime::StartupStatus::WaitingForLock
        );
        assert!(matches!(
            *runtime.state().borrow(),
            desktop_runtime::RuntimeState::Starting
        ));

        let backend = FakeBackend::default();
        let hub = Rc::new(RefCell::new(ShortcutHub::new(backend.clone(), None, None)));
        let status = cx.update(RecordingShortcutStatus::install);
        let controller = cx.new(|cx| {
            RecordingShortcut::new(
                runtime.clone(),
                Box::new(RecordingPort::new(hub)),
                None,
                status.clone(),
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(backend.last(), None);
        assert!(!status.read_with(cx, |status, _| status.ready));

        drop(held);
        wait_until(
            cx.executor(),
            "Control+Alt+KeyR registered once the runtime is ready",
            || {
                backend.last().as_deref()
                    == Some(&[("record".to_owned(), "Control+Alt+KeyR".to_owned())])
            },
        );
        assert!(status.read_with(cx, |status, _| status.ready && status.error.is_none()));

        save_recording_shortcut(&runtime, "Shift+Super+KeyM");
        wait_until(cx.executor(), "Shift+Super+KeyM registered", || {
            backend.last().as_deref()
                == Some(&[("record".to_owned(), "Shift+Super+KeyM".to_owned())])
        });
        assert!(status.read_with(cx, |status, _| status.ready && status.error.is_none()));

        drop(controller);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn wayland_portal_decline_preserves_recording_when_session_survives_and_invalidates_with_retry_when_closed(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        futures::executor::block_on(async {
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            settings::save(
                &runtime,
                "recording_shortcut".into(),
                snapshot["recording_shortcut"].clone(),
                serde_json::json!("Control+Alt+KeyR"),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        });

        let backend = FakeBackend {
            portal: true,
            ..FakeBackend::default()
        };
        let record_gate = Arc::new(Mutex::new(None::<Arc<str>>));
        let hub = Rc::new(RefCell::new(ShortcutHub::new(
            backend.clone(),
            Some(record_gate.clone()),
            None,
        )));
        let (outcome_tx, outcome_rx) = futures::channel::mpsc::unbounded();
        let status = cx.update(RecordingShortcutStatus::install);
        let controller = cx.new(|cx| {
            RecordingShortcut::new(
                runtime.clone(),
                Box::new(RecordingPort::new(hub)),
                Some(outcome_rx),
                status.clone(),
                cx,
            )
        });
        wait_until(cx.executor(), "a portal binding request", || {
            !backend.calls.lock().unwrap().is_empty()
        });

        let record_id = portal_record_id("Control+Alt+KeyR").unwrap();
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 1,
                shortcuts: vec![BoundShortcut {
                    id: record_id.clone().into(),
                    trigger_description: "Ctrl+Alt+R".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.assigned_shortcut.as_deref(), Some("Ctrl+Alt+R"));
            assert_eq!(status.error, None);
        });
        assert_eq!(
            record_gate.lock().unwrap().as_deref(),
            Some(record_id.as_str())
        );

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 2,
                message: "declined".into(),
                session_closed: false,
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.error, None);
        });
        assert_eq!(
            record_gate.lock().unwrap().as_deref(),
            Some(record_id.as_str())
        );

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 3,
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
        assert_eq!(*record_gate.lock().unwrap(), None);

        status.update(cx, |status, cx| status.retry(cx));
        cx.run_until_parked();
        assert_eq!(backend.force_calls.lock().unwrap().last(), Some(&true));
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 2,
                shortcuts: vec![BoundShortcut {
                    id: record_id.clone().into(),
                    trigger_description: "Ctrl+Alt+R".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.assigned_shortcut.as_deref(), Some("Ctrl+Alt+R"));
            assert_eq!(status.error, None);
        });
        assert_eq!(
            record_gate.lock().unwrap().as_deref(),
            Some(record_id.as_str())
        );

        drop(controller);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn wayland_later_shared_bound_restores_record_gate_after_earlier_decline(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            settings::save(
                &runtime,
                "recording_shortcut".into(),
                snapshot["recording_shortcut"].clone(),
                serde_json::json!("Control+Alt+KeyR"),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        });

        let backend = FakeBackend {
            portal: true,
            ..FakeBackend::default()
        };
        let record_gate = Arc::new(Mutex::new(None::<Arc<str>>));
        let hub = Rc::new(RefCell::new(ShortcutHub::new(
            backend.clone(),
            Some(record_gate.clone()),
            None,
        )));
        let (outcome_tx, outcome_rx) = futures::channel::mpsc::unbounded();
        let status = cx.update(RecordingShortcutStatus::install);
        let controller = cx.new(|cx| {
            RecordingShortcut::new(
                runtime.clone(),
                Box::new(RecordingPort::new(hub.clone())),
                Some(outcome_rx),
                status.clone(),
                cx,
            )
        });
        wait_until(cx.executor(), "a portal binding request", || {
            !backend.calls.lock().unwrap().is_empty()
        });

        let record_id = portal_record_id("Control+Alt+KeyR").unwrap();
        let dictation_id =
            crate::dictation::shortcut::portal_dictation_id("Control+Alt+Space").unwrap();

        hub.borrow_mut()
            .configure_dictation_portal(Some("Control+Alt+Space"), false)
            .unwrap();
        outcome_tx
            .unbounded_send(PortalBindingOutcome::Declined {
                request_id: 1,
                message: "declined".into(),
                session_closed: false,
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
            assert_eq!(status.error.as_deref(), Some("declined"));
        });
        assert_eq!(*record_gate.lock().unwrap(), None);

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 2,
                shortcuts: vec![BoundShortcut {
                    id: dictation_id.clone().into(),
                    trigger_description: "Meta+Shift+D".into(),
                }],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(!status.ready);
        });
        assert_eq!(*record_gate.lock().unwrap(), None);

        outcome_tx
            .unbounded_send(PortalBindingOutcome::Bound {
                request_id: 3,
                shortcuts: vec![
                    BoundShortcut {
                        id: dictation_id.into(),
                        trigger_description: "Meta+Shift+D".into(),
                    },
                    BoundShortcut {
                        id: record_id.clone().into(),
                        trigger_description: "Ctrl+Alt+R".into(),
                    },
                ],
            })
            .unwrap();
        cx.run_until_parked();
        status.read_with(cx, |status, _| {
            assert!(status.ready);
            assert_eq!(status.assigned_shortcut.as_deref(), Some("Ctrl+Alt+R"));
            assert_eq!(status.error, None);
        });
        assert_eq!(
            record_gate.lock().unwrap().as_deref(),
            Some(record_id.as_str())
        );
        assert!(
            hub.borrow()
                .desired_bindings()
                .unwrap()
                .iter()
                .any(|shortcut| shortcut.id.as_ref() == record_id.as_str()),
            "confirmed recording shortcut must stay reconciled in ShortcutHub"
        );

        drop(controller);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
