use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::{Arc, Mutex, atomic::AtomicBool, mpsc},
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
        shortcuts::{NativeShortcuts, is_record_shortcut_id},
        tray::{NativeTray, TrayAction, TrayAdapter, TrayModel, UpdateMenu},
    },
    recording_shortcut::{RecordingHotkeys, ShortcutHub},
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
    quits: futures::channel::mpsc::UnboundedSender<()>,
    quit_requests: Arc<Mutex<Option<futures::channel::mpsc::UnboundedReceiver<()>>>>,
}

pub struct NativeHandles {
    pub tray: Option<NativeTray>,
    _shortcuts: Option<Rc<RefCell<ShortcutHub<NativeShortcuts>>>>,
    _portal_outcomes: Option<Task<()>>,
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
        let (quits, quit_requests) = futures::channel::mpsc::unbounded();
        Self {
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
            links: NativeDeepLinks::default(),
            quits,
            quit_requests: Arc::new(Mutex::new(Some(quit_requests))),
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

    /// A deep link is waiting to open: from the launch arguments or, on macOS, from the OS as
    /// the app starts.
    pub fn has_links(&self) -> bool {
        [false, true].into_iter().any(|shares| {
            self.links
                .pending(shares)
                .is_ok_and(|links| !links.is_empty())
        })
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

    /// Every quit entry point lands here; unlike the polled queue, it never drops a request.
    fn quit(&self) {
        let _ = self.quits.unbounded_send(());
    }

    /// The tray menu's Quit click joins every other quit as it arrives.
    fn route_tray_quits(&self) {
        let quits = self.quits.clone();
        crate::platform::tray::on_quit(move || {
            let _ = quits.unbounded_send(());
        });
    }

    #[cfg(test)]
    fn take_quits(&self) -> usize {
        let mut requests = self.quit_requests.lock().unwrap();
        let Some(requests) = requests.as_mut() else {
            return 0;
        };
        std::iter::from_fn(|| requests.try_recv().ok()).count()
    }

    /// Runs `quit` on the main thread as soon as a quit arrives, not on the next native tick.
    pub fn route_quits(&self, cx: &mut App, mut quit: impl FnMut(&mut App) + 'static) {
        let Some(mut requests) = self.quit_requests.lock().ok().and_then(|mut r| r.take()) else {
            return;
        };
        cx.spawn(async move |cx| {
            while requests.next().await.is_some() {
                cx.update(&mut quit);
            }
        })
        .detach();
    }

    pub fn attach(&self, cx: &mut App) -> (NativeHandles, Vec<String>) {
        let mut errors = Vec::new();
        self.route_tray_quits();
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
        let record_gate = portal_mode.then(|| Arc::new(std::sync::Mutex::new(None::<Arc<str>>)));
        let dictation_route = crate::dictation::shortcut::router_with_gates(
            dictation.clone(),
            armed_gate.clone(),
            cancel_active.clone(),
        );
        let record_route_gate = record_gate.clone();
        // Global shortcuts are registered reactively once stored preferences load so a disabled
        // or rebound recording shortcut never grabs OS keys at startup.
        let shortcuts: Result<NativeShortcuts> = NativeShortcuts::new(move |id, pressed| {
            if dictation_route(&id, pressed) {
                return;
            }
            if pressed && is_record_shortcut_id(&id) {
                if let Some(gate) = &record_route_gate {
                    let active = gate.lock().unwrap_or_else(|e| e.into_inner());
                    if active.as_deref() != Some(id.as_ref()) {
                        return;
                    }
                }
                let _ = sender.try_send(NativeEvent::Action(TrayAction::StartMeeting));
            }
        });
        let (shortcuts, portal_outcomes_task) = match shortcuts {
            Ok(mut shortcuts) => {
                let raw_portal_outcomes = shortcuts.take_portal_outcomes();
                let hub = Rc::new(RefCell::new(ShortcutHub::new(
                    shortcuts,
                    record_gate,
                    dictation_configured,
                )));
                let (recording_portal_outcomes, dictation_portal_outcomes, fanout_task) =
                    match raw_portal_outcomes {
                        Some(mut raw_outcomes) => {
                            let (recording_tx, recording_rx) = futures::channel::mpsc::unbounded();
                            let (dictation_tx, dictation_rx) = futures::channel::mpsc::unbounded();
                            let task = cx.spawn(async move |_| {
                                while let Some(outcome) = raw_outcomes.next().await {
                                    let _ = recording_tx.unbounded_send(outcome.clone());
                                    let _ = dictation_tx.unbounded_send(outcome);
                                }
                            });
                            (Some(recording_rx), Some(dictation_rx), Some(task))
                        }
                        None => (None, None, None),
                    };
                cx.set_global(RecordingHotkeys {
                    hub: hub.clone(),
                    portal_outcomes: recording_portal_outcomes,
                });
                cx.set_global(crate::dictation::shortcut::NativeHotkeys {
                    hub: hub.clone(),
                    sender: dictation,
                    events: dictation_events,
                    portal_outcomes: dictation_portal_outcomes,
                    armed_gate,
                    cancel_active,
                });
                (Some(hub), fanout_task)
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
                _portal_outcomes: portal_outcomes_task,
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
            events.quit();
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

/// Answers the quit Apple Events waiting on this quit's outcome; only macOS has them.
pub fn answer_quit_events(quitting: bool) {
    #[cfg(target_os = "macos")]
    quit_monitor::answer_quit_events(quitting);
    #[cfg(not(target_os = "macos"))]
    let _ = quitting;
}

/// An AppKit local event monitor: it sees ⌘Q and ⌘⇧Q in every window before the menu's key
/// equivalent, swallowing held key repeats so holding ⌘Q / ⌘⇧Q across a drain deadline cannot
/// bypass the drain.
#[cfg(target_os = "macos")]
mod quit_monitor {
    use std::ffi::CStr;

    use objc2::{
        class,
        encode::{Encode, Encoding},
        msg_send,
        runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
        sel,
    };

    use super::NativeEvents;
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
    pub(super) unsafe fn handle_event(
        event: *mut AnyObject,
        events: &NativeEvents,
    ) -> *mut AnyObject {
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
                        events.quit();
                    }
                    std::ptr::null_mut()
                }
                _ => event,
            }
        }
    }

    const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const QUIT_APPLICATION: u32 = u32::from_be_bytes(*b"quit");

    const ERROR_NUMBER: u32 = u32::from_be_bytes(*b"errn");
    const USER_CANCELED: i32 = -128;

    static QUITS: std::sync::Mutex<Option<futures::channel::mpsc::UnboundedSender<()>>> =
        std::sync::Mutex::new(None);
    /// Quit Apple Events still waiting for their quit's outcome.
    static SUSPENDED: std::sync::Mutex<Vec<Suspension>> = std::sync::Mutex::new(Vec::new());

    /// An `NSAppleEventManagerSuspensionID`.
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    struct Suspension(*const std::ffi::c_void);

    // SAFETY: an opaque id that only the main thread passes back to the Apple Event manager.
    unsafe impl Send for Suspension {}

    // SAFETY: matches `NSAppleEventManagerSuspensionID`, a pointer to an opaque struct.
    unsafe impl Encode for Suspension {
        const ENCODING: Encoding =
            Encoding::Pointer(&Encoding::Struct("__NSAppleEventManagerSuspension", &[]));
    }

    fn event_manager() -> *mut AnyObject {
        // SAFETY: the shared manager lives for the process.
        unsafe { msg_send![class!(NSAppleEventManager), sharedAppleEventManager] }
    }

    extern "C-unwind" fn handle_quit_event(
        _: &AnyObject,
        _: Sel,
        _: *mut AnyObject,
        _: *mut AnyObject,
    ) {
        // SAFETY: AppKit calls this on the main thread while it dispatches the quit event.
        let suspension: Suspension =
            unsafe { msg_send![event_manager(), suspendCurrentAppleEvent] };
        if !suspension.0.is_null() {
            SUSPENDED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(suspension);
        }
        if let Some(quits) = &*QUITS.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = quits.unbounded_send(());
        }
    }

    /// Answers every quit Apple Event still waiting: success as the app quits, "User canceled"
    /// when the quit stopped, so a logout or shutdown is cancelled instead of timing out.
    pub fn answer_quit_events(quitting: bool) {
        let suspended = std::mem::take(&mut *SUSPENDED.lock().unwrap_or_else(|e| e.into_inner()));
        let manager = event_manager();
        for suspension in suspended {
            // SAFETY: each id came from `suspendCurrentAppleEvent` and is resumed only once, on
            // the main thread that quit runs on.
            unsafe {
                if !quitting {
                    let reply: *mut AnyObject =
                        msg_send![manager, replyAppleEventForSuspensionID: suspension];
                    let code: *mut AnyObject = msg_send![
                        class!(NSAppleEventDescriptor),
                        descriptorWithInt32: USER_CANCELED
                    ];
                    let _: () =
                        msg_send![reply, setParamDescriptor: code, forKeyword: ERROR_NUMBER];
                }
                let _: () = msg_send![manager, resumeWithSuspensionID: suspension];
            }
        }
    }

    /// The Dock's Quit, `NSRunningApplication.terminate` and logout or shutdown send the quit
    /// Apple Event, which AppKit's own handler answers by terminating at once, skipping the drain.
    /// The event waits for the quit's outcome (`answer_quit_events`) while the drain runs.
    pub(super) fn install_quit_event(events: &NativeEvents) -> *mut AnyObject {
        *QUITS.lock().unwrap_or_else(|e| e.into_inner()) = Some(events.quits.clone());
        let class = AnyClass::get(c"AnarlogQuitEvents").unwrap_or_else(|| {
            let mut decl = ClassBuilder::new(c"AnarlogQuitEvents", class!(NSObject))
                .expect("AnarlogQuitEvents is registered once");
            // SAFETY: the signature matches `handleQuitEvent:withReplyEvent:`.
            unsafe {
                decl.add_method(
                    sel!(handleQuitEvent:withReplyEvent:),
                    handle_quit_event
                        as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
                );
            }
            decl.register()
        });
        // SAFETY: the Apple Event manager keeps an unretained handler, so it is never released.
        unsafe {
            let handler: *mut AnyObject = msg_send![class, new];
            let manager = event_manager();
            let _: () = msg_send![
                manager,
                setEventHandler: handler,
                andSelector: sel!(handleQuitEvent:withReplyEvent:),
                forEventClass: CORE_EVENT_CLASS,
                andEventID: QUIT_APPLICATION
            ];
            handler
        }
    }

    pub fn install(events: NativeEvents) {
        install_quit_event(&events);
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
    pub(super) mod tests {
        use std::ffi::CStr;

        use objc2::{
            class,
            encode::{Encode, Encoding, RefEncode},
            msg_send,
            rc::{Retained, autoreleasepool},
            runtime::{AnyObject, Bool},
        };

        use super::*;

        /// The quit Apple Event handler is process-wide, so one test installs it at a time.
        pub(in crate::native_events) static QUIT_EVENT_HANDLER: std::sync::Mutex<()> =
            std::sync::Mutex::new(());

        const ANSWER: u32 = u32::from_be_bytes(*b"ansr");

        #[repr(C)]
        struct AeDesc {
            kind: u32,
            data: *mut std::ffi::c_void,
        }

        // SAFETY: matches the Apple Event Manager's `AEDesc`.
        unsafe impl RefEncode for AeDesc {
            const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct(
                "AEDesc",
                &[
                    Encoding::UInt,
                    Encoding::Pointer(&Encoding::Pointer(&Encoding::Struct(
                        "OpaqueAEDataStorageType",
                        &[],
                    ))),
                ],
            ));
        }

        /// Hands the handler a quit Apple Event as AppKit does; returns the reply it answers.
        fn dispatch_quit() -> Retained<AnyObject> {
            // SAFETY: plain Foundation calls; both events outlive the dispatch.
            unsafe {
                let target: *mut AnyObject = msg_send![
                    class!(NSAppleEventDescriptor),
                    descriptorWithProcessIdentifier: std::process::id() as i32
                ];
                let event = |id: u32| {
                    let event: *mut AnyObject = msg_send![
                        class!(NSAppleEventDescriptor),
                        appleEventWithEventClass: CORE_EVENT_CLASS,
                        eventID: id,
                        targetDescriptor: target,
                        returnID: -1i16,
                        transactionID: 0i32
                    ];
                    Retained::retain(event).expect("an Apple Event")
                };
                let (quit, reply) = (event(QUIT_APPLICATION), event(ANSWER));
                let quit_desc: *const AeDesc = msg_send![&*quit, aeDesc];
                let reply_desc: *const AeDesc = msg_send![&*reply, aeDesc];
                let status: i16 = msg_send![
                    event_manager(),
                    dispatchRawAppleEvent: quit_desc,
                    withRawReply: reply_desc.cast_mut(),
                    handlerRefCon: std::ptr::null_mut::<std::ffi::c_void>()
                ];
                assert_eq!(status, 0);
                reply
            }
        }

        fn error_number(reply: &AnyObject) -> Option<i32> {
            // SAFETY: `reply` is a live Apple Event descriptor.
            unsafe {
                let code: *mut AnyObject =
                    msg_send![reply, paramDescriptorForKeyword: ERROR_NUMBER];
                (!code.is_null()).then(|| msg_send![code, int32Value])
            }
        }

        /// A stopped quit answers every quit Apple Event it held "User canceled", which cancels
        /// a logout or shutdown; a quit that goes ahead answers its event once, with success.
        #[test]
        fn the_quit_apple_event_waits_for_the_quit_and_gets_its_outcome() {
            let _handler_owner = QUIT_EVENT_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
            autoreleasepool(|_| {
                let events = NativeEvents::default();
                install_quit_event(&events);

                // The Dock's Quit is retried while the first one still waits.
                let stopped = [dispatch_quit(), dispatch_quit()];
                assert_eq!(events.take_quits(), 2);
                answer_quit_events(false);
                for reply in &stopped {
                    assert_eq!(error_number(reply), Some(USER_CANCELED));
                }

                let quitting = dispatch_quit();
                assert_eq!(events.take_quits(), 1);
                answer_quit_events(true);
                answer_quit_events(false);
                assert_eq!(
                    error_number(&quitting),
                    None,
                    "an event answered with success is not answered again"
                );
            });
        }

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

        pub(in crate::native_events) unsafe fn key_down_event(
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
                assert_eq!(events.take_quits(), 0);

                // Dvorak–QWERTY ⌘Q produces QWERTY 'q' with Command held and Dvorak '\'' without it.
                let cmd_q = unsafe { key_down_event(COMMAND, c"q", c"'", false) };
                assert!(
                    unsafe { handle_event(cmd_q, &events) }.is_null(),
                    "fresh ⌘Q must be swallowed by quit_monitor"
                );
                assert_eq!(events.take_quits(), 1);

                // Shifted ⌘⇧Q produces uppercase 'Q' and quits on a fresh press.
                let cmd_shift_q = unsafe { key_down_event(COMMAND | SHIFT, c"Q", c"\"", false) };
                assert!(unsafe { handle_event(cmd_shift_q, &events) }.is_null());
                assert_eq!(events.take_quits(), 1);

                // Held repeats of ⌘Q and ⌘⇧Q are swallowed without emitting Quit.
                for (flags, chars, unmodified) in
                    [(COMMAND, c"q", c"'"), (COMMAND | SHIFT, c"Q", c"\"")]
                {
                    let repeat = unsafe { key_down_event(flags, chars, unmodified, true) };
                    assert!(
                        unsafe { handle_event(repeat, &events) }.is_null(),
                        "held quit repeat must be swallowed"
                    );
                    assert_eq!(events.take_quits(), 0);
                }

                // Control and Option modifiers exclude the shortcut from quit_monitor.
                for flags in [COMMAND | OPTION, COMMAND | CONTROL] {
                    let event = unsafe { key_down_event(flags, c"q", c"q", false) };
                    assert_eq!(unsafe { handle_event(event, &events) }, event);
                    assert_eq!(events.take_quits(), 0);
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
        assert_eq!(events.take_quits(), 1);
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
            assert_eq!(events.take_quits(), 0);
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
            assert_eq!(events.take_quits(), 1);
            assert!(events.next().is_none());
        }
    }

    #[gpui::test]
    fn every_quit_entry_point_reaches_the_one_quit_path_without_waiting_for_a_tick(
        cx: &mut gpui::TestAppContext,
    ) {
        let events = NativeEvents::default();
        let quits = Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            events.install_menu_actions(cx);
            let quits = quits.clone();
            events.route_quits(cx, move |_| quits.set(quits.get() + 1));
        });
        let mut expected = 0;
        let mut reaches = |name: &str, cx: &mut gpui::TestAppContext| {
            cx.run_until_parked();
            expected += 1;
            assert_eq!(quits.get(), expected, "{name} must reach the quit path");
        };

        // The app menu's Quit, and ctrl-q on Windows and Linux.
        cx.update(|cx| cx.dispatch_action(&Quit));
        reaches("the Quit action", cx);

        events.route_tray_quits();
        crate::platform::tray::menu_event(tray_icon::menu::MenuEvent {
            id: tray_icon::menu::MenuId::new("anlg_tray_quit"),
        });
        reaches("the tray menu's Quit click", cx);

        #[cfg(target_os = "macos")]
        {
            use objc2::{msg_send, rc::autoreleasepool, runtime::AnyObject};

            autoreleasepool(|_| {
                // SAFETY: a live key-down NSEvent, as AppKit hands the monitor.
                let cmd_q =
                    unsafe { quit_monitor::tests::key_down_event(1 << 20, c"q", c"q", false) };
                assert!(unsafe { quit_monitor::handle_event(cmd_q, &events) }.is_null());
            });
            reaches("⌘Q", cx);

            let _handler_owner = quit_monitor::tests::QUIT_EVENT_HANDLER
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let handler = quit_monitor::install_quit_event(&events);
            // SAFETY: the handler registered for the quit Apple Event, called as AppKit calls it.
            let _: () = unsafe {
                msg_send![
                    handler,
                    handleQuitEvent: std::ptr::null_mut::<AnyObject>(),
                    withReplyEvent: std::ptr::null_mut::<AnyObject>()
                ]
            };
            reaches("the Dock's quit Apple Event", cx);
        }
        assert!(
            events.next().is_none(),
            "no quit goes through the polled queue"
        );
    }

    /// A launch link holds back a pending update's install, so the link isn't lost to the relaunch.
    #[test]
    fn a_launch_link_is_reported_until_it_opens() {
        let events = NativeEvents::default();
        assert!(!events.has_links());
        assert!(events.open_urls(vec!["anarlog://auth/callback?code=1".into()]));
        assert!(events.has_links());
        let Some(NativeEvent::DeepLink { id, .. }) = events.next() else {
            panic!("the link is queued");
        };
        assert!(events.has_links(), "a queued link hasn't opened yet");
        events.links.acknowledge(id).unwrap();
        assert!(!events.has_links());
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
