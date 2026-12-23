use std::{
    fs::File,
    io::Write as _,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use objc2::{
    Encode, Encoding, class, ffi, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, Sel},
    sel,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    origin: Point,
    size: Size,
}

unsafe impl Encode for Point {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for Size {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for Rect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
}

fn native_view(window: &impl HasWindowHandle) -> *mut AnyObject {
    match window.window_handle().expect("window handle").as_raw() {
        RawWindowHandle::AppKit(handle) => handle.ns_view.as_ptr().cast(),
        _ => panic!("not an AppKit window"),
    }
}

pub fn prepare(window: &impl HasWindowHandle, variant: &str) {
    unsafe {
        let panel: *mut AnyObject = msg_send![native_view(window), window];
        if variant != "product" {
            let _: () = msg_send![panel, setSharingType: 1usize];
        }
        if variant == "retrack" {
            let view = native_view(window);
            let areas: *mut AnyObject = msg_send![view, trackingAreas];
            let area: *mut AnyObject = msg_send![areas, firstObject];
            if let Some(area) = Retained::retain(area) {
                let _: () = msg_send![view, removeTrackingArea: &*area];
                let _: () = msg_send![view, addTrackingArea: &*area];
            }
        }
    }
}

static EVENTS: Mutex<Option<(File, Instant)>> = Mutex::new(None);
static MOVED: OnceLock<Imp> = OnceLock::new();
static EXITED: OnceLock<Imp> = OnceLock::new();

fn log_event(name: &str, event: *mut AnyObject) {
    let at: Point = unsafe { msg_send![event, locationInWindow] };
    if let Ok(mut events) = EVENTS.lock()
        && let Some((file, started)) = events.as_mut()
    {
        let _ = writeln!(
            file,
            "{:.3} {name} {:.1},{:.1}",
            started.elapsed().as_secs_f32(),
            at.x,
            at.y
        );
    }
}

fn forward(original: &OnceLock<Imp>, view: &AnyObject, sel: Sel, event: *mut AnyObject) {
    let original = *original.get().expect("the original handler");
    let original: extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) =
        unsafe { std::mem::transmute(original) };
    original(view, sel, event);
}

extern "C-unwind" fn moved(view: &AnyObject, sel: Sel, event: *mut AnyObject) {
    log_event("mouseMoved", event);
    forward(&MOVED, view, sel, event);
}

extern "C-unwind" fn exited(view: &AnyObject, sel: Sel, event: *mut AnyObject) {
    log_event("mouseExited", event);
    forward(&EXITED, view, sel, event);
}

extern "C-unwind" fn entered(_: &AnyObject, _: Sel, event: *mut AnyObject) {
    log_event("mouseEntered", event);
}

type Handler = extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject);

pub fn watch(window: &impl HasWindowHandle, path: &std::path::Path) {
    *EVENTS.lock().expect("event log") = Some((
        File::create(path).expect("event log file"),
        Instant::now(),
    ));
    unsafe {
        let class = (*native_view(window)).class();
        for (sel, handler, original) in [
            (sel!(mouseMoved:), moved as Handler, &MOVED),
            (sel!(mouseExited:), exited as Handler, &EXITED),
        ] {
            let method = class.instance_method(sel).expect("a GPUI handler");
            original
                .set(method.implementation())
                .expect("handlers are watched once");
            method.set_implementation(std::mem::transmute::<Handler, Imp>(handler));
        }
        let added = ffi::class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            sel!(mouseEntered:),
            std::mem::transmute::<Handler, Imp>(entered as Handler),
            c"v@:@".as_ptr(),
        );
        println!("mouseEntered watched: {}", added.as_bool());
    }
}

pub fn tracking(window: &impl HasWindowHandle) -> String {
    unsafe {
        let view = native_view(window);
        let panel: *mut AnyObject = msg_send![view, window];
        let ignores: Bool = msg_send![panel, ignoresMouseEvents];
        let moves: Bool = msg_send![panel, acceptsMouseMovedEvents];
        let style: usize = msg_send![panel, styleMask];
        let areas: *mut AnyObject = msg_send![view, trackingAreas];
        let count: usize = msg_send![areas, count];
        let mut line = format!(
            "ignoresMouseEvents={} acceptsMouseMovedEvents={} styleMask={style:#x} areas={count}",
            ignores.as_bool(),
            moves.as_bool(),
        );
        for index in 0..count {
            let area: *mut AnyObject = msg_send![areas, objectAtIndex: index];
            let options: usize = msg_send![area, options];
            line.push_str(&format!(" options={options:#x}"));
        }
        line
    }
}

pub fn hits(window: &impl HasWindowHandle) -> String {
    unsafe {
        let panel: *mut AnyObject = msg_send![native_view(window), window];
        let own: isize = msg_send![panel, windowNumber];
        let frame: Rect = msg_send![panel, frame];
        let step = if frame.size.width > 200.0 { 12.0 } else { 3.0 };
        let mut map = String::new();
        let mut y = step / 2.0;
        while y < frame.size.height {
            let mut x = step / 2.0;
            while x < frame.size.width {
                let at = Point {
                    x: frame.origin.x + x,
                    y: frame.origin.y + frame.size.height - y,
                };
                let top: isize = msg_send![
                    class!(NSWindow),
                    windowNumberAtPoint: at,
                    belowWindowWithWindowNumber: 0isize
                ];
                map.push(if top == own { '#' } else { '.' });
                x += step;
            }
            map.push('\n');
            y += step;
        }
        map
    }
}

fn text(string: *mut AnyObject) -> String {
    if string.is_null() {
        return "none".into();
    }
    unsafe {
        let bytes: *const std::ffi::c_char = msg_send![string, UTF8String];
        std::ffi::CStr::from_ptr(bytes).to_string_lossy().into_owned()
    }
}

pub fn describe(window: &impl HasWindowHandle) -> String {
    unsafe {
        let view = native_view(window);
        let panel: *mut AnyObject = msg_send![view, window];
        let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
        let primary: *mut AnyObject = msg_send![screens, objectAtIndex: 0usize];
        let screen: Rect = msg_send![primary, frame];
        let frame: Rect = msg_send![panel, frame];
        let key: Bool = msg_send![panel, isKeyWindow];
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let active: Bool = msg_send![app, isActive];
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let reduce: Bool = msg_send![workspace, accessibilityDisplayShouldReduceTransparency];
        let mut line = format!(
            "frame={},{},{},{} key={} active={} reduceTransparency={}",
            frame.origin.x,
            screen.size.height - frame.origin.y - frame.size.height,
            frame.size.width,
            frame.size.height,
            key.as_bool(),
            active.as_bool(),
            reduce.as_bool(),
        );
        let parent: *mut AnyObject = msg_send![view, superview];
        let siblings: *mut AnyObject = msg_send![parent, subviews];
        let count: usize = msg_send![siblings, count];
        for index in 0..count {
            let sibling: *mut AnyObject = msg_send![siblings, objectAtIndex: index];
            let name = (*sibling).class().name().to_string_lossy().into_owned();
            let bounds: Rect = msg_send![sibling, frame];
            let hidden: Bool = msg_send![sibling, isHidden];
            line.push_str(&format!(
                " | {index}:{name} frame={:.2},{:.2},{:.2},{:.2} hidden={}",
                bounds.origin.x,
                bounds.origin.y,
                bounds.size.width,
                bounds.size.height,
                hidden.as_bool(),
            ));
            if name.ends_with("NSGlassEffectView") {
                let radius: f64 = msg_send![sibling, cornerRadius];
                let style: isize = msg_send![sibling, style];
                let appearance: *mut AnyObject = msg_send![sibling, effectiveAppearance];
                let appearance: *mut AnyObject = msg_send![appearance, name];
                line.push_str(&format!(
                    " radius={radius:.2} style={style} appearance={}",
                    text(appearance)
                ));
                let content: *mut AnyObject = msg_send![sibling, contentView];
                if !content.is_null() {
                    let bounds: Rect = msg_send![content, frame];
                    let shown: *mut AnyObject = msg_send![content, effectiveAppearance];
                    let shown: *mut AnyObject = msg_send![shown, name];
                    line.push_str(&format!(
                        " content={}x{} shows={}",
                        bounds.size.width,
                        bounds.size.height,
                        text(shown)
                    ));
                }
            }
        }
        line
    }
}
