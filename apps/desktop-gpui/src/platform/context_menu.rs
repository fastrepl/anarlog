//! The OS's own context menu for the app's right-click menus: an `NSMenu` on macOS and a Win32
//! popup menu on Windows. GPUI's Linux windows have none, and test windows have no native
//! handle, so there [`show`] declines and the caller draws its menu.

use futures::channel::oneshot;
use gpui::{Pixels, Point, SharedString, Window};

/// One row of a context menu.
#[derive(Clone)]
pub struct MenuItem {
    pub label: SharedString,
    pub disabled: bool,
    /// A separator line goes above this row.
    pub separator: bool,
}

impl MenuItem {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            disabled: false,
            separator: false,
        }
    }

    pub fn after_separator(mut self) -> Self {
        self.separator = true;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Opens `items` as a native menu at `position`, in the window's own points, and resolves to
/// the chosen row's index, or `None` when the menu is dismissed. `None` where there is no
/// native menu.
pub fn show(
    window: &Window,
    position: Point<Pixels>,
    items: &[MenuItem],
) -> Option<oneshot::Receiver<Option<usize>>> {
    #[cfg(target_os = "macos")]
    return macos::show(window, position, items);
    #[cfg(target_os = "windows")]
    return win32::show(window, position, items);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (window, position, items);
        None
    }
}

#[cfg(target_os = "macos")]
pub use macos::diag_run_pending;

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        cell::{Cell, RefCell},
        ffi::{CString, c_void},
    };

    use block2::{Block, RcBlock};
    use futures::channel::oneshot;
    use gpui::{Pixels, Point};
    use objc2::{
        class, msg_send,
        rc::{Allocated, Retained, autoreleasepool},
        runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
        sel,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::MenuItem;
    use crate::platform::windows::appkit::{CGPoint, CGRect};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopPerformBlock(
            run_loop: *mut c_void,
            mode: *const c_void,
            block: &Block<dyn Fn()>,
        );
        fn CFRunLoopWakeUp(run_loop: *mut c_void);
    }

    thread_local! {
        static DIAG_PENDING: RefCell<Option<RcBlock<dyn Fn()>>> = const { RefCell::new(None) };
    }

    pub fn diag_run_pending() {
        if let Some(open) = DIAG_PENDING.take() {
            open.call(());
        }
    }

    thread_local! {
        /// The open menu's answer, until a row is chosen or the menu closes.
        static ANSWER: RefCell<Option<oneshot::Sender<Option<usize>>>> = const { RefCell::new(None) };
    }

    extern "C-unwind" fn choose(_: &AnyObject, _: Sel, item: *mut AnyObject) {
        // SAFETY: AppKit sends the chosen NSMenuItem, whose tag is its row.
        let row: isize = unsafe { msg_send![item, tag] };
        if let Some(answer) = ANSWER.take() {
            let _ = answer.send(usize::try_from(row).ok());
        }
    }

    fn ns_string(text: &str) -> *mut AnyObject {
        let text = CString::new(text).unwrap_or_default();
        // SAFETY: `text` is NUL-terminated UTF-8; AppKit copies it into an autoreleased string.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    fn menu(items: &[MenuItem], target: &AnyObject) -> Option<Retained<AnyObject>> {
        // SAFETY: builds an unowned NSMenu and its items on the main thread.
        unsafe {
            let menu: Retained<AnyObject> = msg_send![class!(NSMenu), new];
            let _: () = msg_send![&*menu, setAutoenablesItems: Bool::NO];
            for (row, item) in items.iter().enumerate() {
                if item.separator {
                    let separator: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
                    let _: () = msg_send![&*menu, addItem: separator];
                }
                let allocated: Allocated<AnyObject> = msg_send![class!(NSMenuItem), alloc];
                let entry: Option<Retained<AnyObject>> = msg_send![
                    allocated,
                    initWithTitle: ns_string(&item.label),
                    action: sel!(chooseContextMenuItem:),
                    keyEquivalent: ns_string("")
                ];
                let entry = entry?;
                let _: () = msg_send![&*entry, setTarget: target];
                let _: () = msg_send![&*entry, setTag: row as isize];
                let _: () = msg_send![&*entry, setEnabled: Bool::new(!item.disabled)];
                let _: () = msg_send![&*menu, addItem: &*entry];
            }
            Some(menu)
        }
    }

    pub(super) fn show(
        window: &gpui::Window,
        position: Point<Pixels>,
        items: &[MenuItem],
    ) -> Option<oneshot::Receiver<Option<usize>>> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: the view belongs to this open window; retaining it keeps it for the menu.
        let view = unsafe { Retained::retain(handle.ns_view.as_ptr().cast::<AnyObject>()) }?;
        let class = AnyClass::get(c"AnarlogContextMenuTarget").unwrap_or_else(|| {
            let mut decl = ClassBuilder::new(c"AnarlogContextMenuTarget", class!(NSObject))
                .expect("AnarlogContextMenuTarget is registered once");
            // SAFETY: the signature matches an NSMenuItem action, `chooseContextMenuItem:`.
            unsafe {
                decl.add_method(
                    sel!(chooseContextMenuItem:),
                    choose as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
            }
            decl.register()
        });
        // SAFETY: a plain NSObject subclass; menu items hold their target unretained, so the
        // block below keeps it until the menu closes.
        let target: Retained<AnyObject> = unsafe { msg_send![class, new] };
        let menu = menu(items, &target)?;
        let (x, y) = (
            f64::from(f32::from(position.x)),
            f64::from(f32::from(position.y)),
        );
        let (answer, receiver) = oneshot::channel();
        let pending = Cell::new(Some((menu, view, target, answer)));
        // The menu tracks in a nested run loop until it closes. Opened inside GPUI's event
        // dispatch or a task, it would stall foreground work and painting (the main queue does
        // not drain inside its own blocks) and read as a hang, so it opens on the run loop's
        // next turn instead.
        let open = RcBlock::new(move || {
            let Some((menu, view, _target, answer)) = pending.take() else {
                return;
            };
            autoreleasepool(|_| {
                // SAFETY: GPUI's view is not flipped, so AppKit's y grows up from its bottom.
                let bounds: CGRect = unsafe { msg_send![&*view, bounds] };
                let location = CGPoint {
                    x,
                    y: bounds.size.height - y,
                };
                ANSWER.set(Some(answer));
                eprintln!("diag menu-open {}", crate::telemetry::hang::diag_now());
                // SAFETY: a live menu and view on the main thread; no item is pre-positioned.
                let chosen: Bool = unsafe {
                    msg_send![
                        &*menu,
                        popUpMenuPositioningItem: std::ptr::null_mut::<AnyObject>(),
                        atLocation: location,
                        inView: &*view
                    ]
                };
                eprintln!("diag menu-closed {}", crate::telemetry::hang::diag_now());
                // A chosen row's action answers; a dismissed menu answers nothing.
                if !chosen.as_bool()
                    && let Some(answer) = ANSWER.take()
                {
                    let _ = answer.send(None);
                }
            });
        });
        if std::env::var_os("ANARLOG_DIAG_MENU_IN_TASK").is_some() {
            DIAG_PENDING.set(Some(open));
            return Some(receiver);
        }
        // SAFETY: the main run loop copies the block and runs it once, on the main thread.
        unsafe {
            let main = CFRunLoopGetMain();
            CFRunLoopPerformBlock(main, kCFRunLoopCommonModes, &open);
            CFRunLoopWakeUp(main);
        }
        Some(receiver)
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::cell::RefCell;

    use futures::channel::oneshot;
    use gpui::{Pixels, Point};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, POINT, WPARAM},
            Graphics::Gdi::ClientToScreen,
            UI::{
                HiDpi::GetDpiForWindow,
                WindowsAndMessaging::{
                    AppendMenuW, CreatePopupMenu, DestroyMenu, KillTimer, MF_GRAYED, MF_SEPARATOR,
                    MF_STRING, PostMessageW, SetForegroundWindow, SetTimer, TPM_NONOTIFY,
                    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
                },
            },
        },
        core::HSTRING,
    };

    use super::MenuItem;

    struct Pending {
        hwnd: HWND,
        at: POINT,
        items: Vec<MenuItem>,
        answer: oneshot::Sender<Option<usize>>,
    }

    thread_local! {
        static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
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
        // SAFETY: GPUI owns this open HWND on its UI thread.
        let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.;
        let mut at = POINT {
            x: (f32::from(position.x) * scale).round() as i32,
            y: (f32::from(position.y) * scale).round() as i32,
        };
        // SAFETY: as above; `at` is a client point of that window.
        if !unsafe { ClientToScreen(hwnd, &mut at) }.as_bool() {
            return None;
        }
        let (answer, receiver) = oneshot::channel();
        PENDING.set(Some(Pending {
            hwnd,
            at,
            items: items.to_vec(),
            answer,
        }));
        // The popup tracks in a modal loop until it closes. Like the macOS menu, it opens from
        // the message loop, here on a thread timer, rather than inside GPUI's input dispatch or
        // a task, where it would hold the app borrowed and read as a hang.
        // SAFETY: a thread timer whose callback runs on this thread's message loop.
        if unsafe { SetTimer(None, 0, 0, Some(open)) } == 0 {
            PENDING.take();
            return None;
        }
        Some(receiver)
    }

    unsafe extern "system" fn open(_: HWND, _: u32, timer: usize, _: u32) {
        // SAFETY: `timer` is the thread timer `show` set.
        let _ = unsafe { KillTimer(None, timer) };
        let Some(pending) = PENDING.take() else {
            return;
        };
        // SAFETY: the window was open when the menu was asked for; Win32 fails cleanly when
        // it has closed since.
        let chosen = unsafe { track(pending.hwnd, pending.at, &pending.items) };
        let _ = pending.answer.send(chosen);
    }

    unsafe fn track(hwnd: HWND, at: POINT, items: &[MenuItem]) -> Option<usize> {
        // SAFETY: the caller's HWND, on its UI thread; the menu is destroyed before returning.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (row, item) in items.iter().enumerate() {
                if item.separator {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                }
                let flags = if item.disabled {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, row + 1, &HSTRING::from(&*item.label));
            }
            // A popup's owner must be in the foreground, or a click elsewhere leaves it open.
            let _ = SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenuEx(
                menu,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0,
                at.x,
                at.y,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            usize::try_from(chosen.0).ok()?.checked_sub(1)
        }
    }
}
