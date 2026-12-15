//! Ported from Char `crates/desktop-agent-automation/src/meeting_camera`; see
//! `tools/camera-watermark/PROVENANCE.md`.

use std::time::Duration;

pub use crate::meeting_automation::NativeMeetingApp;
pub use matching::BackgroundEffect;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod matching;

#[cfg(target_os = "macos")]
mod macos;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Switched,
    NoCall,
    PickerUnavailable,
    CameraMissing,
    Unconfirmed,
    Cancelled,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Switched => "switched",
            Outcome::NoCall => "no_call",
            Outcome::PickerUnavailable => "picker_unavailable",
            Outcome::CameraMissing => "camera_missing",
            Outcome::Unconfirmed => "unconfirmed",
            Outcome::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOutcome {
    AlreadyOff,
    TurnedOff(BackgroundEffect),
    Unconfirmed(BackgroundEffect),
    NoCall,
    Unavailable,
    Unsupported,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundReading {
    Off,
    On(BackgroundEffect),
    NoCall,
    Unavailable,
    Unsupported,
}

impl BackgroundReading {
    pub fn as_str(self) -> &'static str {
        match self {
            BackgroundReading::Off => "off",
            BackgroundReading::On(_) => "on",
            BackgroundReading::NoCall => "no_call",
            BackgroundReading::Unavailable => "unavailable",
            BackgroundReading::Unsupported => "unsupported",
        }
    }

    pub fn effect(self) -> Option<BackgroundEffect> {
        match self {
            BackgroundReading::On(effect) => Some(effect),
            _ => None,
        }
    }
}

impl BackgroundOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            BackgroundOutcome::AlreadyOff => "already_off",
            BackgroundOutcome::TurnedOff(_) => "turned_off",
            BackgroundOutcome::Unconfirmed(_) => "unconfirmed",
            BackgroundOutcome::NoCall => "no_call",
            BackgroundOutcome::Unavailable => "unavailable",
            BackgroundOutcome::Unsupported => "unsupported",
            BackgroundOutcome::Cancelled => "cancelled",
        }
    }

    pub fn effect(self) -> Option<BackgroundEffect> {
        match self {
            BackgroundOutcome::TurnedOff(effect) | BackgroundOutcome::Unconfirmed(effect) => {
                Some(effect)
            }
            _ => None,
        }
    }

    pub fn may_have_changed(self) -> bool {
        matches!(
            self,
            BackgroundOutcome::TurnedOff(_) | BackgroundOutcome::Unconfirmed(_)
        )
    }
}

impl BackgroundEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            BackgroundEffect::Blur => "blur",
            BackgroundEffect::Image => "image",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Accessibility permission is required to switch the meeting camera")]
    PermissionRequired,
    #[error("Switching the camera isn't supported for this app")]
    UnsupportedApp,
    #[cfg(not(target_os = "macos"))]
    #[error("Switching the meeting camera is unsupported on this platform")]
    Unsupported,
    #[error("Meeting camera accessibility action failed: {0}")]
    Accessibility(String),
}

#[cfg(target_os = "macos")]
impl From<crate::meeting_automation::macos::AxFailure> for Error {
    fn from(failure: crate::meeting_automation::macos::AxFailure) -> Self {
        Error::Accessibility(failure.0)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(target_os = "macos")]
pub fn select_camera(
    app: NativeMeetingApp,
    pid: i32,
    camera: &str,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome> {
    macos::select_camera(app, pid, camera, timeout, cancelled)
}

#[cfg(not(target_os = "macos"))]
pub fn select_camera(
    _app: NativeMeetingApp,
    _pid: i32,
    _camera: &str,
    _timeout: Duration,
    _cancelled: &dyn Fn() -> bool,
) -> Result<Outcome> {
    Err(Error::Unsupported)
}

#[cfg(target_os = "macos")]
pub fn read_background(
    app: NativeMeetingApp,
    pid: i32,
    timeout: Duration,
) -> Result<BackgroundReading> {
    macos::read_background(app, pid, timeout)
}

#[cfg(not(target_os = "macos"))]
pub fn read_background(
    _app: NativeMeetingApp,
    _pid: i32,
    _timeout: Duration,
) -> Result<BackgroundReading> {
    Err(Error::Unsupported)
}

#[cfg(target_os = "macos")]
pub fn turn_off_background(
    app: NativeMeetingApp,
    pid: i32,
    known: Option<BackgroundEffect>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<BackgroundOutcome> {
    macos::turn_off_background(app, pid, known, timeout, cancelled)
}

#[cfg(not(target_os = "macos"))]
pub fn turn_off_background(
    _app: NativeMeetingApp,
    _pid: i32,
    _known: Option<BackgroundEffect>,
    _timeout: Duration,
    _cancelled: &dyn Fn() -> bool,
) -> Result<BackgroundOutcome> {
    Err(Error::Unsupported)
}
