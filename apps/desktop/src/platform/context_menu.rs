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
    pub icon: Option<&'static str>,
    pub disabled: bool,
    pub destructive: bool,
    pub separator: bool,
}

impl MenuItem {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            disabled: false,
            destructive: false,
            separator: false,
        }
    }

    pub fn icon(mut self, path: &'static str) -> Self {
        self.icon = Some(path);
        self
    }

    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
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
    cx: &App,
) -> Option<oneshot::Receiver<Option<usize>>> {
    #[cfg(target_os = "macos")]
    return macos::show(window, position, items, cx);
    #[cfg(target_os = "windows")]
    return {
        let _ = cx;
        win32::show(window, position, items)
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (window, position, items, cx);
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
        io::Cursor,
    };

    use block2::{Block, RcBlock};
    use futures::channel::oneshot;
    use gpui::{App, DevicePixels, Pixels, Point, SvgSize};
    use objc2::{
        class, msg_send,
        rc::{Allocated, Retained, autoreleasepool},
        runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
        sel,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::MenuItem;
    use crate::platform::windows::appkit::{CGPoint, CGRect, CGSize};

    const ICON_POINTS: f64 = 16.;
    const ICON_PIXELS: u32 = 32;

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

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSFontAttributeName: *const AnyObject;
        static NSForegroundColorAttributeName: *const AnyObject;
    }

    thread_local! {
        static ANSWER: RefCell<Option<oneshot::Sender<Option<usize>>>> = const { RefCell::new(None) };
        static DESTRUCTIVE: RefCell<Vec<Destructive>> = const { RefCell::new(Vec::new()) };
    }

    struct Look {
        title: Retained<AnyObject>,
        image: Option<Retained<AnyObject>>,
    }

    struct Destructive {
        item: Retained<AnyObject>,
        idle: Look,
        highlighted: Look,
    }

    impl Destructive {
        fn apply(&self, highlighted: bool) {
            let look = if highlighted {
                &self.highlighted
            } else {
                &self.idle
            };
            unsafe {
                let _: () = msg_send![&*self.item, setAttributedTitle: &*look.title];
                let _: () = msg_send![&*self.item, setImage: look.image.as_deref()];
            }
        }
    }

    extern "C-unwind" fn highlight(_: &AnyObject, _: Sel, _: *mut AnyObject, item: *mut AnyObject) {
        DESTRUCTIVE.with_borrow(|entries| {
            for entry in entries {
                entry.apply(std::ptr::eq(Retained::as_ptr(&entry.item), item));
            }
        });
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

    fn title(text: &str, color: *mut AnyObject) -> Option<Retained<AnyObject>> {
        unsafe {
            let font: *mut AnyObject = msg_send![class!(NSFont), menuFontOfSize: 0.0f64];
            let keys = [NSFontAttributeName, NSForegroundColorAttributeName];
            let values = [font.cast_const(), color.cast_const()];
            let attributes: *mut AnyObject = msg_send![
                class!(NSDictionary),
                dictionaryWithObjects: values.as_ptr(),
                forKeys: keys.as_ptr(),
                count: keys.len()
            ];
            let allocated: Allocated<AnyObject> = msg_send![class!(NSAttributedString), alloc];
            msg_send![allocated, initWithString: ns_string(text), attributes: attributes]
        }
    }

    fn icon_png(path: &str, rgb: u32, cx: &App) -> Option<Vec<u8>> {
        let bytes = crate::log_err!(cx.asset_source().load(path))??;
        let renderer = cx.svg_renderer();
        let svg = crate::log_err!(renderer.parse_svg(&bytes))?;
        let pixels = DevicePixels(ICON_PIXELS as i32);
        let rendered = crate::log_err!(
            renderer.render_parsed(&svg, SvgSize::ExactSize(gpui::size(pixels, pixels)))
        )?;
        let [_, red, green, blue] = rgb.to_be_bytes();
        let tinted = rendered
            .as_bytes(0)?
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| [red, green, blue, pixel[3]])
            .collect();
        let mut png = Vec::new();
        crate::log_err!(
            image::RgbaImage::from_raw(ICON_PIXELS, ICON_PIXELS, tinted)?
                .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        )?;
        Some(png)
    }

    fn image(png: &[u8], template: bool) -> Option<Retained<AnyObject>> {
        unsafe {
            let data: *mut AnyObject = msg_send![
                class!(NSData),
                dataWithBytes: png.as_ptr().cast::<c_void>(),
                length: png.len()
            ];
            let allocated: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
            let image: Option<Retained<AnyObject>> = msg_send![allocated, initWithData: data];
            let image = image?;
            let _: () = msg_send![
                &*image,
                setSize: CGSize {
                    width: ICON_POINTS,
                    height: ICON_POINTS
                }
            ];
            let _: () = msg_send![&*image, setTemplate: Bool::new(template)];
            Some(image)
        }
    }

    fn destructive(
        entry: &Retained<AnyObject>,
        item: &MenuItem,
        template: Option<Retained<AnyObject>>,
        red: u32,
        cx: &App,
    ) -> Option<Destructive> {
        let (system_red, selected): (*mut AnyObject, *mut AnyObject) = unsafe {
            (
                msg_send![class!(NSColor), systemRedColor],
                msg_send![class!(NSColor), selectedMenuItemTextColor],
            )
        };
        let tinted = item
            .icon
            .and_then(|path| icon_png(path, red, cx))
            .and_then(|png| image(&png, false));
        let destructive = Destructive {
            item: entry.clone(),
            idle: Look {
                title: title(&item.label, system_red)?,
                image: tinted,
            },
            highlighted: Look {
                title: title(&item.label, selected)?,
                image: template,
            },
        };
        destructive.apply(false);
        Some(destructive)
    }

    fn menu(
        items: &[MenuItem],
        target: &AnyObject,
        dark: bool,
        cx: &App,
    ) -> Option<(Retained<AnyObject>, Vec<Destructive>)> {
        let red = if dark { 0xff453a } else { 0xff3b30 };
        let mut styled = Vec::new();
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
                let template = item
                    .icon
                    .and_then(|path| icon_png(path, 0x000000, cx))
                    .and_then(|png| image(&png, true));
                if item.destructive && !item.disabled {
                    styled.extend(destructive(&entry, item, template, red, cx));
                } else {
                    let _: () = msg_send![&*entry, setImage: template.as_deref()];
                }
                let _: () = msg_send![&*menu, addItem: &*entry];
            }
            if !styled.is_empty() {
                let _: () = msg_send![&*menu, setDelegate: target];
            }
            Some((menu, styled))
        }
    }

    pub(super) fn show(
        window: &gpui::Window,
        position: Point<Pixels>,
        items: &[MenuItem],
        cx: &App,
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
                decl.add_method(
                    sel!(menu:willHighlightItem:),
                    highlight as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
                );
            }
            decl.register()
        });
        let target: Retained<AnyObject> = unsafe { msg_send![class, new] };
        let (menu, destructive) = menu(items, &target, crate::ui::theme::is_dark(window), cx)?;
        let (x, y) = (
            f64::from(f32::from(position.x)),
            f64::from(f32::from(position.y)),
        );
        let (answer, receiver) = oneshot::channel();
        let pending = Cell::new(Some((menu, view, target, answer, destructive)));
        let open = RcBlock::new(move || {
            let Some((menu, view, _target, answer, destructive)) = pending.take() else {
                return;
            };
            DESTRUCTIVE.set(destructive);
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
                DESTRUCTIVE.take();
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
