use std::rc::Rc;

use futures::channel::oneshot;
use gpui::{App, Pixels, Point, SharedString, Window};

#[derive(Clone, Default)]
pub(crate) struct NativeMenu(Rc<()>);

impl gpui::Global for NativeMenu {}

impl NativeMenu {
    pub(crate) fn begin(cx: &mut App) -> Self {
        cx.default_global::<Self>().clone()
    }

    pub(crate) fn active(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|menu| Rc::strong_count(&menu.0) > 1)
    }
}

#[derive(Clone)]
pub struct MenuItem {
    pub label: SharedString,
    pub disabled: bool,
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

#[cfg(target_os = "windows")]
mod win32;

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
        static ANSWER: RefCell<Option<oneshot::Sender<Option<usize>>>> = const { RefCell::new(None) };
    }

    extern "C-unwind" fn choose(_: &AnyObject, _: Sel, item: *mut AnyObject) {
        let row: isize = unsafe { msg_send![item, tag] };
        if let Some(answer) = ANSWER.take() {
            let _ = answer.send(usize::try_from(row).ok());
        }
    }

    fn ns_string(text: &str) -> *mut AnyObject {
        let text = CString::new(text).unwrap_or_default();
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    fn menu(items: &[MenuItem], target: &AnyObject) -> Option<Retained<AnyObject>> {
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
        let view = unsafe { Retained::retain(handle.ns_view.as_ptr().cast::<AnyObject>()) }?;
        let class = AnyClass::get(c"AnarlogContextMenuTarget").unwrap_or_else(|| {
            let mut decl = ClassBuilder::new(c"AnarlogContextMenuTarget", class!(NSObject))
                .expect("AnarlogContextMenuTarget is registered once");
            unsafe {
                decl.add_method(
                    sel!(chooseContextMenuItem:),
                    choose as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
            }
            decl.register()
        });
        let target: Retained<AnyObject> = unsafe { msg_send![class, new] };
        let menu = menu(items, &target)?;
        let (x, y) = (
            f64::from(f32::from(position.x)),
            f64::from(f32::from(position.y)),
        );
        let (answer, receiver) = oneshot::channel();
        let pending = Cell::new(Some((menu, view, target, answer)));
        let open = RcBlock::new(move || {
            let Some((menu, view, _target, answer)) = pending.take() else {
                return;
            };
            autoreleasepool(|_| {
                let bounds: CGRect = unsafe { msg_send![&*view, bounds] };
                let location = CGPoint {
                    x,
                    y: bounds.size.height - y - 4.,
                };
                ANSWER.set(Some(answer));
                let chosen: Bool = unsafe {
                    msg_send![
                        &*menu,
                        popUpMenuPositioningItem: std::ptr::null_mut::<AnyObject>(),
                        atLocation: location,
                        inView: &*view
                    ]
                };
                if !chosen.as_bool()
                    && let Some(answer) = ANSWER.take()
                {
                    let _ = answer.send(None);
                }
            });
        });
        unsafe {
            let main = CFRunLoopGetMain();
            CFRunLoopPerformBlock(main, kCFRunLoopCommonModes, &open);
            CFRunLoopWakeUp(main);
        }
        Some(receiver)
    }
}
