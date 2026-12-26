use gpui::{
    App, Bounds, Pixels, Size, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, point, px,
};

const BAR_BOTTOM_MARGIN: f32 = 72.;

pub fn bottom_center(visible: Bounds<Pixels>, size: Size<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        point(
            visible.center().x - size.width / 2.,
            visible.bottom() - size.height - px(BAR_BOTTOM_MARGIN - super::overlay::SHADOW_BOTTOM),
        ),
        size,
    )
}

pub fn available_width(cx: &App) -> Option<Pixels> {
    match pointer_display(cx).or_else(|| cx.primary_display()) {
        Some(display) => Some(display.visible_bounds().size.width),
        None => cx
            .displays()
            .iter()
            .map(|display| display.visible_bounds().size.width)
            .min(),
    }
}

pub fn options(size: Size<Pixels>, cx: &App) -> WindowOptions {
    let display = pointer_display(cx).or_else(|| cx.primary_display());
    let bounds = match &display {
        Some(display) => bottom_center(display.visible_bounds(), size),
        None => Bounds::centered(None, size, cx),
    };
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display.map(|display| display.id()),
        titlebar: None,
        focus: false,
        show: !cfg!(target_os = "macos"),
        kind: WindowKind::PopUp,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: crate::platform::package::window_app_id(),
        ..Default::default()
    }
}

#[cfg(target_os = "macos")]
fn pointer_display(cx: &App) -> Option<std::rc::Rc<dyn gpui::PlatformDisplay>> {
    use std::ffi::c_void;

    #[repr(C)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
        fn CGGetDisplaysWithPoint(
            point: CGPoint,
            max: u32,
            displays: *mut u32,
            count: *mut u32,
        ) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
    }

    let location = unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            return None;
        }
        let location = CGEventGetLocation(event);
        CFRelease(event);
        location
    };
    let mut display = 0_u32;
    let mut count = 0_u32;
    let status = unsafe { CGGetDisplaysWithPoint(location, 1, &mut display, &mut count) };
    (status == 0 && count == 1)
        .then(|| cx.find_display(gpui::DisplayId::new(u64::from(display))))
        .flatten()
}

#[cfg(not(target_os = "macos"))]
fn pointer_display(_: &App) -> Option<std::rc::Rc<dyn gpui::PlatformDisplay>> {
    None
}

#[cfg(target_os = "macos")]
pub fn keep_focus_elsewhere(window: &Window) {
    use objc2::{msg_send, runtime::AnyObject, runtime::Bool};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let view = handle.ns_view.as_ptr().cast::<AnyObject>();
    unsafe {
        let panel: *mut AnyObject = msg_send![view, window];
        if !panel.is_null() {
            let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: Bool::YES];
        }
    }
}

#[cfg(target_os = "windows")]
pub fn keep_focus_elsewhere(window: &Window) {
    crate::platform::windows::configure_floating_panel(window);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn keep_focus_elsewhere(_: &Window) {}
