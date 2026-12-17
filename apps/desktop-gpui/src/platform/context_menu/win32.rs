use std::{cell::Cell, sync::LazyLock};

use futures::channel::oneshot;
use gpui::{Pixels, Point};
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::Threading::GetCurrentThreadId,
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                AppendMenuW, CallNextHookEx, CreatePopupMenu, DestroyMenu, EndMenu,
                GetForegroundWindow, HMENU, KillTimer, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
                MSGF_MENU, SPI_GETHIGHCONTRAST, SetTimer, SetWindowsHookExW, SystemParametersInfoW,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, UnhookWindowsHookEx,
                WH_MSGFILTER, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WindowFromPoint,
            },
        },
    },
    core::HSTRING,
};

use super::MenuItem;

struct Menu(HMENU);

impl Drop for Menu {
    fn drop(&mut self) {
        crate::log_err!(unsafe { DestroyMenu(self.0) });
    }
}

impl Menu {
    fn build(items: &[MenuItem]) -> Option<Self> {
        let menu = Self(unsafe { CreatePopupMenu() }.ok()?);
        for (row, item) in items.iter().enumerate() {
            if item.separator {
                unsafe { AppendMenuW(menu.0, MF_SEPARATOR, 0, None) }.ok()?;
            }
            let flags = if item.disabled { MF_GRAYED } else { MF_STRING };
            let label = HSTRING::from(item.label.replace('&', "&&").as_str());
            unsafe { AppendMenuW(menu.0, flags, row + 1, &label) }.ok()?;
        }
        Some(menu)
    }
}

struct Pending {
    hwnd: HWND,
    at: POINT,
    menu: Menu,
    dark: bool,
    answer: oneshot::Sender<Option<usize>>,
}

thread_local! {
    static PENDING: Cell<Option<Pending>> = const { Cell::new(None) };
    static OWNER: Cell<Option<HWND>> = const { Cell::new(None) };
}

pub(super) fn show(
    window: &gpui::Window,
    position: Point<Pixels>,
    items: &[MenuItem],
) -> Option<oneshot::Receiver<Option<usize>>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(handle.hwnd.get() as *mut _);
    let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.;
    let mut at = POINT {
        x: (f32::from(position.x) * scale).round() as i32,
        y: (f32::from(position.y) * scale).round() as i32,
    };
    if !unsafe { ClientToScreen(hwnd, &mut at) }.as_bool() {
        return None;
    }
    let dark = crate::ui::theme::is_dark(window);
    if dark && MENU_THEME.is_none() {
        return None;
    }
    let menu = Menu::build(items)?;
    let (answer, receiver) = oneshot::channel();
    PENDING.set(Some(Pending {
        hwnd,
        at,
        menu,
        dark,
        answer,
    }));
    if unsafe { SetTimer(None, 0, 0, Some(open)) } == 0 {
        PENDING.set(None);
        return None;
    }
    Some(receiver)
}

unsafe extern "system" fn open(_: HWND, _: u32, timer: usize, _: u32) {
    crate::log_err!(unsafe { KillTimer(None, timer) });
    let Some(pending) = PENDING.take() else {
        return;
    };
    if pending.answer.is_canceled()
        || unsafe { GetForegroundWindow() } != pending.hwnd
        || OWNER.get().is_some()
    {
        return;
    }
    let Some(hook) = crate::log_err!(unsafe {
        SetWindowsHookExW(WH_MSGFILTER, Some(dismiss), None, GetCurrentThreadId())
    }) else {
        return;
    };
    OWNER.set(Some(pending.hwnd));
    let theme = MENU_THEME.as_ref().filter(|_| !high_contrast());
    let mode = if pending.dark {
        FORCE_DARK
    } else {
        FORCE_LIGHT
    };
    let previous = theme.map(|theme| theme.set(mode));
    let chosen = unsafe {
        TrackPopupMenuEx(
            pending.menu.0,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            pending.at.x,
            pending.at.y,
            pending.hwnd,
            None,
        )
    };
    OWNER.set(None);
    crate::log_err!(unsafe { UnhookWindowsHookEx(hook) });
    if let Some((theme, previous)) = theme.zip(previous) {
        theme.set(previous);
    }
    let row = usize::try_from(chosen.0)
        .ok()
        .and_then(|id| id.checked_sub(1));
    let _ = pending.answer.send(row);
}

unsafe extern "system" fn dismiss(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == MSGF_MENU as i32
        && let Some(owner) = OWNER.get()
    {
        let message = unsafe { &*(lparam.0 as *const MSG) };
        if matches!(message.message, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK)
            && unsafe { WindowFromPoint(message.pt) } == owner
            && unsafe { EndMenu() }.is_ok()
        {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn high_contrast() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&raw mut contrast).cast()),
            Default::default(),
        )
    };
    result.is_err() || contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

const FORCE_DARK: i32 = 2;
const FORCE_LIGHT: i32 = 3;
static MENU_THEME: LazyLock<Option<MenuTheme>> = LazyLock::new(MenuTheme::load);

struct MenuTheme {
    _library: Library,
    set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32,
    flush_menu_themes: unsafe extern "system" fn(),
}

impl MenuTheme {
    fn load() -> Option<Self> {
        let build = windows_registry::LOCAL_MACHINE
            .open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
            .ok()?
            .get_string("CurrentBuildNumber")
            .ok()?
            .parse::<u32>()
            .ok()?;
        if build < 18362 {
            return None;
        }
        unsafe {
            let library =
                Library::load_with_flags("uxtheme.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            Some(Self {
                set_preferred_app_mode: *library.get_ordinal(135).ok()?,
                flush_menu_themes: *library.get_ordinal(136).ok()?,
                _library: library,
            })
        }
    }

    fn set(&self, mode: i32) -> i32 {
        unsafe {
            let previous = (self.set_preferred_app_mode)(mode);
            (self.flush_menu_themes)();
            previous
        }
    }
}

#[cfg(test)]
#[test]
fn separator_does_not_shift_commands_or_reenable_disabled_rows() {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYPOSITION,
    };

    let menu = Menu::build(&[
        MenuItem::new("First"),
        MenuItem::new("R&D").after_separator().disabled(true),
        MenuItem::new("Last"),
    ])
    .unwrap();
    unsafe {
        assert_ne!(GetMenuState(menu.0, 1, MF_BYPOSITION) & MF_SEPARATOR.0, 0);
        assert_ne!(GetMenuState(menu.0, 2, MF_BYPOSITION) & MF_GRAYED.0, 0);
        let mut text = [0; 16];
        let len = GetMenuStringW(menu.0, 2, Some(&mut text), MF_BYPOSITION);
        assert_eq!(String::from_utf16_lossy(&text[..len as usize]), "R&&D");
        assert_eq!(GetMenuItemID(menu.0, 3), 3);
    }
}
