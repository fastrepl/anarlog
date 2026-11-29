//! GPUI adapter for the Google Meet browser-extension bridge (`anlg_transcription_core::browser_meeting`).
//!
//! Mirrors `apps/desktop/src-tauri/src/meeting_browser.rs` without JS/WebView round-trips:
//! - `GpuiStartHost` + `ExtensionStarts` dispatch extension start requests over an unbounded
//!   channel to `ApplicationView` so extension starts create a note and record through GPUI's
//!   normal capture path.
//! - `NoticeCoordinator` coordinates `local_meeting_notice_claims` and
//!   `session_disclosure_deliveries` so GPUI's native auto-disclosure and the Chrome extension
//!   never double-post.
//! - `GpuiBrowserPort` implements `BrowserMeetingPort` over `CaptureService`, `CameraService`,
//!   and `NoticeCoordinator`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anlg_audio::meeting::{
    CallPlatform, CaptureAuthority, CaptureEngine, CaptureIdentity, LifecycleOwner, NoticeOutcome,
    ObservationSource, ObservedParticipant, SpeakerObservation, SpeakingCue,
};
use anlg_camera_watermark_core::{CameraWatermark, MeetCameraOutcome};
use anlg_db_app::{
    DisclosureDelivery, MeetingNoticeSettlement, claim_meeting_notice, insert_disclosure_delivery,
    release_meeting_notice, settle_meeting_notice,
};
use anlg_desktop_identity::Channel;
use anlg_detect::meeting_notice::{MEETING_DISCLOSURE_MESSAGE, MEETING_DISCLOSURE_MESSAGE_VERSION};
#[cfg(unix)]
use anlg_transcription_core::browser_meeting::{
    BrowserMeetingRoute, Endpoint, allowed_origin, endpoint_dir, register_host, serve,
};
use anlg_transcription_core::{
    browser_meeting::{
        BrowserMeetingPort, CameraOutcome, ChatOutcome, DEV_EXTENSION_ID_ENV, DetachOutcome,
        ExtensionStart, ExtensionStarts, MeetObservation, NATIVE_HOST_BINARY_NAME, NoticeKind,
        Owner, PortError, RecordedCall, RecorderStatus, RecorderView, StartGo, StartHost,
        StartRequest, browsers_base, host_name, resolve_extension_id, unregister_host,
    },
    meeting::{self as runtime, LinkToken, MeetingError},
};
use desktop_runtime::RuntimeHandle;
use futures::channel::mpsc;

use super::{capture::CaptureService, model::failure};

const SANDBOX_IDENTIFIER: &str = "com.anarlog.gpui.sandbox";
const DEV_IDENTIFIER: &str = "com.hyprnote.dev";
const LOCAL_ACCOUNT: &str = "local";
pub const NEEDS_CALL_RECORDER: &str = "Only Anarlog's call recorder can confirm a Meet call, and it isn't on. Start the recording in Anarlog instead.";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Shared durable notice claim & delivery ledger for both GPUI native auto-disclosure and the
/// Chrome Meet extension, backed by `local_meeting_notice_claims` and
/// `session_disclosure_deliveries`.
#[derive(Clone)]
pub struct NoticeCoordinator {
    runtime: RuntimeHandle,
    enabled: Arc<AtomicBool>,
}

impl NoticeCoordinator {
    pub fn new(runtime: RuntimeHandle) -> Self {
        Self {
            runtime,
            enabled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Durable claim for GPUI's native auto-disclosure path. Returns `false` when the capture is
    /// no longer current, an attached browser extension owns actions for this capture, another
    /// attempt already claimed the session, or storage failed.
    pub async fn claim_native(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> bool {
        if capture.account_id.trim().is_empty()
            || !authority.is_current(capture)
            || authority.extension_handles_actions(capture)
        {
            return false;
        }
        if !self.try_claim(capture).await {
            return false;
        }
        if !authority.is_current(capture) || authority.extension_handles_actions(capture) {
            self.release(capture).await;
            return false;
        }
        true
    }

    /// Durable claim for the browser extension attached to `capture`. Shares the exact same
    /// `local_meeting_notice_claims` key as `claim_native` so neither side can double-post.
    pub async fn claim_extension(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> Option<String> {
        if !self.is_enabled()
            || capture.account_id.trim().is_empty()
            || !authority.is_current(capture)
        {
            return None;
        }
        if !self.try_claim(capture).await {
            return None;
        }
        if !authority.is_current(capture) {
            self.release(capture).await;
            return None;
        }
        Some(MEETING_DISCLOSURE_MESSAGE.to_string())
    }

    pub async fn settle(
        &self,
        capture: &CaptureIdentity,
        outcome: NoticeOutcome,
        platform: &str,
        reason: &str,
    ) {
        let delivery = match outcome {
            NoticeOutcome::Sent => {
                self.settle_claim(capture, MeetingNoticeSettlement::Sent)
                    .await;
                "sent"
            }
            NoticeOutcome::Unconfirmed => {
                self.settle_claim(capture, MeetingNoticeSettlement::Unconfirmed)
                    .await;
                "unconfirmed"
            }
            NoticeOutcome::NotSent => {
                self.release(capture).await;
                "not_sent"
            }
            NoticeOutcome::CancelledBeforeDispatch => {
                self.release(capture).await;
                "cancelled"
            }
        };
        self.record_delivery(capture, platform, delivery, reason)
            .await;
    }

    async fn try_claim(&self, capture: &CaptureIdentity) -> bool {
        let account_id = capture.account_id.clone();
        let session_id = capture.session_id.clone();
        let capture_id = capture.capture_id.clone();
        let at = now_ms();
        let submitted = self.runtime.submit(move |services| async move {
            claim_meeting_notice(
                services.db.pool(),
                &account_id,
                &session_id,
                &capture_id,
                at,
            )
            .await
            .map_err(failure)
        });
        match submitted {
            Ok(reply) => match reply.receive().await {
                Ok(claimed) => claimed,
                Err(error) => {
                    tracing::warn!(%error, "meeting_notice_claim_failed");
                    false
                }
            },
            Err(error) => {
                tracing::warn!(%error, "meeting_notice_claim_submit_failed");
                false
            }
        }
    }

    async fn settle_claim(&self, capture: &CaptureIdentity, settlement: MeetingNoticeSettlement) {
        let account_id = capture.account_id.clone();
        let session_id = capture.session_id.clone();
        let capture_id = capture.capture_id.clone();
        let at = now_ms();
        let submitted = self.runtime.submit(move |services| async move {
            settle_meeting_notice(
                services.db.pool(),
                &account_id,
                &session_id,
                &capture_id,
                settlement,
                at,
            )
            .await
            .map(|_| ())
            .map_err(failure)
        });
        if let Ok(reply) = submitted
            && let Err(error) = reply.receive().await
        {
            tracing::warn!(%error, "meeting_notice_settle_failed");
        }
    }

    async fn release(&self, capture: &CaptureIdentity) {
        let account_id = capture.account_id.clone();
        let session_id = capture.session_id.clone();
        let capture_id = capture.capture_id.clone();
        let submitted = self.runtime.submit(move |services| async move {
            release_meeting_notice(services.db.pool(), &account_id, &session_id, &capture_id)
                .await
                .map(|_| ())
                .map_err(failure)
        });
        if let Ok(reply) = submitted
            && let Err(error) = reply.receive().await
        {
            tracing::warn!(%error, "meeting_notice_release_failed");
        }
    }

    async fn record_delivery(
        &self,
        capture: &CaptureIdentity,
        platform: &str,
        delivery: &str,
        reason: &str,
    ) {
        let row = DisclosureDelivery {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: capture.session_id.clone(),
            capture_id: capture.capture_id.clone(),
            attempted_at_ms: now_ms(),
            platform: normalize_delivery_platform(platform).to_owned(),
            message_version: MEETING_DISCLOSURE_MESSAGE_VERSION.to_owned(),
            message: MEETING_DISCLOSURE_MESSAGE.to_owned(),
            delivery: delivery.to_owned(),
            reason: if delivery == "sent" {
                String::new()
            } else {
                reason.to_owned()
            },
        };
        let submitted = self.runtime.submit(move |services| async move {
            insert_disclosure_delivery(services.db.pool(), &row)
                .await
                .map_err(failure)
        });
        if let Ok(reply) = submitted
            && let Err(error) = reply.receive().await
        {
            tracing::warn!(%error, "meeting_notice_delivery_record_failed");
        }
    }
}

fn normalize_delivery_platform(platform: &str) -> &'static str {
    match platform {
        "slack_huddle" | "slack" => "slack_huddle",
        "zoom" => "zoom",
        "google_meet" => "google_meet",
        "teams" | "microsoft_teams" => "teams",
        "webex" => "webex",
        "browser" => "browser",
        _ => "unknown",
    }
}

/// Commands dispatched from `GpuiStartHost` to `ApplicationView` on GPUI's executor.
#[derive(Debug, Clone)]
pub enum ExtensionStartCommand {
    Request(StartRequest),
    Go(StartGo),
}

pub struct GpuiStartHost {
    capture: CaptureService,
    commands: mpsc::UnboundedSender<ExtensionStartCommand>,
}

impl StartHost for GpuiStartHost {
    fn request(&self, request: StartRequest) -> Result<(), String> {
        self.commands
            .unbounded_send(ExtensionStartCommand::Request(request))
            .map_err(|_| "no main window".to_string())
    }

    fn answer(&self, go: StartGo) {
        if let Err(error) = self.commands.unbounded_send(ExtensionStartCommand::Go(go)) {
            tracing::warn!(%error, "browser_meeting_start_answer_failed");
        }
    }

    fn reserve(&self, request_id: &str, session_id: &str) -> Result<String, String> {
        self.capture
            .meeting_runtime()
            .reserve_extension_start(request_id, session_id)
            .map_err(|error| match error {
                MeetingError::CaptureActive => {
                    "Anarlog is already recording a meeting. Stop it first.".to_string()
                }
                other => other.to_string(),
            })
    }

    fn cancel(&self, request_id: &str) -> Option<CaptureIdentity> {
        self.capture
            .meeting_runtime()
            .cancel_extension_start(request_id)
    }

    fn stop(&self, capture: &CaptureIdentity) {
        let _ = self.capture.stop_capture(capture.clone());
    }
}

pub struct GpuiBrowserPort {
    capture: CaptureService,
    camera: Arc<CameraWatermark>,
    notices: NoticeCoordinator,
    starts: Arc<ExtensionStarts<GpuiStartHost>>,
    epoch: Instant,
}

impl GpuiBrowserPort {
    pub fn new(
        capture: CaptureService,
        camera: Arc<CameraWatermark>,
        notices: NoticeCoordinator,
        starts: Arc<ExtensionStarts<GpuiStartHost>>,
    ) -> Self {
        Self {
            capture,
            camera,
            notices,
            starts,
            epoch: Instant::now(),
        }
    }

    async fn set_paused(&self, capture: &CaptureIdentity, paused: bool) -> Result<(), PortError> {
        if !self.capture.meeting_runtime().is_current(capture) {
            return Err(PortError::Stale);
        }
        if !self.capture.meeting_router().can_pause(capture) {
            return Err(PortError::Unsupported);
        }
        let toggled = if paused {
            self.capture.meeting_router().pause(capture)
        } else {
            self.capture.meeting_router().resume(capture)
        };
        toggled.await.map_err(|error| match error {
            anlg_audio::Error::MeetingCaptureUnavailable(_) => PortError::Unsupported,
            other => PortError::Failed(other.to_string()),
        })
    }

    fn view(&self, active: runtime::ActiveCapture) -> RecorderView<CaptureIdentity> {
        RecorderView {
            session_id: active.identity.session_id.clone(),
            owner: match active.owner {
                LifecycleOwner::App => Owner::App,
                LifecycleOwner::Extension => Owner::Extension,
            },
            status: match (&active.scope, active.paused) {
                (None, _) => RecorderStatus::Starting,
                (Some(_), true) => RecorderStatus::Paused,
                (Some(_), false) => RecorderStatus::Recording,
            },
            pausable: self.capture.meeting_router().can_pause(&active.identity),
            capture: active.identity,
        }
    }
}

fn port_error(error: MeetingError) -> PortError {
    match error {
        MeetingError::NoConfirmedCall | MeetingError::CallMismatch => PortError::CallMismatch,
        MeetingError::Stale | MeetingError::StaleLink | MeetingError::AccountMismatch => {
            PortError::Stale
        }
        other => PortError::Failed(other.to_string()),
    }
}

impl BrowserMeetingPort for GpuiBrowserPort {
    type Capture = CaptureIdentity;

    fn account(&self) -> Option<String> {
        Some(
            self.capture
                .meeting_runtime()
                .account()
                .filter(|account| !account.is_empty())
                .unwrap_or_else(|| LOCAL_ACCOUNT.to_string()),
        )
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn active(&self) -> Option<RecorderView<CaptureIdentity>> {
        let active = self.capture.meeting_runtime().active()?;
        self.capture
            .meeting_runtime()
            .is_current(&active.identity)
            .then(|| self.view(active))
    }

    fn capture(&self, capture: &CaptureIdentity) -> Option<RecorderView<CaptureIdentity>> {
        self.active().filter(|view| view.capture == *capture)
    }

    fn recorded_call(&self, capture: &CaptureIdentity) -> Option<RecordedCall> {
        self.capture
            .meeting_runtime()
            .confirmed_call(capture)
            .map(|call| RecordedCall {
                bundle_id: call.bundle_id,
                call_url: call.call_url,
            })
    }

    #[cfg(target_os = "macos")]
    fn bundle_id_of(&self, pid: u32) -> Option<String> {
        anlg_bundle::bundle_id_for_pid(i32::try_from(pid).ok()?)
    }

    #[cfg(not(target_os = "macos"))]
    fn bundle_id_of(&self, _pid: u32) -> Option<String> {
        None
    }

    fn link(&self, capture: &CaptureIdentity, call_url: &str) -> Result<String, PortError> {
        self.capture
            .meeting_runtime()
            .link(capture, call_url)
            .map(|token| token.0)
            .map_err(port_error)
    }

    fn resolve_link(&self, token: &str) -> Result<CaptureIdentity, PortError> {
        self.capture
            .meeting_runtime()
            .resolve_link(&LinkToken(token.to_string()))
            .map_err(port_error)
    }

    fn detach(&self, token: &str) -> Result<DetachOutcome, PortError> {
        self.capture
            .meeting_runtime()
            .detach(&LinkToken(token.to_string()))
            .map(|outcome| match outcome {
                runtime::DetachOutcome::KeepRecording => DetachOutcome::KeepRecording,
                runtime::DetachOutcome::StopRecording => DetachOutcome::StopRecording,
            })
            .map_err(port_error)
    }

    async fn start(&self, _request: ExtensionStart) -> Result<CaptureIdentity, PortError> {
        if self.capture.meeting_router().capability(None).engine != CaptureEngine::NativeMeeting {
            return Err(PortError::Failed(NEEDS_CALL_RECORDER.into()));
        }
        self.starts.start().await.map_err(PortError::Failed)
    }

    async fn pause(&self, capture: &CaptureIdentity) -> Result<(), PortError> {
        self.set_paused(capture, true).await
    }

    async fn resume(&self, capture: &CaptureIdentity) -> Result<(), PortError> {
        self.set_paused(capture, false).await
    }

    async fn stop(&self, capture: &CaptureIdentity) -> Result<(), PortError> {
        if !self.capture.meeting_runtime().is_current(capture) {
            return Err(PortError::Stale);
        }
        let reply = self
            .capture
            .stop_capture(capture.clone())
            .map_err(|error| PortError::Failed(error.to_string()))?;
        match reply.await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(PortError::Stale),
            Ok(Err(error)) => Err(PortError::Failed(error.to_string())),
            Err(_) => Err(PortError::Failed("capture stop channel closed".into())),
        }
    }

    fn observe(&self, capture: &CaptureIdentity, observation: MeetObservation) {
        let Some(at) = self
            .capture
            .meeting_runtime()
            .instant_from_wall_ms(capture, observation.at_wall_ms)
        else {
            return;
        };
        let observation = SpeakerObservation {
            capture: capture.clone(),
            source: ObservationSource::BrowserExtension,
            platform: CallPlatform::GoogleMeet,
            at,
            participants: observation
                .participants
                .into_iter()
                .map(|participant| ObservedParticipant {
                    participant_id: participant.participant_id,
                    display_name: participant.display_name,
                    is_self: participant.is_self,
                })
                .collect(),
            roster_complete: false,
            participant_count: observation.participant_count,
            speaking: observation.speaking.map(|speakers| {
                speakers
                    .into_iter()
                    .map(|speaker| SpeakingCue {
                        participant_id: Some(speaker.participant_id),
                        display_name: speaker.display_name,
                    })
                    .collect()
            }),
        };
        if let Err(error) = self.capture.meeting_runtime().observe(observation) {
            tracing::debug!(%error, "browser_meeting_observation_dropped");
        }
    }

    async fn claim_notice(&self, capture: &CaptureIdentity) -> Option<String> {
        self.notices
            .claim_extension(capture, self.capture.meeting_runtime().as_ref())
            .await
    }

    fn notice_outcome(&self, capture: &CaptureIdentity, outcome: ChatOutcome) {
        let settled = match outcome.kind() {
            NoticeKind::Sent => NoticeOutcome::Sent,
            NoticeKind::NotSent => NoticeOutcome::NotSent,
            NoticeKind::CancelledBeforeDispatch => NoticeOutcome::CancelledBeforeDispatch,
            NoticeKind::Unconfirmed => NoticeOutcome::Unconfirmed,
        };
        let notices = self.notices.clone();
        let capture = capture.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                notices
                    .settle(&capture, settled, "google_meet", "browser_extension")
                    .await;
            });
        } else {
            tracing::warn!("browser_meeting_notice_outcome_without_tokio_runtime");
        }
    }

    async fn claim_camera(&self, capture: &CaptureIdentity) -> Option<String> {
        let browser = self.recorded_call(capture)?.bundle_id;
        self.camera
            .camera_for_extension(&browser)
            .map(str::to_string)
    }

    fn camera_outcome(&self, capture: &CaptureIdentity, outcome: CameraOutcome) {
        let outcome = match outcome {
            CameraOutcome::Switched => MeetCameraOutcome::Switched,
            CameraOutcome::AlreadyUsing => MeetCameraOutcome::AlreadyUsing,
            CameraOutcome::AlreadyTried => MeetCameraOutcome::AlreadyTried,
            CameraOutcome::CameraMissing => MeetCameraOutcome::CameraMissing,
            CameraOutcome::PickerUnavailable => MeetCameraOutcome::PickerUnavailable,
            CameraOutcome::Unconfirmed => MeetCameraOutcome::Unconfirmed,
            CameraOutcome::NotInCall => MeetCameraOutcome::NotInCall,
            CameraOutcome::Cancelled => MeetCameraOutcome::Cancelled,
        };
        self.camera.meet_camera_outcome(capture, outcome);
    }
}

#[cfg(unix)]
struct Serving {
    endpoint: Endpoint,
    route: Arc<BrowserMeetingRoute<GpuiBrowserPort>>,
}

#[cfg(unix)]
impl Serving {
    async fn retire(self) {
        if !self.endpoint.close().await {
            tracing::warn!("browser_meeting_connections_slow_to_close");
        }
        self.route.retire().await;
    }
}

fn bridge_identifier(channel: Option<Channel>, has_dev_override: bool) -> String {
    match channel {
        Some(channel) => channel.identifier().to_owned(),
        None if cfg!(debug_assertions) && has_dev_override => DEV_IDENTIFIER.to_owned(),
        None => SANDBOX_IDENTIFIER.to_owned(),
    }
}

fn current_resource_dir() -> Option<PathBuf> {
    let resources = crate::platform::package::Resources::current()?;
    resources
        .notification_icons()
        .parent()
        .map(Path::to_path_buf)
}

fn current_host_binary() -> Result<PathBuf, String> {
    if let Some(resources) = crate::platform::package::Resources::current() {
        return Ok(resources.executable(NATIVE_HOST_BINARY_NAME));
    }
    std::env::current_exe()
        .map(|exe| exe.with_file_name(NATIVE_HOST_BINARY_NAME))
        .map_err(|error| error.to_string())
}

/// Hosts the Meet native-messaging Unix socket and browser host manifests for GPUI.
pub struct MeetingBrowserBridge {
    identifier: String,
    resource_dir: Option<PathBuf>,
    capture: CaptureService,
    camera: Arc<CameraWatermark>,
    notices: NoticeCoordinator,
    starts: Arc<ExtensionStarts<GpuiStartHost>>,
    #[cfg(unix)]
    serving: Mutex<Option<Serving>>,
}

impl MeetingBrowserBridge {
    pub fn new(
        capture: CaptureService,
        camera: Arc<CameraWatermark>,
        notices: NoticeCoordinator,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ExtensionStartCommand>) {
        let (commands, rx) = mpsc::unbounded();
        let starts = ExtensionStarts::new(GpuiStartHost {
            capture: capture.clone(),
            commands,
        });
        capture.register_observer(starts.clone());
        let identifier = bridge_identifier(
            crate::platform::package::channel(),
            std::env::var_os(DEV_EXTENSION_ID_ENV).is_some(),
        );
        let bridge = Arc::new(Self {
            identifier,
            resource_dir: current_resource_dir(),
            capture,
            camera,
            notices,
            starts,
            #[cfg(unix)]
            serving: Mutex::new(None),
        });
        (bridge, rx)
    }

    pub fn starts(&self) -> &Arc<ExtensionStarts<GpuiStartHost>> {
        &self.starts
    }

    fn extension_id(&self) -> Result<String, String> {
        resolve_extension_id(
            &self.identifier,
            self.resource_dir.as_deref(),
            super::hooks::is_app_store_build(),
        )
    }

    #[cfg(unix)]
    fn serving(&self) -> std::sync::MutexGuard<'_, Option<Serving>> {
        self.serving
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Serves the Meet bridge socket and registers Chromium native-messaging host manifests.
    /// Must run on a Tokio runtime.
    #[cfg(unix)]
    pub async fn enable(&self) -> Result<(), String> {
        let extension_id = self.extension_id()?;
        let host = host_name(&self.identifier).ok_or("this build has no Meet bridge")?;
        let host_path = current_host_binary()?;
        let dir = endpoint_dir().ok_or("no data directory")?;
        let route = Arc::new(BrowserMeetingRoute::new(GpuiBrowserPort::new(
            self.capture.clone(),
            self.camera.clone(),
            self.notices.clone(),
            self.starts.clone(),
        )));
        let origins = vec![allowed_origin(&extension_id)];
        let endpoint =
            serve(&dir, &self.identifier, origins, route.clone()).map_err(|e| e.to_string())?;
        let previous = self.serving().replace(Serving { endpoint, route });
        if let Some(previous) = previous {
            previous.retire().await;
        }
        let base = browsers_base().ok_or("no browser folder")?;
        register_host(&base, host, &host_path, &extension_id).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(not(unix))]
    pub async fn enable(&self) -> Result<(), String> {
        Err("the Meet bridge isn't available on this system yet".into())
    }

    /// Unregisters browser host manifests (for real channel builds) and retires any open socket
    /// connections cleanly before shutdown.
    pub async fn disable(&self) {
        if let (Some(base), Some(host)) = (browsers_base(), host_name(&self.identifier))
            && let Err(error) = unregister_host(&base, host)
        {
            tracing::warn!(%error, "browser_meeting_host_unregister_failed");
        }
        #[cfg(unix)]
        let serving = self.serving().take();
        #[cfg(unix)]
        if let Some(serving) = serving {
            serving.retire().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_audio::meeting::{
        CaptureEngine, CaptureProvenance, CaptureScope, ConfirmedCall, MicProcessing,
    };
    use anlg_transcription_core::{
        browser_meeting::{BROWSER_FOLDERS, PACKAGED_CONFIG, packaged_extension_id},
        meeting::MeetingRuntime,
    };
    use desktop_runtime::Profile;

    const EXT_ID: &str = "abcdefghijklmnopabcdefghijklmnop";

    #[test]
    fn channel_identifiers_and_fail_closed_packaged_extension_id() {
        assert_eq!(
            bridge_identifier(Some(Channel::Stable), false),
            "com.hyprnote.stable"
        );
        assert_eq!(
            bridge_identifier(Some(Channel::Staging), false),
            "com.hyprnote.staging"
        );
        assert_eq!(bridge_identifier(None, false), SANDBOX_IDENTIFIER);
        assert_eq!(host_name(SANDBOX_IDENTIFIER), None);
        assert_eq!(host_name("com.hyprnote.desktop"), None);
        assert_eq!(
            host_name("com.hyprnote.stable"),
            Some("so.anarlog.browser_meeting")
        );

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(PACKAGED_CONFIG);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            format!(
                r#"{{"version":1,"extensionId":"{EXT_ID}","nativeHost":"so.anarlog.staging.browser_meeting"}}"#
            ),
        )
        .unwrap();

        assert_eq!(
            packaged_extension_id(&config, "com.hyprnote.staging"),
            Ok(EXT_ID.to_string())
        );
        // Channel mismatch and sandbox fail closed.
        assert!(packaged_extension_id(&config, "com.hyprnote.stable").is_err());
        assert!(packaged_extension_id(&config, SANDBOX_IDENTIFIER).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn host_manifests_register_only_installed_browsers_and_unregister_cleanly() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join(BROWSER_FOLDERS[0])).unwrap();
        let written = register_host(
            base.path(),
            "so.anarlog.staging.browser_meeting",
            Path::new("/Applications/Anarlog Staging.app/Contents/MacOS/char-chrome-native-host"),
            EXT_ID,
        )
        .unwrap();
        assert_eq!(written.len(), 1);
        assert!(!base.path().join(BROWSER_FOLDERS[1]).exists());

        unregister_host(base.path(), "so.anarlog.staging.browser_meeting").unwrap();
        assert!(!written[0].exists());
    }

    #[tokio::test]
    async fn durable_notice_claims_prevent_double_posting_between_native_and_extension() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("notices.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Meet sync')".into(),
                        vec![],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let meeting = MeetingRuntime::new(dir.path().join("staging"));
        let capture = meeting.begin_recording("acct-1", "s1", None).unwrap();
        meeting
            .confirm(
                &capture,
                CaptureScope::Call(ConfirmedCall {
                    pid: 42,
                    bundle_id: "com.google.Chrome".into(),
                    platform: CallPlatform::GoogleMeet,
                    call_url: Some("https://meet.google.com/abc-defg-hij".into()),
                }),
                CaptureProvenance {
                    engine: CaptureEngine::NativeMeeting,
                    source_sample_rate: 48_000,
                    mic: MicProcessing::Raw,
                },
            )
            .unwrap();

        let coordinator = NoticeCoordinator::new(runtime.clone());
        // Setting off: extension gets nothing.
        assert_eq!(
            coordinator
                .claim_extension(&capture, meeting.as_ref())
                .await,
            None
        );

        coordinator.set_enabled(true);
        // Extension claims first -> native claim on the same capture/session is refused.
        let message = coordinator
            .claim_extension(&capture, meeting.as_ref())
            .await;
        assert_eq!(message.as_deref(), Some(MEETING_DISCLOSURE_MESSAGE));
        assert!(!coordinator.claim_native(&capture, meeting.as_ref()).await);

        // Settling as NotSent releases the claim so native can claim and send.
        coordinator
            .settle(
                &capture,
                NoticeOutcome::NotSent,
                "google_meet",
                "chat_unavailable",
            )
            .await;
        assert!(coordinator.claim_native(&capture, meeting.as_ref()).await);

        // Settling as Sent keeps the claim durably so a second attempt is refused.
        coordinator
            .settle(&capture, NoticeOutcome::Sent, "google_meet", "")
            .await;
        assert_eq!(
            coordinator
                .claim_extension(&capture, meeting.as_ref())
                .await,
            None
        );
        assert!(!coordinator.claim_native(&capture, meeting.as_ref()).await);

        // Both outcomes were recorded in `session_disclosure_deliveries`.
        let deliveries: i64 = runtime
            .submit(|services| async move {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM session_disclosure_deliveries WHERE session_id = 's1'",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(deliveries, 2);

        runtime.shutdown().await.unwrap();
    }
}
