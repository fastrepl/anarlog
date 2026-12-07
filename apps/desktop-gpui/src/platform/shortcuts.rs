use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use desktop_runtime::{Result, ServiceError};
use futures::channel::mpsc::UnboundedReceiver;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};

static NATIVE_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Whether this session uses the Wayland XDG GlobalShortcuts portal rather than `global-hotkey`.
pub fn uses_portal() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// A shortcut binding as reported by the Wayland GlobalShortcuts portal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundShortcut {
    pub id: Arc<str>,
    pub trigger_description: String,
}

/// Returns true when `id` identifies the meeting-recording global shortcut (native `"record"` or
/// a Wayland portal trigger-scoped `"record-trigger-..."` binding).
pub(crate) fn is_record_shortcut_id(id: &str) -> bool {
    id == "record" || id.starts_with("record-trigger-")
}

/// Returns true when `shortcuts` contains `id` with a non-empty desktop-assigned trigger.
pub(crate) fn has_bound_trigger(shortcuts: &[BoundShortcut], id: &str) -> bool {
    shortcuts.iter().any(|shortcut| {
        shortcut.id.as_ref() == id && !shortcut.trigger_description.trim().is_empty()
    })
}

/// Asynchronous lifecycle outcome from the Wayland GlobalShortcuts portal worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortalBindingOutcome {
    /// The portal approved request `request_id` and returned the active bound shortcuts.
    Bound {
        request_id: u64,
        shortcuts: Vec<BoundShortcut>,
    },
    /// The user explicitly declined/cancelled the portal approval dialog.
    /// `session_closed` is true when the previously live portal session had to be closed
    /// (for example to release a disabled shortcut), invalidating any peer binding that shared it.
    Declined {
        request_id: u64,
        message: String,
        session_closed: bool,
    },
    /// Session creation, subscription, or binding failed or timed out.
    /// `session_closed` is true when the previously live portal session had to be closed
    /// (for example to release a disabled shortcut), invalidating any peer binding that shared it.
    Failed {
        request_id: u64,
        message: String,
        session_closed: bool,
    },
    /// The compositor updated the active session's shortcut triggers (`ShortcutsChanged`).
    Changed { shortcuts: Vec<BoundShortcut> },
    /// The compositor closed the active portal session; live state was invalidated.
    SessionClosed,
}

/// Immediate outcome of submitting a shortcut replacement request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// Bindings are already active (native backend, cleared portal bindings, or portal session
    /// already confirmed with this exact set).
    Applied {
        confirmed: Option<Vec<BoundShortcut>>,
    },
    /// Request was queued on the Wayland portal; wait for [`PortalBindingOutcome`] for `request_id`.
    Pending { request_id: u64 },
    /// The user already declined this exact binding set; caller must not auto-reprompt.
    Declined { message: String },
}

/// Translates a `global_hotkey::hotkey::HotKey` into XDG GlobalShortcuts portal trigger syntax
/// (matching `plugins/shortcut/src/global/trigger.rs`).
pub fn portal_trigger(key: HotKey) -> Result<String> {
    use global_hotkey::hotkey::Modifiers;

    let mut parts = Vec::new();
    for (flag, label) in [
        (Modifiers::CONTROL, "CTRL"),
        (Modifiers::ALT, "ALT"),
        (Modifiers::SHIFT, "SHIFT"),
        (Modifiers::SUPER, "LOGO"),
    ] {
        if key.mods.contains(flag) {
            parts.push(label.to_string());
        }
    }
    let code = key.key.to_string();
    parts.push(match code.as_str() {
        "Space" => "space".into(),
        "Backspace" => "BackSpace".into(),
        "Enter" => "Return".into(),
        "NumpadEnter" => "KP_Enter".into(),
        "NumpadAdd" => "KP_Add".into(),
        "NumpadSubtract" => "KP_Subtract".into(),
        "NumpadMultiply" => "KP_Multiply".into(),
        "NumpadDivide" => "KP_Divide".into(),
        "NumpadDecimal" => "KP_Decimal".into(),
        "NumpadComma" => "KP_Separator".into(),
        "NumpadEqual" => "KP_Equal".into(),
        code if code
            .strip_prefix("Numpad")
            .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit()) =>
        {
            format!("KP_{}", &code[6..])
        }
        "ArrowLeft" => "Left".into(),
        "ArrowRight" => "Right".into(),
        "ArrowUp" => "Up".into(),
        "ArrowDown" => "Down".into(),
        "Minus" => "minus".into(),
        "Equal" => "equal".into(),
        "BracketLeft" => "bracketleft".into(),
        "BracketRight" => "bracketright".into(),
        "Backslash" => "backslash".into(),
        "Semicolon" => "semicolon".into(),
        "Quote" => "apostrophe".into(),
        "Backquote" => "grave".into(),
        "Comma" => "comma".into(),
        "Period" => "period".into(),
        "Slash" => "slash".into(),
        "PageUp" => "Prior".into(),
        "PageDown" => "Next".into(),
        "CapsLock" => "Caps_Lock".into(),
        "ContextMenu" => "Menu".into(),
        "NumLock" => "Num_Lock".into(),
        "PrintScreen" => "Print".into(),
        "ScrollLock" => "Scroll_Lock".into(),
        "IntlBackslash" => "backslash".into(),
        "IntlYen" => "yen".into(),
        "Tab" | "Escape" | "Delete" | "Insert" | "Home" | "End" | "Pause" => code.clone(),
        value
            if value
                .strip_prefix("Key")
                .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_uppercase()) =>
        {
            value[3..].into()
        }
        value
            if value
                .strip_prefix("Digit")
                .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit()) =>
        {
            value[5..].into()
        }
        value
            if value
                .strip_prefix('F')
                .and_then(|s| s.parse::<u8>().ok())
                .is_some_and(|n| (1..=35).contains(&n)) =>
        {
            code.clone()
        }
        _ => {
            return Err(ServiceError::Failed(
                format!(
                    "The {code} key is not supported for Wayland global shortcuts. Choose another key."
                )
                .into(),
            ));
        }
    });
    Ok(parts.join("+"))
}

struct HotKeyBackend {
    manager: GlobalHotKeyManager,
    active: HashMap<u32, HotKey>,
    routes: Arc<Mutex<HashMap<u32, Arc<str>>>>,
}

enum Backend {
    HotKey(HotKeyBackend),
    #[cfg(target_os = "linux")]
    Portal(portal::PortalBackend),
}

pub struct NativeShortcuts {
    backend: Backend,
}

impl NativeShortcuts {
    /// Construct once on GPUI's platform thread, before registering any shortcuts.
    pub fn new(notify: impl Fn(Arc<str>, bool) + Send + Sync + 'static) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if uses_portal() {
            return Ok(Self {
                backend: Backend::Portal(portal::PortalBackend::new(notify)?),
            });
        }
        let manager = GlobalHotKeyManager::new().map_err(native_error)?;
        if NATIVE_HANDLER_INSTALLED.swap(true, Ordering::AcqRel) {
            return Err(ServiceError::Unsupported(
                "Native global shortcut event handler is already installed".into(),
            ));
        }
        let routes = Arc::new(Mutex::new(HashMap::<u32, Arc<str>>::new()));
        let events = routes.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            let id = events
                .lock()
                .ok()
                .and_then(|routes| routes.get(&event.id).cloned());
            if let Some(id) = id {
                notify(id, event.state == HotKeyState::Pressed);
            }
        }));
        Ok(Self {
            backend: Backend::HotKey(HotKeyBackend {
                manager,
                routes,
                active: HashMap::new(),
            }),
        })
    }

    /// Replaces the active shortcut bindings. On Wayland, `force` retries even if the same
    /// binding set was previously declined or already bound.
    pub fn replace_with_outcome(
        &mut self,
        bindings: &[Shortcut],
        force: bool,
    ) -> Result<ReplaceOutcome> {
        match &mut self.backend {
            Backend::HotKey(backend) => {
                let _ = force;
                backend.replace(bindings)?;
                Ok(ReplaceOutcome::Applied { confirmed: None })
            }
            #[cfg(target_os = "linux")]
            Backend::Portal(backend) => backend.replace(bindings, force),
        }
    }

    /// Takes the asynchronous portal outcome stream when backed by the Wayland portal.
    pub fn take_portal_outcomes(&mut self) -> Option<UnboundedReceiver<PortalBindingOutcome>> {
        match &mut self.backend {
            Backend::HotKey(_) => None,
            #[cfg(target_os = "linux")]
            Backend::Portal(backend) => backend.take_outcomes(),
        }
    }

    pub fn uses_portal(&self) -> bool {
        match &self.backend {
            Backend::HotKey(_) => false,
            #[cfg(target_os = "linux")]
            Backend::Portal(_) => true,
        }
    }
}

fn native_error(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

impl HotKeyBackend {
    fn replace(&mut self, bindings: &[Shortcut]) -> Result<()> {
        let mut desired = HashMap::new();
        for binding in bindings {
            let hotkey = HotKey::from_str(&binding.accelerator).map_err(native_error)?;
            if desired
                .insert(hotkey.id(), (hotkey, binding.id.clone()))
                .is_some()
            {
                return Err(ServiceError::Failed(
                    "Accelerators resolve to the same native shortcut".into(),
                ));
            }
        }
        let mut routes = self.routes.lock().map_err(native_error)?;
        let mut added = Vec::new();
        for (id, (hotkey, name)) in &desired {
            if self.active.contains_key(id) {
                continue;
            }
            if let Err(error) = self.manager.register(*hotkey) {
                let mut errors = vec![error.to_string()];
                for hotkey in added {
                    match self.manager.unregister(hotkey) {
                        Ok(()) => {
                            self.active.remove(&hotkey.id());
                            routes.remove(&hotkey.id());
                        }
                        Err(error) => errors.push(format!("Shortcut rollback failed: {error}")),
                    }
                }
                return Err(native_error(errors.join("; ")));
            }
            self.active.insert(*id, *hotkey);
            routes.insert(*id, name.clone());
            added.push(*hotkey);
        }
        let removed: Vec<_> = self
            .active
            .iter()
            .filter(|(id, _)| !desired.contains_key(id))
            .map(|(_, hotkey)| *hotkey)
            .collect();
        for hotkey in removed {
            self.manager.unregister(hotkey).map_err(native_error)?;
            self.active.remove(&hotkey.id());
            routes.remove(&hotkey.id());
        }
        for (id, (_, name)) in desired {
            routes.insert(id, name);
        }
        Ok(())
    }
}

impl Drop for HotKeyBackend {
    fn drop(&mut self) {
        for hotkey in self.active.values() {
            if let Err(error) = self.manager.unregister(*hotkey) {
                tracing::error!(%error, "Native shortcut unregistration failed");
            }
        }
        if let Ok(mut routes) = self.routes.lock() {
            routes.clear();
        }
    }
}

impl ShortcutAdapter for NativeShortcuts {
    fn replace(&mut self, bindings: &[Shortcut]) -> Result<()> {
        self.replace_with_outcome(bindings, false).map(|_| ())
    }
}

#[cfg(any(target_os = "linux", test))]
mod portal {
    use std::{
        collections::HashSet,
        future::Future,
        pin::Pin,
        str::FromStr,
        sync::{Arc, Condvar, Mutex},
        thread::JoinHandle,
        time::Duration,
    };

    use desktop_runtime::{Result, ServiceError};
    use futures::{
        FutureExt, Stream, StreamExt,
        channel::{mpsc, oneshot},
        pin_mut, select_biased,
    };
    use global_hotkey::hotkey::HotKey;

    use super::{
        BoundShortcut, PortalBindingOutcome, ReplaceOutcome, Shortcut, has_bound_trigger,
        is_record_shortcut_id, native_error, portal_trigger,
    };

    pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
    pub(super) type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + 'a>>;

    #[derive(Clone, Copy)]
    pub(super) struct PortalTimeouts {
        pub(super) handshake: Duration,
        pub(super) bind: Duration,
        pub(super) close: Duration,
    }

    impl PortalTimeouts {
        #[cfg(target_os = "linux")]
        pub(super) const DEFAULT: Self = Self {
            handshake: Duration::from_secs(3),
            bind: Duration::from_secs(45),
            close: Duration::from_secs(2),
        };
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct PortalBinding {
        pub(super) id: Arc<str>,
        pub(super) description: &'static str,
        pub(super) trigger: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum PortalSignal {
        Activated {
            session_path: String,
            shortcut_id: Arc<str>,
        },
        Deactivated {
            session_path: String,
            shortcut_id: Arc<str>,
        },
        ShortcutsChanged {
            session_path: String,
            shortcuts: Vec<BoundShortcut>,
        },
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum BindError {
        Declined(String),
        Failed(String),
    }

    pub(super) trait PortalSession {
        fn path(&self) -> &str;
        fn receive_closed(
            &self,
        ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, ()>, String>>;
        fn close(self) -> BoxFuture<'static, ()>;
    }

    pub(super) trait PortalClient: Sized {
        type Session: PortalSession;

        fn receive_signals(
            &self,
        ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, PortalSignal>, String>>;
        fn create_session(&self) -> BoxFuture<'_, std::result::Result<Self::Session, String>>;
        fn bind_shortcuts<'a>(
            &'a self,
            session: &'a Self::Session,
            bindings: &'a [PortalBinding],
        ) -> BoxFuture<'a, std::result::Result<Vec<BoundShortcut>, BindError>>;
    }

    struct ReplaceRequest {
        request_id: u64,
        desired: Vec<PortalBinding>,
    }

    enum Command {
        Replace(ReplaceRequest),
        Shutdown,
    }

    struct LiveBindings {
        bindings: Vec<PortalBinding>,
        confirmed: Vec<BoundShortcut>,
    }

    struct PendingRequest {
        request_id: u64,
        bindings: Vec<PortalBinding>,
    }

    struct DeclinedRequest {
        bindings: Vec<PortalBinding>,
        message: String,
    }

    #[derive(Default)]
    struct PortalState {
        next_request_id: u64,
        live: Option<LiveBindings>,
        pending: Option<PendingRequest>,
        declined: Option<DeclinedRequest>,
    }

    pub(super) struct PortalBackend {
        sender: mpsc::UnboundedSender<Command>,
        state: Arc<Mutex<PortalState>>,
        outcomes: Option<mpsc::UnboundedReceiver<PortalBindingOutcome>>,
        worker: Option<JoinHandle<()>>,
    }

    fn description_for(id: &str) -> &'static str {
        match id {
            id if is_record_shortcut_id(id) => "Start or stop Anarlog recording",
            "dictation" => "Dictate with Anarlog",
            id if id.starts_with("dictation-trigger-") => "Dictate with Anarlog",
            "dictation-cancel" | "dictation-cancel-modified" => "Cancel Anarlog dictation",
            _ => "Anarlog global shortcut",
        }
    }

    struct CancelTimer(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for CancelTimer {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.0.1.notify_all();
        }
    }

    /// Runs `future` with a timeout without requiring a Tokio runtime (keeps `ashpd`/`zbus` on
    /// `async-io` so Linux AccessKit/atspi workers remain healthy).
    async fn with_timeout<T>(duration: Duration, future: impl Future<Output = T>) -> Option<T> {
        let (tx, rx) = oneshot::channel::<()>();
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let _cancel = CancelTimer(signal.clone());
        let _ = std::thread::Builder::new()
            .name("wayland-portal-timeout".into())
            .spawn(move || {
                let (lock, cvar) = &*signal;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = cvar
                    .wait_timeout_while(guard, duration, |cancelled| !*cancelled)
                    .unwrap_or_else(|e| e.into_inner());
                if !*guard {
                    let _ = tx.send(());
                }
            });
        let future = future.fuse();
        let timer = rx.fuse();
        pin_mut!(future, timer);
        select_biased! {
            value = future => Some(value),
            _ = timer => None,
        }
    }

    impl PortalBackend {
        #[cfg(target_os = "linux")]
        pub(super) fn new(notify: impl Fn(Arc<str>, bool) + Send + Sync + 'static) -> Result<Self> {
            Self::with_client(
                || Box::pin(ashpd_client::connect()),
                PortalTimeouts::DEFAULT,
                notify,
            )
        }

        pub(super) fn with_client<C, F>(
            connect: F,
            timeouts: PortalTimeouts,
            notify: impl Fn(Arc<str>, bool) + Send + Sync + 'static,
        ) -> Result<Self>
        where
            C: PortalClient + 'static,
            F: FnOnce() -> BoxFuture<'static, Result<C>> + Send + 'static,
        {
            let (sender, receiver) = mpsc::unbounded();
            let (outcome_tx, outcome_rx) = mpsc::unbounded();
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
            let state = Arc::new(Mutex::new(PortalState::default()));
            let worker_state = state.clone();
            let worker = std::thread::Builder::new()
                .name("wayland-global-shortcuts".into())
                .spawn(move || {
                    futures::executor::block_on(run_worker(
                        connect,
                        timeouts,
                        receiver,
                        ready_tx,
                        worker_state,
                        outcome_tx,
                        Arc::new(notify),
                    ));
                })
                .map_err(native_error)?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    sender,
                    state,
                    outcomes: Some(outcome_rx),
                    worker: Some(worker),
                }),
                Ok(Err(error)) => {
                    let _ = worker.join();
                    Err(error)
                }
                Err(_) => {
                    let _ = worker.join();
                    Err(ServiceError::Unsupported(
                        "Wayland Global Shortcuts portal worker stopped during startup".into(),
                    ))
                }
            }
        }

        pub(super) fn take_outcomes(
            &mut self,
        ) -> Option<mpsc::UnboundedReceiver<PortalBindingOutcome>> {
            self.outcomes.take()
        }

        pub(super) fn replace(
            &mut self,
            bindings: &[Shortcut],
            force: bool,
        ) -> Result<ReplaceOutcome> {
            let mut seen_hotkeys = HashSet::new();
            let mut desired = Vec::with_capacity(bindings.len());
            for binding in bindings {
                let hotkey = HotKey::from_str(&binding.accelerator).map_err(native_error)?;
                if !seen_hotkeys.insert(hotkey.id()) {
                    return Err(ServiceError::Failed(
                        "Accelerators resolve to the same native shortcut".into(),
                    ));
                }
                let trigger = portal_trigger(hotkey)?;
                desired.push(PortalBinding {
                    id: binding.id.clone(),
                    description: description_for(&binding.id),
                    trigger,
                });
            }

            let request_id = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !force {
                    if let Some(pending) = &state.pending
                        && pending.bindings == desired
                    {
                        return Ok(ReplaceOutcome::Pending {
                            request_id: pending.request_id,
                        });
                    }
                    if state.pending.is_none() {
                        if desired.is_empty() && state.live.is_none() {
                            state.declined = None;
                            return Ok(ReplaceOutcome::Applied {
                                confirmed: Some(Vec::new()),
                            });
                        }
                        if let Some(live) = &state.live
                            && live.bindings == desired
                        {
                            return Ok(ReplaceOutcome::Applied {
                                confirmed: Some(live.confirmed.clone()),
                            });
                        }
                        if let Some(declined) = &state.declined
                            && declined.bindings == desired
                        {
                            return Ok(ReplaceOutcome::Declined {
                                message: declined.message.clone(),
                            });
                        }
                    }
                }
                state.next_request_id += 1;
                let request_id = state.next_request_id;
                state.pending = Some(PendingRequest {
                    request_id,
                    bindings: desired.clone(),
                });
                state.declined = None;
                request_id
            };

            if self
                .sender
                .unbounded_send(Command::Replace(ReplaceRequest {
                    request_id,
                    desired,
                }))
                .is_err()
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    state.pending = None;
                }
                return Err(ServiceError::Failed(
                    "Wayland Global Shortcuts portal worker stopped".into(),
                ));
            }
            Ok(ReplaceOutcome::Pending { request_id })
        }
    }

    impl Drop for PortalBackend {
        fn drop(&mut self) {
            let _ = self.sender.unbounded_send(Command::Shutdown);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn release_all(
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
    ) {
        for id in down.drain() {
            notify(id, false);
        }
    }

    async fn close_bounded<S: PortalSession>(session: S, timeout: Duration) {
        if with_timeout(timeout, session.close()).await.is_none() {
            tracing::warn!("Wayland global shortcuts session close timed out");
        }
    }

    async fn next_signal(
        signals: &mut Option<BoxStream<'static, PortalSignal>>,
    ) -> Option<PortalSignal> {
        match signals {
            Some(stream) => stream.next().await,
            None => futures::future::pending().await,
        }
    }

    async fn next_closed(closed: &mut Option<BoxStream<'static, ()>>) {
        match closed {
            Some(stream) => {
                let _ = stream.next().await;
            }
            None => futures::future::pending::<()>().await,
        }
    }

    fn handle_signal(
        signal: PortalSignal,
        active_path: Option<&str>,
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
        state: &Arc<Mutex<PortalState>>,
        outcomes: &mpsc::UnboundedSender<PortalBindingOutcome>,
    ) {
        match signal {
            PortalSignal::Activated {
                session_path,
                shortcut_id,
            } => {
                if active_path != Some(session_path.as_str()) {
                    return;
                }
                down.insert(shortcut_id.clone());
                notify(shortcut_id, true);
            }
            PortalSignal::Deactivated {
                session_path,
                shortcut_id,
            } => {
                if active_path != Some(session_path.as_str()) {
                    return;
                }
                down.remove(&shortcut_id);
                notify(shortcut_id, false);
            }
            PortalSignal::ShortcutsChanged {
                session_path,
                shortcuts,
            } => {
                if active_path != Some(session_path.as_str()) {
                    return;
                }
                if let Ok(mut guard) = state.lock()
                    && let Some(live) = &mut guard.live
                {
                    live.confirmed = shortcuts.clone();
                }
                let _ = outcomes.unbounded_send(PortalBindingOutcome::Changed { shortcuts });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn close_active_session<S: PortalSession>(
        active_session: &mut Option<S>,
        active_closed: &mut Option<BoxStream<'static, ()>>,
        active_bindings: &mut Vec<PortalBinding>,
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
        state: &Arc<Mutex<PortalState>>,
        close_timeout: Duration,
    ) -> bool {
        *active_closed = None;
        active_bindings.clear();
        let old = active_session.take();
        release_all(down, notify);
        if let Some(session) = old {
            close_bounded(session, close_timeout).await;
        }
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .take()
            .is_some()
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_active_loss<S: PortalSession>(
        active_session: &mut Option<S>,
        active_closed: &mut Option<BoxStream<'static, ()>>,
        active_bindings: &mut Vec<PortalBinding>,
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
        state: &Arc<Mutex<PortalState>>,
        outcomes: &mpsc::UnboundedSender<PortalBindingOutcome>,
        close_timeout: Duration,
    ) {
        let had_live = close_active_session(
            active_session,
            active_closed,
            active_bindings,
            down,
            notify,
            state,
            close_timeout,
        )
        .await;
        if had_live {
            let _ = outcomes.unbounded_send(PortalBindingOutcome::SessionClosed);
        }
    }

    enum WaitResult<T> {
        Ready(T),
        TimedOut,
        Superseded(ReplaceRequest),
        Shutdown,
    }

    #[allow(clippy::too_many_arguments)]
    async fn await_while_serving<S, T>(
        future: impl Future<Output = T>,
        timeout: Duration,
        close_timeout: Duration,
        commands: &mut futures::stream::Fuse<mpsc::UnboundedReceiver<Command>>,
        signals: &mut Option<BoxStream<'static, PortalSignal>>,
        active_session: &mut Option<S>,
        active_closed: &mut Option<BoxStream<'static, ()>>,
        active_bindings: &mut Vec<PortalBinding>,
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
        state: &Arc<Mutex<PortalState>>,
        outcomes: &mpsc::UnboundedSender<PortalBindingOutcome>,
    ) -> WaitResult<T>
    where
        S: PortalSession,
    {
        enum PollEvent<T> {
            Command(Option<Command>),
            Work(Option<T>),
            Signal(Option<PortalSignal>),
            ActiveClosed,
        }

        let work = with_timeout(timeout, future).fuse();
        pin_mut!(work);
        loop {
            let event = {
                let signal = next_signal(signals).fuse();
                let closed = next_closed(active_closed).fuse();
                pin_mut!(signal, closed);
                select_biased! {
                    cmd = commands.next() => PollEvent::Command(cmd),
                    result = work => PollEvent::Work(result),
                    sig = signal => PollEvent::Signal(sig),
                    _ = closed => PollEvent::ActiveClosed,
                }
            };
            match event {
                PollEvent::Command(Some(Command::Replace(next))) => {
                    return WaitResult::Superseded(next);
                }
                PollEvent::Command(Some(Command::Shutdown) | None) => {
                    return WaitResult::Shutdown;
                }
                PollEvent::Work(Some(value)) => return WaitResult::Ready(value),
                PollEvent::Work(None) => return WaitResult::TimedOut,
                PollEvent::Signal(Some(sig)) => {
                    handle_signal(
                        sig,
                        active_session.as_ref().map(PortalSession::path),
                        down,
                        notify,
                        state,
                        outcomes,
                    );
                }
                PollEvent::Signal(None) => {
                    *signals = None;
                    handle_active_loss(
                        active_session,
                        active_closed,
                        active_bindings,
                        down,
                        notify,
                        state,
                        outcomes,
                        close_timeout,
                    )
                    .await;
                }
                PollEvent::ActiveClosed => {
                    tracing::info!("Wayland global shortcuts portal session closed");
                    handle_active_loss(
                        active_session,
                        active_closed,
                        active_bindings,
                        down,
                        notify,
                        state,
                        outcomes,
                        close_timeout,
                    )
                    .await;
                }
            }
        }
    }

    fn finish_failed(
        state: &Arc<Mutex<PortalState>>,
        outcomes: &mpsc::UnboundedSender<PortalBindingOutcome>,
        request_id: u64,
        message: String,
        session_closed: bool,
    ) {
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .pending
                .as_ref()
                .is_some_and(|pending| pending.request_id == request_id)
            {
                guard.pending = None;
            }
            guard.declined = None;
        }
        let _ = outcomes.unbounded_send(PortalBindingOutcome::Failed {
            request_id,
            message,
            session_closed,
        });
    }

    fn is_dictation_shortcut_id(id: &str) -> bool {
        id == "dictation" || id.starts_with("dictation-trigger-")
    }

    fn shortcut_role(id: &str) -> &str {
        if is_dictation_shortcut_id(id) {
            "dictation-trigger"
        } else if is_record_shortcut_id(id) {
            "record-trigger"
        } else {
            id
        }
    }

    fn request_removes_active(
        active_bindings: &[PortalBinding],
        desired: &[PortalBinding],
    ) -> bool {
        let desired_roles: HashSet<&str> = desired
            .iter()
            .map(|b| shortcut_role(b.id.as_ref()))
            .collect();
        active_bindings
            .iter()
            .any(|binding| !desired_roles.contains(shortcut_role(binding.id.as_ref())))
    }

    #[allow(clippy::too_many_arguments)]
    async fn close_active_if_removed<S: PortalSession>(
        active_session: &mut Option<S>,
        active_closed: &mut Option<BoxStream<'static, ()>>,
        active_bindings: &mut Vec<PortalBinding>,
        desired: &[PortalBinding],
        down: &mut HashSet<Arc<str>>,
        notify: &Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
        state: &Arc<Mutex<PortalState>>,
        close_timeout: Duration,
    ) -> bool {
        if !request_removes_active(active_bindings, desired) {
            return false;
        }
        close_active_session(
            active_session,
            active_closed,
            active_bindings,
            down,
            notify,
            state,
            close_timeout,
        )
        .await
    }

    async fn run_worker<C, F>(
        connect: F,
        timeouts: PortalTimeouts,
        commands: mpsc::UnboundedReceiver<Command>,
        ready: std::sync::mpsc::SyncSender<Result<()>>,
        state: Arc<Mutex<PortalState>>,
        outcomes: mpsc::UnboundedSender<PortalBindingOutcome>,
        notify: Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
    ) where
        C: PortalClient,
        F: FnOnce() -> BoxFuture<'static, Result<C>>,
    {
        let portal = match with_timeout(timeouts.handshake, connect()).await {
            Some(Ok(portal)) => portal,
            Some(Err(error)) => {
                let _ = ready.send(Err(error));
                return;
            }
            None => {
                let _ = ready.send(Err(ServiceError::Unsupported(
                    "Timed out connecting to the Wayland Global Shortcuts portal".into(),
                )));
                return;
            }
        };
        let initial_signals = match with_timeout(timeouts.handshake, portal.receive_signals()).await
        {
            Some(Ok(stream)) => stream,
            Some(Err(error)) => {
                let _ = ready.send(Err(ServiceError::Unsupported(
                    format!("Could not subscribe to Wayland Global Shortcuts signals: {error}")
                        .into(),
                )));
                return;
            }
            None => {
                let _ = ready.send(Err(ServiceError::Unsupported(
                    "Timed out subscribing to Wayland Global Shortcuts signals".into(),
                )));
                return;
            }
        };
        let _ = ready.send(Ok(()));

        let mut commands = commands.fuse();
        let mut signals: Option<BoxStream<'static, PortalSignal>> = Some(initial_signals);
        let mut active_session: Option<C::Session> = None;
        let mut active_closed: Option<BoxStream<'static, ()>> = None;
        let mut active_bindings: Vec<PortalBinding> = Vec::new();
        let mut down = HashSet::<Arc<str>>::new();
        let mut pending_cmd: Option<ReplaceRequest> = None;

        enum IdleEvent {
            Command(Option<Command>),
            Signal(Option<PortalSignal>),
            ActiveClosed,
        }

        loop {
            let req = match pending_cmd.take() {
                Some(req) => req,
                None => {
                    let event = {
                        let signal = next_signal(&mut signals).fuse();
                        let closed = next_closed(&mut active_closed).fuse();
                        pin_mut!(signal, closed);
                        select_biased! {
                            cmd = commands.next() => IdleEvent::Command(cmd),
                            sig = signal => IdleEvent::Signal(sig),
                            _ = closed => IdleEvent::ActiveClosed,
                        }
                    };
                    match event {
                        IdleEvent::Command(Some(Command::Replace(req))) => req,
                        IdleEvent::Command(Some(Command::Shutdown) | None) => break,
                        IdleEvent::Signal(Some(sig)) => {
                            handle_signal(
                                sig,
                                active_session.as_ref().map(PortalSession::path),
                                &mut down,
                                &notify,
                                &state,
                                &outcomes,
                            );
                            continue;
                        }
                        IdleEvent::Signal(None) => {
                            signals = None;
                            handle_active_loss(
                                &mut active_session,
                                &mut active_closed,
                                &mut active_bindings,
                                &mut down,
                                &notify,
                                &state,
                                &outcomes,
                                timeouts.close,
                            )
                            .await;
                            continue;
                        }
                        IdleEvent::ActiveClosed => {
                            tracing::info!("Wayland global shortcuts portal session closed");
                            handle_active_loss(
                                &mut active_session,
                                &mut active_closed,
                                &mut active_bindings,
                                &mut down,
                                &notify,
                                &state,
                                &outcomes,
                                timeouts.close,
                            )
                            .await;
                            continue;
                        }
                    }
                }
            };

            if req.desired.is_empty() {
                close_active_session(
                    &mut active_session,
                    &mut active_closed,
                    &mut active_bindings,
                    &mut down,
                    &notify,
                    &state,
                    timeouts.close,
                )
                .await;
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    if guard
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.request_id == req.request_id)
                    {
                        guard.pending = None;
                    }
                    guard.declined = None;
                }
                let _ = outcomes.unbounded_send(PortalBindingOutcome::Bound {
                    request_id: req.request_id,
                    shortcuts: Vec::new(),
                });
                continue;
            }

            if signals.is_none() {
                match await_while_serving(
                    portal.receive_signals(),
                    timeouts.handshake,
                    timeouts.close,
                    &mut commands,
                    &mut signals,
                    &mut active_session,
                    &mut active_closed,
                    &mut active_bindings,
                    &mut down,
                    &notify,
                    &state,
                    &outcomes,
                )
                .await
                {
                    WaitResult::Ready(Ok(stream)) => signals = Some(stream),
                    WaitResult::Ready(Err(error)) => {
                        tracing::warn!(%error, "Wayland global shortcuts signal subscription failed");
                        let session_closed = close_active_if_removed(
                            &mut active_session,
                            &mut active_closed,
                            &mut active_bindings,
                            &req.desired,
                            &mut down,
                            &notify,
                            &state,
                            timeouts.close,
                        )
                        .await;
                        finish_failed(
                            &state,
                            &outcomes,
                            req.request_id,
                            format!("Could not listen for global shortcuts: {error}"),
                            session_closed,
                        );
                        continue;
                    }
                    WaitResult::TimedOut => {
                        tracing::warn!("Wayland global shortcuts signal subscription timed out");
                        let session_closed = close_active_if_removed(
                            &mut active_session,
                            &mut active_closed,
                            &mut active_bindings,
                            &req.desired,
                            &mut down,
                            &notify,
                            &state,
                            timeouts.close,
                        )
                        .await;
                        finish_failed(
                            &state,
                            &outcomes,
                            req.request_id,
                            "Timed out subscribing to desktop global shortcut events.".into(),
                            session_closed,
                        );
                        continue;
                    }
                    WaitResult::Superseded(next) => {
                        pending_cmd = Some(next);
                        continue;
                    }
                    WaitResult::Shutdown => break,
                }
            }

            let new_session = match await_while_serving(
                portal.create_session(),
                timeouts.handshake,
                timeouts.close,
                &mut commands,
                &mut signals,
                &mut active_session,
                &mut active_closed,
                &mut active_bindings,
                &mut down,
                &notify,
                &state,
                &outcomes,
            )
            .await
            {
                WaitResult::Ready(Ok(session)) => session,
                WaitResult::Ready(Err(error)) => {
                    tracing::warn!(%error, "Wayland global shortcuts session creation failed");
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(
                        &state,
                        &outcomes,
                        req.request_id,
                        format!("Could not create desktop shortcut session: {error}"),
                        session_closed,
                    );
                    continue;
                }
                WaitResult::TimedOut => {
                    tracing::warn!("Wayland global shortcuts session creation timed out");
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(
                        &state,
                        &outcomes,
                        req.request_id,
                        "Timed out creating a desktop global shortcut session.".into(),
                        session_closed,
                    );
                    continue;
                }
                WaitResult::Superseded(next) => {
                    pending_cmd = Some(next);
                    continue;
                }
                WaitResult::Shutdown => break,
            };

            let new_closed = match await_while_serving(
                new_session.receive_closed(),
                timeouts.handshake,
                timeouts.close,
                &mut commands,
                &mut signals,
                &mut active_session,
                &mut active_closed,
                &mut active_bindings,
                &mut down,
                &notify,
                &state,
                &outcomes,
            )
            .await
            {
                WaitResult::Ready(Ok(closed)) => closed,
                WaitResult::Ready(Err(error)) => {
                    tracing::warn!(%error, "Could not watch Wayland global shortcuts session close");
                    close_bounded(new_session, timeouts.close).await;
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(
                        &state,
                        &outcomes,
                        req.request_id,
                        format!("Could not watch desktop shortcut session: {error}"),
                        session_closed,
                    );
                    continue;
                }
                WaitResult::TimedOut => {
                    tracing::warn!("Timed out watching Wayland global shortcuts session close");
                    close_bounded(new_session, timeouts.close).await;
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(
                        &state,
                        &outcomes,
                        req.request_id,
                        "Timed out subscribing to desktop shortcut session closure.".into(),
                        session_closed,
                    );
                    continue;
                }
                WaitResult::Superseded(next) => {
                    close_bounded(new_session, timeouts.close).await;
                    pending_cmd = Some(next);
                    continue;
                }
                WaitResult::Shutdown => {
                    close_bounded(new_session, timeouts.close).await;
                    break;
                }
            };

            // Keep any previously bound session live while waiting for desktop approval so
            // existing shortcuts (such as `record`) stay usable during the prompt.
            let bind_outcome = await_while_serving(
                portal.bind_shortcuts(&new_session, &req.desired),
                timeouts.bind,
                timeouts.close,
                &mut commands,
                &mut signals,
                &mut active_session,
                &mut active_closed,
                &mut active_bindings,
                &mut down,
                &notify,
                &state,
                &outcomes,
            )
            .await;

            match bind_outcome {
                WaitResult::Ready(Ok(confirmed)) => {
                    let requested_record_id = req
                        .desired
                        .iter()
                        .find(|binding| is_record_shortcut_id(&binding.id))
                        .map(|binding| binding.id.as_ref());
                    let requested_dictation_id = req
                        .desired
                        .iter()
                        .find(|binding| is_dictation_shortcut_id(&binding.id))
                        .map(|binding| binding.id.as_ref());
                    let (dropped_record, dropped_dictation) = if active_session.is_some() {
                        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        let live_confirmed =
                            guard.live.as_ref().map(|live| live.confirmed.as_slice());
                        let dropped = |requested: Option<&str>| {
                            requested.is_some_and(|id| {
                                live_confirmed.is_some_and(|live| has_bound_trigger(live, id))
                                    && !has_bound_trigger(&confirmed, id)
                            })
                        };
                        (
                            dropped(requested_record_id),
                            dropped(requested_dictation_id),
                        )
                    } else {
                        (false, false)
                    };
                    if dropped_record || dropped_dictation {
                        let (kind, message) = match (dropped_record, dropped_dictation) {
                            (true, true) => (
                                "record and dictation",
                                "Your desktop did not keep your active global shortcuts bound. Retry setup and approve all shortcuts in the system prompt.",
                            ),
                            (true, false) => (
                                "record",
                                "Your desktop did not keep the meeting recording shortcut active. Retry setup and approve all shortcuts in the system prompt.",
                            ),
                            (false, true) => (
                                "dictation",
                                "Your desktop did not keep the dictation shortcut active. Retry setup and approve all shortcuts in the system prompt.",
                            ),
                            (false, false) => unreachable!(),
                        };
                        tracing::warn!(
                            "Wayland global shortcuts replacement omitted active `{kind}` binding"
                        );
                        close_bounded(new_session, timeouts.close).await;
                        let session_closed = close_active_if_removed(
                            &mut active_session,
                            &mut active_closed,
                            &mut active_bindings,
                            &req.desired,
                            &mut down,
                            &notify,
                            &state,
                            timeouts.close,
                        )
                        .await;
                        finish_failed(
                            &state,
                            &outcomes,
                            req.request_id,
                            message.into(),
                            session_closed,
                        );
                        continue;
                    }
                    release_all(&mut down, &notify);
                    let old_session = active_session.replace(new_session);
                    active_closed = Some(new_closed);
                    active_bindings = req.desired.clone();
                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.live = Some(LiveBindings {
                            bindings: req.desired,
                            confirmed: confirmed.clone(),
                        });
                        if guard
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.request_id == req.request_id)
                        {
                            guard.pending = None;
                        }
                        guard.declined = None;
                    }
                    let _ = outcomes.unbounded_send(PortalBindingOutcome::Bound {
                        request_id: req.request_id,
                        shortcuts: confirmed,
                    });
                    if let Some(old_session) = old_session {
                        close_bounded(old_session, timeouts.close).await;
                    }
                }
                WaitResult::Ready(Err(BindError::Declined(message))) => {
                    tracing::info!("Wayland global shortcuts prompt was declined");
                    close_bounded(new_session, timeouts.close).await;
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if guard
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.request_id == req.request_id)
                        {
                            guard.pending = None;
                            guard.declined = Some(DeclinedRequest {
                                bindings: req.desired,
                                message: message.clone(),
                            });
                        }
                    }
                    let _ = outcomes.unbounded_send(PortalBindingOutcome::Declined {
                        request_id: req.request_id,
                        message,
                        session_closed,
                    });
                }
                WaitResult::Ready(Err(BindError::Failed(message))) => {
                    tracing::warn!(%message, "Wayland global shortcuts bind failed");
                    close_bounded(new_session, timeouts.close).await;
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(&state, &outcomes, req.request_id, message, session_closed);
                }
                WaitResult::TimedOut => {
                    tracing::warn!(
                        "Wayland global shortcuts bind timed out waiting for desktop approval"
                    );
                    close_bounded(new_session, timeouts.close).await;
                    let session_closed = close_active_if_removed(
                        &mut active_session,
                        &mut active_closed,
                        &mut active_bindings,
                        &req.desired,
                        &mut down,
                        &notify,
                        &state,
                        timeouts.close,
                    )
                    .await;
                    finish_failed(
                        &state,
                        &outcomes,
                        req.request_id,
                        "Shortcut setup timed out. Retry setup and approve your desktop's shortcut prompt.".into(),
                        session_closed,
                    );
                }
                WaitResult::Superseded(next) => {
                    close_bounded(new_session, timeouts.close).await;
                    pending_cmd = Some(next);
                }
                WaitResult::Shutdown => {
                    close_bounded(new_session, timeouts.close).await;
                    break;
                }
            }
        }

        release_all(&mut down, &notify);
        if let Some(session) = active_session.take() {
            close_bounded(session, timeouts.close).await;
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) mod ashpd_client {
        use ashpd::desktop::{
            ResponseError, Session,
            global_shortcuts::{
                Activated, Deactivated, GlobalShortcuts, NewShortcut, ShortcutsChanged,
            },
        };
        use desktop_runtime::{Result, ServiceError};
        use futures::StreamExt;

        use super::{
            BindError, BoundShortcut, BoxFuture, BoxStream, PortalBinding, PortalClient,
            PortalSession, PortalSignal,
        };

        pub(super) struct AshpdClient(GlobalShortcuts<'static>);

        pub(super) struct AshpdSession {
            session: Session<'static, GlobalShortcuts<'static>>,
            connection: ashpd::zbus::Connection,
            path: String,
        }

        pub(super) async fn connect() -> Result<AshpdClient> {
            let portal = GlobalShortcuts::new().await.map_err(|error| {
                ServiceError::Unsupported(
                    format!(
                        "This Wayland desktop does not provide the Global Shortcuts portal: {error}"
                    )
                    .into(),
                )
            })?;
            Ok(AshpdClient(portal))
        }

        pub(in super::super) fn parse_portal_signal(
            msg: ashpd::zbus::Message,
        ) -> Option<PortalSignal> {
            let header = msg.header();
            match header.member().map(|member| member.as_str()) {
                Some("Activated") => {
                    let event = msg.body().deserialize::<Activated>().ok()?;
                    Some(PortalSignal::Activated {
                        session_path: event.session_handle().as_str().to_owned(),
                        shortcut_id: event.shortcut_id().into(),
                    })
                }
                Some("Deactivated") => {
                    let event = msg.body().deserialize::<Deactivated>().ok()?;
                    Some(PortalSignal::Deactivated {
                        session_path: event.session_handle().as_str().to_owned(),
                        shortcut_id: event.shortcut_id().into(),
                    })
                }
                Some("ShortcutsChanged") => {
                    let event = msg.body().deserialize::<ShortcutsChanged>().ok()?;
                    Some(PortalSignal::ShortcutsChanged {
                        session_path: event.session_handle().as_str().to_owned(),
                        shortcuts: event
                            .shortcuts()
                            .iter()
                            .map(|shortcut| BoundShortcut {
                                id: shortcut.id().into(),
                                trigger_description: shortcut.trigger_description().to_owned(),
                            })
                            .collect(),
                    })
                }
                _ => None,
            }
        }

        fn classify_bind_error(error: ashpd::Error) -> BindError {
            if matches!(
                error,
                ashpd::Error::Response(ResponseError::Cancelled)
                    | ashpd::Error::Portal(ashpd::PortalError::Cancelled(_))
            ) {
                BindError::Declined(
                    "Shortcut approval was declined. Retry setup and approve your desktop's shortcut prompt.".into(),
                )
            } else {
                BindError::Failed(format!("Wayland global shortcut setup failed: {error}"))
            }
        }

        impl PortalSession for AshpdSession {
            fn path(&self) -> &str {
                &self.path
            }

            fn receive_closed(
                &self,
            ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, ()>, String>> {
                Box::pin(async move {
                    let proxy = ashpd::zbus::proxy::Builder::<ashpd::zbus::Proxy<'_>>::new(
                        &self.connection,
                    )
                    .destination("org.freedesktop.portal.Desktop")
                    .map_err(|error| error.to_string())?
                    .path(self.path.as_str())
                    .map_err(|error| error.to_string())?
                    .interface("org.freedesktop.portal.Session")
                    .map_err(|error| error.to_string())?
                    .cache_properties(ashpd::zbus::proxy::CacheProperties::No)
                    .build()
                    .await
                    .map_err(|error| error.to_string())?;
                    let stream = proxy
                        .receive_signal("Closed")
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(Box::pin(stream.map(|_| ())) as BoxStream<'static, ()>)
                })
            }

            fn close(self) -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    let _ = self.session.close().await;
                })
            }
        }

        impl PortalClient for AshpdClient {
            type Session = AshpdSession;

            fn receive_signals(
                &self,
            ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, PortalSignal>, String>>
            {
                Box::pin(async move {
                    let stream = self
                        .0
                        .receive_all_signals()
                        .await
                        .map_err(|error| error.to_string())?;
                    let mapped =
                        stream.filter_map(|msg| futures::future::ready(parse_portal_signal(msg)));
                    Ok(Box::pin(mapped) as BoxStream<'static, PortalSignal>)
                })
            }

            fn create_session(&self) -> BoxFuture<'_, std::result::Result<Self::Session, String>> {
                Box::pin(async move {
                    let session = self
                        .0
                        .create_session()
                        .await
                        .map_err(|error| error.to_string())?;
                    let path: String = serde_json::to_value(&session)
                        .and_then(serde_json::from_value)
                        .map_err(|error| error.to_string())?;
                    Ok(AshpdSession {
                        session,
                        connection: self.0.connection().clone(),
                        path,
                    })
                })
            }

            fn bind_shortcuts<'a>(
                &'a self,
                session: &'a Self::Session,
                bindings: &'a [PortalBinding],
            ) -> BoxFuture<'a, std::result::Result<Vec<BoundShortcut>, BindError>> {
                Box::pin(async move {
                    let shortcuts: Vec<NewShortcut> = bindings
                        .iter()
                        .map(|binding| {
                            NewShortcut::new(binding.id.as_ref(), binding.description)
                                .preferred_trigger(binding.trigger.as_str())
                        })
                        .collect();
                    let request = self
                        .0
                        .bind_shortcuts(&session.session, &shortcuts, None)
                        .await
                        .map_err(classify_bind_error)?;
                    let response = request.response().map_err(classify_bind_error)?;
                    Ok(response
                        .shortcuts()
                        .iter()
                        .map(|shortcut| BoundShortcut {
                            id: shortcut.id().into(),
                            trigger_description: shortcut.trigger_description().to_owned(),
                        })
                        .collect())
                })
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub id: Arc<str>,
    pub accelerator: Arc<str>,
    pub active_during_capture_only: bool,
}

pub trait ShortcutAdapter {
    fn replace(&mut self, bindings: &[Shortcut]) -> Result<()>;
}

pub struct Shortcuts<A> {
    adapter: A,
    configured: Vec<Shortcut>,
}

impl<A: ShortcutAdapter> Shortcuts<A> {
    pub fn new(adapter: A) -> Self {
        Self {
            adapter,
            configured: Vec::new(),
        }
    }

    pub fn configure(&mut self, bindings: Vec<Shortcut>, capturing: bool) -> Result<()> {
        let mut ids = HashSet::new();
        let mut accelerators = HashSet::new();
        if bindings.len() > 32
            || bindings.iter().any(|binding| {
                binding.id.is_empty()
                    || binding.accelerator.is_empty()
                    || !ids.insert(binding.id.clone())
                    || !accelerators.insert(binding.accelerator.clone())
            })
        {
            return Err(ServiceError::Failed(
                "Invalid or duplicate global shortcuts".into(),
            ));
        }
        let active: Vec<_> = bindings
            .iter()
            .filter(|binding| capturing || !binding.active_during_capture_only)
            .cloned()
            .collect();
        self.adapter.replace(&active)?;
        self.configured = bindings;
        Ok(())
    }

    pub fn set_capturing(&mut self, capturing: bool) -> Result<()> {
        self.configure(self.configured.clone(), capturing)
    }
}

pub struct UnavailableShortcuts;

impl ShortcutAdapter for UnavailableShortcuts {
    fn replace(&mut self, _: &[Shortcut]) -> Result<()> {
        Err(ServiceError::Unsupported("Native global shortcuts require registration and a Wayland portal adapter where applicable".into()))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
        time::{Duration, Instant},
    };

    use futures::channel::{mpsc, oneshot};

    use super::*;
    use portal::{
        BindError, BoxFuture, BoxStream, PortalBackend, PortalBinding, PortalClient, PortalSession,
        PortalSignal, PortalTimeouts,
    };

    #[derive(Default)]
    struct Host(Vec<Shortcut>);
    impl ShortcutAdapter for Host {
        fn replace(&mut self, bindings: &[Shortcut]) -> Result<()> {
            self.0 = bindings.to_vec();
            Ok(())
        }
    }

    #[test]
    fn capture_cancellation_binding_follows_activity_and_invalid_updates_preserve_config() {
        let mut shortcuts = Shortcuts::new(Host::default());
        let bindings = vec![
            Shortcut {
                id: "start".into(),
                accelerator: "Alt+KeyN".into(),
                active_during_capture_only: false,
            },
            Shortcut {
                id: "cancel".into(),
                accelerator: "Escape".into(),
                active_during_capture_only: true,
            },
        ];
        for binding in &bindings {
            assert!(HotKey::from_str(&binding.accelerator).is_ok());
        }
        shortcuts.configure(bindings.clone(), false).unwrap();
        assert_eq!(shortcuts.adapter.0.len(), 1);
        shortcuts.set_capturing(true).unwrap();
        assert_eq!(shortcuts.adapter.0.len(), 2);
        assert!(
            shortcuts
                .configure(vec![bindings[0].clone(), bindings[0].clone()], true)
                .is_err()
        );
        assert_eq!(shortcuts.configured.len(), 2);
        shortcuts.set_capturing(false).unwrap();
        assert_eq!(shortcuts.adapter.0.len(), 1);
    }

    #[test]
    fn wayland_portal_trigger_translates_xdg_keysyms_and_rejects_unsupported_keys() {
        use global_hotkey::hotkey::{Code, Modifiers};

        for (key, expected) in [
            (Code::Space, "space"),
            (Code::PageUp, "Prior"),
            (Code::PageDown, "Next"),
            (Code::CapsLock, "Caps_Lock"),
            (Code::ContextMenu, "Menu"),
            (Code::NumLock, "Num_Lock"),
            (Code::PrintScreen, "Print"),
            (Code::ScrollLock, "Scroll_Lock"),
            (Code::IntlBackslash, "backslash"),
            (Code::IntlYen, "yen"),
            (Code::NumpadComma, "KP_Separator"),
            (Code::NumpadEqual, "KP_Equal"),
            (Code::KeyD, "D"),
            (Code::Digit1, "1"),
            (Code::F12, "F12"),
            (Code::Numpad5, "KP_5"),
            (Code::ArrowLeft, "Left"),
            (Code::Escape, "Escape"),
        ] {
            assert_eq!(
                portal_trigger(HotKey::new(Some(Modifiers::CONTROL), key)).unwrap(),
                format!("CTRL+{expected}")
            );
        }
        assert_eq!(
            portal_trigger(HotKey::from_str("Control+Alt+Escape").unwrap()).unwrap(),
            "CTRL+ALT+Escape"
        );
        assert_eq!(
            portal_trigger(HotKey::from_str("Super+Shift+KeyR").unwrap()).unwrap(),
            "SHIFT+LOGO+R"
        );
        assert!(portal_trigger(HotKey::new(Some(Modifiers::CONTROL), Code::Unidentified)).is_err());
    }

    type BindAction = Box<
        dyn FnOnce(
                String,
                Vec<PortalBinding>,
            )
                -> BoxFuture<'static, std::result::Result<Vec<BoundShortcut>, BindError>>
            + Send,
    >;

    struct FakeSession {
        path: String,
        closed_rx: Mutex<Option<mpsc::UnboundedReceiver<()>>>,
        hang_close: bool,
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    impl PortalSession for FakeSession {
        fn path(&self) -> &str {
            &self.path
        }

        fn receive_closed(
            &self,
        ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, ()>, String>> {
            let rx = self.closed_rx.lock().unwrap().take();
            Box::pin(async move {
                Ok(Box::pin(rx.expect("receive_closed called once")) as BoxStream<'static, ()>)
            })
        }

        fn close(self) -> BoxFuture<'static, ()> {
            self.closed_sessions.lock().unwrap().push(self.path);
            if self.hang_close {
                Box::pin(futures::future::pending())
            } else {
                Box::pin(async {})
            }
        }
    }

    type SessionQueue =
        Arc<Mutex<VecDeque<std::result::Result<(mpsc::UnboundedReceiver<()>, bool), String>>>>;

    struct TestPortalHarness {
        signal_tx: mpsc::UnboundedSender<PortalSignal>,
        sessions: SessionQueue,
        bind_actions: Arc<Mutex<VecDeque<BindAction>>>,
        bind_calls: Arc<AtomicUsize>,
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    struct TestPortalClient {
        signal_rx: Mutex<Option<mpsc::UnboundedReceiver<PortalSignal>>>,
        next_session: AtomicUsize,
        sessions: SessionQueue,
        bind_actions: Arc<Mutex<VecDeque<BindAction>>>,
        bind_calls: Arc<AtomicUsize>,
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    impl PortalClient for TestPortalClient {
        type Session = FakeSession;

        fn receive_signals(
            &self,
        ) -> BoxFuture<'_, std::result::Result<BoxStream<'static, PortalSignal>, String>> {
            let rx = self.signal_rx.lock().unwrap().take();
            Box::pin(async move {
                Ok(Box::pin(rx.expect("receive_signals")) as BoxStream<'static, PortalSignal>)
            })
        }

        fn create_session(&self) -> BoxFuture<'_, std::result::Result<Self::Session, String>> {
            let spec = self.sessions.lock().unwrap().pop_front();
            let index = self.next_session.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            let closed_sessions = self.closed_sessions.clone();
            Box::pin(async move {
                let (closed_rx, hang_close) = match spec {
                    Some(Ok(pair)) => pair,
                    Some(Err(err)) => return Err(err),
                    None => {
                        let (_tx, rx) = mpsc::unbounded();
                        // Hold sender open by leaking? Instead keep a channel that never closes.
                        std::mem::forget(_tx);
                        (rx, false)
                    }
                };
                Ok(FakeSession {
                    path: format!("/org/freedesktop/portal/desktop/session/test/{index}"),
                    closed_rx: Mutex::new(Some(closed_rx)),
                    hang_close,
                    closed_sessions,
                })
            })
        }

        fn bind_shortcuts<'a>(
            &'a self,
            session: &'a Self::Session,
            bindings: &'a [PortalBinding],
        ) -> BoxFuture<'a, std::result::Result<Vec<BoundShortcut>, BindError>> {
            self.bind_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let path = session.path.clone();
            let desired = bindings.to_vec();
            let action = self.bind_actions.lock().unwrap().pop_front();
            Box::pin(async move {
                match action {
                    Some(action) => action(path, desired).await,
                    None => Ok(desired
                        .into_iter()
                        .map(|binding| BoundShortcut {
                            id: binding.id,
                            trigger_description: binding.trigger,
                        })
                        .collect()),
                }
            })
        }
    }

    fn test_portal(
        timeouts: PortalTimeouts,
        notify: impl Fn(Arc<str>, bool) + Send + Sync + 'static,
    ) -> (
        PortalBackend,
        mpsc::UnboundedReceiver<PortalBindingOutcome>,
        TestPortalHarness,
    ) {
        let (signal_tx, signal_rx) = mpsc::unbounded();
        let sessions = Arc::new(Mutex::new(VecDeque::new()));
        let bind_actions = Arc::new(Mutex::new(VecDeque::new()));
        let bind_calls = Arc::new(AtomicUsize::new(0));
        let closed_sessions = Arc::new(Mutex::new(Vec::new()));
        let client = TestPortalClient {
            signal_rx: Mutex::new(Some(signal_rx)),
            next_session: AtomicUsize::new(0),
            sessions: sessions.clone(),
            bind_actions: bind_actions.clone(),
            bind_calls: bind_calls.clone(),
            closed_sessions: closed_sessions.clone(),
        };
        let mut backend = PortalBackend::with_client(
            move || Box::pin(async move { Ok(client) }),
            timeouts,
            notify,
        )
        .unwrap();
        let outcomes = backend.take_outcomes().unwrap();
        (
            backend,
            outcomes,
            TestPortalHarness {
                signal_tx,
                sessions,
                bind_actions,
                bind_calls,
                closed_sessions,
            },
        )
    }

    fn recv_outcome(
        outcomes: &mut mpsc::UnboundedReceiver<PortalBindingOutcome>,
    ) -> PortalBindingOutcome {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(outcome) = outcomes.try_recv() {
                return outcome;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for portal outcome"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fast_timeouts() -> PortalTimeouts {
        PortalTimeouts {
            handshake: Duration::from_millis(200),
            bind: Duration::from_millis(200),
            close: Duration::from_millis(60),
        }
    }

    #[test]
    fn wayland_portal_delivers_buffered_activate_deactivate_activate_in_bus_order_for_hands_free() {
        let (dictation_tx, mut dictation_rx) = crate::dictation::shortcut::channel();
        let route = crate::dictation::shortcut::router(dictation_tx);
        let raw_notifications = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let raw_sink = raw_notifications.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                raw_sink.lock().unwrap().push((id.clone(), pressed));
                let _ = route(&id, pressed);
            });

        let dictation = vec![Shortcut {
            id: "dictation-trigger-CTRL-ALT-space".into(),
            accelerator: "Control+Alt+Space".into(),
            active_during_capture_only: false,
        }];
        let ReplaceOutcome::Pending { request_id } = backend.replace(&dictation, false).unwrap()
        else {
            panic!("expected pending portal request");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id: id, .. } if id == request_id
        ));

        // Buffer Activated -> Deactivated -> Activated before polling, plus a wrong-session signal.
        let session = "/org/freedesktop/portal/desktop/session/test/1".to_owned();
        let shortcut_id: Arc<str> = "dictation-trigger-CTRL-ALT-space".into();
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/wrong/session".into(),
                shortcut_id: shortcut_id.clone(),
            })
            .unwrap();
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: session.clone(),
                shortcut_id: shortcut_id.clone(),
            })
            .unwrap();
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Deactivated {
                session_path: session.clone(),
                shortcut_id: shortcut_id.clone(),
            })
            .unwrap();
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: session,
                shortcut_id: shortcut_id.clone(),
            })
            .unwrap();

        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while events.len() < 3 {
            if let Ok(event) = dictation_rx.try_recv() {
                events.push(event);
            } else {
                assert!(Instant::now() < deadline, "only received {events:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Assert on raw worker notifications BEFORE router deduplication so a missing session
        // filter would fail even though the foreign Activated shares the next shortcut ID.
        assert_eq!(
            *raw_notifications.lock().unwrap(),
            vec![
                (shortcut_id.clone(), true),
                (shortcut_id.clone(), false),
                (shortcut_id, true),
            ]
        );
        assert_eq!(
            events,
            vec![
                crate::dictation::shortcut::ShortcutEvent::Pressed,
                crate::dictation::shortcut::ShortcutEvent::Released,
                crate::dictation::shortcut::ShortcutEvent::Pressed,
            ]
        );

        // Verify the delivered order starts and then stops hands-free dictation.
        let mut controller = crate::dictation::controller::Controller::new(true);
        assert_eq!(
            controller.press(),
            Some(crate::dictation::controller::Effect::Start)
        );
        assert_eq!(controller.started(true), None);
        assert_eq!(controller.release(false), None);
        assert_eq!(
            controller.press(),
            Some(crate::dictation::controller::Effect::Finish)
        );
    }

    #[test]
    fn wayland_portal_keeps_record_live_during_pending_approval_and_recovers_after_loss() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let record = vec![Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        }];
        let with_dictation = vec![
            record[0].clone(),
            Shortcut {
                id: "dictation-trigger-CTRL-ALT-space".into(),
                accelerator: "Control+Alt+Space".into(),
                active_during_capture_only: false,
            },
        ];

        // Session 1 binds `record` and stays controllable via `closed_1_tx`.
        let (closed_1_tx, closed_1_rx) = mpsc::unbounded();
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_1_rx, false)));
        let ReplaceOutcome::Pending { request_id: r1 } = backend.replace(&record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Session 2 holds approval pending via a oneshot gate; `record` on session 1 stays usable.
        let (closed_2_tx, closed_2_rx) = mpsc::unbounded();
        let (gate_tx, gate_rx) =
            oneshot::channel::<std::result::Result<Vec<BoundShortcut>, BindError>>();
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_2_rx, false)));
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(move |_, _| {
                Box::pin(async move { gate_rx.await.unwrap() })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("expected pending");
        };

        // Press `record` on session 1 while dictation approval is still pending.
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.bind_calls.load(AtomicOrdering::SeqCst) < 2 {
            assert!(Instant::now() < deadline, "bind 2 did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/org/freedesktop/portal/desktop/session/test/1".into(),
                shortcut_id: "record".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while delivered.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "record press was not delivered during pending bind"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(delivered.lock().unwrap()[0], ("record".into(), true));

        // User declines session 2 -> Declined outcome, no auto-reprompt on same set, force retries.
        gate_tx
            .send(Err(BindError::Declined("declined by user".into())))
            .unwrap();
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Declined {
                request_id,
                session_closed: false,
                ..
            } if request_id == r2
        ));
        assert!(matches!(
            backend.replace(&with_dictation, false).unwrap(),
            ReplaceOutcome::Declined { .. }
        ));
        assert_eq!(harness.bind_calls.load(AtomicOrdering::SeqCst), 2);
        drop(closed_2_tx);

        // Session creation failure does NOT lock out resubmitting the same bindings.
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Err("portal busy".into()));
        let ReplaceOutcome::Pending { request_id: r3 } =
            backend.replace(&with_dictation, true).unwrap()
        else {
            panic!("force retry must submit");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Failed { request_id, .. } if request_id == r3
        ));
        // Bind error (non-decline) also invalidates pending so resubmitting recovers.
        let (_closed_fail_tx, closed_fail_rx) = mpsc::unbounded();
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_fail_rx, false)));
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Failed("portal error".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r3b } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("resubmit after create_session failure must not no-op");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Failed { request_id, .. } if request_id == r3b
        ));
        // Resubmitting without force recovers after bind failure.
        let (closed_3_tx, closed_3_rx) = mpsc::unbounded();
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_3_rx, false)));
        let ReplaceOutcome::Pending { request_id: r4 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("resubmit after failure must not no-op");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r4
        ));
        drop(closed_1_tx);

        // ShortcutsChanged on the live session updates confirmed bindings and notifies listeners.
        let updated = vec![BoundShortcut {
            id: "dictation-trigger-CTRL-ALT-space".into(),
            trigger_description: "Meta+F9".into(),
        }];
        harness
            .signal_tx
            .unbounded_send(PortalSignal::ShortcutsChanged {
                session_path: "/org/freedesktop/portal/desktop/session/test/5".into(),
                shortcuts: updated.clone(),
            })
            .unwrap();
        assert_eq!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Changed {
                shortcuts: updated.clone()
            }
        );
        assert_eq!(
            backend.replace(&with_dictation, false).unwrap(),
            ReplaceOutcome::Applied {
                confirmed: Some(updated)
            }
        );

        // Portal closing the live session invalidates live state so resubmitting recovers.
        closed_3_tx.unbounded_send(()).unwrap();
        assert_eq!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::SessionClosed
        );
        let (_closed_4_tx, closed_4_rx) = mpsc::unbounded();
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_4_rx, false)));
        let ReplaceOutcome::Pending { request_id: r5 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("resubmit after session close must not no-op");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r5
        ));
    }

    #[test]
    fn wayland_portal_shutdown_bounds_unresponsive_session_close() {
        let (mut backend, mut outcomes, harness) = test_portal(fast_timeouts(), |_, _| {});
        let (_closed_tx, closed_rx) = mpsc::unbounded();
        // `hang_close = true` simulates a portal that never replies to Session.Close.
        harness
            .sessions
            .lock()
            .unwrap()
            .push_back(Ok((closed_rx, true)));
        let record = vec![Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        }];
        let ReplaceOutcome::Pending { request_id } = backend.replace(&record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id: id, .. } if id == request_id
        ));

        let started = Instant::now();
        drop(backend);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Drop hung on unresponsive portal session close"
        );
    }

    #[test]
    fn wayland_portal_closes_previous_session_when_disabling_dictation_is_declined_or_fails() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let record = vec![Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        }];
        let with_dictation = vec![
            record[0].clone(),
            Shortcut {
                id: "dictation-trigger-CTRL-ALT-space".into(),
                accelerator: "Control+Alt+Space".into(),
                active_during_capture_only: false,
            },
            Shortcut {
                id: "dictation-cancel".into(),
                accelerator: "Control+Alt+Escape".into(),
                active_during_capture_only: false,
            },
        ];

        // Session 1 owns record + dictation + cancel.
        let ReplaceOutcome::Pending { request_id: r1 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Disabling dictation requests only `record`; declining session 2 must close session 1
        // so the compositor releases the disabled dictation shortcut.
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Declined("user declined".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } = backend.replace(&record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Declined {
                request_id,
                session_closed: true,
                ..
            } if request_id == r2
        ));
        {
            let closed = harness.closed_sessions.lock().unwrap();
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
                "previous session owning disabled dictation must be closed: {closed:?}"
            );
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/2".to_owned()),
                "declined replacement session must be closed: {closed:?}"
            );
        }

        // Re-enable dictation on session 3, then disable dictation and fail session 4.
        let ReplaceOutcome::Pending { request_id: r3 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r3
        ));
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Failed("portal error".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r4 } = backend.replace(&record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Failed {
                request_id,
                session_closed: true,
                ..
            } if request_id == r4
        ));
        let closed = harness.closed_sessions.lock().unwrap();
        assert!(
            closed.contains(&"/org/freedesktop/portal/desktop/session/test/3".to_owned()),
            "previous session owning disabled dictation must close on bind failure: {closed:?}"
        );
    }

    #[test]
    fn wayland_portal_preserves_record_session_when_dictation_trigger_edit_is_declined() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let record = Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        };
        let cancel = Shortcut {
            id: "dictation-cancel".into(),
            accelerator: "Control+Alt+Escape".into(),
            active_during_capture_only: false,
        };
        let initial = vec![
            record.clone(),
            Shortcut {
                id: "dictation-trigger-CTRL-ALT-space".into(),
                accelerator: "Control+Alt+Space".into(),
                active_during_capture_only: false,
            },
            cancel.clone(),
        ];
        let edited = vec![
            record,
            Shortcut {
                id: "dictation-trigger-CTRL-ALT-keyd".into(),
                accelerator: "Control+Alt+KeyD".into(),
                active_during_capture_only: false,
            },
            cancel,
        ];

        let ReplaceOutcome::Pending { request_id: r1 } = backend.replace(&initial, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Declining a dictation key change must NOT close session 1 (which still owns `record`).
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Declined("user declined".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } = backend.replace(&edited, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Declined {
                request_id,
                session_closed: false,
                ..
            } if request_id == r2
        ));
        {
            let closed = harness.closed_sessions.lock().unwrap();
            assert!(
                !closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
                "editing dictation trigger must preserve working session on decline: {closed:?}"
            );
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/2".to_owned()),
                "declined replacement session must be closed: {closed:?}"
            );
        }

        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/org/freedesktop/portal/desktop/session/test/1".into(),
                shortcut_id: "record".into(),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if delivered
                .lock()
                .unwrap()
                .iter()
                .any(|(id, pressed)| id.as_ref() == "record" && *pressed)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "record shortcut stopped delivering events after declined dictation edit: {:?}",
            delivered.lock().unwrap()
        );
    }

    #[test]
    fn wayland_portal_keeps_working_record_session_when_replacement_omits_record() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let record = vec![Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        }];
        let with_dictation = vec![
            record[0].clone(),
            Shortcut {
                id: "dictation-trigger-CTRL-ALT-space".into(),
                accelerator: "Control+Alt+Space".into(),
                active_during_capture_only: false,
            },
        ];

        // Session 1 binds `record`.
        let ReplaceOutcome::Pending { request_id: r1 } = backend.replace(&record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Session 2 responds with only dictation (omitting `record`): must close session 2,
        // keep session 1 alive, and report Failed.
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async {
                    Ok(vec![BoundShortcut {
                        id: "dictation-trigger-CTRL-ALT-space".into(),
                        trigger_description: "Meta+Shift+D".into(),
                    }])
                })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Failed { request_id, .. } if request_id == r2
        ));
        {
            let closed = harness.closed_sessions.lock().unwrap();
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/2".to_owned()),
                "incomplete replacement session must be closed: {closed:?}"
            );
            assert!(
                !closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
                "working record session must remain open: {closed:?}"
            );
        }

        // `record` on session 1 is still active and delivers events.
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/org/freedesktop/portal/desktop/session/test/1".into(),
                shortcut_id: "record".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while delivered.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "record event was not delivered on preserved session 1"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(delivered.lock().unwrap()[0], ("record".into(), true));

        // A complete replacement binding both `record` and dictation activates normally and retires
        // session 1.
        let ReplaceOutcome::Pending { request_id: r3 } =
            backend.replace(&with_dictation, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r3
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !harness
            .closed_sessions
            .lock()
            .unwrap()
            .contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned())
        {
            assert!(
                Instant::now() < deadline,
                "old session 1 was not retired after complete replacement"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn wayland_portal_keeps_working_dictation_session_when_replacement_omits_dictation() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let dictation_shortcut = Shortcut {
            id: "dictation-trigger-CTRL-ALT-space".into(),
            accelerator: "Control+Alt+Space".into(),
            active_during_capture_only: false,
        };
        let cancel_shortcut = Shortcut {
            id: "dictation-cancel".into(),
            accelerator: "Control+Alt+Escape".into(),
            active_during_capture_only: false,
        };
        let record_shortcut = Shortcut {
            id: "record-trigger-CTRL-ALT-R".into(),
            accelerator: "Control+Alt+KeyR".into(),
            active_during_capture_only: false,
        };
        let dictation_only = vec![dictation_shortcut.clone(), cancel_shortcut.clone()];
        let with_record = vec![
            record_shortcut.clone(),
            dictation_shortcut.clone(),
            cancel_shortcut,
        ];

        // Session 1 binds dictation + cancel.
        let ReplaceOutcome::Pending { request_id: r1 } =
            backend.replace(&dictation_only, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Session 2 adds recording, but portal responds with only recording (omitting the
        // unchanged dictation trigger): must reject, keep session 1 open, and report Failed.
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async {
                    Ok(vec![BoundShortcut {
                        id: "record-trigger-CTRL-ALT-R".into(),
                        trigger_description: "Ctrl+Alt+R".into(),
                    }])
                })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } =
            backend.replace(&with_record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Failed {
                request_id,
                session_closed: false,
                ..
            } if request_id == r2
        ));
        {
            let closed = harness.closed_sessions.lock().unwrap();
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/2".to_owned()),
                "incomplete replacement session must be closed: {closed:?}"
            );
            assert!(
                !closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
                "working dictation session must remain open: {closed:?}"
            );
        }

        // Dictation on session 1 is still active and delivers events.
        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/org/freedesktop/portal/desktop/session/test/1".into(),
                shortcut_id: "dictation-trigger-CTRL-ALT-space".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while delivered.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "dictation event was not delivered on preserved session 1"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            delivered.lock().unwrap()[0],
            ("dictation-trigger-CTRL-ALT-space".into(), true)
        );

        // A complete replacement confirming both triggers activates and retires session 1.
        let ReplaceOutcome::Pending { request_id: r3 } =
            backend.replace(&with_record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r3
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !harness
            .closed_sessions
            .lock()
            .unwrap()
            .contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned())
        {
            assert!(
                Instant::now() < deadline,
                "old session 1 was not retired after complete replacement"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Explicitly removing dictation must succeed without requiring the removed dictation ID.
        let ReplaceOutcome::Pending { request_id: r4 } =
            backend.replace(&[record_shortcut], false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r4
        ));
    }

    #[test]
    fn wayland_portal_preserves_dictation_on_recording_rebind_decline_and_closes_on_clear() {
        let delivered = Arc::new(Mutex::new(Vec::<(Arc<str>, bool)>::new()));
        let sink = delivered.clone();
        let (mut backend, mut outcomes, harness) =
            test_portal(fast_timeouts(), move |id, pressed| {
                sink.lock().unwrap().push((id, pressed));
            });

        let dictation_shortcut = Shortcut {
            id: "dictation-trigger-CTRL-ALT-space".into(),
            accelerator: "Control+Alt+Space".into(),
            active_during_capture_only: false,
        };
        let cancel_shortcut = Shortcut {
            id: "dictation-cancel".into(),
            accelerator: "Control+Alt+Escape".into(),
            active_during_capture_only: false,
        };
        let initial = vec![
            Shortcut {
                id: "record-trigger-CTRL-ALT-R".into(),
                accelerator: "Control+Alt+KeyR".into(),
                active_during_capture_only: false,
            },
            dictation_shortcut.clone(),
            cancel_shortcut.clone(),
        ];
        let rebound_record = vec![
            Shortcut {
                id: "record-trigger-CTRL-ALT-M".into(),
                accelerator: "Control+Alt+KeyM".into(),
                active_during_capture_only: false,
            },
            dictation_shortcut.clone(),
            cancel_shortcut.clone(),
        ];
        let dictation_only = vec![dictation_shortcut, cancel_shortcut];

        // Session 1 binds recording + dictation + cancel.
        let ReplaceOutcome::Pending { request_id: r1 } = backend.replace(&initial, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Bound { request_id, .. } if request_id == r1
        ));

        // Declining a recording trigger rebind must preserve session 1 so dictation stays live.
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Declined("user declined".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r2 } =
            backend.replace(&rebound_record, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Declined {
                request_id,
                session_closed: false,
                ..
            } if request_id == r2
        ));
        {
            let closed = harness.closed_sessions.lock().unwrap();
            assert!(
                !closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
                "rebind decline must keep session 1 alive for dictation: {closed:?}"
            );
            assert!(
                closed.contains(&"/org/freedesktop/portal/desktop/session/test/2".to_owned()),
                "declined replacement session must be closed: {closed:?}"
            );
        }

        harness
            .signal_tx
            .unbounded_send(PortalSignal::Activated {
                session_path: "/org/freedesktop/portal/desktop/session/test/1".into(),
                shortcut_id: "dictation-trigger-CTRL-ALT-space".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while delivered.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "dictation stopped delivering after declined recording rebind"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            delivered.lock().unwrap()[0],
            ("dictation-trigger-CTRL-ALT-space".into(), true)
        );

        // Clearing recording and declining the dictation-only replacement must close session 1
        // to release the cleared recording key and signal `session_closed: true` to controllers.
        harness
            .bind_actions
            .lock()
            .unwrap()
            .push_back(Box::new(|_, _| {
                Box::pin(async { Err(BindError::Declined("user declined".into())) })
            }));
        let ReplaceOutcome::Pending { request_id: r3 } =
            backend.replace(&dictation_only, false).unwrap()
        else {
            panic!("expected pending");
        };
        assert!(matches!(
            recv_outcome(&mut outcomes),
            PortalBindingOutcome::Declined {
                request_id,
                session_closed: true,
                ..
            } if request_id == r3
        ));
        let closed = harness.closed_sessions.lock().unwrap();
        assert!(
            closed.contains(&"/org/freedesktop/portal/desktop/session/test/1".to_owned()),
            "clearing recording on decline must close session 1 to release the key: {closed:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_portal_signal_decodes_dbus_activated_deactivated_and_shortcuts_changed_messages() {
        use std::collections::HashMap;

        use ashpd::zbus::zvariant::{ObjectPath, Value};

        let session_path = "/org/freedesktop/portal/desktop/session/1_42/u1";
        let obj = ObjectPath::try_from(session_path).unwrap();
        let empty_opts = HashMap::<&str, Value<'_>>::new();

        let activated = ashpd::zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "Activated",
        )
        .unwrap()
        .build(&(
            obj.clone(),
            "dictation-trigger-CTRL-ALT-space",
            1234u64,
            &empty_opts,
        ))
        .unwrap();
        assert_eq!(
            portal::ashpd_client::parse_portal_signal(activated),
            Some(PortalSignal::Activated {
                session_path: session_path.into(),
                shortcut_id: "dictation-trigger-CTRL-ALT-space".into(),
            })
        );

        let deactivated = ashpd::zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "Deactivated",
        )
        .unwrap()
        .build(&(
            obj.clone(),
            "dictation-trigger-CTRL-ALT-space",
            1235u64,
            &empty_opts,
        ))
        .unwrap();
        assert_eq!(
            portal::ashpd_client::parse_portal_signal(deactivated),
            Some(PortalSignal::Deactivated {
                session_path: session_path.into(),
                shortcut_id: "dictation-trigger-CTRL-ALT-space".into(),
            })
        );

        let mut shortcut_info = HashMap::<&str, Value<'_>>::new();
        shortcut_info.insert("description", Value::from("Dictate with Anarlog"));
        shortcut_info.insert("trigger_description", Value::from("Ctrl+Alt+Space"));
        let changed = ashpd::zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "ShortcutsChanged",
        )
        .unwrap()
        .build(&(
            obj,
            vec![("dictation-trigger-CTRL-ALT-space", shortcut_info)],
        ))
        .unwrap();
        assert_eq!(
            portal::ashpd_client::parse_portal_signal(changed),
            Some(PortalSignal::ShortcutsChanged {
                session_path: session_path.into(),
                shortcuts: vec![BoundShortcut {
                    id: "dictation-trigger-CTRL-ALT-space".into(),
                    trigger_description: "Ctrl+Alt+Space".into(),
                }],
            })
        );

        let unrelated = ashpd::zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "UnknownSignal",
        )
        .unwrap()
        .build(&("ignored",))
        .unwrap();
        assert_eq!(portal::ashpd_client::parse_portal_signal(unrelated), None);

        let malformed = ashpd::zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "Activated",
        )
        .unwrap()
        .build(&("wrong-body-type",))
        .unwrap();
        assert_eq!(portal::ashpd_client::parse_portal_signal(malformed), None);
    }
}
