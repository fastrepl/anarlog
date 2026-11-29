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
/// for channel-storage runs, or `<storage_root>/camera-watermark.json` for sandbox / `--profile`
/// runs (even when launched from a packaged channel binary).
pub fn prefs_path(
    storage_channel: Option<Channel>,
    storage_root: Option<&Path>,
) -> Option<PathBuf> {
    match storage_channel {
        Some(channel) => Locations::resolve(channel.identifier())
            .and_then(|locations| locations.app_data_dir())
            .map(|dir| dir.join(PREFS_FILE)),
        None => storage_root.map(|root| root.join(PREFS_FILE)),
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
        package_channel: Option<Channel>,
        storage_channel: Option<Channel>,
        storage_root: Option<&Path>,
    ) -> (Self, mpsc::UnboundedReceiver<CameraGuidance>) {
        let (tx, rx) = mpsc::unbounded();
        let agent_dir = anlg_camera_watermark_core::agent_directory()
            .unwrap_or_else(|| std::env::temp_dir().join("so.anarlog.camera"));
        let watermark = CameraWatermark::new(
            prefs_path(storage_channel, storage_root),
            helper_executable_for(package_channel, super::hooks::is_app_store_build()),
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
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn prefs_path_keeps_explicit_profile_isolated_from_channel_storage() {
        let profile = tempfile::tempdir().unwrap();
        // Explicit `--profile` sets `storage_channel = None` even on a Stable binary.
        assert_eq!(
            prefs_path(None, Some(profile.path())),
            Some(profile.path().join(PREFS_FILE))
        );
        assert_eq!(prefs_path(None, None), None);
        if let Some(stable) = prefs_path(Some(Channel::Stable), Some(profile.path())) {
            assert_eq!(
                stable.file_name().and_then(|name| name.to_str()),
                Some(PREFS_FILE)
            );
            assert!(!stable.starts_with(profile.path()));
        }

        // CameraService keeps preferences inside `--profile` even when package_channel is Stable.
        let (service, _rx) = CameraService::new(Some(Channel::Stable), None, Some(profile.path()));
        service.watermark().set_auto_switch(false).unwrap();
        assert!(profile.path().join(PREFS_FILE).is_file());
    }

    #[test]
    fn app_store_disables_helper_executable() {
        assert_eq!(helper_executable_for(Some(Channel::Stable), true), None);
    }

    #[test]
    fn guidance_maps_all_four_kinds_with_distinct_messages_and_app_names() {
        let kinds = [
            (CameraGuidanceKind::PickCamera, "pick_camera"),
            (
                CameraGuidanceKind::CheckBackgroundFirst,
                "check_background_first",
            ),
            (
                CameraGuidanceKind::TurnOffAppBackground,
                "turn_off_app_background",
            ),
            (
                CameraGuidanceKind::AppBackgroundLeftOn,
                "app_background_left_on",
            ),
        ];
        let apps = [
            CameraApp::Zoom,
            CameraApp::Teams,
            CameraApp::Webex,
            CameraApp::GoogleMeet,
        ];

        for app in apps {
            let mut distinct_messages = BTreeSet::new();
            let display = app_display_name(app);
            for (kind, key) in kinds {
                let guidance = CameraGuidance {
                    session_id: "s1".into(),
                    kind,
                    app,
                };
                assert_eq!(
                    guidance_toast_id(&guidance),
                    format!("camera-guidance:s1:{key}")
                );
                let message = guidance_message(&guidance);
                assert!(!message.trim().is_empty());
                assert!(
                    message.contains(display),
                    "guidance message for {kind:?} should mention {display}"
                );
                distinct_messages.insert(message);
            }
            assert_eq!(distinct_messages.len(), kinds.len());
        }
    }
}
