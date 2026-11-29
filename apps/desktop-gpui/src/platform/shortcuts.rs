use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use desktop_runtime::{Result, ServiceError};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};

static NATIVE_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Whether this session uses the Wayland XDG GlobalShortcuts portal rather than `global-hotkey`.
pub fn uses_portal() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Translates a `global_hotkey::hotkey::HotKey` into XDG GlobalShortcuts portal trigger syntax
/// (matching `plugins/shortcut/src/global/trigger.rs`).
#[cfg(any(target_os = "linux", test))]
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
        match &mut self.backend {
            Backend::HotKey(backend) => backend.replace(bindings),
            #[cfg(target_os = "linux")]
            Backend::Portal(backend) => backend.replace(bindings),
        }
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use std::{
        collections::HashSet,
        future::Future,
        str::FromStr,
        sync::{Arc, Condvar, Mutex},
        thread::JoinHandle,
        time::Duration,
    };

    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use desktop_runtime::{Result, ServiceError};
    use futures::{
        FutureExt, StreamExt,
        channel::{mpsc, oneshot},
        pin_mut, select_biased,
    };
    use global_hotkey::hotkey::HotKey;

    use super::{Shortcut, native_error, portal_trigger};

    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
    const BIND_TIMEOUT: Duration = Duration::from_secs(45);

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct PortalBinding {
        id: Arc<str>,
        description: &'static str,
        trigger: String,
    }

    enum Command {
        Replace(Vec<PortalBinding>),
        Shutdown,
    }

    pub(super) struct PortalBackend {
        sender: mpsc::UnboundedSender<Command>,
        bound: Vec<PortalBinding>,
        worker: Option<JoinHandle<()>>,
    }

    fn description_for(id: &str) -> &'static str {
        match id {
            "record" => "Start or stop Anarlog recording",
            "dictation" => "Dictate with Anarlog",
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
        pub(super) fn new(notify: impl Fn(Arc<str>, bool) + Send + Sync + 'static) -> Result<Self> {
            let (sender, receiver) = mpsc::unbounded();
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
            let worker = std::thread::Builder::new()
                .name("wayland-global-shortcuts".into())
                .spawn(move || {
                    futures::executor::block_on(run_worker(receiver, ready_tx, Arc::new(notify)));
                })
                .map_err(native_error)?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    sender,
                    bound: Vec::new(),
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

        pub(super) fn replace(&mut self, bindings: &[Shortcut]) -> Result<()> {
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
            if desired == self.bound {
                return Ok(());
            }
            self.sender
                .unbounded_send(Command::Replace(desired.clone()))
                .map_err(|_| {
                    ServiceError::Failed("Wayland Global Shortcuts portal worker stopped".into())
                })?;
            self.bound = desired;
            Ok(())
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

    async fn run_worker(
        commands: mpsc::UnboundedReceiver<Command>,
        ready: std::sync::mpsc::SyncSender<Result<()>>,
        notify: Arc<dyn Fn(Arc<str>, bool) + Send + Sync>,
    ) {
        let portal = match with_timeout(HANDSHAKE_TIMEOUT, GlobalShortcuts::new()).await {
            Some(Ok(portal)) => portal,
            Some(Err(error)) => {
                let _ = ready.send(Err(ServiceError::Unsupported(
                    format!(
                        "This Wayland desktop does not provide the Global Shortcuts portal: {error}"
                    )
                    .into(),
                )));
                return;
            }
            None => {
                let _ = ready.send(Err(ServiceError::Unsupported(
                    "Timed out connecting to the Wayland Global Shortcuts portal".into(),
                )));
                return;
            }
        };
        let _ = ready.send(Ok(()));

        let mut commands = commands.fuse();
        let mut pending: Option<Vec<PortalBinding>> = None;
        let mut down = HashSet::<Arc<str>>::new();

        loop {
            let desired = match pending.take() {
                Some(desired) => desired,
                None => match commands.next().await {
                    Some(Command::Replace(desired)) => desired,
                    Some(Command::Shutdown) | None => break,
                },
            };
            release_all(&mut down, &notify);
            if desired.is_empty() {
                continue;
            }

            let session = match with_timeout(HANDSHAKE_TIMEOUT, portal.create_session()).await {
                Some(Ok(session)) => session,
                Some(Err(error)) => {
                    tracing::warn!(%error, "Wayland global shortcuts session creation failed");
                    continue;
                }
                None => {
                    tracing::warn!("Wayland global shortcuts session creation timed out");
                    continue;
                }
            };
            let session_path: String = match serde_json::to_value(&session)
                .and_then(serde_json::from_value::<String>)
            {
                Ok(path) => path,
                Err(error) => {
                    tracing::warn!(%error, "Could not inspect Wayland global shortcuts session path");
                    let _ = session.close().await;
                    continue;
                }
            };

            let (activated, deactivated, closed) = match (
                portal.receive_activated().await,
                portal.receive_deactivated().await,
                session.receive_closed().await,
            ) {
                (Ok(activated), Ok(deactivated), Ok(closed)) => (activated, deactivated, closed),
                (a, d, c) => {
                    tracing::warn!(
                        activated_ok = a.is_ok(),
                        deactivated_ok = d.is_ok(),
                        closed_ok = c.is_ok(),
                        "Could not subscribe to Wayland global shortcuts portal signals"
                    );
                    let _ = session.close().await;
                    continue;
                }
            };

            let shortcuts: Vec<NewShortcut> = desired
                .iter()
                .map(|binding| {
                    NewShortcut::new(binding.id.as_ref(), binding.description)
                        .preferred_trigger(binding.trigger.as_str())
                })
                .collect();

            // Wait for bind_shortcuts while still accepting a newer Replace or Shutdown command so
            // startup/settings updates supersede an in-flight portal prompt immediately.
            enum BindOutcome {
                Bound(Option<std::result::Result<(), ashpd::Error>>),
                Command(Option<Command>),
            }
            let outcome = {
                let bind = with_timeout(BIND_TIMEOUT, async {
                    portal
                        .bind_shortcuts(&session, &shortcuts, None)
                        .await?
                        .response()
                        .map(|_| ())
                })
                .fuse();
                pin_mut!(bind);
                select_biased! {
                    cmd = commands.next() => BindOutcome::Command(cmd),
                    result = bind => BindOutcome::Bound(result),
                }
            };
            match outcome {
                BindOutcome::Command(Some(Command::Replace(next))) => {
                    let _ = session.close().await;
                    pending = Some(next);
                    continue;
                }
                BindOutcome::Command(Some(Command::Shutdown) | None) => {
                    let _ = session.close().await;
                    break;
                }
                BindOutcome::Bound(Some(Ok(()))) => {}
                BindOutcome::Bound(Some(Err(error))) => {
                    tracing::warn!(%error, "Wayland global shortcuts bind failed");
                    let _ = session.close().await;
                    continue;
                }
                BindOutcome::Bound(None) => {
                    tracing::warn!(
                        "Wayland global shortcuts bind timed out waiting for desktop approval"
                    );
                    let _ = session.close().await;
                    continue;
                }
            }

            let activated = activated.fuse();
            let deactivated = deactivated.fuse();
            let closed = closed.fuse();
            pin_mut!(activated, deactivated, closed);

            let mut shutdown = false;
            loop {
                select_biased! {
                    cmd = commands.next() => {
                        match cmd {
                            Some(Command::Replace(next)) => pending = Some(next),
                            Some(Command::Shutdown) | None => shutdown = true,
                        }
                        break;
                    }
                    _ = closed.next() => {
                        tracing::info!("Wayland global shortcuts portal session closed");
                        break;
                    }
                    event = activated.next() => {
                        let Some(event) = event else { break; };
                        if event.session_handle().as_str() != session_path {
                            continue;
                        }
                        let id: Arc<str> = event.shortcut_id().into();
                        down.insert(id.clone());
                        notify(id, true);
                    }
                    event = deactivated.next() => {
                        let Some(event) = event else { break; };
                        if event.session_handle().as_str() != session_path {
                            continue;
                        }
                        let id: Arc<str> = event.shortcut_id().into();
                        down.remove(&id);
                        notify(id, false);
                    }
                }
            }
            release_all(&mut down, &notify);
            let _ = session.close().await;
            if shutdown {
                break;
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
    use super::*;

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
}
