use std::sync::Arc;

use desktop_runtime::{Result, ServiceError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Microphone,
    SystemAudio,
    #[cfg(target_os = "macos")]
    ScreenRecording,
    Accessibility,
    Calendar,
}

#[derive(Clone, Debug)]
pub enum Status {
    Granted,
    Denied(String),
    NotRequired,
}

pub const NOT_REQUESTED: &str = "Not requested yet";

#[cfg(not(target_os = "macos"))]
fn probed(result: std::result::Result<(), impl std::fmt::Display>) -> Status {
    match result {
        Ok(()) => Status::Granted,
        Err(error) => Status::Denied(error.to_string()),
    }
}

#[derive(Clone)]
pub struct NativePermissions {
    audio: Arc<dyn anlg_audio::AudioProvider>,
}

impl NativePermissions {
    pub fn new(audio: Arc<dyn anlg_audio::AudioProvider>) -> Self {
        Self { audio }
    }

    pub fn check(&self, permission: Permission) -> Status {
        match permission {
            Permission::Microphone => self.microphone(),
            Permission::SystemAudio => self.system_audio(),
            #[cfg(target_os = "macos")]
            Permission::ScreenRecording => screen_recording_status(),
            Permission::Accessibility => accessibility(false),
            Permission::Calendar => calendar(false),
        }
    }

    #[cfg(target_os = "macos")]
    fn microphone(&self) -> Status {
        use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
        let Some(media_type) = (unsafe { AVMediaTypeAudio }) else {
            return Status::Denied("Audio media type unavailable".into());
        };
        match unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) } {
            AVAuthorizationStatus::Authorized => Status::Granted,
            AVAuthorizationStatus::NotDetermined => Status::Denied(NOT_REQUESTED.into()),
            _ => Status::Denied("Microphone access denied in System Settings".into()),
        }
    }

    #[cfg(target_os = "macos")]
    fn system_audio(&self) -> Status {
        match anlg_tcc::audio_capture_permission_status() {
            0 => Status::Granted,
            2 => Status::Denied(NOT_REQUESTED.into()),
            _ => Status::Denied("System audio recording denied in System Settings".into()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn microphone(&self) -> Status {
        probed(self.audio.probe_mic(None))
    }

    #[cfg(not(target_os = "macos"))]
    fn system_audio(&self) -> Status {
        probed(self.audio.probe_speaker())
    }

    pub fn request(&self, permission: Permission) -> Status {
        if super::os::headless() {
            return self.check(permission);
        }
        match permission {
            #[cfg(target_os = "macos")]
            Permission::Microphone => request_microphone(),
            #[cfg(target_os = "macos")]
            Permission::ScreenRecording => {
                if anlg_tcc::request_screen_capture_permission() {
                    Status::Granted
                } else {
                    screen_recording_status()
                }
            }
            Permission::SystemAudio => {
                let stop = self.audio.play_silence();
                if let Err(error) = self.audio.probe_speaker() {
                    tracing::warn!(%error, "system audio probe failed");
                }
                let _ = stop.send(());
                self.check(permission)
            }
            Permission::Accessibility => accessibility(true),
            Permission::Calendar => calendar(true),
            #[cfg(not(target_os = "macos"))]
            Permission::Microphone => self.check(permission),
        }
    }

    pub fn open_settings(&self, permission: Permission) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let _ = permission;
            if super::os::headless() {
                return Ok(());
            }
            for (command, args) in [
                ("gnome-control-center", vec!["sound"]),
                ("systemsettings", vec!["kcm_pulseaudio"]),
                ("pavucontrol", vec![]),
            ] {
                match super::process::command(command).args(args).spawn() {
                    Ok(_) => return Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(ServiceError::Failed(error.to_string().into())),
                }
            }
            Err(ServiceError::Failed("Open your desktop's Sound settings and allow the microphone and PipeWire portal capture for Anarlog.".into()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let url = settings_url(permission);
            super::os::open(url).map_err(|e| ServiceError::Failed(e.to_string().into()))
        }
    }
}

#[cfg(target_os = "macos")]
fn request_microphone() -> Status {
    let (sender, receiver) = std::sync::mpsc::channel();
    let completion = block2::RcBlock::new(move |granted: objc2::runtime::Bool| {
        let _ = sender.send(granted.as_bool());
    });
    unsafe {
        let Some(media_type) = objc2_av_foundation::AVMediaTypeAudio else {
            return Status::Denied("Audio media type unavailable".into());
        };
        objc2_av_foundation::AVCaptureDevice::requestAccessForMediaType_completionHandler(
            media_type,
            &completion,
        );
    }
    match receiver.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(true) => Status::Granted,
        Ok(false) => Status::Denied("Microphone access denied in System Settings".into()),
        Err(error) => Status::Denied(error.to_string()),
    }
}

#[cfg(not(target_os = "linux"))]
fn settings_url(permission: Permission) -> &'static str {
    if cfg!(target_os = "macos") {
        match permission {
            Permission::Microphone => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
            Permission::SystemAudio => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture"
            }
            #[cfg(target_os = "macos")]
            Permission::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Permission::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            Permission::Calendar => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars"
            }
        }
    } else if cfg!(target_os = "windows") {
        match permission {
            Permission::Calendar => "ms-settings:privacy-calendar",
            Permission::Accessibility => "ms-settings:easeofaccess",
            _ => "ms-settings:privacy-microphone",
        }
    } else {
        "settings://privacy"
    }
}

#[cfg(target_os = "macos")]
pub fn screen_recording_granted() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    unsafe { CGPreflightScreenCaptureAccess() }
}

#[cfg(target_os = "macos")]
fn screen_recording_status() -> Status {
    if screen_recording_granted() {
        return Status::Granted;
    }
    missing_screen_recording_access(anlg_tcc::screen_capture_permission_status())
}

#[cfg(target_os = "macos")]
fn missing_screen_recording_access(tcc: isize) -> Status {
    match tcc {
        anlg_tcc::NEVER_ASKED => Status::Denied(NOT_REQUESTED.into()),
        _ => Status::Denied("Enable Screen Recording for Anarlog in System Settings".into()),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn enable_screen_recording() -> Result<()> {
    if super::os::headless() {
        return Ok(());
    }
    enable_screen_recording_with(
        screen_recording_status(),
        anlg_tcc::request_screen_capture_permission,
        super::os::open,
    )
}

#[cfg(target_os = "macos")]
fn enable_screen_recording_with(
    status: Status,
    request: impl FnOnce() -> bool,
    open: impl FnOnce(&'static str) -> std::io::Result<()>,
) -> Result<()> {
    if let Status::Denied(reason) = status {
        if reason == NOT_REQUESTED {
            request();
        } else {
            open(settings_url(Permission::ScreenRecording))
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn denied_or_unknown_screen_recording_access_opens_the_privacy_pane_without_prompting() {
    for tcc in [anlg_tcc::DENIED, anlg_tcc::TCC_ERROR] {
        let mut opened = None;
        enable_screen_recording_with(
            missing_screen_recording_access(tcc),
            || panic!("only a first request can prompt"),
            |url| {
                opened = Some(url);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            opened,
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        );
    }
}

#[cfg(target_os = "macos")]
fn accessibility(request: bool) -> Status {
    let granted = if request {
        macos_accessibility_client::accessibility::application_is_trusted_with_prompt()
    } else {
        macos_accessibility_client::accessibility::application_is_trusted()
    };
    if granted {
        Status::Granted
    } else {
        Status::Denied(format!(
            "Enable Anarlog in Privacy & Security → {}",
            *ACCESSIBILITY_PANE
        ))
    }
}

pub static ACCESSIBILITY_PANE: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| accessibility_pane(&anlg_host::os_version()));

pub fn accessibility_pane(os_version: &str) -> &'static str {
    let mut parts = os_version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    match (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) {
        (major, _) if major < 27 => "Accessibility",
        (27, minor) if minor < 3 => "Device Control and Data Access",
        _ => "System & App Protection Override",
    }
}

#[cfg(not(target_os = "macos"))]
fn accessibility(_: bool) -> Status {
    Status::NotRequired
}

#[cfg(target_os = "macos")]
fn calendar(request: bool) -> Status {
    use anlg_apple_calendar::{CalendarAuthStatus, Handle};
    let status = if request {
        if Handle::request_full_access() {
            CalendarAuthStatus::Authorized
        } else {
            CalendarAuthStatus::Denied
        }
    } else {
        Handle::authorization_status()
    };
    match status {
        CalendarAuthStatus::Authorized => Status::Granted,
        CalendarAuthStatus::NotDetermined => Status::Denied(NOT_REQUESTED.into()),
        CalendarAuthStatus::Denied => {
            Status::Denied("Allow calendar access in System Settings".into())
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn calendar(_: bool) -> Status {
    Status::NotRequired
}
