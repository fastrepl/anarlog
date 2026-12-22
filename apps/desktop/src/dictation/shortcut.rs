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
    Ready {
        assigned: Option<String>,
        cancel_assigned: Option<String>,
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

pub trait Shortcuts {
    fn configure(&mut self, shortcut: Option<&str>, force: bool) -> Result<ConfigureOutcome>;
    fn set_active(&mut self, active: bool) -> Result<()>;
    fn set_suspended(&mut self, suspended: bool) -> Result<()> {
        let _ = suspended;
        Ok(())
    }
    fn set_portal_confirmed(&mut self, confirmed: bool) {
        let _ = confirmed;
    }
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

pub(crate) fn native_only(shortcut: &str) -> bool {
    cfg!(target_os = "macos") && matches!(shortcut, "Fn" | "RightCommand")
}

fn parse(shortcut: &str) -> Result<HotKey> {
    let key = HotKey::from_str(shortcut).map_err(|error| {
        failed(crate::i18n::source_message(
            crate::i18n::INVALID_DICTATION_SHORTCUT,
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
            "Escape is reserved for cancelling dictation. Choose another key.",
        ));
    }
    Ok(key)
}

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

pub(crate) fn portal_dictation_id(shortcut: &str) -> Result<String> {
    let trigger = portal_trigger(parse(shortcut)?)?;
    Ok(format!(
        "{PORTAL_SHORTCUT_PREFIX}{}",
        trigger.replace('+', "-")
    ))
}

pub(crate) fn assigned_trigger(shortcuts: &[BoundShortcut], binding_id: &str) -> Option<String> {
    shortcuts
        .iter()
        .find(|shortcut| shortcut.id.as_ref() == binding_id)
        .map(|shortcut| shortcut.trigger_description.trim())
        .filter(|trigger| !trigger.is_empty())
        .map(str::to_owned)
}

pub(crate) fn bindings(shortcut: Option<&str>, active: bool) -> Vec<Shortcut> {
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

pub(crate) fn portal_bindings(shortcut: Option<&str>) -> Result<Vec<Shortcut>> {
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

#[cfg_attr(not(test), allow(dead_code))]
pub fn router(sender: UnboundedSender<ShortcutEvent>) -> impl Fn(&str, bool) -> bool + Send + Sync {
    router_with_gates(sender, None, None)
}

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

pub struct NativeHotkeys {
    pub hub: Rc<RefCell<crate::recording_shortcut::ShortcutHub<NativeShortcuts>>>,
    pub sender: UnboundedSender<ShortcutEvent>,
    pub events: UnboundedReceiver<ShortcutEvent>,
    pub portal_outcomes: Option<UnboundedReceiver<PortalBindingOutcome>>,
    pub armed_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    pub cancel_active: Option<Arc<AtomicBool>>,
}

impl gpui::Global for NativeHotkeys {}

pub struct NativePort {
    hub: Rc<RefCell<crate::recording_shortcut::ShortcutHub<NativeShortcuts>>>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    sender: UnboundedSender<ShortcutEvent>,
    portal_mode: bool,
    portal_confirmed: bool,
    portal_cancel_confirmed: bool,
    armed_gate: Option<Arc<Mutex<Option<Arc<str>>>>>,
    cancel_active: Option<Arc<AtomicBool>>,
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
                hub: hotkeys.hub,
                sender: hotkeys.sender,
                portal_mode,
                portal_confirmed: false,
                portal_cancel_confirmed: false,
                armed_gate: hotkeys.armed_gate,
                cancel_active: hotkeys.cancel_active,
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
        self.hub
            .borrow_mut()
            .apply_dictation_native(shortcut, active)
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
            let outcome = self
                .hub
                .borrow_mut()
                .configure_dictation_portal(shortcut, force)?;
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
        if self.hub.borrow().recording_conflicts_with(shortcut) {
            return Err(failed(
                "This shortcut is already used for meeting recording. Choose another shortcut.",
            ));
        }
        self.apply_native(Some(shortcut), false).map_err(|error| {
            failed(crate::i18n::source_message(
                crate::i18n::DICTATION_SHORTCUT_UNAVAILABLE,
                &[("error", &error.to_string())],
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
            failed(crate::i18n::source_message(
                crate::i18n::DICTATION_SHORTCUT_UNAVAILABLE,
                &[("error", &error.to_string())],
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

        assert!(route(&first[0].id, true));
        assert!(route(&first[0].id, false));
        assert!(route(CANCEL_ID, true));
        assert!(events.try_recv().is_err());

        *armed.lock().unwrap() = Some(edited[0].id.clone());
        assert!(route(&first[0].id, true));
        assert!(events.try_recv().is_err());
        assert!(route(&edited[0].id, true));
        assert_eq!(events.try_recv().ok(), Some(ShortcutEvent::Pressed));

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
