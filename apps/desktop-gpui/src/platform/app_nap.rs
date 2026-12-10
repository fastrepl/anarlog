//! Keeps macOS from App Napping the app while it records. Once the app is in the background
//! and nothing on screen changes, macOS coalesces its timers and lowers its priority, which
//! starves audio capture and on-device live transcription of the time they need.

pub struct Guard {
    #[cfg(target_os = "macos")]
    token: Option<macos::Token>,
}

impl Guard {
    pub fn begin(reason: &str) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = reason;
        Self {
            #[cfg(target_os = "macos")]
            token: macos::begin(reason),
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            macos::end(token);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};

    /// `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical`: no App
    /// Nap and no timer coalescing, while an idle Mac may still sleep as it otherwise would.
    const OPTIONS: u64 = (0x00FF_FFFF & !(1 << 20)) | 0xFF_0000_0000;

    pub struct Token(Retained<AnyObject>);

    // NSProcessInfo's activity API is thread-safe, and the token is an opaque object only
    // handed back to `endActivity:`, so it may end on whichever thread drops the capture.
    unsafe impl Send for Token {}

    pub fn begin(reason: &str) -> Option<Token> {
        let reason = std::ffi::CString::new(reason).ok()?;
        objc2::rc::autoreleasepool(|_| unsafe {
            let info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            let reason: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: reason.as_ptr()];
            let token: Option<Retained<AnyObject>> =
                msg_send![info, beginActivityWithOptions: OPTIONS, reason: reason];
            token.map(Token)
        })
    }

    pub fn end(token: Token) {
        objc2::rc::autoreleasepool(|_| unsafe {
            let info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            let _: () = msg_send![info, endActivity: &*token.0];
        });
    }
}
