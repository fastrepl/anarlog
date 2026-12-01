use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use desktop_runtime::Result;
use futures::StreamExt;
use gpui::{
    App, Application, KeyBinding, Keystroke, Menu, MenuItem, OsAction, SharedString, Subscription,
    Task, WindowHandle,
};

use crate::{
    application::ApplicationView,
    platform::{
        deeplinks::NativeDeepLinks,
        shortcuts::{
            NativeShortcuts, PortalBindingOutcome, ReplaceOutcome, Shortcut, has_bound_trigger,
        },
        tray::{NativeTray, TrayAction, TrayAdapter, TrayModel, UpdateMenu},
    },
    zoom,
};

gpui::actions!(
    native,
    [
        About,
        CheckUpdate,
        Settings,
        HideApp,
        HideOthers,
        ShowAll,
        Quit,
        NewNote,
        CloseWindow,
        Undo,
        Redo,
        Cut,
        Copy,
        Paste,
        SelectAll,
        ActualSize,
        ZoomIn,
        ZoomOut,
        ToggleFullScreen,
        Minimize,
        Zoom,
        ReportBug,
        SuggestFeature,
    ]
);

/// Key equivalents shown in the menu bar. No view uses this context, so GPUI never matches
/// them: the focused view handles the keys itself and the menu only acts on unhandled ones.
const MENU_ONLY: &str = "AnarlogAppMenu";
const FEEDBACK_URL: &str = "https://anarlog.so/discord";

pub enum NativeEvent {
    Action(TrayAction),
    NewNote,
    About,
    /// Quits through the drain and exits.
    Quit,
    DeepLink {
        id: u64,
        raw: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuState {
    /// The update item's label and whether it is enabled; download progress never rebuilds menus.
    pub update: (SharedString, bool),
    pub fullscreen: bool,
    pub locale: &'static str,
}

/// Shipping's macOS app menu (`plugins/tray/src/ext.rs` `build_app_menu`).
pub fn app_menus(state: &MenuState) -> Vec<Menu> {
    let tr = |msgid: &'static str| crate::i18n::t_for_shared(state.locale, msgid);
    let menu = |name: SharedString, items: Vec<MenuItem>| Menu {
        name,
        items,
        disabled: false,
    };
    vec![
        menu(
            SharedString::new_static("Anarlog"),
            vec![
                MenuItem::action(tr("About Anarlog"), About),
                MenuItem::action(state.update.0.clone(), CheckUpdate).disabled(!state.update.1),
                MenuItem::action(tr("Settings"), Settings),
                MenuItem::separator(),
                MenuItem::os_submenu(tr("Services"), gpui::SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action(tr("Hide Anarlog"), HideApp),
                MenuItem::action(tr("Hide Others"), HideOthers),
                MenuItem::action(tr("Show All"), ShowAll),
                MenuItem::separator(),
                MenuItem::action(tr("Quit"), Quit),
            ],
        ),
        menu(
            tr("File"),
            vec![
                MenuItem::action(tr("New Note"), NewNote),
                MenuItem::action(tr("Close Window"), CloseWindow),
            ],
        ),
        menu(
            tr("Edit"),
            vec![
                MenuItem::os_action(tr("Undo"), Undo, OsAction::Undo),
                MenuItem::os_action(tr("Redo"), Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action(tr("Cut"), Cut, OsAction::Cut),
                MenuItem::os_action(tr("Copy"), Copy, OsAction::Copy),
                MenuItem::os_action(tr("Paste"), Paste, OsAction::Paste),
                MenuItem::os_action(tr("Select All"), SelectAll, OsAction::SelectAll),
            ],
        ),
        menu(
            tr("View"),
            vec![
                MenuItem::action(tr("Actual Size"), ActualSize),
                MenuItem::action(tr("Zoom In"), ZoomIn),
                MenuItem::action(tr("Zoom Out"), ZoomOut),
                MenuItem::separator(),
                MenuItem::action(
                    tr(if state.fullscreen {
                        "Exit Full Screen"
                    } else {
                        "Enter Full Screen"
                    }),
                    ToggleFullScreen,
                ),
            ],
        ),
        menu(
            // GPUI's macOS backend calls `NSApp.setWindowsMenu:` only when the title is literally "Window".
            if cfg!(target_os = "macos") {
                "Window".into()
            } else {
                tr("Window")
            },
            vec![
                MenuItem::action(tr("Minimize"), Minimize),
                MenuItem::action(tr("Zoom"), Zoom),
                MenuItem::separator(),
                MenuItem::action(tr("Close Window"), CloseWindow),
            ],
        ),
        menu(
            tr("Help"),
            vec![
                MenuItem::action(tr("Report Bug"), ReportBug),
                MenuItem::action(tr("Suggest Feature"), SuggestFeature),
            ],
        ),
    ]
}

fn menu_bindings() -> Vec<KeyBinding> {
    let only = Some(MENU_ONLY);
    vec![
        KeyBinding::new("cmd-q", Quit, only),
        KeyBinding::new("cmd-h", HideApp, only),
        KeyBinding::new("alt-cmd-h", HideOthers, only),
        KeyBinding::new("cmd-n", NewNote, only),
        KeyBinding::new("cmd-w", CloseWindow, only),
        KeyBinding::new("cmd-z", Undo, only),
        KeyBinding::new("cmd-shift-z", Redo, only),
        KeyBinding::new("cmd-x", Cut, only),
        KeyBinding::new("cmd-c", Copy, only),
        KeyBinding::new("cmd-v", Paste, only),
        KeyBinding::new("cmd-a", SelectAll, only),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, only),
        KeyBinding::new("cmd-m", Minimize, only),
    ]
}

/// Quits from any window on the first press on non-macOS; macOS filters ⌘Q / ⌘⇧Q through
/// `quit_monitor` so held key repeats never reach the app menu or bypass a timed-out drain.
#[cfg(not(target_os = "macos"))]
fn quit_bindings() -> Vec<KeyBinding> {
    vec![KeyBinding::new("ctrl-q", Quit, None)]
}

/// Shipping's zoom keys work in every window and also take Control. Unlike the menu-only keys,
/// GPUI matches these itself; the menu shows the first binding of each action.
fn zoom_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-+", ZoomIn, None),
        KeyBinding::new("cmd-=", ZoomIn, None),
        KeyBinding::new("ctrl-+", ZoomIn, None),
        KeyBinding::new("ctrl-=", ZoomIn, None),
        KeyBinding::new("cmd--", ZoomOut, None),
        KeyBinding::new("cmd-_", ZoomOut, None),
        KeyBinding::new("ctrl--", ZoomOut, None),
        KeyBinding::new("ctrl-_", ZoomOut, None),
        KeyBinding::new("cmd-0", ActualSize, None),
        KeyBinding::new("ctrl-0", ActualSize, None),
    ]
}

/// Runs a window command on the key window once the current dispatch has released it.
fn on_active_window(cx: &mut App, command: impl FnOnce(&mut gpui::Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, cx| command(window, cx));
        }
    });
}

/// The text views own their edit keys; menu clicks replay the shortcut into the focused view.
fn replay(cx: &mut App, keystroke: &'static str) {
    on_active_window(cx, move |window, cx| {
        if let Ok(keystroke) = Keystroke::parse(keystroke) {
            window.dispatch_keystroke(keystroke, cx);
        }
    });
}

#[derive(Clone)]
pub struct NativeEvents {
    sender: mpsc::SyncSender<NativeEvent>,
    receiver: Arc<Mutex<mpsc::Receiver<NativeEvent>>>,
    links: NativeDeepLinks,
}

pub struct NativeHandles {
    pub tray: Option<NativeTray>,
    _shortcuts: Option<Rc<RefCell<NativeShortcuts>>>,
    _base_shortcuts: Option<Task<()>>,
    menus: Rc<RefCell<Option<MenuState>>>,
    update_menu: Rc<RefCell<UpdateMenu>>,
    _locale_subscription: Option<Subscription>,
    waiting: Waiting,
}

impl NativeHandles {
    pub fn set_update_menu(&mut self, update: UpdateMenu) {
        *self.update_menu.borrow_mut() = update;
    }
}

const BASE_SHORTCUT_MAX_RETRIES: u32 = 4;
const BASE_SHORTCUT_INITIAL_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
enum BaseShortcutAction {
    None,
    ScheduleRetry { delay: Duration },
    Exhausted { message: String },
}

/// Tracks the base `record` global shortcut through Wayland portal confirmation even when
/// dictation is disabled, scheduling bounded retries on transient failures/session closures while
/// never auto-retrying explicit user declines.
struct BaseShortcutRetry {
    max_attempts: u32,
    base_delay: Duration,
    attempts: u32,
    declined: bool,
    confirmed: bool,
    retry_scheduled: bool,
}

impl BaseShortcutRetry {
    fn new(max_attempts: u32, base_delay: Duration) -> Self {
        Self {
            max_attempts,
            base_delay,
            attempts: 0,
            declined: false,
            confirmed: false,
            retry_scheduled: false,
        }
    }

    fn schedule_retry(&mut self, message: String) -> BaseShortcutAction {
        if self.retry_scheduled {
            return BaseShortcutAction::None;
        }
        if self.attempts >= self.max_attempts {
            return BaseShortcutAction::Exhausted { message };
        }
        let shift = self.attempts.min(10);
        let delay = self.base_delay.saturating_mul(1u32 << shift);
        self.attempts += 1;
        self.retry_scheduled = true;
        BaseShortcutAction::ScheduleRetry { delay }
    }

    fn on_outcome(
        &mut self,
        outcome: &PortalBindingOutcome,
        dictation_configured: bool,
    ) -> BaseShortcutAction {
        match outcome {
            PortalBindingOutcome::Bound { shortcuts, .. } => {
                let bound = has_bound_trigger(shortcuts, "record");
                self.confirmed = bound;
                self.attempts = 0;
                self.declined = false;
                self.retry_scheduled = false;
                if !bound && !dictation_configured {
                    tracing::warn!(
                        "Desktop portal did not assign a trigger for the meeting recording shortcut"
                    );
                }
                BaseShortcutAction::None
            }
            PortalBindingOutcome::Changed { shortcuts } => {
                let bound = has_bound_trigger(shortcuts, "record");
                self.confirmed = bound;
                if bound {
                    self.attempts = 0;
                    self.declined = false;
                }
                BaseShortcutAction::None
            }
            PortalBindingOutcome::Declined { message, .. } => {
                if dictation_configured {
                    return BaseShortcutAction::None;
                }
                self.confirmed = false;
                self.declined = true;
                self.retry_scheduled = false;
                tracing::warn!(
                    %message,
                    "Meeting recording global shortcut approval was declined; not retrying automatically"
                );
                BaseShortcutAction::None
            }
            PortalBindingOutcome::Failed { message, .. } => {
                if dictation_configured {
                    return BaseShortcutAction::None;
                }
                self.confirmed = false;
                if self.declined {
                    return BaseShortcutAction::None;
                }
                tracing::warn!(%message, "Meeting recording global shortcut registration failed");
                self.schedule_retry(message.clone())
            }
            PortalBindingOutcome::SessionClosed => {
                self.confirmed = false;
                if dictation_configured || self.declined {
                    return BaseShortcutAction::None;
                }
                tracing::warn!("Wayland global shortcut portal session closed while idle");
                self.schedule_retry("Desktop closed the global shortcut session.".into())
            }
        }
    }

    fn take_retry_due(&mut self, dictation_configured: bool) -> bool {
        self.retry_scheduled = false;
        !dictation_configured && !self.declined && !self.confirmed
    }

    fn on_retry_result(&mut self, result: Result<ReplaceOutcome>) -> BaseShortcutAction {
        match result {
            Ok(ReplaceOutcome::Pending { .. }) => BaseShortcutAction::None,
            Ok(ReplaceOutcome::Applied { confirmed }) => {
                self.confirmed = confirmed
                    .as_deref()
                    .is_some_and(|list| has_bound_trigger(list, "record"));
                self.attempts = 0;
                BaseShortcutAction::None
            }
            Ok(ReplaceOutcome::Declined { .. }) => {
                self.declined = true;
                self.confirmed = false;
                BaseShortcutAction::None
            }
            Err(error) => {
                self.confirmed = false;
                tracing::warn!(%error, "Meeting recording global shortcut retry failed");
                self.schedule_retry(error.to_string())
            }
        }
    }
}

impl NativeEvent {
    /// Quitting, closing, reopening and About never need the native services, which may
    /// start late or not at all.
    fn without_services(&self) -> bool {
        matches!(
            self,
            Self::Quit
                | Self::About
                | Self::Action(TrayAction::Open | TrayAction::Hide | TrayAction::Quit)
        )
    }
}

/// Events that need the native services wait here, in order, until they are ready.
#[derive(Default)]
struct Waiting(VecDeque<NativeEvent>);

impl Waiting {
    const LIMIT: usize = 64;

    /// The events to handle now; a full queue hands back the event it refused.
    fn take(
        &mut self,
        incoming: impl IntoIterator<Item = NativeEvent>,
        ready: bool,
    ) -> (Vec<NativeEvent>, Vec<NativeEvent>) {
        let mut now: Vec<_> = if ready {
            self.0.drain(..).collect()
        } else {
            Vec::new()
        };
        let mut refused = Vec::new();
        for event in incoming {
            if ready || event.without_services() {
                now.push(event);
            } else if self.0.len() < Self::LIMIT {
                self.0.push_back(event);
            } else {
                refused.push(event);
            }
        }
        (now, refused)
    }
}

const QUEUE: usize = 64;

impl Default for NativeEvents {
    fn default() -> Self {
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        Self {
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
            links: NativeDeepLinks::default(),
        }
    }
}

impl NativeEvents {
    /// Queues deep links, from the OS or from launch arguments on Windows and Linux, and says
    /// whether it took them all.
    pub fn open_urls(&self, urls: Vec<String>) -> bool {
        if urls.len() > QUEUE {
            tracing::warn!(count = urls.len(), "Too many deep links at once");
            return false;
        }
        let mut taken = true;
        for url in urls {
            match self.links.receive(&url) {
                Ok(id) => {
                    if self
                        .sender
                        .try_send(NativeEvent::DeepLink { id, raw: url })
                        .is_err()
                    {
                        let _ = self.links.acknowledge(id);
                        tracing::warn!("Native event queue is full");
                        taken = false;
                    }
                }
                Err(error) => {
                    tracing::warn!("Deep link rejected: {error}");
                    taken = false;
                }
            }
        }
        taken
    }

    /// A later launch of this app: like shipping's single-instance callback, it shows the main
    /// window, and its links open here.
    pub fn relaunched(&self, urls: Vec<String>) -> bool {
        let shown = self
            .sender
            .try_send(NativeEvent::Action(TrayAction::Open))
            .is_ok();
        if !shown {
            tracing::warn!("Native event queue is full");
        }
        // A plain relaunch only shows the window, so it fails when that can't be queued.
        if urls.is_empty() {
            shown
        } else {
            self.open_urls(urls)
        }
    }

    pub fn install(&self, application: &Application) {
        let links = self.clone();
        application.on_open_urls(move |urls| {
            links.open_urls(urls);
        });
        let reopen = self.clone();
        application.on_reopen(move |_| reopen.send(NativeEvent::Action(TrayAction::Open)));
    }

    pub fn next(&self) -> Option<NativeEvent> {
        self.receiver.lock().ok()?.try_recv().ok()
    }

    fn send(&self, event: NativeEvent) {
        if self.sender.try_send(event).is_err() {
            tracing::warn!("Native event queue is full");
        }
    }

    pub fn attach(&self, cx: &mut App) -> (NativeHandles, Vec<String>) {
        let mut errors = Vec::new();
        let tray = match NativeTray::new() {
            Ok(tray) => Some(tray),
            Err(error) => {
                errors.push(format!("Tray: {error}"));
                None
            }
        };
        let sender = self.sender.clone();
        let (dictation, dictation_events) = crate::dictation::shortcut::channel();
        let portal_mode = crate::platform::shortcuts::uses_portal();
        let armed_gate = portal_mode.then(|| Arc::new(std::sync::Mutex::new(None::<Arc<str>>)));
        let cancel_active = portal_mode.then(|| Arc::new(AtomicBool::new(false)));
        let dictation_configured = portal_mode.then(|| Arc::new(AtomicBool::new(false)));
        let dictation_route = crate::dictation::shortcut::router_with_gates(
            dictation.clone(),
            armed_gate.clone(),
            cancel_active.clone(),
        );
        let base = vec![Shortcut {
            id: "record".into(),
            accelerator: "CommandOrControl+Shift+KeyR".into(),
            active_during_capture_only: false,
        }];
        let shortcuts: Result<(NativeShortcuts, ReplaceOutcome)> =
            NativeShortcuts::new(move |id, pressed| {
                if dictation_route(&id, pressed) {
                    return;
                }
                if pressed {
                    let action = match id.as_ref() {
                        "record" => NativeEvent::Action(TrayAction::StartMeeting),
                        _ => return,
                    };
                    let _ = sender.try_send(action);
                }
            })
            .and_then(|mut shortcuts| {
                let outcome = shortcuts.replace_with_outcome(&base, false)?;
                Ok((shortcuts, outcome))
            });
        let (shortcuts, base_shortcuts) = match shortcuts {
            Ok((mut shortcuts, initial_outcome)) => {
                let raw_portal_outcomes = shortcuts.take_portal_outcomes();
                // Dictation adds its own keys to the same registration and event handler.
                let shortcuts = Rc::new(RefCell::new(shortcuts));
                let (portal_outcomes, base_shortcuts) = match raw_portal_outcomes {
                    Some(raw_outcomes) => {
                        let (forward_tx, forward_rx) = futures::channel::mpsc::unbounded();
                        let monitor_shortcuts = shortcuts.clone();
                        let monitor_base = base.clone();
                        let monitor_dictation = dictation_configured
                            .clone()
                            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                        let task = cx.spawn(async move |cx| {
                            let mut monitor = BaseShortcutRetry::new(
                                BASE_SHORTCUT_MAX_RETRIES,
                                BASE_SHORTCUT_INITIAL_DELAY,
                            );
                            let (retry_tx, retry_rx) = futures::channel::mpsc::unbounded::<()>();
                            let schedule = |action: BaseShortcutAction,
                                            cx: &gpui::AsyncApp,
                                            retry_tx: &futures::channel::mpsc::UnboundedSender<()>| {
                                match action {
                                    BaseShortcutAction::None => {}
                                    BaseShortcutAction::ScheduleRetry { delay } => {
                                        let retry_tx = retry_tx.clone();
                                        cx.spawn(async move |cx| {
                                            cx.background_executor().timer(delay).await;
                                            let _ = retry_tx.unbounded_send(());
                                        })
                                        .detach();
                                    }
                                    BaseShortcutAction::Exhausted { message } => {
                                        tracing::warn!(
                                            %message,
                                            "Meeting recording global shortcut failed after bounded retries"
                                        );
                                    }
                                }
                            };
                            schedule(monitor.on_retry_result(Ok(initial_outcome)), cx, &retry_tx);
                            let mut raw_outcomes = raw_outcomes.fuse();
                            let mut retry_rx = retry_rx.fuse();
                            loop {
                                futures::select_biased! {
                                    outcome = raw_outcomes.next() => {
                                        let Some(outcome) = outcome else {
                                            break;
                                        };
                                        let _ = forward_tx.unbounded_send(outcome.clone());
                                        let dict_active = monitor_dictation.load(Ordering::SeqCst);
                                        let action = monitor.on_outcome(&outcome, dict_active);
                                        schedule(action, cx, &retry_tx);
                                    }
                                    tick = retry_rx.next() => {
                                        if tick.is_none() {
                                            break;
                                        }
                                        let dict_active = monitor_dictation.load(Ordering::SeqCst);
                                        if monitor.take_retry_due(dict_active) {
                                            let result = monitor_shortcuts
                                                .borrow_mut()
                                                .replace_with_outcome(&monitor_base, false);
                                            let action = monitor.on_retry_result(result);
                                            schedule(action, cx, &retry_tx);
                                        }
                                    }
                                }
                            }
                        });
                        (Some(forward_rx), Some(task))
                    }
                    None => (None, None),
                };
                cx.set_global(crate::dictation::shortcut::NativeHotkeys {
                    shortcuts: shortcuts.clone(),
                    base,
                    sender: dictation,
                    events: dictation_events,
                    portal_outcomes,
                    armed_gate,
                    cancel_active,
                    dictation_configured,
                });
                (Some(shortcuts), base_shortcuts)
            }
            Err(error) => {
                errors.push(format!("Global shortcuts: {error}"));
                (None, None)
            }
        };
        self.install_menu_actions(cx);
        #[cfg(target_os = "macos")]
        self.install_quit_keys();
        let locale = crate::i18n::current_locale(cx);
        let initial_update = UpdateMenu::default();
        let initial_menus = MenuState {
            update: (initial_update.label_for(locale).into(), true),
            fullscreen: false,
            locale,
        };
        cx.set_menus(app_menus(&initial_menus));
        let menus = Rc::new(RefCell::new(Some(initial_menus)));
        let update_menu = Rc::new(RefCell::new(initial_update));
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>({
            let menus = menus.clone();
            let update_menu = update_menu.clone();
            move |cx| {
                let locale = crate::i18n::current_locale(cx);
                let mut current = menus.borrow_mut();
                if let Some(state) = current.as_mut()
                    && state.locale != locale
                {
                    let update = update_menu.borrow();
                    state.update = (update.label_for(locale).into(), update.enabled());
                    state.locale = locale;
                    cx.set_menus(app_menus(state));
                }
            }
        });
        (
            NativeHandles {
                tray,
                _shortcuts: shortcuts,
                _base_shortcuts: base_shortcuts,
                menus,
                update_menu,
                _locale_subscription: Some(locale_subscription),
                waiting: Waiting::default(),
            },
            errors,
        )
    }

    pub(crate) fn install_menu_actions(&self, cx: &mut App) {
        let events = self.clone();
        cx.on_action(move |_: &About, _| events.send(NativeEvent::About));
        let events = self.clone();
        cx.on_action(move |_: &CheckUpdate, _| {
            events.send(NativeEvent::Action(TrayAction::CheckUpdate))
        });
        let events = self.clone();
        cx.on_action(move |_: &Settings, _| events.send(NativeEvent::Action(TrayAction::Settings)));
        let events = self.clone();
        cx.on_action(move |_: &Quit, cx| {
            #[cfg(not(target_os = "macos"))]
            if crate::application::is_quit_drain_closing(cx) {
                return;
            }
            let _ = cx;
            events.send(NativeEvent::Quit);
        });
        let events = self.clone();
        cx.on_action(move |_: &NewNote, _| events.send(NativeEvent::NewNote));
        cx.on_action(|_: &HideApp, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
        cx.on_action(|_: &CloseWindow, cx| {
            on_active_window(cx, |window, cx| {
                crate::platform::windows::perform_close(window, cx)
            })
        });
        cx.on_action(|_: &ActualSize, cx| zoom::apply(zoom::Step::Reset, cx));
        cx.on_action(|_: &ZoomIn, cx| zoom::apply(zoom::Step::In, cx));
        cx.on_action(|_: &ZoomOut, cx| zoom::apply(zoom::Step::Out, cx));
        cx.on_action(|_: &ToggleFullScreen, cx| {
            on_active_window(cx, |window, _| window.toggle_fullscreen())
        });
        cx.on_action(|_: &Minimize, cx| on_active_window(cx, |window, _| window.minimize_window()));
        cx.on_action(|_: &Zoom, cx| on_active_window(cx, |window, _| window.zoom_window()));
        cx.on_action(|_: &Undo, cx| replay(cx, "cmd-z"));
        cx.on_action(|_: &Redo, cx| replay(cx, "cmd-shift-z"));
        cx.on_action(|_: &Cut, cx| replay(cx, "cmd-x"));
        cx.on_action(|_: &Copy, cx| replay(cx, "cmd-c"));
        cx.on_action(|_: &Paste, cx| replay(cx, "cmd-v"));
        cx.on_action(|_: &SelectAll, cx| replay(cx, "cmd-a"));
        cx.on_action(|_: &ReportBug, cx| cx.open_url(FEEDBACK_URL));
        cx.on_action(|_: &SuggestFeature, cx| cx.open_url(FEEDBACK_URL));
        cx.bind_keys(menu_bindings());
        #[cfg(not(target_os = "macos"))]
        cx.bind_keys(quit_bindings());
        cx.bind_keys(zoom_bindings());
    }

    /// macOS ⌘Q / ⌘⇧Q monitor: quits immediately on a fresh press and swallows held repeats so
    /// holding ⌘Q / ⌘⇧Q across a drain deadline cannot bypass the drain.
    #[cfg(target_os = "macos")]
    fn install_quit_keys(&self) {
        quit_monitor::install(self.clone());
    }

    /// Re-applies the app menu when its update item, full-screen title, or locale changes.
    pub fn sync_menus(&self, handles: &mut NativeHandles, state: MenuState, cx: &mut App) {
        let mut current = handles.menus.borrow_mut();
        if current.as_ref() != Some(&state) {
            cx.set_menus(app_menus(&state));
            *current = Some(state);
        }
    }

    pub fn poll(
        &self,
        handles: &mut NativeHandles,
        model: &TrayModel,
        main: WindowHandle<ApplicationView>,
        cx: &mut App,
    ) {
        let ready = main
            .update(cx, |view, _, _| view.native_ready())
            .unwrap_or(false);
        let mut incoming = Vec::new();
        if let Some(tray) = &mut handles.tray {
            if ready && let Err(error) = tray.update(model) {
                tracing::warn!(%error, "tray update failed");
            }
            incoming.extend(tray.poll().into_iter().map(NativeEvent::Action));
        }
        crate::platform::tray::pump_native_events();
        for _ in 0..64 {
            let Some(event) = self.next() else {
                break;
            };
            incoming.push(event);
        }
        let (events, refused) = handles.waiting.take(incoming, ready);
        for event in refused {
            tracing::warn!("Native event dropped while services start");
            if let NativeEvent::DeepLink { id, .. } = event {
                let _ = self.links.acknowledge(id);
            }
        }
        for event in events {
            let id = match &event {
                NativeEvent::DeepLink { id, .. } => Some(*id),
                _ => None,
            };
            let _ = main.update(cx, |view, window, cx| view.native_event(event, window, cx));
            if let Some(id) = id {
                let _ = self.links.acknowledge(id);
            }
        }
    }
}

/// An AppKit local event monitor: it sees ⌘Q and ⌘⇧Q in every window before the menu's key
/// equivalent, swallowing held key repeats so holding ⌘Q / ⌘⇧Q across a drain deadline cannot
/// bypass the drain.
#[cfg(target_os = "macos")]
mod quit_monitor {
    use std::ffi::CStr;

    use objc2::{
        class, msg_send,
        runtime::{AnyObject, Bool},
    };

    use super::{NativeEvent, NativeEvents};
    use crate::application::lifecycle::{QuitKeys, QuitSignal};

    const KEY_DOWN: usize = 10;
    const SHIFT: usize = 1 << 17;
    const CONTROL: usize = 1 << 18;
    const OPTION: usize = 1 << 19;
    const COMMAND: usize = 1 << 20;
    const DEVICE_INDEPENDENT: usize = 0xffff_0000;

    /// Matches Command-modified characters (not `charactersIgnoringModifiers`) so layouts like
    /// Dvorak–QWERTY ⌘—which switch to QWERTY while Command is held—treat ⌘X as Cut rather than
    /// Dvorak's un-modified `'q'`. Control and Option are excluded before calling this.
    ///
    /// SAFETY: `event` is a live NSEvent of a key type.
    unsafe fn is_q(event: *mut AnyObject) -> bool {
        unsafe {
            let characters: *mut AnyObject = msg_send![event, characters];
            if characters.is_null() {
                return false;
            }
            let text: *const std::ffi::c_char = msg_send![characters, UTF8String];
            !text.is_null() && CStr::from_ptr(text).to_bytes().eq_ignore_ascii_case(b"q")
        }
    }

    /// SAFETY: `event` is either null or a live `NSEvent`.
    unsafe fn handle_event(event: *mut AnyObject, events: &NativeEvents) -> *mut AnyObject {
        if event.is_null() {
            return event;
        }
        unsafe {
            let kind: usize = msg_send![event, type];
            let flags: usize = msg_send![event, modifierFlags];
            let flags = flags & DEVICE_INDEPENDENT;
            match kind {
                KEY_DOWN
                    if flags & COMMAND != 0 && flags & (CONTROL | OPTION) == 0 && is_q(event) =>
                {
                    let repeat: Bool = msg_send![event, isARepeat];
                    let mut keys = QuitKeys;
                    if keys.press(flags & SHIFT != 0, repeat.as_bool()) == Some(QuitSignal::Quit) {
                        events.send(NativeEvent::Quit);
                    }
                    std::ptr::null_mut()
                }
                _ => event,
            }
        }
    }

    pub fn install(events: NativeEvents) {
        let handler = block2::RcBlock::new(move |event: *mut AnyObject| -> *mut AnyObject {
            // SAFETY: AppKit passes a live NSEvent matching the monitor's mask.
            unsafe { handle_event(event, &events) }
        });
        let mask: u64 = 1 << KEY_DOWN;
        // SAFETY: AppKit copies the block and keeps the monitor for the process lifetime.
        let monitor: *mut AnyObject = unsafe {
            msg_send![class!(NSEvent), addLocalMonitorForEventsMatchingMask: mask, handler: &*handler]
        };
        if monitor.is_null() {
            tracing::warn!("⌘Q monitor is unavailable; the app menu handles Quit");
        }
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::CStr;

        use objc2::{
            class,
            encode::{Encode, Encoding},
            msg_send,
            rc::autoreleasepool,
            runtime::{AnyObject, Bool},
        };

        use super::*;

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct NSPoint {
            x: f64,
            y: f64,
        }

        // SAFETY: matches AppKit's 64-bit `NSPoint` / `CGPoint` ABI layout and encoding.
        unsafe impl Encode for NSPoint {
            const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
        }

        unsafe fn key_down_event(
            flags: usize,
            characters: &CStr,
            unmodified: &CStr,
            repeat: bool,
        ) -> *mut AnyObject {
            unsafe {
                let chars: *mut AnyObject =
                    msg_send![class!(NSString), stringWithUTF8String: characters.as_ptr()];
                let raw_chars: *mut AnyObject =
                    msg_send![class!(NSString), stringWithUTF8String: unmodified.as_ptr()];
                let event: *mut AnyObject = msg_send![
                    class!(NSEvent),
                    keyEventWithType: KEY_DOWN,
                    location: NSPoint { x: 0.0, y: 0.0 },
                    modifierFlags: flags,
                    timestamp: 0.0f64,
                    windowNumber: 0isize,
                    context: std::ptr::null_mut::<AnyObject>(),
                    characters: chars,
                    charactersIgnoringModifiers: raw_chars,
                    isARepeat: Bool::new(repeat),
                    keyCode: 0u16,
                ];
                assert!(!event.is_null(), "NSEvent factory must construct key event");
                event
            }
        }

        #[test]
        fn dvorak_qwerty_cmd_x_passes_through_while_cmd_q_quits_and_swallows_repeats() {
            autoreleasepool(|_| {
                let events = NativeEvents::default();

                // Dvorak–QWERTY ⌘X produces QWERTY 'x' with Command held and Dvorak 'q' without it.
                let cmd_x = unsafe { key_down_event(COMMAND, c"x", c"q", false) };
                assert_eq!(
                    unsafe { handle_event(cmd_x, &events) },
                    cmd_x,
                    "Dvorak–QWERTY ⌘X must pass through to Cut"
                );
                assert!(events.next().is_none());

                // Dvorak–QWERTY ⌘Q produces QWERTY 'q' with Command held and Dvorak '\'' without it.
                let cmd_q = unsafe { key_down_event(COMMAND, c"q", c"'", false) };
                assert!(
                    unsafe { handle_event(cmd_q, &events) }.is_null(),
                    "fresh ⌘Q must be swallowed by quit_monitor"
                );
                assert!(matches!(events.next(), Some(NativeEvent::Quit)));
                assert!(events.next().is_none());

                // Shifted ⌘⇧Q produces uppercase 'Q' and quits on a fresh press.
                let cmd_shift_q = unsafe { key_down_event(COMMAND | SHIFT, c"Q", c"\"", false) };
                assert!(unsafe { handle_event(cmd_shift_q, &events) }.is_null());
                assert!(matches!(events.next(), Some(NativeEvent::Quit)));
                assert!(events.next().is_none());

                // Held repeats of ⌘Q and ⌘⇧Q are swallowed without emitting Quit.
                for (flags, chars, unmodified) in
                    [(COMMAND, c"q", c"'"), (COMMAND | SHIFT, c"Q", c"\"")]
                {
                    let repeat = unsafe { key_down_event(flags, chars, unmodified, true) };
                    assert!(
                        unsafe { handle_event(repeat, &events) }.is_null(),
                        "held quit repeat must be swallowed"
                    );
                    assert!(events.next().is_none());
                }

                // Control and Option modifiers exclude the shortcut from quit_monitor.
                for flags in [COMMAND | OPTION, COMMAND | CONTROL] {
                    let event = unsafe { key_down_event(flags, c"q", c"q", false) };
                    assert_eq!(unsafe { handle_event(event, &events) }, event);
                    assert!(events.next().is_none());
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quitting_works_before_services_start_and_other_events_wait_in_order() {
        let mut waiting = Waiting::default();
        let (now, refused) = waiting.take(
            [
                NativeEvent::NewNote,
                NativeEvent::Action(TrayAction::Open),
                NativeEvent::Action(TrayAction::Settings),
                NativeEvent::Action(TrayAction::Quit),
                NativeEvent::Quit,
            ],
            false,
        );
        assert!(refused.is_empty());
        assert!(matches!(
            now.as_slice(),
            [
                NativeEvent::Action(TrayAction::Open),
                NativeEvent::Action(TrayAction::Quit),
                NativeEvent::Quit,
            ]
        ));
        let (now, _) = waiting.take([NativeEvent::About], true);
        assert!(matches!(
            now.as_slice(),
            [
                NativeEvent::NewNote,
                NativeEvent::Action(TrayAction::Settings),
                NativeEvent::About
            ]
        ));
    }

    #[gpui::test]
    fn single_press_quit_shortcut_and_app_menu_quit_immediately(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;

        struct TestView;
        impl gpui::Render for TestView {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::Empty
            }
        }

        let events = NativeEvents::default();
        cx.update(|cx| events.install_menu_actions(cx));
        let window: gpui::AnyWindowHandle = cx.add_window(|_, _| TestView).into();
        let menus = app_menus(&MenuState {
            update: (SharedString::new_static("Check for Updates…"), true),
            fullscreen: false,
            locale: crate::i18n::SOURCE_LOCALE,
        });
        let quit_action = menus
            .iter()
            .flat_map(|menu| &menu.items)
            .find_map(|item| match item {
                MenuItem::Action { action, .. } if action.as_any().is::<Quit>() => {
                    Some(action.boxed_clone())
                }
                _ => None,
            })
            .expect("app menu must include Quit action");
        cx.update(|cx| cx.dispatch_action(quit_action.as_ref()));
        assert!(matches!(events.next(), Some(NativeEvent::Quit)));
        assert!(events.next().is_none());

        #[cfg(target_os = "macos")]
        {
            let handled = cx
                .update(|cx| {
                    cx.update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        window.dispatch_keystroke(Keystroke::parse("cmd-q").unwrap(), cx)
                    })
                })
                .unwrap();
            assert!(
                !handled,
                "macOS keeps cmd-q menu-only in GPUI so quit_monitor enforces the key-repeat guard"
            );
            assert!(events.next().is_none());
        }

        #[cfg(not(target_os = "macos"))]
        {
            let handled = cx
                .update(|cx| {
                    cx.update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        window.dispatch_keystroke(Keystroke::parse("ctrl-q").unwrap(), cx)
                    })
                })
                .unwrap();
            assert!(handled, "quit shortcut must be handled on the first press");
            assert!(matches!(events.next(), Some(NativeEvent::Quit)));
            assert!(events.next().is_none());
        }
    }

    /// A launch the running app can't take fails, so it isn't reported as opened.
    #[test]
    fn a_relaunch_fails_when_the_running_app_cant_take_it() {
        let events = NativeEvents::default();
        let links = |count: usize| {
            (0..count)
                .map(|n| format!("anarlog-staging://auth/callback?code={n}"))
                .collect::<Vec<_>>()
        };
        assert!(!events.open_urls(links(QUEUE + 1)));
        assert!(
            events.next().is_none(),
            "a batch is taken whole or not at all"
        );

        for _ in 0..QUEUE {
            events.sender.try_send(NativeEvent::NewNote).unwrap();
        }
        assert!(!events.relaunched(Vec::new()));
    }

    #[test]
    fn base_record_shortcut_retries_transient_failures_with_backoff_but_never_retries_declines() {
        use crate::platform::shortcuts::BoundShortcut;

        let mut monitor = BaseShortcutRetry::new(2, Duration::from_secs(1));

        // Transient failure while dictation is disabled schedules exponential retries up to limit.
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 1,
                    message: "portal starting".into(),
                },
                false,
            ),
            BaseShortcutAction::ScheduleRetry {
                delay: Duration::from_secs(1),
            }
        );
        assert!(monitor.take_retry_due(false));
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 2,
                    message: "still starting".into(),
                },
                false,
            ),
            BaseShortcutAction::ScheduleRetry {
                delay: Duration::from_secs(2),
            }
        );
        assert!(monitor.take_retry_due(false));
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Failed {
                    request_id: 3,
                    message: "unavailable".into(),
                },
                false,
            ),
            BaseShortcutAction::Exhausted {
                message: "unavailable".into(),
            }
        );

        // Portal recovery resets backoff, and SessionClosed schedules a fresh retry outside dictation.
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Bound {
                    request_id: 4,
                    shortcuts: vec![BoundShortcut {
                        id: "record".into(),
                        trigger_description: "Ctrl+Shift+R".into(),
                    }],
                },
                false,
            ),
            BaseShortcutAction::None
        );
        assert_eq!(
            monitor.on_outcome(&PortalBindingOutcome::SessionClosed, false),
            BaseShortcutAction::ScheduleRetry {
                delay: Duration::from_secs(1),
            }
        );
        // If dictation becomes configured before the retry fires, do not overwrite its bindings.
        assert!(!monitor.take_retry_due(true));

        // Explicit declines must NEVER schedule an automatic retry.
        assert_eq!(
            monitor.on_outcome(
                &PortalBindingOutcome::Declined {
                    request_id: 5,
                    message: "user declined".into(),
                },
                false,
            ),
            BaseShortcutAction::None
        );
        assert_eq!(
            monitor.on_outcome(&PortalBindingOutcome::SessionClosed, false),
            BaseShortcutAction::None
        );
        assert!(!monitor.take_retry_due(false));
    }

    #[test]
    fn app_menus_builds_localized_structure_and_tracks_locale_in_state() {
        let en = MenuState {
            update: (UpdateMenu::CheckForUpdate.label_for("en").into(), true),
            fullscreen: false,
            locale: "en",
        };
        let ko = MenuState {
            update: (UpdateMenu::CheckForUpdate.label_for("ko").into(), true),
            fullscreen: false,
            locale: "ko",
        };
        let ja = MenuState {
            update: (UpdateMenu::CheckForUpdate.label_for("ja").into(), true),
            fullscreen: false,
            locale: "ja",
        };
        assert_ne!(en, ko, "locale changes must trigger a menu rebuild");
        let en_menus = app_menus(&en);
        let ko_menus = app_menus(&ko);
        let ja_menus = app_menus(&ja);
        assert_eq!(en_menus.len(), 6);
        assert_eq!(ko_menus.len(), 6);
        assert_eq!(en_menus[0].name, "Anarlog");
        assert_eq!(ko_menus[0].name, "Anarlog");
        assert_eq!(en_menus[1].name, "File");
        assert_eq!(ko_menus[1].name, "파일");
        assert_eq!(ko_menus[2].name, "편집");
        assert_eq!(ko_menus[3].name, "보기");
        assert_eq!(
            ko_menus[4].name,
            if cfg!(target_os = "macos") {
                "Window"
            } else {
                "윈도우"
            }
        );
        assert_eq!(ko_menus[5].name, "도움말");
        assert_ne!(ko_menus[1].name, en_menus[1].name);
        assert_eq!(ja_menus[1].name, "ファイル");

        fn action_names(menu: &Menu) -> Vec<&str> {
            menu.items
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Action { name, .. } => Some(name.as_ref()),
                    _ => None,
                })
                .collect()
        }
        assert_eq!(
            action_names(&ko_menus[0]),
            vec![
                "Anarlog에 관하여",
                "업데이트 확인",
                "설정",
                "Anarlog 가리기",
                "기타 가리기",
                "모두 보기",
                "종료",
            ]
        );
    }
}
