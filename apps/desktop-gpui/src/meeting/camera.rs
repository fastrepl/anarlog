//! Anarlog Camera (`anlg-camera-watermark-core`) host for GPUI: preference path resolution,
//! lifecycle wiring, GPUI global access for Preferences, and guidance toast copy matching
//! `apps/desktop/src/services/camera-guidance.tsx`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anlg_camera_watermark_core::{
    CameraApp, CameraGuidance, CameraGuidanceKind, CameraWatermark, PREFS_FILE,
};
use anlg_desktop_identity::{Channel, Locations};
use futures::channel::mpsc;

use crate::application::toasts::{self, Toast};

const APP_STORE_IDENTIFIER: &str = "com.hyprnote.desktop";

/// Preference file path matching shipping's `app.path().app_data_dir()/camera-watermark.json`
/// for channeled builds, or `<sandbox_root>/camera-watermark.json` for isolated/sandbox runs.
pub fn prefs_path(channel: Option<Channel>, sandbox_root: Option<&Path>) -> Option<PathBuf> {
    match channel {
        Some(channel) => Locations::resolve(channel.identifier())
            .and_then(|locations| locations.app_data_dir())
            .map(|dir| dir.join(PREFS_FILE)),
        None => sandbox_root.map(|root| root.join(PREFS_FILE)),
    }
}

fn helper_executable_for(channel: Option<Channel>, app_store: bool) -> Option<PathBuf> {
    if app_store || channel.map(Channel::identifier) == Some(APP_STORE_IDENTIFIER) {
        return None;
    }
    anlg_camera_watermark_core::helper_executable()
}

pub fn app_display_name(app: CameraApp) -> &'static str {
    match app {
        CameraApp::Zoom => "Zoom",
        CameraApp::Teams => "Microsoft Teams",
        CameraApp::Webex => "Webex",
        CameraApp::GoogleMeet => "Google Meet",
    }
}

pub fn guidance_kind_key(kind: CameraGuidanceKind) -> &'static str {
    match kind {
        CameraGuidanceKind::PickCamera => "pick_camera",
        CameraGuidanceKind::CheckBackgroundFirst => "check_background_first",
        CameraGuidanceKind::TurnOffAppBackground => "turn_off_app_background",
        CameraGuidanceKind::AppBackgroundLeftOn => "app_background_left_on",
    }
}

pub fn guidance_toast_id(guidance: &CameraGuidance) -> String {
    format!(
        "camera-guidance:{}:{}",
        guidance.session_id,
        guidance_kind_key(guidance.kind)
    )
}

/// Exact guidance copy from `apps/desktop/src/services/camera-guidance.tsx`.
pub fn guidance_message(guidance: &CameraGuidance) -> String {
    let app = app_display_name(guidance.app);
    match guidance.kind {
        CameraGuidanceKind::PickCamera => {
            format!("Pick Anarlog Camera as your camera. Anarlog couldn't switch it in {app}.")
        }
        CameraGuidanceKind::CheckBackgroundFirst => format!(
            "If {app} blurs or replaces your background, that hides the badge. Keep it on until Anarlog Camera hides your room, then check your video before turning off {app}'s background."
        ),
        CameraGuidanceKind::TurnOffAppBackground => format!(
            "Anarlog Camera is hiding your room now. Turn off {app}'s blur or background: it hides the badge."
        ),
        CameraGuidanceKind::AppBackgroundLeftOn => format!(
            "Anarlog left {app}'s blur or background on because it couldn't confirm Anarlog Camera hides your room yet."
        ),
    }
}

pub fn show_guidance_toast(guidance: &CameraGuidance, cx: &mut gpui::App) {
    toasts::show(
        Toast::warning(guidance_message(guidance)).id(guidance_toast_id(guidance)),
        cx,
    );
}

#[derive(Clone)]
pub struct CameraService {
    inner: Arc<CameraWatermark>,
}

impl gpui::Global for CameraService {}

impl CameraService {
    pub fn new(
        channel: Option<Channel>,
        sandbox_root: Option<&Path>,
    ) -> (Self, mpsc::UnboundedReceiver<CameraGuidance>) {
        let (tx, rx) = mpsc::unbounded();
        let agent_dir = anlg_camera_watermark_core::agent_directory()
            .unwrap_or_else(|| std::env::temp_dir().join("so.anarlog.camera"));
        let watermark = CameraWatermark::new(
            prefs_path(channel, sandbox_root),
            helper_executable_for(channel, super::hooks::is_app_store_build()),
            agent_dir,
            Arc::new(move |guidance| {
                let _ = tx.unbounded_send(guidance);
            }),
        );
        (Self { inner: watermark }, rx)
    }

    #[cfg(test)]
    pub fn from_watermark(inner: Arc<CameraWatermark>) -> Self {
        Self { inner }
    }

    pub fn install(cx: &mut gpui::App, service: Self) {
        cx.set_global(service);
    }

    pub fn installed(cx: &gpui::App) -> Option<Self> {
        cx.try_global::<Self>().cloned()
    }

    pub fn watermark(&self) -> &Arc<CameraWatermark> {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_path_uses_channel_app_data_or_sandbox_root() {
        let sandbox = tempfile::tempdir().unwrap();
        assert_eq!(
            prefs_path(None, Some(sandbox.path())),
            Some(sandbox.path().join(PREFS_FILE))
        );
        assert_eq!(prefs_path(None, None), None);
        if let Some(stable) = prefs_path(Some(Channel::Stable), Some(sandbox.path())) {
            assert_eq!(
                stable.file_name().and_then(|name| name.to_str()),
                Some(PREFS_FILE)
            );
            assert!(!stable.starts_with(sandbox.path()));
        }
    }

    #[test]
    fn app_store_disables_helper_executable() {
        assert_eq!(helper_executable_for(Some(Channel::Stable), true), None);
    }

    #[test]
    fn guidance_maps_all_four_kinds_and_app_names_like_shipping() {
        let cases = [
            (
                CameraGuidanceKind::PickCamera,
                CameraApp::Zoom,
                "camera-guidance:s1:pick_camera",
                "Pick Anarlog Camera as your camera. Anarlog couldn't switch it in Zoom.",
            ),
            (
                CameraGuidanceKind::CheckBackgroundFirst,
                CameraApp::Teams,
                "camera-guidance:s1:check_background_first",
                "If Microsoft Teams blurs or replaces your background, that hides the badge. Keep it on until Anarlog Camera hides your room, then check your video before turning off Microsoft Teams's background.",
            ),
            (
                CameraGuidanceKind::TurnOffAppBackground,
                CameraApp::Webex,
                "camera-guidance:s1:turn_off_app_background",
                "Anarlog Camera is hiding your room now. Turn off Webex's blur or background: it hides the badge.",
            ),
            (
                CameraGuidanceKind::AppBackgroundLeftOn,
                CameraApp::GoogleMeet,
                "camera-guidance:s1:app_background_left_on",
                "Anarlog left Google Meet's blur or background on because it couldn't confirm Anarlog Camera hides your room yet.",
            ),
        ];
        for (kind, app, expected_id, expected_message) in cases {
            let guidance = CameraGuidance {
                session_id: "s1".into(),
                kind,
                app,
            };
            assert_eq!(guidance_toast_id(&guidance), expected_id);
            assert_eq!(guidance_message(&guidance), expected_message);
        }
    }
}
