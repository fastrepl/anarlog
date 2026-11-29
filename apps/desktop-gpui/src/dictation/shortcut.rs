//! The dictation shortcut, as shipping's `plugins/shortcut` registers it: an accelerator such
//! as `Control+Alt+Space` through the shared global-hotkey registration, or on macOS the Fn /
//! Right Command keys through the native event tap (`crates/shortcut-macos`). Escape (and the
//! shortcut's modifiers with Escape) cancel only while a dictation is active.

use std::{
    cell::RefCell,
    rc::Rc,
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use desktop_runtime::{Result, ServiceError};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use global_hotkey::hotkey::{Code, HotKey};

use crate::platform::shortcuts::{
    BoundShortcut, NativeShortcuts, PortalBindingOutcome, ReplaceOutcome, Shortcut, portal_trigger,
    uses_portal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutEvent {
    Pressed,
    Released,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigureOutcome {
    /// Shortcut is active immediately (native backend or already confirmed by the Wayland portal).
    Ready {
        assigned: Option<String>,
        cancel_assigned: Option<String>,
    },
    /// Wayland portal approval is pending for `request_id` expecting `binding_id`.
    Pending {
        request_id: u64,
        binding_id: Arc<str>,
    },
    /// Wayland portal session is live, but `binding_id` has no assigned trigger.
    Unbound { binding_id: Arc<str> },
    /// User previously declined this binding set; do not auto-reprompt until retried or edited.
    Declined { message: String },
}

/// The OS side of the shortcut; tests use a recording fake.
pub trait Shortcuts {
    fn configure(&mut self, shortcut: Option<&str>, force: bool) -> Result<ConfigureOutcome>;
    fn set_active(&mut self, active: bool) -> Result<()>;
    /// Temporarily pauses dictation (e.g. during a meeting or shortcut capture).
    /// Native backends unregister the hotkey; Wayland portal keeps approved bindings and
    /// suppresses dictation events in the router.
    fn set_suspended(&mut self, suspended: bool) -> Result<()> {
        let _ = suspended;
        Ok(())
    }
    /// Updates whether the Wayland portal currently has a confirmed dictation binding.
    fn set_portal_confirmed(&mut self, confirmed: bool) {
        let _ = confirmed;
    }
    /// Updates whether the Wayland portal currently has a confirmed `dictation-cancel` binding.
    fn set_portal_cancel_confirmed(&mut self, confirmed: bool) {
        let _ = confirmed;
    }
    fn uses_portal(&self) -> bool {
        false
    }
}

const SHORTCUT_ID: &str = "dictation";
const PORTAL_SHORTCUT_PREFIX: &str = "dictation-trigger-";
pub(crate) const CANCEL_ID: &str = "dictation-cancel";
const MODIFIED_CANCEL_ID: &str = "dictation-cancel-modified";

fn is_dictation_id(id: &str) -> bool {
    id == SHORTCUT_ID || id.starts_with(PORTAL_SHORTCUT_PREFIX)
}

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

/// Keys only the macOS event tap can observe.
fn native_only(shortcut: &str) -> bool {
    cfg!(target_os = "macos") && matches!(shortcut, "Fn" | "RightCommand")
}

fn parse(shortcut: &str) -> Result<HotKey> {
    let key = HotKey::from_str(shortcut)
        .map_err(|error| failed(format!("Invalid dictation shortcut: {error}")))?;
    if key.mods.is_empty() {
        return Err(failed(
            "Choose a shortcut with Control, Alt, Shift, or Command.",
        ));
    }
    if key.key == Code::Escape {
        return Err(failed(
            "Escape is reserved for cancelling dictation. Choose another key.",
        ));
    }
    Ok(key)
}

/// Shipping's `validate` command, without registering anything.
pub fn validate(shortcut: &str) -> Result<()> {
    if native_only(shortcut) {
        return Ok(());
    }
    let key = parse(shortcut)?;
    if uses_portal() {
        portal_trigger(key)?;
    }
    Ok(())
}

/// Distinct Wayland portal shortcut ID scoped to the canonical requested trigger so editing the
/// shortcut in settings asks Plasma to approve the new key instead of silently reusing an older
/// saved trigger under a fixed ID.
pub(crate) fn portal_dictation_id(shortcut: &str) -> Result<String> {
    let trigger = portal_trigger(parse(shortcut)?)?;
    Ok(format!(
        "{PORTAL_SHORTCUT_PREFIX}{}",
        trigger.replace('+', "-")
    ))
}

/// Extracts the non-empty portal-assigned trigger description for `binding_id`, if any.
pub(crate) fn assigned_trigger(shortcuts: &[BoundShortcut], binding_id: &str) -> Option<String> {
    shortcuts
        .iter()
        .find(|shortcut| shortcut.id.as_ref() == binding_id)
        .map(|shortcut| shortcut.trigger_description.trim())
        .filter(|trigger| !trigger.is_empty())
        .map(str::to_owned)
}

/// The global bindings while dictation is armed; cancel keys only while it is active.
fn bindings(shortcut: Option<&str>, active: bool) -> Vec<Shortcut> {
    let binding = |id: &str, accelerator: String| Shortcut {
        id: id.into(),
        accelerator: accelerator.into(),
        active_during_capture_only: false,
    };
    let mut bindings = Vec::new();
    let registered = shortcut.filter(|shortcut| !native_only(shortcut));
    if let Some(shortcut) = registered {
        bindings.push(binding(SHORTCUT_ID, shortcut.into()));
    }
    if active {
        bindings.push(binding(CANCEL_ID, "Escape".into()));
        if let Some((modifiers, _)) = registered.and_then(|shortcut| shortcut.rsplit_once('+')) {
            bindings.push(binding(MODIFIED_CANCEL_ID, format!("{modifiers}+Escape")));
        }
    }
    bindings
}

/// Wayland's GlobalShortcuts portal binds cancel up front (`CTRL+ALT+Escape`, matching shipping)
/// instead of re-prompting the compositor on every dictation press/release.
fn portal_bindings(shortcut: Option<&str>) -> Result<Vec<Shortcut>> {
    let Some(shortcut) = shortcut.filter(|shortcut| !native_only(shortcut)) else {
        return Ok(Vec::new());
    };
    let id = portal_dictation_id(shortcut)?;
    Ok(vec![
        Shortcut {
            id: id.into(),
            accelerator: shortcut.into(),
            active_during_capture_only: false,
        },
        Shortcut {
            id: CANCEL_ID.into(),
            accelerator: "Control+Alt+Escape".into(),
            active_during_capture_only: false,
        },
    ])
}

/// Routes the shared global-hotkey handler's dictation events; `false` for other shortcuts.
/// Repeated presses and releases are dropped, like shipping's `down.swap`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn router(sender: UnboundedSender<ShortcutEvent>) -> impl Fn(&str, bool) -> bool + Send + Sync {
    router_with_gates(sender, None, None)
}

/// Like [`router`], optionally suppressing Wayland portal dictation and cancel events through
/// shared gates. Only Wayland portal routes supply gates (storing the exact confirmed portal
/// dictation ID so stale Plasma-saved triggers cannot fire, while keeping approved portal bindings
/// registered across idle periods and temporary meeting disarms); native `global-hotkey` routes
/// pass `None` and stay controlled purely by OS registration.
pub fn router_with_gates(
    sender: UnboundedSender<ShortcutEvent>,
    armed_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    cancel_gate: Option<Arc<AtomicBool>>,
) -> impl Fn(&str, bool) -> bool + Send + Sync {
    let down = AtomicBool::new(false);
    move |id, pressed| {
        let event = match id {
            id if is_dictation_id(id) => {
                if id.starts_with(PORTAL_SHORTCUT_PREFIX)
                    && let Some(armed) = &armed_gate
                {
                    let active = armed.lock().unwrap_or_else(|e| e.into_inner());
                    if active.as_deref() != Some(id) {
                        if active.is_none() && !pressed {
                            down.store(false, Ordering::SeqCst);
                        }
                        return true;
                    }
                }
                if down.swap(pressed, Ordering::SeqCst) == pressed {
                    return true;
                }
                if pressed {
                    ShortcutEvent::Pressed
                } else {
                    ShortcutEvent::Released
                }
            }
            CANCEL_ID | MODIFIED_CANCEL_ID if pressed => {
                if let Some(cancel_active) = &cancel_gate
                    && !cancel_active.load(Ordering::SeqCst)
                {
                    return true;
                }
                ShortcutEvent::Cancelled
            }
            CANCEL_ID | MODIFIED_CANCEL_ID => return true,
            _ => return false,
        };
        let _ = sender.unbounded_send(event);
        true
    }
}

pub fn channel() -> (
    UnboundedSender<ShortcutEvent>,
    UnboundedReceiver<ShortcutEvent>,
) {
    unbounded()
}

/// The application's native shortcut registration, handed to dictation once at startup.
pub struct NativeHotkeys {
    pub shortcuts: Rc<RefCell<NativeShortcuts>>,
    /// The application's own bindings, kept when dictation changes its keys.
    pub base: Vec<Shortcut>,
    pub sender: UnboundedSender<ShortcutEvent>,
    pub events: UnboundedReceiver<ShortcutEvent>,
    pub portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
    pub armed_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    pub cancel_active: Option<Arc<AtomicBool>>,
    pub dictation_configured: Option<Arc<AtomicBool>>,
}

impl gpui::Global for NativeHotkeys {}

pub struct NativePort {
    shortcuts: Rc<RefCell<NativeShortcuts>>,
    base: Vec<Shortcut>,
    // Only the macOS modifier-key listener sends through it; elsewhere it keeps the channel open.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    sender: UnboundedSender<ShortcutEvent>,
    portal_mode: bool,
    portal_confirmed: bool,
    portal_cancel_confirmed: bool,
    armed_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    cancel_active: Option<Arc<AtomicBool>>,
    dictation_configured: Option<Arc<AtomicBool>>,
    shortcut: Option<String>,
    suspended: bool,
    active: bool,
    #[cfg(target_os = "macos")]
    listener: Option<anlg_shortcut_macos::Listener>,
}

impl NativePort {
    pub fn new(
        hotkeys: NativeHotkeys,
    ) -> (
        Self,
        UnboundedReceiver<ShortcutEvent>,
        Option<UnboundedReceiver<PortalBindingOutcome>>,
    ) {
        let portal_mode = hotkeys.portal_outcomes.is_some();
        (
            Self {
                shortcuts: hotkeys.shortcuts,
                base: hotkeys.base,
                sender: hotkeys.sender,
                portal_mode,
                portal_confirmed: false,
                portal_cancel_confirmed: false,
                armed_gate: hotkeys.armed_gate,
                cancel_active: hotkeys.cancel_active,
                dictation_configured: hotkeys.dictation_configured,
                shortcut: None,
                suspended: false,
                active: false,
                #[cfg(target_os = "macos")]
                listener: None,
            },
            hotkeys.events,
            hotkeys.portal_outcomes,
        )
    }

    fn apply_native(&mut self, shortcut: Option<&str>, active: bool) -> Result<()> {
        let mut all = self.base.clone();
        all.extend(bindings(shortcut, active));
        self.shortcuts
            .borrow_mut()
            .replace_with_outcome(&all, false)
            .map(|_| ())
    }

    fn sync_portal_armed_gate(&self) {
        if let Some(armed) = &self.armed_gate {
            let active_id = if self.portal_confirmed && !self.suspended {
                self.shortcut
                    .as_deref()
                    .and_then(|shortcut| portal_dictation_id(shortcut).ok())
                    .map(Arc::<str>::from)
            } else {
                None
            };
            *armed.lock().unwrap_or_else(|e| e.into_inner()) = active_id;
        }
    }

    fn sync_portal_cancel_gate(&self) {
        if let Some(cancel_active) = &self.cancel_active {
            cancel_active.store(
                self.portal_cancel_confirmed && !self.suspended && self.active,
                Ordering::SeqCst,
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn listen(&mut self, shortcut: &str) -> Result<()> {
        use anlg_shortcut_macos::{HotKey, Modifier, Modifiers, Options, Output};
        let modifier = if shortcut == "Fn" {
            Modifier::Fn
        } else {
            Modifier::RightCommand
        };
        let sender = self.sender.clone();
        let listener = anlg_shortcut_macos::Listener::start(
            HotKey::new(None, Modifiers::from_slice(&[modifier])),
            Options {
                double_tap_lock_enabled: false,
                ..Options::default()
            },
            move |output| {
                let _ = sender.unbounded_send(match output {
                    Output::StartRecording => ShortcutEvent::Pressed,
                    Output::StopRecording => ShortcutEvent::Released,
                    Output::Cancel | Output::Discard => ShortcutEvent::Cancelled,
                });
            },
        )
        .map_err(|error| failed(error.to_string()))?;
        self.listener = Some(listener);
        Ok(())
    }
}

impl Shortcuts for NativePort {
    fn configure(&mut self, shortcut: Option<&str>, force: bool) -> Result<ConfigureOutcome> {
        if let Some(shortcut) = shortcut {
            validate(shortcut)?;
        }
        self.active = false;
        if let Some(cancel_active) = &self.cancel_active {
            cancel_active.store(false, Ordering::SeqCst);
        }
        #[cfg(target_os = "macos")]
        self.listener.take();

        if self.portal_mode {
            self.portal_confirmed = false;
            self.portal_cancel_confirmed = false;
            self.sync_portal_armed_gate();
            self.sync_portal_cancel_gate();
            let mut all = self.base.clone();
            all.extend(portal_bindings(shortcut)?);
            if let Some(configured) = &self.dictation_configured {
                configured.store(shortcut.is_some(), Ordering::SeqCst);
            }
            let outcome = self
                .shortcuts
                .borrow_mut()
                .replace_with_outcome(&all, force)
                .map_err(|error| {
                    if let Some(configured) = &self.dictation_configured {
                        configured.store(self.shortcut.is_some(), Ordering::SeqCst);
                    }
                    failed(format!(
                        "Could not register dictation shortcut. It may be used by another app: {error}"
                    ))
                })?;
            self.shortcut = shortcut.map(str::to_owned);
            return match (shortcut, outcome) {
                (None, _) => Ok(ConfigureOutcome::Ready {
                    assigned: None,
                    cancel_assigned: None,
                }),
                (Some(shortcut), ReplaceOutcome::Pending { request_id }) => {
                    Ok(ConfigureOutcome::Pending {
                        request_id,
                        binding_id: portal_dictation_id(shortcut)?.into(),
                    })
                }
                (Some(shortcut), ReplaceOutcome::Applied { confirmed }) => {
                    let binding_id: Arc<str> = portal_dictation_id(shortcut)?.into();
                    if let Some(trigger) = confirmed
                        .as_deref()
                        .and_then(|list| assigned_trigger(list, &binding_id))
                    {
                        let cancel_assigned = confirmed
                            .as_deref()
                            .and_then(|list| assigned_trigger(list, CANCEL_ID));
                        self.portal_confirmed = true;
                        self.portal_cancel_confirmed = cancel_assigned.is_some();
                        self.sync_portal_armed_gate();
                        self.sync_portal_cancel_gate();
                        Ok(ConfigureOutcome::Ready {
                            assigned: Some(trigger),
                            cancel_assigned,
                        })
                    } else {
                        Ok(ConfigureOutcome::Unbound { binding_id })
                    }
                }
                (Some(_), ReplaceOutcome::Declined { message }) => {
                    Ok(ConfigureOutcome::Declined { message })
                }
            };
        }

        self.shortcut = None;
        self.apply_native(None, false)?;
        let Some(shortcut) = shortcut else {
            return Ok(ConfigureOutcome::Ready {
                assigned: None,
                cancel_assigned: None,
            });
        };
        if self.suspended {
            self.shortcut = Some(shortcut.into());
            return Ok(ConfigureOutcome::Ready {
                assigned: None,
                cancel_assigned: None,
            });
        }
        #[cfg(target_os = "macos")]
        if native_only(shortcut) {
            self.listen(shortcut)?;
            self.shortcut = Some(shortcut.into());
            return Ok(ConfigureOutcome::Ready {
                assigned: None,
                cancel_assigned: None,
            });
        }
        self.apply_native(Some(shortcut), false).map_err(|error| {
            failed(format!(
                "Could not register dictation shortcut. It may be used by another app: {error}"
            ))
        })?;
        self.shortcut = Some(shortcut.into());
        Ok(ConfigureOutcome::Ready {
            assigned: None,
            cancel_assigned: None,
        })
    }

    fn set_active(&mut self, active: bool) -> Result<()> {
        if self.active == active {
            return Ok(());
        }
        if self.portal_mode {
            self.active = active;
            self.sync_portal_cancel_gate();
            return Ok(());
        }
        if self.suspended {
            self.active = false;
            return Ok(());
        }
        let shortcut = self.shortcut.clone();
        self.apply_native(shortcut.as_deref(), active)?;
        self.active = active;
        Ok(())
    }

    fn set_suspended(&mut self, suspended: bool) -> Result<()> {
        if self.suspended == suspended {
            return Ok(());
        }
        self.suspended = suspended;
        if self.portal_mode {
            if suspended {
                self.active = false;
            }
            self.sync_portal_armed_gate();
            self.sync_portal_cancel_gate();
            return Ok(());
        }
        if suspended {
            self.active = false;
            #[cfg(target_os = "macos")]
            self.listener.take();
            return self.apply_native(None, false);
        }
        let Some(shortcut) = self.shortcut.clone() else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        if native_only(&shortcut) {
            return self.listen(&shortcut);
        }
        self.apply_native(Some(&shortcut), false).map_err(|error| {
            failed(format!(
                "Could not register dictation shortcut. It may be used by another app: {error}"
            ))
        })
    }

    fn set_portal_confirmed(&mut self, confirmed: bool) {
        self.portal_confirmed = confirmed;
        self.sync_portal_armed_gate();
    }

    fn set_portal_cancel_confirmed(&mut self, confirmed: bool) {
        self.portal_cancel_confirmed = confirmed;
        self.sync_portal_cancel_gate();
    }

    fn uses_portal(&self) -> bool {
        self.portal_mode
    }
}

/// Used when the platform has no global shortcut registration (for example Wayland).
pub struct UnavailableShortcuts;

impl Shortcuts for UnavailableShortcuts {
    fn configure(&mut self, shortcut: Option<&str>, _: bool) -> Result<ConfigureOutcome> {
        match shortcut {
            None => Ok(ConfigureOutcome::Ready {
                assigned: None,
                cancel_assigned: None,
            }),
            Some(_) => Err(failed(
                "Global shortcuts are unavailable in this desktop session.",
            )),
        }
    }

    fn set_active(&mut self, _: bool) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_and_reserved_shortcuts() {
        for shortcut in ["", "KeyD", "not-a-shortcut", "Control+Escape"] {
            assert!(validate(shortcut).is_err(), "{shortcut}");
        }
        assert!(validate("Control+Alt+Space").is_ok());
        assert!(validate("Super+Shift+KeyD").is_ok());
        assert_eq!(validate("Fn").is_ok(), cfg!(target_os = "macos"));
    }

    #[test]
    fn cancel_keys_are_registered_only_while_dictating() {
        let ids = |bindings: Vec<Shortcut>| {
            bindings
                .into_iter()
                .map(|binding| format!("{}={}", binding.id, binding.accelerator))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(bindings(Some("Control+Alt+Space"), false)),
            ["dictation=Control+Alt+Space"]
        );
        assert_eq!(
            ids(bindings(Some("Control+Alt+Space"), true)),
            [
                "dictation=Control+Alt+Space",
                "dictation-cancel=Escape",
                "dictation-cancel-modified=Control+Alt+Escape"
            ]
        );
        assert!(bindings(None, false).is_empty());
        for binding in bindings(Some("Control+Alt+Space"), true) {
            assert!(HotKey::from_str(&binding.accelerator).is_ok());
        }
        if cfg!(target_os = "macos") {
            assert_eq!(ids(bindings(Some("Fn"), true)), ["dictation-cancel=Escape"]);
        }
    }

    #[test]
    fn router_forwards_native_keys_without_cancel_gate_and_ignores_other_shortcuts() {
        let (sender, mut events) = channel();
        let route = router(sender);
        assert!(!route("show", true));
        assert!(route(SHORTCUT_ID, true));
        assert!(route(SHORTCUT_ID, true));
        assert!(route(SHORTCUT_ID, false));
        assert!(route(CANCEL_ID, false));
        assert!(route(CANCEL_ID, true));
        assert!(route(MODIFIED_CANCEL_ID, true));
        let mut received = Vec::new();
        while let Ok(event) = events.try_recv() {
            received.push(event);
        }
        assert_eq!(
            received,
            [
                ShortcutEvent::Pressed,
                ShortcutEvent::Released,
                ShortcutEvent::Cancelled,
                ShortcutEvent::Cancelled,
            ]
        );
    }

    #[test]
    fn portal_bindings_use_trigger_scoped_ids_and_gate_events_while_disarmed_or_idle() {
        let first = portal_bindings(Some("Control+Alt+Space")).unwrap();
        let edited = portal_bindings(Some("Control+Alt+KeyD")).unwrap();
        assert_eq!(
            first
                .iter()
                .map(|binding| format!("{}={}", binding.id, binding.accelerator))
                .collect::<Vec<_>>(),
            [
                "dictation-trigger-CTRL-ALT-space=Control+Alt+Space",
                "dictation-cancel=Control+Alt+Escape"
            ]
        );
        assert_ne!(
            first[0].id, edited[0].id,
            "editing the shortcut uses a distinct portal ID so Plasma prompts for the new key"
        );
        assert!(portal_bindings(None).unwrap().is_empty());

        let (sender, mut events) = channel();
        let armed = Arc::new(Mutex::new(None::<Arc<str>>));
        let cancel_active = Arc::new(AtomicBool::new(false));
        let route = router_with_gates(sender, Some(armed.clone()), Some(cancel_active.clone()));

        // While disarmed (e.g. during a meeting), dictation events are suppressed.
        assert!(route(&first[0].id, true));
        assert!(route(&first[0].id, false));
        assert!(route(CANCEL_ID, true));
        assert!(events.try_recv().is_err());

        // Re-arming for the edited ID delivers ONLY that confirmed ID and drops stale IDs.
        *armed.lock().unwrap() = Some(edited[0].id.clone());
        assert!(route(&first[0].id, true));
        assert!(events.try_recv().is_err());
        assert!(route(&edited[0].id, true));
        assert_eq!(events.try_recv().ok(), Some(ShortcutEvent::Pressed));

        // Cancel stays gated until dictation is active.
        assert!(route(CANCEL_ID, true));
        assert!(events.try_recv().is_err());
        cancel_active.store(true, Ordering::SeqCst);
        assert!(route(CANCEL_ID, true));
        assert_eq!(events.try_recv().ok(), Some(ShortcutEvent::Cancelled));
    }

    #[test]
    fn assigned_trigger_requires_matching_id_with_non_empty_trigger() {
        let id = portal_dictation_id("Control+Alt+Space").unwrap();
        let record_only = vec![BoundShortcut {
            id: "record".into(),
            trigger_description: "Ctrl+Shift+R".into(),
        }];
        assert_eq!(assigned_trigger(&record_only, &id), None);

        let unassigned = vec![BoundShortcut {
            id: id.clone().into(),
            trigger_description: "   ".into(),
        }];
        assert_eq!(assigned_trigger(&unassigned, &id), None);

        let bound = vec![BoundShortcut {
            id: id.clone().into(),
            trigger_description: "Meta+Shift+D".into(),
        }];
        assert_eq!(
            assigned_trigger(&bound, &id).as_deref(),
            Some("Meta+Shift+D")
        );
    }
}
