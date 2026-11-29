#![forbid(unsafe_code)]

//! Anarlog Camera (`tools/camera-watermark`): an opt-in virtual camera that shows the person's
//! camera with an "anarlog is taking notes" badge while Anarlog records, and an automatic switch
//! to it in Zoom, Teams and Webex. macOS direct distribution only; other builds report
//! `unavailable`.

use std::path::PathBuf;

pub mod camera;
pub mod error;
pub mod helper;
pub mod prefs;
pub mod receipt;
pub mod switch;

pub use camera::{
    AutomationSupport, CameraAvailability, CameraWatermark, CameraWatermarkState, ExtensionSetup,
    UnavailableReason,
};
pub use error::{Error, Result};
pub use helper::{
    AGENT_STALE, AgentRegistration, AgentStatus, BORROWED_SERVE, CameraAccess, ExtensionState,
    Helper, HelperCommand, HelperEvent, Snapshot, agent_directory, now_ms, parse_event,
    parse_status,
};
pub use prefs::{BackgroundRevision, CameraBackground, CameraPrefs, CameraScene, PrefsStore};
pub use receipt::{RECEIPT_WAIT, confirms, wait_for};
pub use switch::{
    CAMERA_NAME, CameraApp, CameraGuidance, CameraGuidanceKind, CameraState, MeetCameraOutcome,
    SETTLE, SwitchHost, SwitchObserver, Switcher, call_uses_camera,
};

pub const PREFS_FILE: &str = "camera-watermark.json";

/// `Anarlog.app/Contents/Helpers/Anarlog Camera.app/Contents/MacOS/anarlog-camera`. A debug build
/// may point `ANARLOG_CAMERA_HELPER` at a dev bundle instead
/// (`tools/camera-watermark/bundle.noindex/...`).
pub fn helper_executable() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("ANARLOG_CAMERA_HELPER") {
        return Some(PathBuf::from(path));
    }
    let contents = std::env::current_exe()
        .ok()?
        .parent()?
        .parent()?
        .to_path_buf();
    Some(contents.join("Helpers/Anarlog Camera.app/Contents/MacOS/anarlog-camera"))
}
