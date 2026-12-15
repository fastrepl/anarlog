use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anlg_audio::meeting::{CaptureIdentity, MeetingLifecycleObserver};
use anlg_detect::meeting_camera::{
    self, BackgroundEffect, BackgroundOutcome, BackgroundReading, NativeMeetingApp, Outcome,
};
use serde::{Deserialize, Serialize};

use crate::helper::{
    AgentRegistration, CameraAccess, ExtensionState, Helper, HelperCommand, HelperEvent,
};
use crate::prefs::{CameraBackground, CameraPrefs, PrefsStore};
use crate::receipt;
use crate::switch::{
    CAMERA_NAME, CameraApp, CameraGuidance, CameraState, MeetCameraOutcome, SETTLE, SwitchHost,
    SwitchObserver, Switcher,
};

const NATIVE_TIMEOUT: Duration = Duration::from_secs(8);
const EXTENSION_ANSWER: Duration = Duration::from_secs(5);
const CHECK_ANSWER: Duration = Duration::from_secs(2);
const LOGIN_ITEMS_AND_EXTENSIONS: &str =
    "x-apple.systempreferences:com.apple.LoginItems-Settings.extension";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    UnsupportedPlatform,
    NotBundled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CameraAvailability {
    Available,
    Unavailable { reason: UnavailableReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionSetup {
    NotAdded,
    NeedsApproval,
    Active,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationSupport {
    pub switches_camera: Vec<CameraApp>,
    pub removes_app_background: Vec<CameraApp>,
    pub manual_app_background: Vec<CameraApp>,
}

impl AutomationSupport {
    fn current() -> Self {
        if !meeting_camera::is_supported() {
            return Self {
                switches_camera: vec![],
                removes_app_background: vec![],
                manual_app_background: vec![],
            };
        }
        Self {
            switches_camera: vec![CameraApp::Zoom, CameraApp::Teams, CameraApp::Webex],
            removes_app_background: vec![CameraApp::Zoom, CameraApp::Teams],
            manual_app_background: vec![CameraApp::Webex, CameraApp::GoogleMeet],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraWatermarkState {
    pub prefs: CameraPrefs,
    pub availability: CameraAvailability,
    pub extension: ExtensionSetup,
    pub extension_failure: Option<String>,
    pub camera_access: CameraAccess,
    pub agent_running: bool,
    pub agent_registration: Option<AgentRegistration>,
    pub in_use_by: Vec<String>,
    pub automation: AutomationSupport,
}

pub struct CameraWatermark {
    prefs: Arc<PrefsStore>,
    helper: Arc<Helper>,
    switcher: Arc<Switcher>,
}

impl CameraWatermark {
    pub fn new(
        prefs_path: Option<PathBuf>,
        helper_executable: Option<PathBuf>,
        agent_directory: PathBuf,
        guide: Arc<dyn Fn(CameraGuidance) + Send + Sync>,
    ) -> Arc<Self> {
        let prefs = Arc::new(PrefsStore::load(prefs_path));
        let helper = Helper::new(helper_executable, agent_directory);
        let host = Arc::new(NativeHost {
            helper: helper.clone(),
            available: meeting_camera::is_supported() && helper.is_bundled(),
        });
        let switcher = Switcher::new(prefs.clone(), host, guide, SETTLE);
        Arc::new(Self {
            prefs,
            helper,
            switcher,
        })
    }

    pub fn availability(&self) -> CameraAvailability {
        if !meeting_camera::is_supported() {
            return CameraAvailability::Unavailable {
                reason: UnavailableReason::UnsupportedPlatform,
            };
        }
        if !self.helper.is_bundled() {
            return CameraAvailability::Unavailable {
                reason: UnavailableReason::NotBundled,
            };
        }
        CameraAvailability::Available
    }

    fn available(&self) -> bool {
        self.availability() == CameraAvailability::Available
    }

    pub fn launch(&self) {
        if !self.available() {
            return;
        }
        let prefs = self.prefs.get();
        self.helper.set_background(prefs.background);
        if prefs.enabled {
            self.helper.start();
        }
    }

    pub fn close(&self) {
        if self.available() {
            self.helper.close();
        }
    }

    pub fn state(&self) -> CameraWatermarkState {
        let snapshot = self.helper.snapshot();
        let request = snapshot.extension.clone();
        let installed = snapshot
            .status
            .as_ref()
            .is_some_and(|status| status.camera_installed)
            || snapshot.camera_found == Some(true)
            || matches!(request, Some((ExtensionState::Active, _)));
        let extension = match &request {
            _ if installed => ExtensionSetup::Active,
            Some((ExtensionState::NeedsApproval, _)) => ExtensionSetup::NeedsApproval,
            Some((ExtensionState::Failed, _)) => ExtensionSetup::Failed,
            _ => ExtensionSetup::NotAdded,
        };
        CameraWatermarkState {
            prefs: self.prefs.get(),
            availability: self.availability(),
            extension,
            extension_failure: match (extension, request) {
                (ExtensionSetup::Failed, Some((_, detail))) => detail,
                _ => None,
            },
            camera_access: snapshot.camera_permission.unwrap_or(CameraAccess::NotAsked),
            agent_running: snapshot.running,
            agent_registration: snapshot.agent.map(|(state, _)| state),
            in_use_by: snapshot
                .status
                .map(|status| status.consumers)
                .unwrap_or_default(),
            automation: AutomationSupport::current(),
        }
    }

    pub fn set_enabled(&self, enabled: bool) -> crate::Result<CameraWatermarkState> {
        if enabled && !self.available() {
            return Err(crate::Error::Unavailable);
        }
        self.prefs.set_enabled(enabled)?;
        if enabled {
            self.helper.start();
        } else {
            self.helper.stop();
        }
        Ok(self.state())
    }

    pub fn set_auto_switch(&self, auto_switch: bool) -> crate::Result<CameraWatermarkState> {
        self.prefs.set_auto_switch(auto_switch)?;
        Ok(self.state())
    }

    pub fn set_background(
        &self,
        background: CameraBackground,
    ) -> crate::Result<CameraWatermarkState> {
        self.switcher.set_background(background)?;
        Ok(self.state())
    }

    pub async fn refreshed_state(&self) -> CameraWatermarkState {
        if self.available() && !self.helper.snapshot().running {
            self.ask(HelperCommand::Check, CHECK_ANSWER, |event| {
                matches!(event, HelperEvent::Camera { .. })
            })
            .await;
        }
        self.state()
    }

    async fn ask(
        &self,
        command: HelperCommand,
        wait: Duration,
        answers: impl Fn(&HelperEvent) -> bool,
    ) {
        let mut events = self.helper.subscribe();
        self.helper.send(command);
        let _ = tokio::time::timeout(wait, async {
            while let Ok(event) = events.recv().await {
                if answers(&event) {
                    break;
                }
            }
        })
        .await;
    }

    pub async fn add_extension(&self) -> CameraWatermarkState {
        if self.available() {
            self.ask(HelperCommand::Activate, EXTENSION_ANSWER, |event| {
                matches!(event, HelperEvent::Extension { .. })
            })
            .await;
        }
        self.state()
    }

    pub fn allow_camera(&self) -> CameraWatermarkState {
        if self.available() && self.state().camera_access == CameraAccess::NotAsked {
            self.helper.request_camera();
        }
        self.state()
    }

    pub fn open_extension_settings(&self) -> crate::Result<()> {
        #[cfg(target_os = "macos")]
        std::process::Command::new("/usr/bin/open")
            .arg(LOGIN_ITEMS_AND_EXTENSIONS)
            .spawn()?;
        #[cfg(not(target_os = "macos"))]
        let _ = LOGIN_ITEMS_AND_EXTENSIONS;
        Ok(())
    }

    pub fn observer(&self) -> Arc<dyn MeetingLifecycleObserver> {
        Arc::new(SwitchObserver(self.switcher.clone()))
    }

    pub fn meet_camera_outcome(&self, capture: &CaptureIdentity, outcome: MeetCameraOutcome) {
        self.switcher.meet_outcome(capture, outcome);
    }

    pub fn camera_for_extension(&self, browser_bundle_id: &str) -> Option<&'static str> {
        self.switcher.camera_for_extension(browser_bundle_id)
    }
}

struct NativeHost {
    helper: Arc<Helper>,
    available: bool,
}

impl SwitchHost for NativeHost {
    fn camera_state(&self) -> Option<CameraState> {
        let snapshot = self.helper.snapshot();
        let status = snapshot.status.filter(|_| snapshot.running)?;
        Some(CameraState {
            installed: status.camera_installed,
            can_show_camera: status.camera_permission == CameraAccess::Allowed
                && status.problem.is_none(),
            consumers: status.consumers,
        })
    }

    fn apply_background(&self, background: CameraBackground) -> String {
        self.helper.set_background(background)
    }

    fn current_request(&self) -> (CameraBackground, String) {
        let snapshot = self.helper.snapshot();
        (snapshot.background, snapshot.background_id)
    }

    fn output_hides_room(
        &self,
        expected: CameraBackground,
        request_id: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        receipt::wait_for(
            || self.helper.snapshot(),
            expected,
            request_id,
            receipt::RECEIPT_WAIT,
            cancelled,
        )
    }

    fn set_recording(&self, recording: bool) {
        if self.available {
            self.helper.set_recording(recording);
        }
    }

    fn select(
        &self,
        app: NativeMeetingApp,
        pid: i32,
        cancelled: &dyn Fn() -> bool,
    ) -> meeting_camera::Result<Outcome> {
        meeting_camera::select_camera(app, pid, CAMERA_NAME, NATIVE_TIMEOUT, cancelled)
    }

    fn read_background(
        &self,
        app: NativeMeetingApp,
        pid: i32,
    ) -> meeting_camera::Result<BackgroundReading> {
        meeting_camera::read_background(app, pid, NATIVE_TIMEOUT)
    }

    fn turn_off_background(
        &self,
        app: NativeMeetingApp,
        pid: i32,
        known: BackgroundEffect,
        cancelled: &dyn Fn() -> bool,
    ) -> meeting_camera::Result<BackgroundOutcome> {
        meeting_camera::turn_off_background(app, pid, Some(known), NATIVE_TIMEOUT, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_when_helper_binary_is_missing_and_refuses_enable() {
        let dir = tempfile::tempdir().unwrap();
        let prefs_path = dir.path().join("prefs.json");
        let missing_helper = dir.path().join("missing-anarlog-camera");
        let camera = CameraWatermark::new(
            Some(prefs_path),
            Some(missing_helper),
            dir.path().join("agent"),
            Arc::new(|_| {}),
        );

        let expected = if meeting_camera::is_supported() {
            CameraAvailability::Unavailable {
                reason: UnavailableReason::NotBundled,
            }
        } else {
            CameraAvailability::Unavailable {
                reason: UnavailableReason::UnsupportedPlatform,
            }
        };
        assert_eq!(camera.availability(), expected);
        assert!(matches!(
            camera.set_enabled(true),
            Err(crate::Error::Unavailable)
        ));
        assert!(!camera.state().prefs.enabled);

        let state = camera.set_auto_switch(true).unwrap();
        assert!(state.prefs.auto_switch);
        let state = camera.set_background(CameraBackground::Blur).unwrap();
        assert_eq!(state.prefs.background, CameraBackground::Blur);
        let state = camera.set_enabled(false).unwrap();
        assert!(!state.prefs.enabled);
    }

    #[test]
    fn state_derives_active_extension_and_consumers_from_fresh_agent_status() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let status = serde_json::json!({
            "event": "status",
            "camera_installed": true,
            "consumers": ["us.zoom.caphost", "com.microsoft.teams2"],
            "camera_permission": "allowed",
            "recording": true,
            "badge": true
        });
        std::fs::write(agent_dir.join("status.json"), status.to_string()).unwrap();

        let camera = CameraWatermark::new(None, None, agent_dir, Arc::new(|_| {}));
        let state = camera.state();
        assert_eq!(state.extension, ExtensionSetup::Active);
        assert_eq!(state.extension_failure, None);
        assert_eq!(state.camera_access, CameraAccess::Allowed);
        assert!(state.agent_running);
        assert_eq!(
            state.in_use_by,
            vec![
                "us.zoom.caphost".to_string(),
                "com.microsoft.teams2".to_string()
            ]
        );
    }
}
