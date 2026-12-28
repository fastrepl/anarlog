mod schedule;

use std::{
    borrow::Cow,
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use desktop_runtime::{Result, ServiceError};

pub use schedule::{ScheduleEvent, agenda_sections, menu_bar_title};

const TRAY_ID: &str = "anlg-tray";

static VISIBLE: AtomicBool = AtomicBool::new(true);

pub fn set_visible(visible: bool) {
    VISIBLE.store(visible, Ordering::Relaxed);
}

type Quit = Box<dyn Fn() + Send>;
type MenuEvents = (
    std::sync::mpsc::Sender<tray_icon::menu::MenuEvent>,
    std::sync::Mutex<std::sync::mpsc::Receiver<tray_icon::menu::MenuEvent>>,
);

static QUIT: std::sync::Mutex<Option<Quit>> = std::sync::Mutex::new(None);
static MENU_EVENTS: std::sync::LazyLock<MenuEvents> = std::sync::LazyLock::new(|| {
    let (sender, receiver) = std::sync::mpsc::channel();
    (sender, std::sync::Mutex::new(receiver))
});

pub fn on_quit(quit: impl Fn() + Send + 'static) {
    *QUIT.lock().unwrap_or_else(|error| error.into_inner()) = Some(Box::new(quit));
}

pub(crate) fn menu_event(event: tray_icon::menu::MenuEvent) {
    if event.id.0 == QUIT_ID
        && let Some(quit) = &*QUIT.lock().unwrap_or_else(|error| error.into_inner())
    {
        quit();
        return;
    }
    let _ = MENU_EVENTS.0.send(event);
}

const QUIT_ID: &str = "anlg_tray_quit";

const AGENDA_PREFIX: &str = "anlg_tray_agenda_";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    StartMeeting,
    Settings,
    ToggleShowEvents,
    CheckUpdate,
    Hide,
    Quit,
    Agenda(Arc<str>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateMenu {
    #[default]
    CheckForUpdate,
    Available(Arc<str>),
    Downloading(Arc<str>, Option<u8>),
    RestartToApply(Arc<str>),
    Failed(Arc<str>, Arc<str>),
}

impl UpdateMenu {
    pub fn label_for(&self, locale: &str) -> Cow<'static, str> {
        let msgid = match self {
            Self::CheckForUpdate | Self::Available(_) | Self::Failed(..) => "Check for Updates",
            Self::Downloading(..) => "Downloading...",
            Self::RestartToApply(_) => "Restart to Apply Update",
        };
        crate::i18n::t_for(locale, msgid)
    }

    pub fn enabled(&self) -> bool {
        !matches!(self, Self::Downloading(..))
    }

    fn available(&self) -> bool {
        matches!(
            self,
            Self::Available(_) | Self::Downloading(..) | Self::RestartToApply(_)
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    pub recording: bool,
    pub degraded: bool,
    pub update: UpdateMenu,
    pub show_events: bool,
    pub schedule: Arc<[ScheduleEvent]>,
    pub recording_title: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayIcon {
    Default,
    Degraded,
    UpdateAvailable,
    Recording(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrayItem {
    Heading(String),
    Item {
        id: String,
        label: String,
        enabled: bool,
    },
    Check {
        id: String,
        label: String,
        checked: bool,
    },
    Separator,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrayModel {
    pub items: Vec<TrayItem>,
    pub title: Option<String>,
    pub icon: TrayIcon,
}

const RECORDING_FRAME_MS: f64 = 250.0;

pub fn version_label() -> String {
    use crate::platform::package;
    format!(
        "v{} ({})",
        package::VERSION,
        package::tray_channel(package::channel())
    )
}

fn item(id: &str, label: impl Into<String>, enabled: bool) -> TrayItem {
    TrayItem::Item {
        id: id.into(),
        label: label.into(),
        enabled,
    }
}

impl TrayModel {
    pub fn new(state: &TrayState, now_ms: f64) -> Self {
        Self::new_for_locale(state, now_ms, crate::i18n::active_locale())
    }

    pub fn new_for_locale(state: &TrayState, now_ms: f64, locale: &str) -> Self {
        let tr = |msgid: &str| crate::i18n::t_for(locale, msgid);
        let mut items = Vec::new();
        for section in agenda_sections(&state.schedule, now_ms, state.show_events) {
            items.push(TrayItem::Heading(tr(section.label).into_owned()));
            items.extend(
                section
                    .events
                    .into_iter()
                    .map(|event| item(&format!("{AGENDA_PREFIX}{}", event.id), event.label, true)),
            );
        }
        items.extend([
            TrayItem::Check {
                id: "anlg_tray_show_events".into(),
                label: tr("Show events in menu bar").into_owned(),
                checked: state.show_events,
            },
            TrayItem::Separator,
            item("anlg_tray_open", tr("Open Anarlog"), true),
            item(
                "anlg_tray_start",
                tr("Start a new meeting"),
                !state.recording,
            ),
            item("anlg_tray_settings", tr("Settings"), true),
            TrayItem::Separator,
            item("anlg_tray_version", version_label(), false),
            item(
                "anlg_tray_check_update",
                state.update.label_for(locale),
                state.update.enabled(),
            ),
            TrayItem::Separator,
            item("anlg_tray_hide", tr("Hide"), true),
            item("anlg_tray_quit", tr("Quit"), true),
        ]);
        let icon = if state.recording && !state.degraded {
            TrayIcon::Recording((now_ms / RECORDING_FRAME_MS) as usize % RECORDING_FRAMES.len())
        } else if state.update.available() {
            TrayIcon::UpdateAvailable
        } else if state.degraded {
            TrayIcon::Degraded
        } else {
            TrayIcon::Default
        };
        Self {
            items,
            title: menu_bar_title(
                &state.schedule,
                now_ms,
                state.show_events,
                state.recording,
                state.recording_title.as_deref(),
            ),
            icon,
        }
    }
}

pub fn action_for(model: &TrayModel, id: &str) -> Option<TrayAction> {
    let enabled = model.items.iter().any(|item| match item {
        TrayItem::Item {
            id: item, enabled, ..
        } => item == id && *enabled,
        TrayItem::Check { id: item, .. } => item == id,
        _ => false,
    });
    if !enabled {
        return None;
    }
    if let Some(event) = id.strip_prefix(AGENDA_PREFIX) {
        return Some(TrayAction::Agenda(event.into()));
    }
    Some(match id {
        "anlg_tray_show_events" => TrayAction::ToggleShowEvents,
        "anlg_tray_open" => TrayAction::Open,
        "anlg_tray_start" => TrayAction::StartMeeting,
        "anlg_tray_settings" => TrayAction::Settings,
        "anlg_tray_check_update" => TrayAction::CheckUpdate,
        "anlg_tray_hide" => TrayAction::Hide,
        QUIT_ID => TrayAction::Quit,
        _ => return None,
    })
}

const RECORDING_FRAMES: [&[u8]; 3] = [
    include_bytes!("../../assets/tray/tray_recording_0.png"),
    include_bytes!("../../assets/tray/tray_recording_1.png"),
    include_bytes!("../../assets/tray/tray_recording_2.png"),
];

fn icon_bytes(icon: TrayIcon) -> &'static [u8] {
    match icon {
        TrayIcon::Default => include_bytes!("../../assets/tray/tray_default.png"),
        TrayIcon::Degraded => include_bytes!("../../assets/tray/tray_degraded.png"),
        TrayIcon::UpdateAvailable => include_bytes!("../../assets/tray/tray_update.png"),
        TrayIcon::Recording(frame) => RECORDING_FRAMES[frame % RECORDING_FRAMES.len()],
    }
}

#[cfg(any(target_os = "macos", test))]
fn icon_as_template(icon: TrayIcon) -> bool {
    !matches!(icon, TrayIcon::Degraded)
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

const MACOS_ICON_MARGIN: u32 = 8;

fn native_icon(icon: TrayIcon) -> Result<tray_icon::Icon> {
    let mut image = image::load_from_memory(icon_bytes(icon))
        .map_err(failure)?
        .into_rgba8();
    if cfg!(target_os = "macos") {
        let mut canvas = image::RgbaImage::new(
            image.width() + 2 * MACOS_ICON_MARGIN,
            image.height() + 2 * MACOS_ICON_MARGIN,
        );
        image::imageops::replace(
            &mut canvas,
            &image,
            MACOS_ICON_MARGIN.into(),
            MACOS_ICON_MARGIN.into(),
        );
        image = canvas;
    }
    let (width, height) = image.dimensions();
    tray_icon::Icon::from_rgba(image.into_raw(), width, height).map_err(failure)
}

enum LiveItem {
    Item(tray_icon::menu::MenuItem),
    Check(tray_icon::menu::CheckMenuItem),
}

struct LiveMenu {
    items: Vec<TrayItem>,
    live: Vec<Option<LiveItem>>,
}

fn same_layout(a: &[TrayItem], b: &[TrayItem]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (TrayItem::Heading(_), TrayItem::Heading(_))
            | (TrayItem::Separator, TrayItem::Separator) => true,
            (TrayItem::Item { id: a, .. }, TrayItem::Item { id: b, .. })
            | (TrayItem::Check { id: a, .. }, TrayItem::Check { id: b, .. }) => a == b,
            _ => false,
        })
}

fn same_row(a: &TrayItem, b: &TrayItem) -> bool {
    match (a, b) {
        (TrayItem::Item { id: a, .. }, TrayItem::Item { id: b, .. })
        | (TrayItem::Check { id: a, .. }, TrayItem::Check { id: b, .. }) => a == b,
        _ => false,
    }
}

impl LiveMenu {
    fn refresh(&mut self, items: &[TrayItem]) -> bool {
        let same = same_layout(&self.items, items);
        for (index, (live, old)) in self.live.iter().zip(&mut self.items).enumerate() {
            let new = if same {
                items.get(index)
            } else {
                items.iter().find(|new| same_row(old, new))
            };
            let Some(new) = new.filter(|new| *new != old) else {
                continue;
            };
            match (live, new) {
                (Some(LiveItem::Item(item)), TrayItem::Heading(label)) => item.set_text(label),
                (Some(LiveItem::Item(item)), TrayItem::Item { label, enabled, .. }) => {
                    item.set_text(label);
                    item.set_enabled(*enabled);
                }
                (Some(LiveItem::Check(item)), TrayItem::Check { label, checked, .. }) => {
                    item.set_text(label);
                    item.set_checked(*checked);
                }
                _ => {}
            }
            *old = new.clone();
        }
        same
    }
}

fn native_menu(items: &[TrayItem]) -> Result<(tray_icon::menu::Menu, LiveMenu)> {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    let menu = Menu::new();
    let mut live = Vec::with_capacity(items.len());
    for (index, entry) in items.iter().enumerate() {
        let appended = match entry {
            TrayItem::Heading(label) => {
                let item = MenuItem::with_id(
                    format!("{AGENDA_PREFIX}section_{index}"),
                    label,
                    false,
                    None,
                );
                let appended = menu.append(&item);
                live.push(Some(LiveItem::Item(item)));
                appended
            }
            TrayItem::Item { id, label, enabled } => {
                let item = MenuItem::with_id(id.as_str(), label, *enabled, None);
                let appended = menu.append(&item);
                live.push(Some(LiveItem::Item(item)));
                appended
            }
            TrayItem::Check { id, label, checked } => {
                let item = CheckMenuItem::with_id(id.as_str(), label, true, *checked, None);
                let appended = menu.append(&item);
                live.push(Some(LiveItem::Check(item)));
                appended
            }
            TrayItem::Separator => {
                live.push(None);
                menu.append(&PredefinedMenuItem::separator())
            }
        };
        appended.map_err(failure)?;
    }
    Ok((
        menu,
        LiveMenu {
            items: items.to_vec(),
            live,
        },
    ))
}

pub trait TrayAdapter {
    fn update(&mut self, model: &TrayModel) -> Result<()>;
}

#[derive(Default)]
struct Menus {
    attached: Option<LiveMenu>,
    #[cfg(target_os = "macos")]
    pending: Option<(tray_icon::TrayIcon, tray_icon::menu::Menu, LiveMenu)>,
}

thread_local! {
    static MENUS: std::cell::RefCell<Menus> = std::cell::RefCell::new(Menus::default());
}

#[cfg(target_os = "macos")]
fn restore_position(icon: &tray_icon::TrayIcon) {
    use objc2::{
        class, msg_send,
        runtime::{AnyObject, Bool},
    };
    let Some(item) = icon.ns_status_item() else {
        return;
    };
    let item = objc2::rc::Retained::as_ptr(&item) as *mut AnyObject;
    let string = |text: &str| -> *mut AnyObject {
        let text = std::ffi::CString::new(text).expect("no NUL in the tray ID");
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    };
    unsafe {
        let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let visible = string(&format!("NSStatusItem Visible {TRAY_ID}"));
        let _: () = msg_send![defaults, removeObjectForKey: visible];
        let _: () = msg_send![item, setAutosaveName: string(TRAY_ID)];
        let _: () = msg_send![item, setVisible: Bool::YES];
    }
}

pub struct NativeTray {
    icon: tray_icon::TrayIcon,
    model: Option<TrayModel>,
    visible: Cell<bool>,
}

#[cfg(any(target_os = "linux", test))]
const LINUX_APPINDICATOR_LIBRARIES: &[&str] = &[
    "libayatana-appindicator3.so.1",
    "libappindicator3.so.1",
    "libayatana-appindicator3.so",
    "libappindicator3.so",
];

#[cfg(any(target_os = "linux", test))]
fn has_linux_tray_backend<F>(mut probe: F) -> bool
where
    F: FnMut(&'static str) -> bool,
{
    LINUX_APPINDICATOR_LIBRARIES.iter().any(|name| probe(name))
}

impl NativeTray {
    pub fn new() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::new_with_linux_probe(|name| unsafe { libloading::Library::new(name) }.is_ok())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::build_native()
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn new_with_linux_probe<F>(probe: F) -> Result<Self>
    where
        F: FnMut(&'static str) -> bool,
    {
        if !has_linux_tray_backend(probe) {
            return Err(ServiceError::Unsupported(
                "system tray requires libayatana-appindicator3 or libappindicator3".into(),
            ));
        }
        Self::build_native()
    }

    fn build_native() -> Result<Self> {
        #[cfg(target_os = "linux")]
        gtk::init().map_err(failure)?;
        let builder = tray_icon::TrayIconBuilder::new()
            .with_id(TRAY_ID)
            .with_tooltip("Anarlog")
            .with_menu_on_left_click(!cfg!(target_os = "windows"));
        let icon = native_icon(TrayIcon::Default)?;
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);
        #[cfg(target_os = "linux")]
        let builder = builder.with_menu(Box::new(tray_icon::menu::Menu::new()));
        let icon = builder.build().map_err(failure)?;
        tray_icon::menu::MenuEvent::set_event_handler(Some(Arc::new(menu_event)));
        #[cfg(target_os = "macos")]
        restore_position(&icon);
        #[cfg(target_os = "macos")]
        tray_icon::TrayIconEvent::set_event_handler(Some(|event| {
            if let tray_icon::TrayIconEvent::Click {
                button_state: tray_icon::MouseButtonState::Down,
                ..
            } = event
            {
                MENUS.with(|menus| {
                    let mut menus = menus.borrow_mut();
                    if let Some((icon, menu, live)) = menus.pending.take() {
                        icon.set_menu(Some(Box::new(menu)));
                        menus.attached = Some(live);
                    }
                });
            }
        }));
        Ok(Self {
            icon,
            model: None,
            visible: Cell::new(true),
        })
    }

    pub fn poll(&self) -> Vec<TrayAction> {
        let visible = VISIBLE.load(Ordering::Relaxed);
        if self.visible.get() != visible && self.icon.set_visible(visible).is_ok() {
            self.visible.set(visible);
        }
        #[allow(unused_mut)]
        let mut actions = Vec::new();
        #[cfg(target_os = "windows")]
        for event in tray_icon::TrayIconEvent::receiver().try_iter().take(64) {
            if matches!(
                event,
                tray_icon::TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            ) {
                actions.push(TrayAction::Open);
            }
        }
        let Some(model) = &self.model else {
            return actions;
        };
        actions.extend(
            MENU_EVENTS
                .1
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .try_iter()
                .take(64)
                .filter_map(|event| action_for(model, &event.id.0)),
        );
        actions
    }
}

impl TrayAdapter for NativeTray {
    fn update(&mut self, model: &TrayModel) -> Result<()> {
        let previous = self.model.as_ref();
        if previous.map(|previous| &previous.items) != Some(&model.items) {
            MENUS.with(|menus| -> Result<()> {
                let mut menus = menus.borrow_mut();
                let menus = &mut *menus;
                let attached = menus
                    .attached
                    .as_mut()
                    .is_some_and(|live| live.refresh(&model.items));
                #[cfg(target_os = "macos")]
                let current = match &mut menus.pending {
                    Some((_, _, live)) => live.refresh(&model.items),
                    None => attached,
                };
                #[cfg(not(target_os = "macos"))]
                let current = attached;
                if current {
                    return Ok(());
                }
                let (menu, live) = native_menu(&model.items)?;
                #[cfg(target_os = "macos")]
                if menus.attached.is_some() {
                    menus.pending = Some((self.icon.clone(), menu, live));
                    return Ok(());
                }
                self.icon.set_menu(Some(Box::new(menu)));
                menus.attached = Some(live);
                Ok(())
            })?;
        }
        if previous.map(|previous| &previous.title) != Some(&model.title) {
            #[cfg(target_os = "windows")]
            {
                let tooltip = match model.title.as_deref() {
                    Some(title) if !title.is_empty() => format!("Anarlog — {title}"),
                    _ => "Anarlog".to_string(),
                };
                let _ = self.icon.set_tooltip(Some(tooltip));
            }
            #[cfg(not(target_os = "windows"))]
            {
                self.icon
                    .set_title(Some(model.title.as_deref().unwrap_or("")));
            }
        }
        if previous.map(|previous| previous.icon) != Some(model.icon) {
            let icon = native_icon(model.icon)?;
            #[cfg(target_os = "macos")]
            let result = if icon_as_template(model.icon) {
                self.icon.set_icon_templated(Some(icon))
            } else {
                self.icon.set_icon(Some(icon))
            };
            #[cfg(not(target_os = "macos"))]
            let result = self.icon.set_icon(Some(icon));
            result.map_err(failure)?;
        }
        self.model = Some(model.clone());
        Ok(())
    }
}

pub fn pump_native_events() {
    #[cfg(target_os = "linux")]
    if gtk::is_initialized_main_thread() {
        for _ in 0..64 {
            if !gtk::events_pending() {
                break;
            }
            gtk::main_iteration_do(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_disables_start_while_recording_and_shows_the_recording_or_update_icon() {
        let idle = TrayState {
            show_events: true,
            ..Default::default()
        };
        let model = TrayModel::new(&idle, 0.);
        assert_eq!(model.icon, TrayIcon::Default);
        assert_eq!(
            action_for(&model, "anlg_tray_start"),
            Some(TrayAction::StartMeeting)
        );
        assert_eq!(action_for(&model, "anlg_tray_version"), None);

        let recording = TrayState {
            recording: true,
            ..idle.clone()
        };
        let model = TrayModel::new(&recording, 600.);
        assert_eq!(model.icon, TrayIcon::Recording(2));
        assert_eq!(action_for(&model, "anlg_tray_start"), None);

        let degraded_update = TrayState {
            degraded: true,
            update: UpdateMenu::RestartToApply("1.2.3".into()),
            ..recording
        };
        assert_eq!(
            TrayModel::new(&degraded_update, 0.).icon,
            TrayIcon::UpdateAvailable
        );
        let downloading = TrayState {
            update: UpdateMenu::Downloading("1.2.3".into(), Some(40)),
            ..idle.clone()
        };
        assert_eq!(
            action_for(&TrayModel::new(&downloading, 0.), "anlg_tray_check_update"),
            None
        );
        let failed = TrayState {
            update: UpdateMenu::Failed("1.2.3".into(), "Failed to download update.".into()),
            ..idle
        };
        let model = TrayModel::new(&failed, 0.);
        assert_eq!(model.icon, TrayIcon::Default);
        assert_eq!(
            action_for(&model, "anlg_tray_check_update"),
            Some(TrayAction::CheckUpdate)
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_built_tray_menu_follows_every_update_state_in_place() {
        use tray_icon::menu::MenuItemKind;
        fn row(menu: &tray_icon::menu::Menu) -> (String, bool) {
            menu.items()
                .into_iter()
                .find_map(|item| match item {
                    MenuItemKind::MenuItem(item) if item.id().0 == "anlg_tray_check_update" => {
                        Some((item.text(), item.is_enabled()))
                    }
                    _ => None,
                })
                .expect("the tray has an update row")
        }
        let model = |update: UpdateMenu| {
            TrayModel::new_for_locale(
                &TrayState {
                    update,
                    ..Default::default()
                },
                0.,
                "ko",
            )
        };
        let (menu, mut live) = native_menu(&model(UpdateMenu::CheckForUpdate).items).unwrap();
        for update in [
            UpdateMenu::Available("2.0.20".into()),
            UpdateMenu::Downloading("2.0.20".into(), None),
            UpdateMenu::Downloading("2.0.20".into(), Some(40)),
            UpdateMenu::RestartToApply("2.0.20".into()),
            UpdateMenu::Failed("2.0.20".into(), "offline".into()),
            UpdateMenu::CheckForUpdate,
        ] {
            assert!(live.refresh(&model(update.clone()).items), "{update:?}");
            assert_eq!(
                row(&menu),
                (update.label_for("ko").into_owned(), update.enabled()),
                "{update:?}"
            );
        }

        let downloading = UpdateMenu::Downloading("2.0.20".into(), None);
        let with_agenda = TrayModel::new_for_locale(
            &TrayState {
                update: downloading.clone(),
                show_events: true,
                schedule: Arc::from([ScheduleEvent {
                    id: "event-1".into(),
                    title: "Standup".into(),
                    meeting_link: None,
                    starts_at_ms: 60_000.,
                    ends_at_ms: None,
                    day_start_ms: 0.,
                    previous_day_start_ms: -86_400_000.,
                    time_label: "9:00 AM".into(),
                }]),
                ..Default::default()
            },
            0.,
            "ko",
        );
        assert!(
            !live.refresh(&with_agenda.items),
            "new agenda rows need a rebuilt menu"
        );
        assert_eq!(
            row(&menu),
            (downloading.label_for("ko").into_owned(), false),
            "the menu that is still attached keeps its update row current"
        );
    }

    #[test]
    fn agenda_items_open_their_event() {
        let state = TrayState {
            show_events: true,
            schedule: Arc::from([ScheduleEvent {
                id: "event-1".into(),
                title: "Standup".into(),
                meeting_link: None,
                starts_at_ms: 60_000.,
                ends_at_ms: None,
                day_start_ms: 0.,
                previous_day_start_ms: -86_400_000.,
                time_label: "9:00 AM".into(),
            }]),
            ..Default::default()
        };
        let model = TrayModel::new(&state, 0.);
        assert_eq!(
            action_for(&model, "anlg_tray_agenda_event-1"),
            Some(TrayAction::Agenda("event-1".into()))
        );
        assert_eq!(model.title.as_deref(), Some("Standup • in 1m"));
        let hidden = TrayModel::new(
            &TrayState {
                show_events: false,
                ..state
            },
            0.,
        );
        assert_eq!(action_for(&hidden, "anlg_tray_agenda_event-1"), None);
        assert_eq!(hidden.title, None);
    }

    #[test]
    fn linux_tray_backend_probe_checks_all_appindicator_candidates() {
        let mut probed = Vec::new();
        assert!(matches!(
            NativeTray::new_with_linux_probe(|name| {
                probed.push(name);
                false
            }),
            Err(ServiceError::Unsupported(_))
        ));
        assert_eq!(probed, LINUX_APPINDICATOR_LIBRARIES);
        assert!(has_linux_tray_backend(|name| {
            name == "libappindicator3.so.1"
        }));
    }

    #[test]
    fn tray_and_update_menu_build_localized_labels_for_locale() {
        let state = TrayState {
            update: UpdateMenu::RestartToApply("2.0.4".into()),
            ..Default::default()
        };
        assert_eq!(
            UpdateMenu::CheckForUpdate.label_for("en"),
            "Check for Updates"
        );
        assert_eq!(UpdateMenu::CheckForUpdate.label_for("ko"), "업데이트 확인");
        assert_eq!(
            UpdateMenu::Downloading("2.0.4".into(), Some(50)).label_for("ko"),
            "다운로드 중..."
        );
        assert_eq!(
            UpdateMenu::RestartToApply("2.0.4".into()).label_for("ko"),
            "재시작하여 업데이트 적용"
        );
        assert_eq!(
            UpdateMenu::CheckForUpdate.label_for("ja"),
            "アップデートを確認"
        );
        let en = TrayModel::new_for_locale(&state, 0., "en");
        let ko = TrayModel::new_for_locale(&state, 0., "ko");
        fn label<'a>(model: &'a TrayModel, target_id: &str) -> Option<&'a str> {
            model.items.iter().find_map(|item| match item {
                TrayItem::Item { id, label, .. } if id == target_id => Some(label.as_str()),
                TrayItem::Check { id, label, .. } if id == target_id => Some(label.as_str()),
                _ => None,
            })
        }
        assert_eq!(label(&en, "anlg_tray_settings"), Some("Settings"));
        assert_eq!(
            label(&en, "anlg_tray_check_update"),
            Some("Restart to Apply Update")
        );
        assert_eq!(label(&ko, "anlg_tray_settings"), Some("설정"));
        assert_eq!(
            label(&ko, "anlg_tray_show_events"),
            Some("메뉴 막대에 일정 표시")
        );
        assert_eq!(label(&ko, "anlg_tray_open"), Some("Anarlog 열기"));
        assert_eq!(label(&ko, "anlg_tray_start"), Some("새 회의 시작"));
        assert_eq!(
            label(&ko, "anlg_tray_check_update"),
            Some("재시작하여 업데이트 적용")
        );
        assert_eq!(label(&en, "anlg_tray_hide"), Some("Hide"));
        assert_eq!(label(&en, "anlg_tray_quit"), Some("Quit"));
        assert_eq!(action_for(&en, "anlg_tray_hide"), Some(TrayAction::Hide));
        assert_eq!(action_for(&en, "anlg_tray_quit"), Some(TrayAction::Quit));
        assert_eq!(label(&ko, "anlg_tray_hide"), Some("가리기"));
        assert_eq!(label(&ko, "anlg_tray_quit"), Some("종료"));
        assert_ne!(
            label(&ko, "anlg_tray_settings"),
            label(&en, "anlg_tray_settings")
        );
    }

    #[test]
    fn macos_template_mode_matches_tray_icon_assets() {
        let icons = [
            TrayIcon::Default,
            TrayIcon::Degraded,
            TrayIcon::UpdateAvailable,
            TrayIcon::Recording(0),
            TrayIcon::Recording(1),
            TrayIcon::Recording(2),
        ];
        for icon in icons {
            let image = image::load_from_memory(icon_bytes(icon))
                .expect("embedded tray icon PNG should decode")
                .into_rgba8();
            let has_color = image.pixels().any(|pixel| {
                let [r, g, b, a] = pixel.0;
                a > 0 && r.max(g).max(b) - r.min(g).min(b) > 5
            });
            assert_eq!(
                icon_as_template(icon),
                !has_color,
                "macOS template mode for {icon:?} should match whether its asset is monochrome"
            );
            assert!(native_icon(icon).is_ok());
        }
        assert!(icon_as_template(TrayIcon::Default));
        assert!(icon_as_template(TrayIcon::UpdateAvailable));
        assert!(icon_as_template(TrayIcon::Recording(0)));
        assert!(!icon_as_template(TrayIcon::Degraded));
    }
}
