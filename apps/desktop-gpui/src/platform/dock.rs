//! 1.x's recording badge on the macOS Dock icon (`plugins/icon` `set_recording_indicator`):
//! the listener set it on capture's `started` event and cleared it on `stopped`, drawn over
//! whichever icon `set_dock_icon` chose. Quitting needs no reset because macOS drops a running
//! app's icon image when it exits. Other platforms have no Dock badge.

use crate::meeting::capture::Phase;

/// Whether the Dock shows the badge, applied once per change rather than on every poll.
#[derive(Default)]
pub struct DockIndicator {
    shown: bool,
}

impl DockIndicator {
    pub fn sync(&mut self, phase: Phase) {
        let Some(show) = self.change(phase) else {
            return;
        };
        #[cfg(target_os = "macos")]
        native::set_recording(show);
        #[cfg(not(target_os = "macos"))]
        let _ = show;
    }

    /// Finalizing keeps the badge, as 1.x cleared it only once capture stopped.
    fn change(&mut self, phase: Phase) -> Option<bool> {
        let show = matches!(phase, Phase::Listening | Phase::Finalizing);
        (self.shown != show).then(|| {
            self.shown = show;
            show
        })
    }
}

#[cfg(target_os = "macos")]
pub(super) use native::set_icon;

#[cfg(target_os = "macos")]
mod native {
    use std::cell::{Cell, RefCell};

    use objc2::{
        class,
        encode::{Encode, Encoding},
        msg_send,
        rc::{Allocated, Retained},
        runtime::AnyObject,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    // SAFETY: these match CoreGraphics' 64-bit layouts and encodings.
    unsafe impl Encode for CGPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
    }

    const COMPOSITING_OPERATION_COPY: usize = 1;

    thread_local! {
        /// The icon `set_dock_icon` last chose; `None` keeps the bundle's.
        static ICON: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static RECORDING: Cell<bool> = const { Cell::new(false) };
    }

    /// Called on the main thread with the icon `set_dock_icon` loaded.
    pub fn set_icon(icon: Retained<AnyObject>) {
        ICON.set(Some(icon));
        apply();
    }

    /// Called on the main thread when the badge changes.
    pub fn set_recording(show: bool) {
        RECORDING.set(show);
        apply();
    }

    fn apply() {
        let icon = ICON.with_borrow(Clone::clone);
        // SAFETY: called on the main thread; NSApplication is the running shared instance.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let badged = if RECORDING.get() {
                let base: Option<Retained<AnyObject>> = match &icon {
                    Some(icon) => Some(icon.clone()),
                    None => {
                        // After nil, AppKit reports the bundle's icon rather than a badged one.
                        let _: () = msg_send![app, setApplicationIconImage: None::<&AnyObject>];
                        msg_send![app, applicationIconImage]
                    }
                };
                base.and_then(|base| badged(&base))
            } else {
                None
            };
            let _: () =
                msg_send![app, setApplicationIconImage: badged.as_deref().or(icon.as_deref())];
        }
    }

    /// 1.x's `draw_recording`: a white-ringed red dot with a white center in the icon's
    /// bottom-right corner.
    ///
    /// SAFETY: `base` is a live NSImage.
    unsafe fn badged(base: &AnyObject) -> Option<Retained<AnyObject>> {
        unsafe {
            let size: CGSize = msg_send![base, size];
            let allocated: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
            let image: Option<Retained<AnyObject>> = msg_send![allocated, initWithSize: size];
            let image = image?;
            let _: () = msg_send![&*image, lockFocus];
            let origin = CGPoint { x: 0.0, y: 0.0 };
            let _: () = msg_send![
                base,
                drawAtPoint: origin,
                fromRect: CGRect { origin, size },
                operation: COMPOSITING_OPERATION_COPY,
                fraction: 1.0f64,
            ];
            let dot = size.width * 0.33;
            let border = dot * 0.08;
            let x = size.width - dot - size.width * 0.02;
            let y = size.height * 0.02;
            let inner = dot - border * 2.0;
            let center = inner * 0.45;
            let white: *mut AnyObject = msg_send![class!(NSColor), whiteColor];
            let red: *mut AnyObject = msg_send![class!(NSColor), systemRedColor];
            fill_circle(white, x, y, dot);
            fill_circle(red, x + border, y + border, inner);
            let offset = border + (inner - center) / 2.0;
            fill_circle(white, x + offset, y + offset, center);
            let _: () = msg_send![&*image, unlockFocus];
            Some(image)
        }
    }

    /// SAFETY: `color` is a live NSColor and an image has focus.
    unsafe fn fill_circle(color: *mut AnyObject, x: f64, y: f64, diameter: f64) {
        let rect = CGRect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: diameter,
                height: diameter,
            },
        };
        unsafe {
            let _: () = msg_send![color, setFill];
            let path: *mut AnyObject =
                msg_send![class!(NSBezierPath), bezierPathWithOvalInRect: rect];
            let _: () = msg_send![path, fill];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_badge_shows_from_capture_start_until_capture_stops() {
        let mut dock = DockIndicator::default();
        let changes: Vec<_> = [
            Phase::Idle,
            Phase::Loading,
            Phase::Listening,
            Phase::Listening,
            Phase::Finalizing,
            Phase::Idle,
            Phase::Loading,
            Phase::Failed,
        ]
        .into_iter()
        .map(|phase| dock.change(phase))
        .collect();
        assert_eq!(
            changes,
            [None, None, Some(true), None, None, Some(false), None, None]
        );
    }
}
