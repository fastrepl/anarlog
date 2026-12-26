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

    const OPTIONS: u64 = (0x00FF_FFFF & !(1 << 20)) | 0xFF_0000_0000;

    pub struct Token(Retained<AnyObject>);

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
