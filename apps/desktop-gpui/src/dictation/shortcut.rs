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
    /// One of the additional shortcuts from [`ShortcutSettings::extra`].
    ExtraPressed(Action),
    ExtraReleased(Action),
}

/// What a dictation shortcut does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Records while the keys are held.
    Hold,
    /// Starts on one press and finishes on the next.
    HandsFree,
    /// Inserts the last dictation again into the focused field.
    PasteLast,
}

impl Action {
    pub fn key(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::HandsFree => "hands-free",
            Self::PasteLast => "paste-last",
        }
    }
}

pub const HOLD_KEY: &str = "dictation_hold_shortcuts";
pub const HANDS_FREE_KEY: &str = "dictation_handsfree_shortcuts";
pub const PASTE_LAST_KEY: &str = "dictation_paste_last_shortcut";
pub const LEGACY_KEY: &str = "dictation_shortcut";
pub const LEGACY_HANDS_FREE_KEY: &str = "dictation_hands_free";

/// The Dictation page's shortcut rows. The hold-to-talk and hands-free lists are stored as JSON
/// string arrays; until either has been saved, the single legacy `dictation_shortcut` belongs
/// to the list its `dictation_hands_free` switch chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShortcutSettings {
    pub hold: Vec<String>,
    pub hands_free: Vec<String>,
    pub paste_last: Option<String>,
}

impl ShortcutSettings {
    pub fn resolve(
        hold: &str,
        hands_free: &str,
        paste_last: &str,
        legacy: &str,
        legacy_hands_free: bool,
    ) -> Self {
        let list = |json: &str| {
            serde_json::from_str::<Vec<String>>(json)
                .unwrap_or_default()
                .into_iter()
                .map(|shortcut| shortcut.trim().to_owned())
                .filter(|shortcut| !shortcut.is_empty())
                .collect::<Vec<_>>()
        };
        let mut settings = Self {
            hold: list(hold),
            hands_free: list(hands_free),
            paste_last: Some(paste_last.trim())
                .filter(|shortcut| !shortcut.is_empty())
                .map(str::to_owned),
        };
        let legacy = legacy.trim();
        if settings.hold.is_empty() && settings.hands_free.is_empty() && !legacy.is_empty() {
            match legacy_hands_free {
                true => settings.hands_free.push(legacy.to_owned()),
                false => settings.hold.push(legacy.to_owned()),
            }
        }
        settings
    }

    /// The shortcut that keeps dictation's main registration (and its Wayland portal binding):
    /// the first hold-to-talk one, else the first hands-free one, with whether it is hands-free.
    pub fn primary(&self) -> Option<(&str, bool)> {
        self.hold
            .first()
            .map(|shortcut| (shortcut.as_str(), false))
            .or_else(|| {
                self.hands_free
                    .first()
                    .map(|shortcut| (shortcut.as_str(), true))
            })
    }

    fn slots(&self) -> impl Iterator<Item = (&str, Action)> {
        self.hold
            .iter()
            .map(|shortcut| (shortcut.as_str(), Action::Hold))
            .chain(
                self.hands_free
                    .iter()
                    .map(|shortcut| (shortcut.as_str(), Action::HandsFree)),
            )
            .chain(
                self.paste_last
                    .iter()
                    .map(|shortcut| (shortcut.as_str(), Action::PasteLast)),
            )
    }

    /// The row already using `shortcut`, if any.
    pub fn uses(&self, shortcut: &str) -> Option<Action> {
        self.slots()
            .find(|(other, _)| same(other, shortcut))
            .map(|(_, action)| action)
    }

    /// Every shortcut after the primary one, registered alongside it on native backends. Invalid
    /// ones, repeats of an earlier shortcut and keys only the macOS event tap sees (it follows a
    /// single key, the primary one) are left out.
    pub fn extra(&self) -> Vec<(String, Action)> {
        let skip = usize::from(self.primary().is_some());
        let mut seen: Vec<&str> = self
            .primary()
            .map(|(shortcut, _)| shortcut)
            .into_iter()
            .collect();
        let mut extra = Vec::new();
        for (shortcut, action) in self.slots().skip(skip) {
            if native_only(shortcut)
                || parse(shortcut).is_err()
                || seen.iter().any(|other| same(other, shortcut))
            {
                continue;
            }
            seen.push(shortcut);
            extra.push((shortcut.to_owned(), action));
        }
        extra
    }
}

/// Whether two stored shortcuts are the same keys.
fn same(a: &str, b: &str) -> bool {
    match (parse(a), parse(b)) {
        (Ok(a), Ok(b)) => a.mods == b.mods && a.key == b.key,
        _ => a == b,
    }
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
    /// The shortcuts registered alongside the main one from the next `configure`; the Wayland
    /// portal keeps only the main one.
    fn set_extra(&mut self, extra: &[(String, Action)]) {
        let _ = extra;
    }
}

const SHORTCUT_ID: &str = "dictation";
const PORTAL_SHORTCUT_PREFIX: &str = "dictation-trigger-";
const EXTRA_PREFIX: &str = "dictation-extra-";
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

/// The additional shortcuts' global bindings, as `dictation-extra-<action>-<index>`.
fn extra_bindings(extra: &[(String, Action)]) -> Vec<Shortcut> {
    extra
        .iter()
        .enumerate()
        .map(|(index, (shortcut, action))| Shortcut {
            id: format!("{EXTRA_PREFIX}{}-{index}", action.key()).into(),
            accelerator: shortcut.as_str().into(),
            active_during_capture_only: false,
        })
        .collect()
}

fn extra_action(id: &str) -> Option<Action> {
    let rest = id.strip_prefix(EXTRA_PREFIX)?;
    [Action::Hold, Action::HandsFree, Action::PasteLast]
        .into_iter()
        .find(|action| {
            rest.strip_prefix(action.key())
                .is_some_and(|index| index.starts_with('-'))
        })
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
    let extra_down = Mutex::new(std::collections::HashSet::<String>::new());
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
            id if id.starts_with(EXTRA_PREFIX) => {
                let Some(action) = extra_action(id) else {
                    return false;
                };
                let mut held = extra_down.lock().unwrap_or_else(|e| e.into_inner());
                let changed = match pressed {
                    true => held.insert(id.to_owned()),
                    false => held.remove(id),
                };
                if !changed {
                    return true;
                }
                if pressed {
                    ShortcutEvent::ExtraPressed(action)
                } else {
                    ShortcutEvent::ExtraReleased(action)
                }
            }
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
    extra: Vec<(String, Action)>,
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
                extra: Vec::new(),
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
        if shortcut.is_some() {
            all.extend(extra_bindings(&self.extra));
        }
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
            if !self.extra.is_empty() {
                self.apply_native(Some(shortcut), false).map_err(|error| {
                    failed(format!(
                        "Could not register dictation shortcut. It may be used by another app: {error}"
                    ))
                })?;
            }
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
            self.listen(&shortcut)?;
            if self.extra.is_empty() {
                return Ok(());
            }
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

    fn set_extra(&mut self, extra: &[(String, Action)]) {
        self.extra = extra.to_vec();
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
    fn extra_shortcuts_follow_the_primary_one_and_route_with_their_action() {
        // Before either list is saved, the legacy shortcut is the hands-free one.
        let legacy = ShortcutSettings::resolve("", "", "", "Control+Alt+Space", true);
        assert_eq!(legacy.primary(), Some(("Control+Alt+Space", true)));
        assert!(legacy.extra().is_empty());

        let settings = ShortcutSettings::resolve(
            r#"["Control+Alt+Space"]"#,
            r#"["Control+Alt+KeyH", "Alt+Control+Space"]"#,
            "Control+Super+KeyV",
            "Control+Alt+KeyD",
            false,
        );
        assert_eq!(settings.primary(), Some(("Control+Alt+Space", false)));
        // The repeat of the primary shortcut is left out.
        assert_eq!(
            settings.extra(),
            [
                ("Control+Alt+KeyH".to_owned(), Action::HandsFree),
                ("Control+Super+KeyV".to_owned(), Action::PasteLast),
            ]
        );

        let (sender, mut events) = channel();
        let route = router(sender);
        let ids: Vec<_> = extra_bindings(&settings.extra())
            .into_iter()
            .map(|binding| binding.id)
            .collect();
        assert!(route(&ids[0], true));
        assert!(route(&ids[0], true));
        assert!(route(&ids[1], true));
        assert!(route(&ids[1], false));
        assert_eq!(
            std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>(),
            [
                ShortcutEvent::ExtraPressed(Action::HandsFree),
                ShortcutEvent::ExtraPressed(Action::PasteLast),
                ShortcutEvent::ExtraReleased(Action::PasteLast),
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
