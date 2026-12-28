use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BeginPaint,
    BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_EDITCONTROL, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_TOP, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetDC, HDC, HFONT, InvalidateRect,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, SRCCOPY, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW, DI_NORMAL,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, DrawIconEx, GetCursorPos,
    GetMessageW, HICON, HWND_MESSAGE, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW, MF_STRING, MSG,
    PostMessageW, RegisterClassExW, SM_CXDRAG, SM_CYDRAG, SPI_GETWORKAREA, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetLayeredWindowAttributes,
    SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_DESTROY, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use anlg_notification_interface::{
    DismissTimer, Notification, NotificationLabels, PrimaryAction, unix_now,
};

use crate::callbacks;
use crate::icon::{destroy_icon, header_title, load_notification_icon};
use crate::layout::{
    HitTarget, MAX_NOTIFICATIONS, NotificationLayout, Rect, expanded_body, fit_stack,
    stacked_origin, try_expand,
};

const CLASS_NAME: windows::core::PCWSTR = w!("AnarlogNotification");
const TIMER_ID: usize = 1;
const WRAPPED_TEXT: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_TOP.0 | DT_WORDBREAK.0 | DT_EDITCONTROL.0);

enum Command {
    Show(Box<(Notification, NotificationLabels)>),
    DismissAll,
}

static COMMANDS: Mutex<VecDeque<Command>> = Mutex::new(VecDeque::new());

struct NotificationInstance {
    key: String,
    payload: Notification,
    labels: NotificationLabels,
    hwnd: HWND,
    layout: NotificationLayout,
    dismiss_timer: Option<DismissTimer>,
    is_hovered: bool,
    parked_at: Option<POINT>,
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

    fn show(&mut self, notification: Notification, labels: NotificationLabels) {
        let key = notification
            .key
            .clone()
            .unwrap_or_else(|| notification.title.clone());
        if let Some(existing) = self.active.shift_remove(&key) {
            unsafe {
                let _ = DestroyWindow(existing.hwnd);
            }
            destroy_icon(existing.icon);
        }
        while self.active.len() >= MAX_NOTIFICATIONS {
            if let Some(oldest) = self.active.keys().next().cloned() {
                self.dismiss(&oldest, DismissReason::Superseded);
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
            None => return,
        };
        let icon = load_notification_icon(notification.icon.as_ref());
        let timeout = notification.timeout.filter(|timeout| !timeout.is_zero());
        let instance = NotificationInstance {
            key: key.clone(),
            payload: notification,
            labels,
            hwnd,
            layout,
            dismiss_timer: timeout.map(DismissTimer::new),
            is_hovered: false,
            parked_at: None,
            is_expanded: false,
            menu_open: false,
            tracking_leave: false,
            icon,
        };
        unsafe {
            let _ = SetTimer(Some(hwnd), TIMER_ID, 50, None);
        }
        self.active.insert(key, instance);
        self.reposition();
        if self.active.values().any(|instance| instance.hwnd == hwnd) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    fn occupied_height(&self) -> i32 {
        self.active
            .values()
            .map(|instance| {
                instance.layout.height + instance.layout.scale(crate::layout::NOTIFICATION_SPACING)
            })
            .sum()
    }

    fn reposition(&mut self) {
        let (work_x, work_y, work_width, work_height) = work_area();
        let mut layouts: Vec<_> = self
            .active
            .values()
            .map(|instance| {
                let dpi = unsafe { GetDpiForWindow(instance.hwnd) }.max(96);
                let layout = NotificationLayout::for_state(&instance.payload, instance.is_expanded)
                    .at_dpi(dpi);
                if instance.wraps_countdown() {
                    fit_countdown(instance, layout)
                } else {
                    layout
                }
            })
            .collect();
        let first = fit_stack(&mut layouts, work_height);
        for _ in 0..first {
            if let Some((_, instance)) = self.active.shift_remove_index(0) {
                unsafe {
                    let _ = KillTimer(Some(instance.hwnd), TIMER_ID);
                    let _ = DestroyWindow(instance.hwnd);
                }
                destroy_icon(instance.icon);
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

    fn dismiss(&mut self, key: &str, reason: DismissReason) {
        let Some(instance) = self.active.shift_remove(key) else {
            return;
        };
        match reason {
            DismissReason::User => callbacks::dismiss(key.to_string()),
            DismissReason::Timeout => callbacks::timeout(key.to_string()),
            DismissReason::Action | DismissReason::Superseded => {}
        }
        unsafe {
            let _ = KillTimer(Some(instance.hwnd), TIMER_ID);
            let _ = DestroyWindow(instance.hwnd);
        }
        destroy_icon(instance.icon);
        self.reposition();
    }

    fn dismiss_all(&mut self) {
        let keys: Vec<String> = self.active.keys().cloned().collect();
        for key in keys {
            self.dismiss(&key, DismissReason::Superseded);
        }
    }

    fn instance_by_hwnd_mut(&mut self, hwnd: HWND) -> Option<&mut NotificationInstance> {
        self.active
            .values_mut()
            .find(|instance| instance.hwnd == hwnd)
    }

    fn tick(&mut self, hwnd: HWND) {
        if self
            .instance_by_hwnd_mut(hwnd)
            .is_some_and(|instance| unsafe { GetDpiForWindow(hwnd) }.max(96) != instance.layout.dpi)
        {
            self.reposition();
        }
        let now = Instant::now();
        let key = self.instance_by_hwnd_mut(hwnd).and_then(|instance| {
            instance
                .dismiss_timer
                .as_ref()
                .filter(|timer| timer.is_running() && timer.is_expired(now))
                .map(|_| instance.key.clone())
        });
        if let Some(key) = key {
            self.dismiss(&key, DismissReason::Timeout);
            return;
        }
        let started_key = self.instance_by_hwnd_mut(hwnd).and_then(|instance| {
            (!instance.menu_open && instance.payload.should_dismiss_started(unix_now()))
                .then(|| instance.key.clone())
        });
        if let Some(key) = started_key {
            self.dismiss(&key, DismissReason::Timeout);
            return;
        }
        if let Some(instance) = self.instance_by_hwnd_mut(hwnd) {
            unsafe {
                let _ = InvalidateRect(Some(instance.hwnd), None, false);
            }
        }
    }

    fn set_hover(&mut self, hwnd: HWND, hovered: bool) {
        let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
            return;
        };
        if instance.is_hovered == hovered {
            return;
        }
        instance.is_hovered = hovered;
        instance.parked_at =
            cursor_position().filter(|_| hovered && instance.payload.shows_stop_countdown());
        if instance.parked_at.is_none()
            && !instance.is_expanded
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

    fn pointer_moved(&mut self, hwnd: HWND) {
        let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
            return;
        };
        let Some((from, to)) = instance.parked_at.zip(cursor_position()) else {
            return;
        };
        let (width, height) = unsafe {
            (
                GetSystemMetricsForDpi(SM_CXDRAG, instance.layout.dpi),
                GetSystemMetricsForDpi(SM_CYDRAG, instance.layout.dpi),
            )
        };
        if (to.x - from.x).abs() <= width && (to.y - from.y).abs() <= height {
            return;
        }
        instance.parked_at = None;
        if let Some(timer) = &mut instance.dismiss_timer {
            timer.pause(Instant::now());
        }
    }

    fn handle_click(&mut self, hwnd: HWND, x: i32, y: i32) -> Option<Vec<String>> {
        let instance = self.instance_by_hwnd_mut(hwnd)?;
        let target = instance.layout.action_hit(&instance.payload, x, y);
        let key = instance.key.clone();
        match target {
            HitTarget::Close => self.dismiss(&key, DismissReason::User),
            HitTarget::Action => {
                callbacks::accept(key.clone());
                self.dismiss(&key, DismissReason::Action);
            }
            HitTarget::Options => return instance.begin_options_menu(),
            HitTarget::Footer => {
                callbacks::footer_action(key.clone());
                self.dismiss(&key, DismissReason::Action);
            }
            HitTarget::Collapse => self.toggle_expanded(hwnd),
            HitTarget::Body => {
                if instance.payload.has_options() {
                    return instance.begin_options_menu();
                } else if instance.payload.has_expandable_content() || instance.is_expanded {
                    self.toggle_expanded(hwnd);
                } else {
                    callbacks::confirm(key.clone());
                    self.dismiss(&key, DismissReason::Action);
                }
            }
        }
        None
    }

    fn toggle_expanded(&mut self, hwnd: HWND) {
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
            } else if !instance.is_hovered {
                timer.resume(Instant::now());
            }
        }
        self.reposition();
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    fn finish_options_menu(&mut self, hwnd: HWND, selected: i32) {
        let Some(instance) = self.instance_by_hwnd_mut(hwnd) else {
            return;
        };
        instance.menu_open = false;
        if selected > 0 {
            let key = instance.key.clone();
            callbacks::option_selected(key.clone(), selected - 1);
            self.dismiss(&key, DismissReason::Action);
        } else if !instance.is_expanded
            && !instance.is_hovered
            && let Some(timer) = &mut instance.dismiss_timer
        {
            timer.resume(Instant::now());
        }
    }
}

fn track_options_menu(hwnd: HWND, items: &[String]) -> i32 {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        for (index, item) in items.iter().enumerate() {
            let text = wide(&item.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, index + 1, PCWSTR(text.as_ptr()));
        }
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let selected = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            cursor.x,
            cursor.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        selected.0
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
    static MANAGER: std::cell::RefCell<NotificationManager> =
        std::cell::RefCell::new(NotificationManager::new());
}

fn command_window() -> Option<HWND> {
    static WINDOW: Mutex<Option<isize>> = Mutex::new(None);
    let mut window = WINDOW.lock().unwrap();
    if window.is_none() {
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("notification-windows".into())
            .spawn(move || ui_thread(ready_tx))
            .expect("failed to start Windows notification thread");
        *window = ready_rx.recv().ok();
    }
    window.map(|window| HWND(window as *mut std::ffi::c_void))
}

fn ui_thread(ready: Sender<isize>) {
    unsafe {
        register_class();
        let Some(window) = create_command_window() else {
            return;
        };
        let _ = ready.send(window.0 as isize);
        loop {
            let mut msg = MSG::default();
            let status = GetMessageW(&mut msg, None, 0, 0);
            if status.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn send_command(command: Command) {
    let Some(window) = command_window() else {
        return;
    };
    COMMANDS.lock().unwrap().push_back(command);
    unsafe {
        let _ = PostMessageW(Some(window), WM_APP, WPARAM(0), LPARAM(0));
    }
}

fn run_commands() {
    let commands = std::mem::take(&mut *COMMANDS.lock().unwrap());
    for command in commands {
        MANAGER.with(|manager| match command {
            Command::Show(show) => {
                let (notification, labels) = *show;
                manager.borrow_mut().show(notification, labels);
            }
            Command::DismissAll => manager.borrow_mut().dismiss_all(),
        });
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

fn create_command_window() -> Option<HWND> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        CreateWindowExW(
            Default::default(),
            CLASS_NAME,
            w!(""),
            Default::default(),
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
            let menu = MANAGER.with(|manager| manager.borrow_mut().handle_click(hwnd, x, y));
            if let Some(items) = menu {
                let selected = track_options_menu(hwnd, &items);
                MANAGER.with(|manager| manager.borrow_mut().finish_options_menu(hwnd, selected));
            }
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
                manager.pointer_moved(hwnd);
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
            MANAGER.with(|manager| manager.borrow_mut().tick(hwnd));
            LRESULT(0)
        }
        WM_APP => {
            run_commands();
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
                present(hdc, instance);
            }
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

fn present(hdc: HDC, instance: &NotificationInstance) {
    let (width, height) = (instance.layout.width, instance.layout.height);
    unsafe {
        let buffer = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, width, height);
        let previous = SelectObject(buffer, bitmap.into());
        let presented = !previous.is_invalid() && {
            draw_notification(buffer, instance);
            BitBlt(hdc, 0, 0, width, height, Some(buffer), 0, 0, SRCCOPY).is_ok()
        };
        if !presented {
            draw_notification(hdc, instance);
        }
        SelectObject(buffer, previous);
        let _ = DeleteDC(buffer);
        let _ = DeleteObject(bitmap.into());
    }
}

fn fit_countdown(
    instance: &NotificationInstance,
    layout: NotificationLayout,
) -> NotificationLayout {
    unsafe {
        let hdc = GetDC(Some(instance.hwnd));
        let title_font = create_font(14, true, layout.dpi);
        let body_font = create_font(11, false, layout.dpi);
        let previous = SelectObject(hdc, title_font.into());
        let title_height = wrapped_height(
            hdc,
            layout.title,
            header_title(&instance.payload, instance.is_expanded),
        );
        let _ = SelectObject(hdc, body_font.into());
        let layout = layout.fit_text(title_height, |rect| {
            instance
                .labels
                .stop_listening_in_seconds
                .iter()
                .map(|text| wrapped_height(hdc, rect, text))
                .max()
                .unwrap_or(0)
        });
        let _ = SelectObject(hdc, previous);
        let _ = DeleteObject(title_font.into());
        let _ = DeleteObject(body_font.into());
        ReleaseDC(Some(instance.hwnd), hdc);
        layout
    }
}

fn wrapped_height(hdc: HDC, rect: Rect, text: &str) -> i32 {
    draw_label(hdc, rect, text, WRAPPED_TEXT | DT_CALCRECT)
}

fn draw_notification(hdc: HDC, instance: &NotificationInstance) {
    let compact_text = if instance.wraps_countdown() {
        WRAPPED_TEXT
    } else {
        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS
    };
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
            compact_text,
        );
        let _ = SelectObject(hdc, body_font.into());
        SetTextColor(hdc, rgb(102, 102, 102));
        let body = if instance.is_expanded {
            expanded_body(
                &instance.payload,
                &instance.labels,
                instance.schedule_remaining(),
            )
        } else {
            instance
                .payload
                .compact_message(instance.compact_remaining(Instant::now()), &instance.labels)
                .to_owned()
        };
        draw_label(
            hdc,
            instance.layout.message,
            &body,
            if instance.is_expanded {
                DT_LEFT | DT_TOP | DT_WORDBREAK
            } else {
                compact_text
            },
        );

        if let Some(action) = instance.layout.action {
            let (label, destructive) = match instance.payload.primary_action(&instance.labels) {
                PrimaryAction::Options(_) if !instance.is_expanded => {
                    (instance.labels.options.as_str(), false)
                }
                PrimaryAction::Options(_) => (
                    instance.payload.expanded_action_label(&instance.labels),
                    instance.payload.is_destructive_action(),
                ),
                PrimaryAction::Accept { label, destructive } => (label, destructive),
            };
            fill_pill(
                hdc,
                action,
                if destructive {
                    rgb(196, 43, 28)
                } else {
                    rgb(230, 230, 230)
                },
            );
            SetTextColor(
                hdc,
                if destructive {
                    rgb(255, 255, 255)
                } else {
                    rgb(26, 26, 26)
                },
            );
            let has_caret = instance.payload.has_action_menu() && !instance.is_expanded;
            let (caret_width, label_inset) = if has_caret {
                (instance.layout.scale(28), instance.layout.scale(6))
            } else {
                (0, 0)
            };
            draw_label(
                hdc,
                Rect {
                    x: action.x + label_inset,
                    width: action.width - caret_width,
                    ..action
                },
                label,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            if has_caret {
                SetTextColor(hdc, rgb(26, 26, 26));
                draw_label(
                    hdc,
                    Rect {
                        x: action.right() - caret_width,
                        width: caret_width,
                        ..action
                    },
                    "▾",
                    DT_VCENTER | DT_SINGLELINE | DT_CENTER,
                );
            }
        }

        if let Some(collapse) = instance.layout.collapse {
            SetTextColor(hdc, rgb(26, 26, 26));
            draw_label(
                hdc,
                collapse,
                &instance.labels.show_less,
                DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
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
            fill_pill(
                hdc,
                Rect {
                    width: (f64::from(progress.width) * ratio).round() as i32,
                    ..progress
                },
                rgb(102, 153, 230),
            );
        }

        if instance.is_hovered {
            fill_pill(hdc, instance.layout.close, rgb(255, 255, 255));
            SetTextColor(hdc, rgb(0, 0, 0));
            draw_label(
                hdc,
                instance.layout.close,
                "×",
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }

        let _ = SelectObject(hdc, previous);
        let _ = DeleteObject(title_font.into());
        let _ = DeleteObject(body_font.into());
    }
}

impl NotificationInstance {
    fn wraps_countdown(&self) -> bool {
        !self.is_expanded && self.payload.shows_stop_countdown()
    }

    fn begin_options_menu(&mut self) -> Option<Vec<String>> {
        let items = match (
            self.payload.primary_action(&self.labels),
            &self.payload.action_menu,
        ) {
            (PrimaryAction::Options(options), None) => options
                .iter()
                .chain([&self.labels.create_new_note])
                .cloned()
                .collect(),
            (PrimaryAction::Options(options), Some(_)) => options.to_vec(),
            (PrimaryAction::Accept { .. }, Some(menu)) => vec![menu.label.clone()],
            (PrimaryAction::Accept { .. }, None) => return None,
        };
        self.menu_open = true;
        if let Some(timer) = &mut self.dismiss_timer {
            timer.pause(Instant::now());
        }
        Some(items)
    }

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

fn draw_label(hdc: HDC, rect: crate::layout::Rect, text: &str, format: DRAW_TEXT_FORMAT) -> i32 {
    let mut wide_text = wide(text);
    let length = wide_text.len() - 1;
    let mut bounds = rect_from(rect);
    unsafe {
        DrawTextW(
            hdc,
            &mut wide_text[..length],
            &mut bounds,
            format | DT_NOPREFIX,
        )
    }
}

fn fill_pill(hdc: HDC, rect: Rect, color: COLORREF) {
    if rect.width > 0 && !blend_pill(hdc, rect, color) {
        unsafe {
            let brush = CreateSolidBrush(color);
            let _ = FillRect(hdc, &rect_from(rect), brush);
            let _ = DeleteObject(brush.into());
        }
    }
}

fn blend_pill(hdc: HDC, rect: Rect, color: COLORREF) -> bool {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: rect.width,
            biHeight: -rect.height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(hdc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            return false;
        };
        let pixels = std::slice::from_raw_parts_mut(
            bits.cast::<[u8; 4]>(),
            (rect.width * rect.height) as usize,
        );
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let index = index as i32;
            let alpha = rect.pill_alpha(rect.x + index % rect.width, rect.y + index / rect.width);
            *pixel = [color.0 >> 16, color.0 >> 8, color.0, 255]
                .map(|channel| ((channel & 0xff) * alpha / 255) as u8);
        }
        let source = CreateCompatibleDC(Some(hdc));
        let previous = SelectObject(source, bitmap.into());
        let blended = AlphaBlend(
            hdc,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            source,
            0,
            0,
            rect.width,
            rect.height,
            blend,
        );
        SelectObject(source, previous);
        let _ = DeleteDC(source);
        let _ = DeleteObject(bitmap.into());
        blended.as_bool()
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

fn cursor_position() -> Option<POINT> {
    let mut position = POINT::default();
    unsafe { GetCursorPos(&mut position) }.ok()?;
    Some(position)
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

pub fn show(notification: &Notification, labels: &NotificationLabels) {
    send_command(Command::Show(Box::new((
        notification.clone(),
        labels.clone(),
    ))));
}

pub fn dismiss_all() {
    send_command(Command::DismissAll);
}

#[cfg(test)]
mod tests {
    use anlg_notification_interface::{NotificationActionVariant, NotificationCountdown};
    use windows::Win32::Graphics::Gdi::GetPixel;

    use super::*;

    fn render<T>(
        payload: Notification,
        dpi: u32,
        read: impl FnOnce(HDC, &NotificationLayout) -> T,
    ) -> T {
        let layout = NotificationLayout::compact(&payload).at_dpi(dpi);
        render_layout(payload, layout, read)
    }

    fn render_layout<T>(
        payload: Notification,
        layout: NotificationLayout,
        read: impl FnOnce(HDC, &NotificationLayout) -> T,
    ) -> T {
        let instance = NotificationInstance {
            key: String::new(),
            payload,
            labels: NotificationLabels::english(),
            hwnd: HWND::default(),
            layout,
            dismiss_timer: Some(DismissTimer::new(Duration::from_secs(60))),
            is_hovered: true,
            parked_at: None,
            is_expanded: false,
            menu_open: false,
            tracking_leave: false,
            icon: None,
        };
        unsafe {
            let screen = GetDC(None);
            let hdc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, 720, 760);
            ReleaseDC(None, screen);
            let previous = SelectObject(hdc, bitmap.into());
            present(hdc, &instance);
            let value = read(hdc, &instance.layout);
            SelectObject(hdc, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(hdc);
            value
        }
    }

    fn text_columns(title: &str, area: impl Fn(&NotificationLayout) -> Rect) -> Vec<i32> {
        let payload = Notification::builder().title(title).message("").build();
        render(payload, 96, |hdc, layout| {
            let area = area(layout);
            let pixel = |x, y| unsafe { GetPixel(hdc, area.x + x, area.y + y) };
            (0..area.width)
                .filter(|x| (0..area.height).any(|y| pixel(*x, y) != pixel(0, 0)))
                .collect()
        })
    }

    #[test]
    fn ampersand_in_a_title_takes_up_space() {
        let last_column = |title| text_columns(title, |layout| layout.title).pop().unwrap();
        assert!(last_column("R&D") >= last_column("RD") + 5);
    }

    #[test]
    fn close_mark_is_centered_in_its_square() {
        let inside = |layout: &NotificationLayout| Rect {
            x: layout.close.x + 4,
            y: layout.close.y + 4,
            width: layout.close.width - 8,
            height: layout.close.height - 8,
        };
        let columns = text_columns("", inside);
        let left = columns[0];
        let right = crate::layout::CLOSE_BUTTON_SIZE - 9 - columns[columns.len() - 1];
        assert!((left - right).abs() <= 2, "{left}px left, {right}px right");
    }

    #[test]
    fn buttons_and_countdown_bar_have_rounded_ends() {
        for dpi in [96, 120, 144, 192] {
            let payload = Notification::builder()
                .title("Did your meeting end?")
                .message("")
                .timeout(Duration::from_secs(60))
                .action_label("Stop")
                .countdown(NotificationCountdown::StopListening)
                .build();
            render(payload, dpi, |hdc, layout| {
                let pixel = |x, y| unsafe { GetPixel(hdc, x, y) };
                let action = layout.action.unwrap();
                for shape in [action, layout.close, layout.progress.unwrap()] {
                    let inset = shape.height / 8;
                    let end = pixel(shape.x, shape.y + shape.height / 2);
                    for y in [shape.y + inset, shape.bottom() - 1 - inset] {
                        assert_ne!(pixel(shape.x + inset, y), end, "{shape:?} at {dpi} dpi");
                    }
                }
            });
        }
    }

    #[test]
    fn stop_keeps_its_red_fill_when_drawing_buffers_cannot_be_created() {
        const TOO_LARGE: i32 = 1 << 20;
        let payload = Notification::builder()
            .title("Did your meeting end?")
            .message("")
            .action_label("Stop")
            .action_variant(NotificationActionVariant::Destructive)
            .build();
        let normal = NotificationLayout::compact(&payload);
        let action = normal.action.unwrap();
        let no_pill = NotificationLayout {
            action: Some(Rect {
                width: TOO_LARGE,
                height: TOO_LARGE,
                ..action
            }),
            ..normal.clone()
        };
        let no_frame = NotificationLayout {
            width: TOO_LARGE,
            height: TOO_LARGE,
            ..normal
        };
        for (failure, layout) in [("pill", no_pill), ("frame", no_frame)] {
            let fill = render_layout(payload.clone(), layout, |hdc, _| unsafe {
                GetPixel(hdc, action.x + 14, action.y + 3)
            });
            assert_eq!(fill, rgb(196, 43, 28), "{failure} buffer");
        }
    }
}
