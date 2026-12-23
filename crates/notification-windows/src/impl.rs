use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_SINGLELINE, DT_TOP, DT_VCENTER, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FW_NORMAL,
    FW_SEMIBOLD, FillRect, HDC, HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW, DI_NORMAL,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, DrawIconEx, GetCursorPos,
    GetMessageW, HICON, HWND_MESSAGE, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW, MF_STRING, MSG,
    PostMessageW, RegisterClassExW, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetLayeredWindowAttributes, SetTimer,
    SetWindowPos, ShowWindow, SystemParametersInfoW, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use anlg_notification_interface::{
    DismissTimer, Notification, PrimaryAction, expanded_schedule_text, unix_now,
};

use crate::callbacks;
use crate::icon::{destroy_icon, header_title, load_notification_icon};
use crate::layout::{
    HitTarget, MAX_NOTIFICATIONS, NotificationLayout, Rect, fit_stack, stacked_origin, try_expand,
};

const CLASS_NAME: windows::core::PCWSTR = w!("AnarlogNotification");
const MSG_CLASS_NAME: windows::core::PCWSTR = w!("AnarlogNotificationMessage");
const TIMER_ID: usize = 1;

enum Command {
    Show(Box<Notification>),
    DismissAll,
}

enum CallbackEvent {
    Confirm(String),
    Accept(String),
    Dismiss(String),
    Timeout(String),
    OptionSelected(String, i32),
    FooterAction(String),
}

struct MenuRequest {
    hwnd: HWND,
    key: String,
    options: Vec<String>,
    include_create_new: bool,
}

enum Effect {
    Callback(CallbackEvent),
    OpenMenu(MenuRequest),
    Destroy { hwnd: HWND, icon: Option<HICON> },
}

static COMMANDS: OnceLock<Mutex<Option<Sender<Command>>>> = OnceLock::new();
static MSG_HWND: AtomicIsize = AtomicIsize::new(0);

struct NotificationInstance {
    key: String,
    payload: Notification,
    hwnd: HWND,
    layout: NotificationLayout,
    dismiss_timer: Option<DismissTimer>,
    is_hovered: bool,
    is_expanded: bool,
    menu_open: bool,
    tracking_leave: bool,
    icon: Option<HICON>,
}

struct NotificationManager {
    active: IndexMap<String, NotificationInstance>,
}

impl NotificationManager {
    fn new() -> Self {
        Self {
            active: IndexMap::new(),
        }
    }

    fn show(&mut self, notification: Notification) -> Vec<Effect> {
        let mut effects = Vec::new();
        let key = notification
            .key
            .clone()
            .unwrap_or_else(|| notification.title.clone());
        if let Some(existing) = self.active.shift_remove(&key) {
            effects.push(Effect::Destroy {
                hwnd: existing.hwnd,
                icon: existing.icon,
            });
        }
        while self.active.len() >= MAX_NOTIFICATIONS {
            if let Some(oldest) = self.active.keys().next().cloned() {
                self.dismiss(&oldest, DismissReason::Superseded, &mut effects);
            } else {
                break;
            }
        }

        let layout = NotificationLayout::compact(&notification);
        let occupied = self.occupied_height();
        let (work_x, work_y, work_width, _) = work_area();
        let (x, y) = stacked_origin(work_x, work_y, work_width, occupied, &layout);
        let hwnd = match create_overlay_window(x, y, layout.width, layout.height) {
            Some(hwnd) => hwnd,
            None => return effects,
        };
        let icon = load_notification_icon(notification.icon.as_ref());
        let timeout = notification.timeout.filter(|timeout| !timeout.is_zero());
        let instance = NotificationInstance {
            key: key.clone(),
            payload: notification,
            hwnd,
            layout,
            dismiss_timer: timeout.map(DismissTimer::new),
            is_hovered: false,
            is_expanded: false,
            menu_open: false,
            tracking_leave: false,
            icon,
        };
        unsafe {
            let _ = SetTimer(Some(hwnd), TIMER_ID, 50, None);
        }
        self.active.insert(key, instance);
        self.reposition(&mut effects);
        if self.active.values().any(|instance| instance.hwnd == hwnd) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        effects
    }

    fn occupied_height(&self) -> i32 {
        self.active
            .values()
            .map(|instance| {
                instance.layout.height + instance.layout.scale(crate::layout::NOTIFICATION_SPACING)
            })
            .sum()
    }

    fn reposition(&mut self, effects: &mut Vec<Effect>) {
        let (work_x, work_y, work_width, work_height) = work_area();
        let mut layouts: Vec<_> = self
            .active
            .values()
            .map(|instance| {
                let dpi = unsafe { GetDpiForWindow(instance.hwnd) }.max(96);
                NotificationLayout::for_state(&instance.payload, instance.is_expanded).at_dpi(dpi)
            })
            .collect();
        let first = fit_stack(&mut layouts, work_height);
        for _ in 0..first {
            if let Some((_, instance)) = self.active.shift_remove_index(0) {
                effects.push(Effect::Destroy {
                    hwnd: instance.hwnd,
                    icon: instance.icon,
                });
            }
        }
        let mut occupied = 0;
        for (instance, layout) in self
            .active
            .values_mut()
            .zip(layouts.into_iter().skip(first))
        {
            instance.layout = layout;
            let (x, y) = stacked_origin(work_x, work_y, work_width, occupied, &instance.layout);
            occupied +=
                instance.layout.height + instance.layout.scale(crate::layout::NOTIFICATION_SPACING);
            unsafe {
                let _ = SetWindowPos(
                    instance.hwnd,
                    None,
                    x,
                    y,
                    instance.layout.width,
                    instance.layout.height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
    }

    fn dismiss(&mut self, key: &str, reason: DismissReason, effects: &mut Vec<Effect>) {
        let Some(instance) = self.active.shift_remove(key) else {
            return;
        };
        match reason {
            DismissReason::User => {
                effects.push(Effect::Callback(CallbackEvent::Dismiss(key.to_string())))
            }
            DismissReason::Timeout => {
                effects.push(Effect::Callback(CallbackEvent::Timeout(key.to_string())));
            }
            DismissReason::Action | DismissReason::Superseded => {}
        }
        effects.push(Effect::Destroy {
            hwnd: instance.hwnd,
            icon: instance.icon,
        });
        self.reposition(effects);
    }

    fn dismiss_all(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        let keys: Vec<String> = self.active.keys().cloned().collect();
        for key in keys {
            self.dismiss(&key, DismissReason::Superseded, &mut effects);
        }
        effects
    }

    fn instance_by_hwnd_mut(&mut self, hwnd: HWND) -> Option<&mut NotificationInstance> {
        self.active
            .values_mut()
            .find(|instance| instance.hwnd == hwnd)
    }

    fn tick(&mut self, hwnd: HWND) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self
            .instance_by_hwnd_mut(hwnd)
            .is_some_and(|instance| unsafe { GetDpiForWindow(hwnd) }.max(96) != instance.layout.dpi)
        {
            self.reposition(&mut effects);
        }
        let now = Instant::now();
        let key = self.instance_by_hwnd_mut(hwnd).and_then(|instance| {
            instance
                .dismiss_timer
                .as_ref()
                .filter(|timer| !instance.menu_open && timer.is_running() && timer.is_expired(now))
                .map(|_| instance.key.clone())
        });
        if let Some(key) = key {
            self.dismiss(&key, DismissReason::Timeout, &mut effects);
            return effects;
        }
        let started_key = self.instance_by_hwnd_mut(hwnd).and_then(|instance| {
            (!instance.menu_open && instance.payload.should_dismiss_started(unix_now()))
                .then(|| instance.key.clone())
        });
        if let Some(key) = started_key {
            self.dismiss(&key, DismissReason::Timeout, &mut effects);
            return effects;
        }
        if let Some(instance) = self.instance_by_hwnd_mut(hwnd) {
            unsafe {
                let _ = InvalidateRect(Some(instance.hwnd), None, false);
            }
        }
        effects
    }

    fn set_hover(&mut self, hwnd: HWND, hovered: bool) {
        let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
            return;
        };
        if instance.is_hovered == hovered {
            return;
        }
        instance.is_hovered = hovered;
        if !instance.is_expanded
            && !instance.menu_open
            && let Some(timer) = &mut instance.dismiss_timer
        {
            if hovered {
                timer.pause(Instant::now());
            } else {
                timer.resume(Instant::now());
            }
        }
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    fn handle_click(&mut self, hwnd: HWND, x: i32, y: i32) -> Vec<Effect> {
        let mut effects = Vec::new();
        let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
            return effects;
        };
        let target = instance.layout.action_hit(&instance.payload, x, y);
        let key = instance.key.clone();
        match target {
            HitTarget::Close => self.dismiss(&key, DismissReason::User, &mut effects),
            HitTarget::Action => {
                effects.push(Effect::Callback(CallbackEvent::Accept(key.clone())));
                self.dismiss(&key, DismissReason::Action, &mut effects);
            }
            HitTarget::Options => {
                if let Some(request) = self.prepare_options_menu(hwnd) {
                    effects.push(Effect::OpenMenu(request));
                }
            }
            HitTarget::Footer => {
                effects.push(Effect::Callback(CallbackEvent::FooterAction(key.clone())));
                self.dismiss(&key, DismissReason::Action, &mut effects);
            }
            HitTarget::Collapse => self.toggle_expanded(hwnd, &mut effects),
            HitTarget::Body => {
                let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
                    return effects;
                };
                if instance.payload.has_options() {
                    if let Some(request) = self.prepare_options_menu(hwnd) {
                        effects.push(Effect::OpenMenu(request));
                    }
                } else if instance.payload.has_expandable_content() || instance.is_expanded {
                    self.toggle_expanded(hwnd, &mut effects);
                } else {
                    effects.push(Effect::Callback(CallbackEvent::Confirm(key.clone())));
                    self.dismiss(&key, DismissReason::Action, &mut effects);
                }
            }
        }
        effects
    }

    fn toggle_expanded(&mut self, hwnd: HWND, effects: &mut Vec<Effect>) {
        let Some(index) = self
            .active
            .values()
            .position(|instance| instance.hwnd == hwnd)
        else {
            return;
        };
        let instance = self.active.get_index(index).unwrap().1;
        if !instance.payload.has_expandable_content() && !instance.is_expanded {
            return;
        }
        if !instance.is_expanded {
            let mut layouts: Vec<_> = self
                .active
                .values()
                .map(|instance| instance.layout.clone())
                .collect();
            if !try_expand(&mut layouts, index, &instance.payload, work_area().3) {
                return;
            }
        }
        let instance = self.active.get_index_mut(index).unwrap().1;
        instance.is_expanded = !instance.is_expanded;
        instance.layout = NotificationLayout::for_state(&instance.payload, instance.is_expanded);
        if let Some(timer) = &mut instance.dismiss_timer {
            if instance.is_expanded {
                timer.pause(Instant::now());
            } else if !instance.is_hovered && !instance.menu_open {
                timer.resume(Instant::now());
            }
        }
        self.reposition(effects);
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    fn prepare_options_menu(&mut self, hwnd: HWND) -> Option<MenuRequest> {
        let instance = self.instance_by_hwnd_mut(hwnd)?;
        let semantic_menu = instance.payload.action_menu.clone();
        let options = match instance.payload.primary_action() {
            PrimaryAction::Options(options) => options.to_vec(),
            PrimaryAction::Accept { .. } if semantic_menu.is_some() => {
                vec![semantic_menu.as_ref().unwrap().label.clone()]
            }
            PrimaryAction::Accept { .. } => return None,
        };
        instance.menu_open = true;
        if let Some(timer) = &mut instance.dismiss_timer {
            timer.pause(Instant::now());
        }
        Some(MenuRequest {
            hwnd,
            key: instance.key.clone(),
            options,
            include_create_new: semantic_menu.is_none(),
        })
    }

    fn complete_options_menu(&mut self, request: MenuRequest, selected: i32) -> Vec<Effect> {
        let mut effects = Vec::new();
        let Some(instance) = self.active.get_mut(&request.key) else {
            return effects;
        };
        if instance.hwnd != request.hwnd {
            return effects;
        }
        instance.menu_open = false;
        if selected > 0 {
            effects.push(Effect::Callback(CallbackEvent::OptionSelected(
                request.key.clone(),
                selected - 1,
            )));
            self.dismiss(&request.key, DismissReason::Action, &mut effects);
        } else {
            if !instance.is_expanded
                && !instance.is_hovered
                && let Some(timer) = &mut instance.dismiss_timer
            {
                timer.resume(Instant::now());
            }
            unsafe {
                let _ = InvalidateRect(Some(request.hwnd), None, false);
            }
        }
        effects
    }
}

fn show_options_menu(request: &MenuRequest) -> i32 {
    let menu = unsafe { CreatePopupMenu().ok() };
    let Some(menu) = menu else {
        return 0;
    };
    for (index, option) in request.options.iter().enumerate() {
        let mut text = wide(option);
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, index + 1, PCWSTR(text.as_mut_ptr()));
        }
    }
    if request.include_create_new {
        let mut create_new = wide("Create New Note...");
        unsafe {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                request.options.len() + 1,
                PCWSTR(create_new.as_mut_ptr()),
            );
        }
    }
    let mut cursor = POINT::default();
    let selected = unsafe {
        let _ = GetCursorPos(&mut cursor);
        let selected = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            cursor.x,
            cursor.y,
            None,
            request.hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        selected
    };
    selected.0
}

fn destroy_overlay_window(hwnd: HWND, icon: Option<HICON>) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_ID);
        let _ = DestroyWindow(hwnd);
    }
    destroy_icon(icon);
}

fn run_effects(effects: Vec<Effect>) {
    let mut queue = VecDeque::from(effects);
    while let Some(effect) = queue.pop_front() {
        match effect {
            Effect::Callback(CallbackEvent::Confirm(key)) => callbacks::confirm(key),
            Effect::Callback(CallbackEvent::Accept(key)) => callbacks::accept(key),
            Effect::Callback(CallbackEvent::Dismiss(key)) => callbacks::dismiss(key),
            Effect::Callback(CallbackEvent::Timeout(key)) => callbacks::timeout(key),
            Effect::Callback(CallbackEvent::OptionSelected(key, index)) => {
                callbacks::option_selected(key, index);
            }
            Effect::Callback(CallbackEvent::FooterAction(key)) => callbacks::footer_action(key),
            Effect::OpenMenu(request) => {
                let selected = show_options_menu(&request);
                let follow_up = MANAGER.with(|manager| {
                    manager
                        .borrow_mut()
                        .complete_options_menu(request, selected)
                });
                queue.extend(follow_up);
            }
            Effect::Destroy { hwnd, icon } => destroy_overlay_window(hwnd, icon),
        }
    }
}

#[derive(Clone, Copy)]
enum DismissReason {
    User,
    Timeout,
    Action,
    Superseded,
}

thread_local! {
    static MANAGER: RefCell<NotificationManager> = RefCell::new(NotificationManager::new());
    static COMMAND_RX: RefCell<Option<Receiver<Command>>> = const { RefCell::new(None) };
}

fn ensure_ui_thread() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        *COMMANDS.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(tx);
        std::thread::Builder::new()
            .name("notification-windows".into())
            .spawn(move || ui_thread(rx, ready_tx))
            .expect("failed to start Windows notification thread");
        let _ = ready_rx.recv();
    });
}

fn ui_thread(rx: Receiver<Command>, ready: Sender<()>) {
    unsafe {
        register_class();
        register_message_class();
        let Some(msg_hwnd) = create_message_window() else {
            let _ = ready.send(());
            return;
        };
        COMMAND_RX.with(|slot| *slot.borrow_mut() = Some(rx));
        MSG_HWND.store(msg_hwnd.0 as isize, Ordering::Release);
        let _ = ready.send(());
        drain_commands();
        loop {
            let mut msg = MSG::default();
            let status = GetMessageW(&mut msg, None, 0, 0);
            if status.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        MSG_HWND.store(0, Ordering::Release);
        COMMAND_RX.with(|slot| *slot.borrow_mut() = None);
    }
}

fn drain_commands() {
    let mut pending = Vec::new();
    COMMAND_RX.with(|slot| {
        if let Some(rx) = slot.borrow().as_ref() {
            while let Ok(command) = rx.try_recv() {
                pending.push(command);
            }
        }
    });
    for command in pending {
        let effects = MANAGER.with(|manager| match command {
            Command::Show(notification) => manager.borrow_mut().show(*notification),
            Command::DismissAll => manager.borrow_mut().dismiss_all(),
        });
        run_effects(effects);
    }
}

fn send_command(command: Command) {
    ensure_ui_thread();
    if let Some(tx) = COMMANDS
        .get()
        .and_then(|lock| lock.lock().ok().and_then(|guard| guard.clone()))
    {
        let _ = tx.send(command);
    }
    let raw_hwnd = MSG_HWND.load(Ordering::Acquire);
    if raw_hwnd != 0 {
        let hwnd = HWND(raw_hwnd as *mut std::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn register_class() {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassExW(&class);
    }
}

unsafe fn register_message_class() {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(msg_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: MSG_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassExW(&class);
    }
}

fn create_message_window() -> Option<HWND> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            MSG_CLASS_NAME,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()
    }
}

unsafe extern "system" fn msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP => {
            drain_commands();
            LRESULT(0)
        }
        WM_DESTROY => {
            MSG_HWND.store(0, Ordering::Release);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_overlay_window(x: i32, y: i32, width: i32, height: i32) -> Option<HWND> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            CLASS_NAME,
            w!(""),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 242, LWA_ALPHA);
        let preference = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const DWM_WINDOW_CORNER_PREFERENCE as *const std::ffi::c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        Some(hwnd)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = loword(lparam);
            let y = hiword(lparam);
            let effects = MANAGER.with(|manager| manager.borrow_mut().handle_click(hwnd, x, y));
            run_effects(effects);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            MANAGER.with(|manager| {
                let mut manager = manager.borrow_mut();
                if let Some(instance) = manager.instance_by_hwnd_mut(hwnd)
                    && !instance.tracking_leave
                {
                    instance.tracking_leave = true;
                    let mut event = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = unsafe { TrackMouseEvent(&mut event) };
                }
                manager.set_hover(hwnd, true);
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            MANAGER.with(|manager| {
                let mut manager = manager.borrow_mut();
                if let Some(instance) = manager.instance_by_hwnd_mut(hwnd) {
                    instance.tracking_leave = false;
                }
                manager.set_hover(hwnd, false);
            });
            LRESULT(0)
        }
        WM_TIMER => {
            let effects = MANAGER.with(|manager| manager.borrow_mut().tick(hwnd));
            run_effects(effects);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        MANAGER.with(|manager| {
            if let Some(instance) = manager
                .borrow()
                .active
                .values()
                .find(|instance| instance.hwnd == hwnd)
            {
                draw_notification(hdc, instance);
            }
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

fn draw_notification(hdc: HDC, instance: &NotificationInstance) {
    unsafe {
        let bg = CreateSolidBrush(rgb(245, 245, 247));
        let bounds = RECT {
            left: 0,
            top: 0,
            right: instance.layout.width,
            bottom: instance.layout.height,
        };
        let _ = FillRect(hdc, &bounds, bg);
        let _ = DeleteObject(bg.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, rgb(26, 26, 26));

        let dpi = instance.layout.dpi;
        if let (Some(icon), Some(icon_rect)) = (instance.icon, instance.layout.icon) {
            let _ = DrawIconEx(
                hdc,
                icon_rect.x,
                icon_rect.y,
                icon,
                icon_rect.width,
                icon_rect.height,
                0,
                None,
                DI_NORMAL,
            );
        }

        let title_font = create_font(14, true, dpi);
        let body_font = create_font(11, false, dpi);
        let previous = SelectObject(hdc, title_font.into());
        draw_label(
            hdc,
            instance.layout.title,
            header_title(&instance.payload, instance.is_expanded),
            DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let _ = SelectObject(hdc, body_font.into());
        SetTextColor(hdc, rgb(102, 102, 102));
        let body = if instance.is_expanded {
            expanded_body(&instance.payload, instance.schedule_remaining())
        } else {
            instance
                .payload
                .compact_message(instance.compact_remaining(Instant::now()))
        };
        draw_label(
            hdc,
            instance.layout.message,
            &body,
            if instance.is_expanded {
                DT_LEFT | DT_TOP | DT_WORDBREAK
            } else {
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS
            },
        );

        if let Some(action) = instance.layout.action {
            let (label, destructive) = match instance.payload.primary_action() {
                PrimaryAction::Options(_) if !instance.is_expanded => ("Options", false),
                PrimaryAction::Options(_) => (
                    instance.payload.expanded_action_label(),
                    instance.payload.is_destructive_action(),
                ),
                PrimaryAction::Accept { label, destructive } => (label, destructive),
            };
            let brush = CreateSolidBrush(if destructive {
                rgb(196, 43, 28)
            } else {
                rgb(230, 230, 230)
            });
            let rect = rect_from(action);
            let _ = FillRect(hdc, &rect, brush);
            let _ = DeleteObject(brush.into());
            SetTextColor(
                hdc,
                if destructive {
                    rgb(255, 255, 255)
                } else {
                    rgb(26, 26, 26)
                },
            );
            draw_label(hdc, action, label, DT_VCENTER | DT_SINGLELINE);
            if instance.payload.has_action_menu() && !instance.is_expanded {
                SetTextColor(hdc, rgb(26, 26, 26));
                draw_label(
                    hdc,
                    Rect {
                        x: action.right() - instance.layout.scale(28),
                        y: action.y,
                        width: instance.layout.scale(28),
                        height: action.height,
                    },
                    "▾",
                    DT_VCENTER | DT_SINGLELINE | DT_CENTER,
                );
            }
        }

        if let Some(collapse) = instance.layout.collapse {
            SetTextColor(hdc, rgb(26, 26, 26));
            draw_label(hdc, collapse, "Show less", DT_VCENTER | DT_SINGLELINE);
        }

        if let Some(footer) = instance.layout.footer_action
            && let Some(footer_payload) = &instance.payload.footer
        {
            SetTextColor(hdc, rgb(26, 26, 26));
            draw_label(
                hdc,
                crate::layout::Rect {
                    x: instance.layout.scale(12),
                    y: footer.y,
                    width: footer.x - instance.layout.scale(20),
                    height: footer.height,
                },
                &footer_payload.text,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER,
            );
            draw_label(
                hdc,
                footer,
                &footer_payload.action_label,
                DT_VCENTER | DT_SINGLELINE,
            );
        }

        if let Some(progress) = instance.layout.progress
            && let Some(timer) = &instance.dismiss_timer
        {
            let ratio = timer.progress_ratio(Instant::now()).clamp(0.0, 1.0);
            let brush = CreateSolidBrush(rgb(102, 153, 230));
            let width = ((progress.width as f64) * ratio).round() as i32;
            let rect = RECT {
                left: progress.x,
                top: progress.y,
                right: progress.x + width.max(0),
                bottom: progress.bottom(),
            };
            let _ = FillRect(hdc, &rect, brush);
            let _ = DeleteObject(brush.into());
        }

        if instance.is_hovered {
            let brush = CreateSolidBrush(rgb(255, 255, 255));
            let rect = rect_from(instance.layout.close);
            let _ = FillRect(hdc, &rect, brush);
            let _ = DeleteObject(brush.into());
            SetTextColor(hdc, rgb(0, 0, 0));
            draw_label(hdc, instance.layout.close, "×", DT_VCENTER | DT_SINGLELINE);
        }

        let _ = SelectObject(hdc, previous);
        let _ = DeleteObject(title_font.into());
        let _ = DeleteObject(body_font.into());
    }
}

fn expanded_body(notification: &Notification, remaining: Option<Duration>) -> String {
    let mut lines = Vec::new();
    if let Some(details) = &notification.event_details {
        lines.push(format!("What: {}", details.what));
        if let Some(timezone) = &details.timezone {
            lines.push(format!("Invitee Time Zone: {timezone}"));
        }
        if let Some(location) = &details.location {
            lines.push(format!("Where: {location}"));
        }
    }
    if let Some(participants) = &notification.participants {
        for participant in participants {
            let name = participant.name.clone().unwrap_or_default();
            let display = if name.is_empty() {
                participant.email.clone()
            } else {
                format!("{name} ({})", participant.email)
            };
            lines.push(display);
        }
    }
    if let Some(remaining) = remaining {
        lines.push(expanded_schedule_text(remaining));
    }
    if lines.is_empty() {
        notification.message.clone()
    } else {
        lines.join("\n")
    }
}

impl NotificationInstance {
    fn schedule_remaining(&self) -> Option<Duration> {
        let start_time = self.payload.start_time?;
        Some(Duration::from_secs(
            start_time.saturating_sub(unix_now()).max(0) as u64,
        ))
    }

    fn compact_remaining(&self, now: Instant) -> Option<Duration> {
        if self.payload.start_time.is_some() {
            self.schedule_remaining()
        } else if self.payload.shows_stop_countdown() {
            self.dismiss_timer
                .as_ref()
                .map(|timer| timer.remaining(now))
        } else {
            None
        }
    }
}

fn draw_label(hdc: HDC, rect: crate::layout::Rect, text: &str, format: DRAW_TEXT_FORMAT) {
    let mut wide_text = wide(text);
    let mut bounds = rect_from(rect);
    unsafe {
        let _ = DrawTextW(hdc, &mut wide_text, &mut bounds, format);
    }
}

fn create_font(size: i32, bold: bool, dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -((size * dpi as i32) / 96),
            0,
            0,
            0,
            if bold {
                FW_SEMIBOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        )
    }
}

fn rect_from(rect: crate::layout::Rect) -> RECT {
    RECT {
        left: rect.x,
        top: rect.y,
        right: rect.right(),
        bottom: rect.bottom(),
    }
}

fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn loword(lparam: LPARAM) -> i32 {
    (lparam.0 as u16) as i16 as i32
}

fn hiword(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) as u16) as i16 as i32
}

fn work_area() -> (i32, i32, i32, i32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    (
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    )
}

pub fn show(notification: &Notification) {
    send_command(Command::Show(Box::new(notification.clone())));
}

pub fn dismiss_all() {
    send_command(Command::DismissAll);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use anlg_notification_interface::{Notification, NotificationAction};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::InvalidateRect;
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, IsWindow, PostMessageW, WM_CANCELMODE, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
        WM_TIMER,
    };

    use super::*;

    fn wait_for_window(timeout: Duration) -> Option<HWND> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(hwnd) = unsafe { FindWindowExW(None, None, CLASS_NAME, None) }
                && !hwnd.0.is_null()
            {
                return Some(hwnd);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        predicate()
    }

    fn pack_lparam(x: i32, y: i32) -> LPARAM {
        LPARAM(((y as u16 as isize) << 16) | (x as u16 as isize))
    }

    #[test]
    fn opening_options_menu_does_not_abort_on_reentrant_messages() {
        let dismissed = Arc::new((Mutex::new(false), Condvar::new()));
        let dismissed_cb = Arc::clone(&dismissed);
        callbacks::setup_notification_dismiss_handler(move |key| {
            if key == "menu-reentrancy-test" {
                dismiss_all();
                let (lock, cvar) = &*dismissed_cb;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
        });

        let notification = Notification::builder()
            .key("menu-reentrancy-test")
            .title("Design sync")
            .message("Starting soon")
            .timeout(Duration::from_secs(10))
            .action(NotificationAction::JoinAndRecord)
            .action_menu("Open meeting", NotificationAction::OpenMeeting)
            .build();

        show(&notification);
        let hwnd = wait_for_window(Duration::from_secs(2))
            .expect("notification overlay window should be created");

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let layout = NotificationLayout::compact(&notification).at_dpi(dpi);
        let action = layout.action.expect("action rect");
        let caret_lparam = pack_lparam(action.right() - 2, action.y + action.height / 2);

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), caret_lparam);
        }

        std::thread::sleep(Duration::from_millis(150));

        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = PostMessageW(Some(hwnd), WM_PAINT, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_TIMER, WPARAM(TIMER_ID), LPARAM(0));
            let _ = PostMessageW(
                Some(hwnd),
                WM_MOUSEMOVE,
                WPARAM(0),
                pack_lparam(layout.close.x + 1, layout.close.y + 1),
            );
            let _ = PostMessageW(Some(hwnd), WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        }

        std::thread::sleep(Duration::from_millis(150));

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
        }

        std::thread::sleep(Duration::from_millis(100));

        assert!(
            unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "notification window should remain alive after cancelling options menu"
        );

        let close_lparam = pack_lparam(layout.close.x + 2, layout.close.y + 2);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), close_lparam);
        }

        let (lock, cvar) = &*dismissed;
        let guard = lock.lock().unwrap();
        let (guard, result) = cvar
            .wait_timeout_while(guard, Duration::from_secs(2), |done| !*done)
            .unwrap();
        assert!(
            *guard && !result.timed_out(),
            "dismiss callback should run without deadlock or panic after menu closes"
        );

        assert!(
            wait_until(Duration::from_secs(2), || !unsafe { IsWindow(Some(hwnd)) }
                .as_bool()),
            "notification window should be destroyed after close"
        );
    }
}
