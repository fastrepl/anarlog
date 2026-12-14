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
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anlg_audio::meeting::{
    CallPlatform, CaptureAuthority, CaptureEngine, CaptureIdentity, LifecycleOwner,
    MeetingLifecycleEvent, MeetingLifecycleObserver, NoticeOutcome, ObservationSource,
    ObservedParticipant, SpeakerObservation, SpeakingCue,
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
    BrowserMeetingRoute, Endpoint, NATIVE_HOST_BINARY_NAME, allowed_origin, browsers_base,
    endpoint_dir, host_name, register_host_tracking, resolve_extension_id, serve,
};
use anlg_transcription_core::{
    browser_meeting::{
        BrowserMeetingPort, CameraOutcome, ChatOutcome, DEV_EXTENSION_ID_ENV, DetachOutcome,
        ExtensionStart, ExtensionStarts, MeetObservation, NoticeKind, Owner, PortError,
        RecordedCall, RecorderStatus, RecorderView, StartGo, StartHost, StartRequest,
    },
    meeting::{self as runtime, LinkToken, MeetingError},
};
use desktop_runtime::{RuntimeHandle, ServiceError};
use futures::channel::mpsc;

use super::{capture::CaptureService, model::failure};

const SANDBOX_IDENTIFIER: &str = "com.anarlog.gpui.sandbox";
const DEV_IDENTIFIER: &str = "com.hyprnote.dev";
const LOCAL_ACCOUNT: &str = "local";
const NATIVE_HANDOFF_TIMEOUT: Duration = Duration::from_millis(500);
const RELEASE_RETRY_ATTEMPTS: usize = 12;
const RELEASE_RETRY_DELAY: Duration = Duration::from_millis(15);
const CLAIM_BUSY_RETRY_ATTEMPTS: usize = 12;
const CLAIM_BUSY_RETRY_DELAY: Duration = Duration::from_millis(15);
pub const NEEDS_CALL_RECORDER: &str = "Only Anarlog's call recorder can confirm a Meet call, and it isn't on. Start the recording in Anarlog instead.";

/// Resolves the same effective microphone device that `CaptureService` and `meeting::config`
/// select when starting a recording.
pub async fn effective_microphone(
    runtime: &RuntimeHandle,
    capture: &CaptureService,
) -> desktop_runtime::Result<Option<String>> {
    if let Some(selected) = capture.selected_microphone() {
        return Ok(selected.filter(|device| !device.trim().is_empty()));
    }
    let preferences = super::config::preferences(runtime).await?;
    Ok(Some(preferences.text("microphone_device")).filter(|device| !device.is_empty()))
}

/// Refuses an extension start when the effective microphone selection routes capture to the
/// legacy recorder instead of the native call recorder.
pub async fn check_extension_start_capability(
    runtime: &RuntimeHandle,
    capture: &CaptureService,
) -> Result<(), String> {
    let mic = effective_microphone(runtime, capture)
        .await
        .map_err(|error| error.to_string())?;
    if capture.meeting_router().capability(mic.as_deref()).engine != CaptureEngine::NativeMeeting {
        return Err(NEEDS_CALL_RECORDER.to_string());
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum HandoffPhase {
    /// Native holds the durable claim.
    HeldByNative,
    /// Native is releasing the durable claim in SQLite for waiting extension(s).
    Releasing,
    /// Native released the durable claim and is waiting for an extension waiter to acquire and
    /// confirm takeover, or for all waiters (and any abandoned releases) to clear.
    AwaitingTakeover,
    /// All waiters cleared without taking over; native is reclaiming the durable claim.
    Reclaiming,
    /// An extension waiter acquired the durable claim and confirmed takeover.
    TakenByExtension,
}

struct NativeClaim {
    capture_id: String,
    handoff_waiters: usize,
    pending_abandoned_releases: usize,
    phase: HandoffPhase,
    handoff_waiter: Arc<tokio::sync::Notify>,
    released: Arc<tokio::sync::Notify>,
    handoff_done: Arc<tokio::sync::Notify>,
}

/// Keeps `handoff_waiters` balanced across normal returns, timeouts, and cancelled/dropped
/// extension futures, and wakes native once the last waiter clears so native can reclaim
/// ownership without a gap.
struct HandoffRequestGuard {
    coordinator: NoticeCoordinator,
    capture_id: String,
    active: bool,
}

impl HandoffRequestGuard {
    fn confirm_takeover(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = self.coordinator.native_claim();
        if let Some(claim) = state
            .as_mut()
            .filter(|claim| claim.capture_id == self.capture_id)
        {
            claim.handoff_waiters = claim.handoff_waiters.saturating_sub(1);
            if claim.phase == HandoffPhase::AwaitingTakeover {
                claim.phase = HandoffPhase::TakenByExtension;
                claim.handoff_done.notify_waiters();
            }
        }
    }

    fn clear(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = self.coordinator.native_claim();
        if let Some(claim) = state
            .as_mut()
            .filter(|claim| claim.capture_id == self.capture_id)
        {
            claim.handoff_waiters = claim.handoff_waiters.saturating_sub(1);
            if claim.handoff_waiters == 0 && claim.pending_abandoned_releases == 0 {
                claim.handoff_done.notify_waiters();
            }
        }
    }
}

impl Drop for HandoffRequestGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Tracks a background `release_meeting_notice` spawned when an abandoned claim could not be
/// submitted synchronously onto the FIFO DB queue, so native waits for it before reclaiming the
/// same `capture_id`.
struct AbandonedReleaseGuard {
    coordinator: NoticeCoordinator,
    capture_id: String,
}

impl AbandonedReleaseGuard {
    fn register(coordinator: NoticeCoordinator, capture_id: String) -> Self {
        {
            let mut state = coordinator.native_claim();
            if let Some(claim) = state
                .as_mut()
                .filter(|claim| claim.capture_id == capture_id)
            {
                claim.pending_abandoned_releases += 1;
            }
        }
        Self {
            coordinator,
            capture_id,
        }
    }
}

impl Drop for AbandonedReleaseGuard {
    fn drop(&mut self) {
        let mut state = self.coordinator.native_claim();
        if let Some(claim) = state
            .as_mut()
            .filter(|claim| claim.capture_id == self.capture_id)
        {
            claim.pending_abandoned_releases = claim.pending_abandoned_releases.saturating_sub(1);
            if claim.handoff_waiters == 0 && claim.pending_abandoned_releases == 0 {
                claim.handoff_done.notify_waiters();
            }
        }
    }
}

/// Result of attempting to acquire a native disclosure claim.
pub enum NativeClaimOutcome {
    Claimed(Box<NativeNoticeClaim>),
    /// Another sender already holds the durable claim, or the capture is no longer eligible
    /// (not current, missing account, or an attached extension already handles actions).
    Skipped,
    /// The database queue is temporarily full; the caller should retry while the capture is current.
    Busy,
    /// Storage failed or closed while attempting to claim.
    Failed(ServiceError),
}

/// Outcome of a cooperative native-to-extension disclosure handoff.
pub enum NativeYieldOutcome {
    /// Native retains (or reclaimed) the durable claim and remains the disclosure owner.
    Retained(Box<NativeNoticeClaim>),
    /// An extension waiter acquired the durable claim and confirmed takeover.
    TakenByExtension,
    /// Another sender already holds the durable claim, so native must not double-post.
    AlreadyHeld,
    /// Extension did not take over, and native reclaim hit a saturated DB queue; caller should
    /// retry reclaiming while the capture remains current.
    ReclaimBusy,
    /// Extension did not take over, and native reclaim failed with a storage error.
    ReclaimFailed(ServiceError),
}

enum ClaimAttempt {
    Claimed(ClaimAttemptGuard),
    AlreadyHeld,
    Busy,
    Failed(ServiceError),
}

/// Active native disclosure claim guard. Coordinates cooperative handoff if the Meet extension
/// attaches between native retries, releases the durable claim if dropped before dispatch, and
/// unblocks any waiting handoff on drop.
pub struct NativeNoticeClaim {
    coordinator: NoticeCoordinator,
    capture_id: String,
    active: bool,
    attempt: Option<ClaimAttemptGuard>,
}

impl NativeNoticeClaim {
    /// Marks that a chat dispatch is starting so cancelling/dropping the task retains the durable
    /// claim instead of risking a duplicate notice.
    pub fn begin_dispatch(&mut self) {
        self.disarm_release();
    }

    /// Re-arms cancellation-safe durable release once a dispatch attempt definitively returned
    /// without pressing send.
    pub fn mark_undispatched(&mut self) {
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.rearm();
        }
    }

    /// True once dispatch may have started and was not confirmed undispatched.
    pub fn may_have_dispatched(&self) -> bool {
        self.attempt
            .as_ref()
            .is_none_or(|attempt| attempt.handed_off)
    }

    fn disarm_release(&mut self) {
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.disarm();
        }
    }

    /// Resolves as soon as an attached browser extension asks to take over this claim.
    pub async fn handoff_requested(&self) {
        let waiter = {
            let state = self.coordinator.native_claim();
            match state
                .as_ref()
                .filter(|claim| claim.capture_id == self.capture_id)
            {
                Some(claim) if claim.handoff_waiters > 0 => return,
                Some(claim) => claim.handoff_waiter.clone(),
                None => return,
            }
        };
        let notified = waiter.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = self.coordinator.native_claim();
            match state
                .as_ref()
                .filter(|claim| claim.capture_id == self.capture_id)
            {
                Some(claim) if claim.handoff_waiters == 0 => {}
                _ => return,
            }
        }
        notified.await;
    }

    /// Releases the durable claim for an actively waiting extension handoff and waits until an
    /// extension confirms acquisition or every waiter (and any abandoned in-flight claim release)
    /// clears. If no extension acquires the claim, native reclaims it so ownership remains
    /// continuous and never ends with zero senders.
    pub async fn yield_if_requested(
        mut self,
        capture: &CaptureIdentity,
        platform: &str,
    ) -> NativeYieldOutcome {
        if self.may_have_dispatched() {
            return NativeYieldOutcome::Retained(Box::new(self));
        }
        let Some((released, handoff_done)) = ({
            let mut state = self.coordinator.native_claim();
            match state
                .as_mut()
                .filter(|claim| claim.capture_id == self.capture_id)
            {
                Some(claim) if claim.handoff_waiters > 0 => {
                    claim.phase = HandoffPhase::Releasing;
                    Some((claim.released.clone(), claim.handoff_done.clone()))
                }
                _ => None,
            }
        }) else {
            return NativeYieldOutcome::Retained(Box::new(self));
        };
        if let Err(error) = self.coordinator.release(capture).await {
            tracing::warn!(%error, "meeting_notice_handoff_release_failed");
            {
                let mut state = self.coordinator.native_claim();
                if let Some(claim) = state
                    .as_mut()
                    .filter(|claim| claim.capture_id == self.capture_id)
                {
                    claim.phase = HandoffPhase::HeldByNative;
                    claim.released.notify_waiters();
                }
            }
            return NativeYieldOutcome::Retained(Box::new(self));
        }
        self.disarm_release();
        {
            let mut state = self.coordinator.native_claim();
            if let Some(claim) = state
                .as_mut()
                .filter(|claim| claim.capture_id == self.capture_id)
            {
                claim.phase = HandoffPhase::AwaitingTakeover;
            }
        }
        released.notify_waiters();

        let taken = loop {
            let notified = handoff_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let outcome = {
                let mut state = self.coordinator.native_claim();
                match state
                    .as_mut()
                    .filter(|claim| claim.capture_id == self.capture_id)
                {
                    Some(claim) if claim.phase == HandoffPhase::TakenByExtension => Some(true),
                    Some(claim)
                        if claim.handoff_waiters == 0 && claim.pending_abandoned_releases == 0 =>
                    {
                        claim.phase = HandoffPhase::Reclaiming;
                        Some(false)
                    }
                    Some(_) => None,
                    None => Some(false),
                }
            };
            match outcome {
                Some(taken) => break taken,
                None => notified.await,
            }
        };

        if taken {
            self.finish();
            self.coordinator
                .record_delivery(capture, platform, "cancelled", "extension_takeover")
                .await;
            return NativeYieldOutcome::TakenByExtension;
        }

        // Every extension waiter cancelled, became ineligible, or exhausted retries without
        // acquiring the claim; reclaim so native keeps continuous ownership.
        match self.coordinator.try_reclaim_native_guard(capture).await {
            ClaimAttempt::Claimed(attempt) => {
                self.attempt = Some(attempt);
                {
                    let mut state = self.coordinator.native_claim();
                    if let Some(claim) = state
                        .as_mut()
                        .filter(|claim| claim.capture_id == self.capture_id)
                    {
                        claim.phase = HandoffPhase::HeldByNative;
                    }
                }
                NativeYieldOutcome::Retained(Box::new(self))
            }
            ClaimAttempt::AlreadyHeld => {
                self.finish();
                NativeYieldOutcome::AlreadyHeld
            }
            ClaimAttempt::Busy => {
                self.finish();
                NativeYieldOutcome::ReclaimBusy
            }
            ClaimAttempt::Failed(error) => {
                self.finish();
                NativeYieldOutcome::ReclaimFailed(error)
            }
        }
    }

    pub async fn settle(
        mut self,
        capture: &CaptureIdentity,
        outcome: NoticeOutcome,
        platform: &str,
        reason: &str,
    ) {
        match outcome {
            NoticeOutcome::Sent | NoticeOutcome::Unconfirmed => {
                self.disarm_release();
                self.coordinator
                    .settle(capture, outcome, platform, reason)
                    .await;
            }
            NoticeOutcome::NotSent | NoticeOutcome::CancelledBeforeDispatch => {
                // Keep `self.attempt` armed until the durable release succeeds so cancelling
                // mid-settle still cleans up the durable row in the background.
                if self.coordinator.release(capture).await.is_ok() {
                    self.disarm_release();
                }
                let delivery = match outcome {
                    NoticeOutcome::NotSent => "not_sent",
                    NoticeOutcome::CancelledBeforeDispatch => "cancelled",
                    _ => unreachable!(),
                };
                self.coordinator
                    .record_delivery(capture, platform, delivery, reason)
                    .await;
            }
        }
        self.finish();
    }

    fn finish(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = self.coordinator.native_claim();
        if state
            .as_ref()
            .is_some_and(|claim| claim.capture_id == self.capture_id)
            && let Some(claim) = state.take()
        {
            claim.released.notify_waiters();
            claim.handoff_done.notify_waiters();
        }
    }
}

impl Drop for NativeNoticeClaim {
    fn drop(&mut self) {
        // Queue durable release for an undispatched claim before waking handoff waiters that may
        // immediately try to claim the same note.
        drop(self.attempt.take());
        self.finish();
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClaimOwnership {
    Pending,
    CallerAbandoned,
    Committed,
}

/// Cancellation-safe owner for an accepted `claim_meeting_notice` DB job. If the caller's future
/// is dropped before handing off the claim, either the DB job reverts its own commit immediately
/// or `Drop` schedules a release, preventing 7-day lockouts when a bridge connection closes.
struct ClaimAttemptGuard {
    coordinator: NoticeCoordinator,
    capture: CaptureIdentity,
    ownership: Arc<Mutex<ClaimOwnership>>,
    handed_off: bool,
}

impl ClaimAttemptGuard {
    fn disarm(&mut self) {
        self.handed_off = true;
    }

    fn rearm(&mut self) {
        self.handed_off = false;
    }
}

impl Drop for ClaimAttemptGuard {
    fn drop(&mut self) {
        if self.handed_off {
            return;
        }
        let needs_release = {
            let mut state = self
                .ownership
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match *state {
                ClaimOwnership::Pending => {
                    *state = ClaimOwnership::CallerAbandoned;
                    false
                }
                ClaimOwnership::Committed => {
                    *state = ClaimOwnership::CallerAbandoned;
                    true
                }
                ClaimOwnership::CallerAbandoned => false,
            }
        };
        if needs_release {
            self.coordinator.spawn_release(self.capture.clone());
        }
    }
}

#[cfg(test)]
type ClaimCommitHook = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Shared durable notice claim & delivery ledger for both GPUI native auto-disclosure and the
/// Chrome Meet extension, backed by `local_meeting_notice_claims` and
/// `session_disclosure_deliveries`.
#[derive(Clone)]
pub struct NoticeCoordinator {
    runtime: RuntimeHandle,
    enabled: Arc<AtomicBool>,
    native_claim: Arc<Mutex<Option<NativeClaim>>>,
    #[cfg(test)]
    after_claim_commit_hook: Arc<Mutex<Option<ClaimCommitHook>>>,
    #[cfg(test)]
    after_handoff_ready_hook: Arc<Mutex<Option<ClaimCommitHook>>>,
}

impl NoticeCoordinator {
    pub fn new(runtime: RuntimeHandle) -> Self {
        Self {
            runtime,
            enabled: Arc::new(AtomicBool::new(false)),
            native_claim: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_claim_commit_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_handoff_ready_hook: Arc::new(Mutex::new(None)),
        }
    }

    fn native_claim(&self) -> std::sync::MutexGuard<'_, Option<NativeClaim>> {
        self.native_claim
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn runtime(&self) -> &RuntimeHandle {
        &self.runtime
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Durable claim for GPUI's native auto-disclosure path. Distinguishes an already-held or
    /// ineligible capture (`Skipped`) from transient queue saturation (`Busy`) and other storage
    /// failures (`Failed`) so callers can retry `Busy` and warn on persistent storage failure.
    pub async fn claim_native(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> NativeClaimOutcome {
        self.claim_native_inner(capture, authority, true).await
    }

    /// Reclaims a native disclosure claim after an extension handoff failed without taking over
    /// and immediate reclaim hit `Busy`. Unlike [`Self::claim_native`], does not defer to
    /// `extension_handles_actions` because the attached extension already failed to acquire the
    /// notice and browser status polls do not retry notice claims.
    pub async fn reclaim_native(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> NativeClaimOutcome {
        self.claim_native_inner(capture, authority, false).await
    }

    async fn claim_native_inner(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
        respect_extension_actions: bool,
    ) -> NativeClaimOutcome {
        if capture.account_id.trim().is_empty()
            || !authority.is_current(capture)
            || (respect_extension_actions && authority.extension_handles_actions(capture))
        {
            return NativeClaimOutcome::Skipped;
        }
        {
            let mut state = self.native_claim();
            if let Some(previous) = state.replace(NativeClaim {
                capture_id: capture.capture_id.clone(),
                handoff_waiters: 0,
                pending_abandoned_releases: 0,
                phase: HandoffPhase::HeldByNative,
                handoff_waiter: Arc::new(tokio::sync::Notify::new()),
                released: Arc::new(tokio::sync::Notify::new()),
                handoff_done: Arc::new(tokio::sync::Notify::new()),
            }) {
                previous.released.notify_waiters();
                previous.handoff_done.notify_waiters();
            }
        }
        let mut guard = NativeNoticeClaim {
            coordinator: self.clone(),
            capture_id: capture.capture_id.clone(),
            active: true,
            attempt: None,
        };
        let mut attempt = match self.try_claim_guard(capture).await {
            ClaimAttempt::Claimed(attempt) => attempt,
            ClaimAttempt::AlreadyHeld => {
                guard.finish();
                return NativeClaimOutcome::Skipped;
            }
            ClaimAttempt::Busy => {
                guard.finish();
                return NativeClaimOutcome::Busy;
            }
            ClaimAttempt::Failed(error) => {
                guard.finish();
                return NativeClaimOutcome::Failed(error);
            }
        };
        if !authority.is_current(capture) {
            if self.release(capture).await.is_ok() {
                attempt.disarm();
            }
            guard.finish();
            return NativeClaimOutcome::Skipped;
        }
        guard.attempt = Some(attempt);
        NativeClaimOutcome::Claimed(Box::new(guard))
    }

    async fn try_claim_extension_guard(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> ClaimAttempt {
        for attempt in 0..CLAIM_BUSY_RETRY_ATTEMPTS {
            if !self.is_enabled() || !authority.is_current(capture) {
                return ClaimAttempt::Failed(ServiceError::Cancelled);
            }
            match self.try_claim_guard(capture).await {
                ClaimAttempt::Busy if attempt + 1 < CLAIM_BUSY_RETRY_ATTEMPTS => {
                    self.retry_sleep(CLAIM_BUSY_RETRY_DELAY).await;
                }
                other => return other,
            }
        }
        ClaimAttempt::Busy
    }

    async fn try_reclaim_native_guard(&self, capture: &CaptureIdentity) -> ClaimAttempt {
        for attempt in 0..CLAIM_BUSY_RETRY_ATTEMPTS {
            match self.try_claim_guard(capture).await {
                ClaimAttempt::Busy if attempt + 1 < CLAIM_BUSY_RETRY_ATTEMPTS => {
                    self.retry_sleep(CLAIM_BUSY_RETRY_DELAY).await;
                }
                other => return other,
            }
        }
        ClaimAttempt::Busy
    }

    /// Durable claim for the browser extension attached to `capture`. Shares the exact same
    /// `local_meeting_notice_claims` key as `claim_native` so neither side can double-post, and
    /// coordinates handoff if native disclosure currently holds the claim between retries.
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
        // Declared before `attempt` so any cancellation/error drops `ClaimAttemptGuard` (queuing
        // durable release or incrementing `pending_abandoned_releases`) before `HandoffRequestGuard`
        // wakes native to reclaim.
        let mut handoff_guard: Option<HandoffRequestGuard> = None;
        let mut attempt = match self.try_claim_extension_guard(capture, authority).await {
            ClaimAttempt::Claimed(attempt) => attempt,
            ClaimAttempt::AlreadyHeld => {
                let guard = self.wait_for_native_handoff(capture).await?;
                handoff_guard = Some(guard);
                if !self.is_enabled() || !authority.is_current(capture) {
                    return None;
                }
                #[cfg(test)]
                {
                    let hook = self
                        .after_handoff_ready_hook
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .take();
                    if let Some((entered, release)) = hook {
                        let _ = entered.send(());
                        let _ = release.await;
                    }
                }
                match self.try_claim_extension_guard(capture, authority).await {
                    ClaimAttempt::Claimed(attempt) => attempt,
                    ClaimAttempt::AlreadyHeld | ClaimAttempt::Busy | ClaimAttempt::Failed(_) => {
                        return None;
                    }
                }
            }
            ClaimAttempt::Busy | ClaimAttempt::Failed(_) => return None,
        };
        if !self.is_enabled() || !authority.is_current(capture) {
            if self.release(capture).await.is_ok() {
                attempt.disarm();
            }
            return None;
        }
        attempt.disarm();
        if let Some(mut guard) = handoff_guard {
            guard.confirm_takeover();
        }
        Some(MEETING_DISCLOSURE_MESSAGE.to_string())
    }

    async fn wait_for_native_handoff(
        &self,
        capture: &CaptureIdentity,
    ) -> Option<HandoffRequestGuard> {
        let (released, handoff_waiter) = {
            let mut state = self.native_claim();
            let claim = state
                .as_mut()
                .filter(|claim| claim.capture_id == capture.capture_id)?;
            if claim.phase == HandoffPhase::TakenByExtension {
                return None;
            }
            claim.handoff_waiters += 1;
            (claim.released.clone(), claim.handoff_waiter.clone())
        };
        let mut request = HandoffRequestGuard {
            coordinator: self.clone(),
            capture_id: capture.capture_id.clone(),
            active: true,
        };
        let deadline = tokio::time::Instant::now() + NATIVE_HANDOFF_TIMEOUT;
        loop {
            let notified = released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let immediate = {
                let state = self.native_claim();
                match state
                    .as_ref()
                    .filter(|claim| claim.capture_id == capture.capture_id)
                {
                    None => Some(true),
                    Some(claim) => match claim.phase {
                        HandoffPhase::AwaitingTakeover => Some(true),
                        HandoffPhase::TakenByExtension => Some(false),
                        HandoffPhase::HeldByNative
                        | HandoffPhase::Releasing
                        | HandoffPhase::Reclaiming => None,
                    },
                }
            };
            if let Some(ready) = immediate {
                return if ready {
                    Some(request)
                } else {
                    request.clear();
                    None
                };
            }
            handoff_waiter.notify_one();

            if tokio::time::timeout_at(deadline, notified.as_mut())
                .await
                .is_ok()
            {
                let after_wake = {
                    let state = self.native_claim();
                    match state
                        .as_ref()
                        .filter(|claim| claim.capture_id == capture.capture_id)
                    {
                        None => Some(true),
                        Some(claim) => match claim.phase {
                            HandoffPhase::AwaitingTakeover => Some(true),
                            HandoffPhase::HeldByNative | HandoffPhase::TakenByExtension => {
                                Some(false)
                            }
                            HandoffPhase::Releasing | HandoffPhase::Reclaiming => None,
                        },
                    }
                };
                match after_wake {
                    Some(true) => return Some(request),
                    Some(false) => {
                        request.clear();
                        return None;
                    }
                    None => continue,
                }
            }

            let wait_for_release = {
                let mut state = self.native_claim();
                match state
                    .as_mut()
                    .filter(|claim| claim.capture_id == capture.capture_id)
                {
                    None => {
                        request.active = false;
                        return Some(request);
                    }
                    Some(claim) => match claim.phase {
                        HandoffPhase::AwaitingTakeover => return Some(request),
                        HandoffPhase::Releasing => true,
                        HandoffPhase::HeldByNative
                        | HandoffPhase::Reclaiming
                        | HandoffPhase::TakenByExtension => {
                            claim.handoff_waiters = claim.handoff_waiters.saturating_sub(1);
                            request.active = false;
                            return None;
                        }
                    },
                }
            };
            if wait_for_release {
                notified.await;
                let ready = {
                    let state = self.native_claim();
                    match state
                        .as_ref()
                        .filter(|claim| claim.capture_id == capture.capture_id)
                    {
                        None => true,
                        Some(claim) => claim.phase == HandoffPhase::AwaitingTakeover,
                    }
                };
                return if ready {
                    Some(request)
                } else {
                    request.clear();
                    None
                };
            }
        }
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
                let _ = self.release(capture).await;
                "not_sent"
            }
            NoticeOutcome::CancelledBeforeDispatch => {
                let _ = self.release(capture).await;
                "cancelled"
            }
        };
        self.record_delivery(capture, platform, delivery, reason)
            .await;
    }

    async fn try_claim_guard(&self, capture: &CaptureIdentity) -> ClaimAttempt {
        let account_id = capture.account_id.clone();
        let session_id = capture.session_id.clone();
        let capture_id = capture.capture_id.clone();
        let at = now_ms();
        let ownership = Arc::new(Mutex::new(ClaimOwnership::Pending));
        let job_ownership = ownership.clone();
        #[cfg(test)]
        let commit_hook = self
            .after_claim_commit_hook
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        let submitted = self.runtime.submit(move |services| async move {
            if matches!(
                *job_ownership
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()),
                ClaimOwnership::CallerAbandoned
            ) {
                return Ok(false);
            }
            let claimed = claim_meeting_notice(
                services.db.pool(),
                &account_id,
                &session_id,
                &capture_id,
                at,
            )
            .await
            .map_err(failure)?;
            if !claimed {
                return Ok(false);
            }
            #[cfg(test)]
            if let Some((entered, release)) = commit_hook {
                let _ = entered.send(());
                let _ = release.await;
            }
            let caller_abandoned = {
                let mut state = job_ownership
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                match *state {
                    ClaimOwnership::Pending => {
                        *state = ClaimOwnership::Committed;
                        false
                    }
                    ClaimOwnership::CallerAbandoned => true,
                    ClaimOwnership::Committed => false,
                }
            };
            if caller_abandoned {
                if let Err(error) = release_meeting_notice(
                    services.db.pool(),
                    &account_id,
                    &session_id,
                    &capture_id,
                )
                .await
                {
                    tracing::warn!(%error, "meeting_notice_abandoned_claim_release_failed");
                }
                return Ok(false);
            }
            Ok(true)
        });
        let reply = match submitted {
            Ok(reply) => reply,
            Err(ServiceError::Busy) => {
                tracing::warn!("meeting_notice_claim_submit_busy");
                return ClaimAttempt::Busy;
            }
            Err(error) => {
                tracing::warn!(%error, "meeting_notice_claim_submit_failed");
                return ClaimAttempt::Failed(error);
            }
        };
        let mut guard = ClaimAttemptGuard {
            coordinator: self.clone(),
            capture: capture.clone(),
            ownership,
            handed_off: false,
        };
        match reply.receive().await {
            Ok(true) => ClaimAttempt::Claimed(guard),
            Ok(false) => {
                guard.disarm();
                ClaimAttempt::AlreadyHeld
            }
            Err(ServiceError::Busy) => {
                tracing::warn!("meeting_notice_claim_busy");
                ClaimAttempt::Busy
            }
            Err(error) => {
                tracing::warn!(%error, "meeting_notice_claim_failed");
                ClaimAttempt::Failed(error)
            }
        }
    }

    fn spawn_release(&self, capture: CaptureIdentity) {
        let account_id = capture.account_id.clone();
        let session_id = capture.session_id.clone();
        let capture_id = capture.capture_id.clone();
        match self.runtime.submit(move |services| async move {
            release_meeting_notice(services.db.pool(), &account_id, &session_id, &capture_id)
                .await
                .map(|_| ())
                .map_err(failure)
        }) {
            Ok(_) | Err(ServiceError::Closed) => return,
            Err(error) => {
                tracing::debug!(%error, "meeting_notice_drop_release_retrying");
            }
        }
        let pending = AbandonedReleaseGuard::register(self.clone(), capture.capture_id.clone());
        let coordinator = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _pending = pending;
                let _ = coordinator.release(&capture).await;
            });
        } else {
            let _ = self.runtime.service(move |_| async move {
                let _pending = pending;
                let _ = coordinator.release(&capture).await;
                Ok(())
            });
        }
    }

    async fn retry_sleep(&self, delay: Duration) {
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::time::sleep(delay).await;
        } else if let Ok(reply) = self.runtime.service(move |_| async move {
            tokio::time::sleep(delay).await;
            Ok(())
        }) {
            let _ = reply.receive().await;
        } else {
            std::thread::sleep(delay);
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

    async fn release(&self, capture: &CaptureIdentity) -> desktop_runtime::Result<()> {
        for attempt in 0..RELEASE_RETRY_ATTEMPTS {
            let account_id = capture.account_id.clone();
            let session_id = capture.session_id.clone();
            let capture_id = capture.capture_id.clone();
            let submitted = self.runtime.submit(move |services| async move {
                release_meeting_notice(services.db.pool(), &account_id, &session_id, &capture_id)
                    .await
                    .map(|_| ())
                    .map_err(failure)
            });
            let result = match submitted {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(ServiceError::Busy) if attempt + 1 < RELEASE_RETRY_ATTEMPTS => {
                    self.retry_sleep(RELEASE_RETRY_DELAY).await;
                }
                Err(error) => {
                    tracing::warn!(%error, "meeting_notice_release_failed");
                    return Err(error);
                }
            }
        }
        Err(ServiceError::Busy)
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
            reason: normalize_delivery_reason(delivery, reason),
        };
        let submitted = self.runtime.submit(move |services| async move {
            insert_disclosure_delivery(services.db.pool(), &row)
                .await
                .map_err(failure)
        });
        if let Ok(reply) = submitted
            && let Err(error) = reply.receive().await
        {
            tracing::error!(%error, "meeting_notice_delivery_record_failed");
        }
    }
}

const MAX_DELIVERY_REASON_CHARS: usize = 64;

fn normalize_delivery_reason(delivery: &str, reason: &str) -> String {
    if delivery == "sent" {
        return String::new();
    }
    let trimmed = reason.trim();
    if trimmed.chars().count() <= MAX_DELIVERY_REASON_CHARS {
        trimmed.to_owned()
    } else {
        delivery.to_owned()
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

    fn reserve_for_account(
        &self,
        request_id: &str,
        session_id: &str,
        account_id: &str,
    ) -> Result<String, String> {
        self.capture
            .meeting_runtime()
            .reserve_extension_start_for_account(request_id, session_id, account_id, LOCAL_ACCOUNT)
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
        self.capture.enqueue_urgent_stop(capture.clone());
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

    async fn start(&self, request: ExtensionStart) -> Result<CaptureIdentity, PortError> {
        if self.account().as_deref() != Some(request.account_id.as_str()) {
            return Err(PortError::Stale);
        }
        check_extension_start_capability(self.notices.runtime(), &self.capture)
            .await
            .map_err(PortError::Failed)?;
        self.starts
            .start_for_account(request.account_id)
            .await
            .map_err(PortError::Failed)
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
            .stop_capture_reliable(capture.clone())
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

#[cfg(unix)]
fn current_host_binary() -> Result<PathBuf, String> {
    if let Some(resources) = crate::platform::package::Resources::current() {
        return Ok(resources.executable(NATIVE_HOST_BINARY_NAME));
    }
    std::env::current_exe()
        .map(|exe| exe.with_file_name(NATIVE_HOST_BINARY_NAME))
        .map_err(|error| error.to_string())
}

/// Weak forwarding observer that prevents an ownership cycle between `MeetingRuntime` and
/// `ExtensionStarts` (whose `GpuiStartHost` owns a `CaptureService` clone).
struct WeakStartsObserver(Weak<ExtensionStarts<GpuiStartHost>>);

impl MeetingLifecycleObserver for WeakStartsObserver {
    fn on_lifecycle(&self, event: &MeetingLifecycleEvent, authority: Arc<dyn CaptureAuthority>) {
        if let Some(starts) = self.0.upgrade() {
            starts.on_lifecycle(event, authority);
        }
    }
}

/// Hosts the Meet native-messaging Unix socket and browser host manifests for GPUI.
#[cfg_attr(not(unix), allow(dead_code))]
pub struct MeetingBrowserBridge {
    identifier: String,
    resource_dir: Option<PathBuf>,
    capture: CaptureService,
    camera: Arc<CameraWatermark>,
    notices: NoticeCoordinator,
    starts: Arc<ExtensionStarts<GpuiStartHost>>,
    registered_manifests: Mutex<Vec<PathBuf>>,
    #[cfg(unix)]
    serving: Mutex<Option<Serving>>,
}

impl MeetingBrowserBridge {
    pub fn new(
        capture: CaptureService,
        camera: Arc<CameraWatermark>,
        notices: NoticeCoordinator,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ExtensionStartCommand>) {
        let identifier = bridge_identifier(
            crate::platform::package::channel(),
            std::env::var_os(DEV_EXTENSION_ID_ENV).is_some(),
        );
        Self::new_with(capture, camera, notices, identifier, current_resource_dir())
    }

    fn new_with(
        capture: CaptureService,
        camera: Arc<CameraWatermark>,
        notices: NoticeCoordinator,
        identifier: String,
        resource_dir: Option<PathBuf>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ExtensionStartCommand>) {
        let (commands, rx) = mpsc::unbounded();
        let starts = ExtensionStarts::new(GpuiStartHost {
            capture: capture.clone(),
            commands,
        });
        capture.register_observer(Arc::new(WeakStartsObserver(Arc::downgrade(&starts))));
        let bridge = Arc::new(Self {
            identifier,
            resource_dir,
            capture,
            camera,
            notices,
            starts,
            registered_manifests: Mutex::new(Vec::new()),
            #[cfg(unix)]
            serving: Mutex::new(None),
        });
        (bridge, rx)
    }

    pub fn starts(&self) -> &Arc<ExtensionStarts<GpuiStartHost>> {
        &self.starts
    }

    #[cfg(unix)]
    fn extension_id(&self) -> Result<String, String> {
        resolve_extension_id(
            &self.identifier,
            self.resource_dir.as_deref(),
            super::hooks::is_app_store_build(),
        )
    }

    fn registered_manifests(&self) -> std::sync::MutexGuard<'_, Vec<PathBuf>> {
        self.registered_manifests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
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
        self.enable_with(current_host_binary()?, endpoint_dir(), browsers_base())
            .await
    }

    #[cfg(unix)]
    async fn enable_with(
        &self,
        host_path: PathBuf,
        endpoint_base: Option<PathBuf>,
        browsers_root: Option<PathBuf>,
    ) -> Result<(), String> {
        let extension_id = self.extension_id()?;
        let host = host_name(&self.identifier).ok_or("this build has no Meet bridge")?;
        let dir = endpoint_base.ok_or("no data directory")?;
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
        let base = browsers_root.ok_or("no browser folder")?;
        let mut written = Vec::new();
        let result = register_host_tracking(&base, host, &host_path, &extension_id, &mut written);
        if !written.is_empty() {
            let mut manifests = self.registered_manifests();
            for path in written {
                if !manifests.contains(&path) {
                    manifests.push(path);
                }
            }
        }
        result.map_err(|error| error.to_string())
    }

    #[cfg(not(unix))]
    pub async fn enable(&self) -> Result<(), String> {
        Err("the Meet bridge isn't available on this system yet".into())
    }

    /// Removes only the browser host manifests written by this bridge instance and retires any
    /// open socket connections cleanly before shutdown.
    pub async fn disable(&self) {
        let manifests = std::mem::take(&mut *self.registered_manifests());
        for path in manifests {
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, path = %path.display(), "browser_meeting_host_unregister_failed");
            }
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
    use anlg_audio::{
        AudioProvider, CaptureConfig, CaptureStream, Error as AudioError,
        meeting::{
            CallApp, CaptureEngine, CaptureProvenance, CaptureScope, ConfirmedCall,
            EngineAvailability, MeetingCapture, MeetingCaptureEngine, MeetingCaptureRequest,
            MicProcessing,
        },
    };
    use anlg_storage::StorageRuntime;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use anlg_transcription_core::browser_meeting::{
        BROWSER_FOLDERS, register_host, unregister_host,
    };
    use anlg_transcription_core::{
        browser_meeting::{PACKAGED_CONFIG, host_name, packaged_extension_id},
        meeting::MeetingRuntime,
    };
    use desktop_runtime::Profile;

    const EXT_ID: &str = "abcdefghijklmnopabcdefghijklmnop";

    struct TempStorage(PathBuf);

    impl StorageRuntime for TempStorage {
        fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }

        fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.join("vault"))
        }
    }

    struct DefaultMicOnlyNativeEngine;

    impl MeetingCaptureEngine for DefaultMicOnlyNativeEngine {
        fn availability(&self) -> EngineAvailability {
            EngineAvailability::Available {
                selects_microphone: false,
            }
        }

        fn calls_in_progress(&self) -> Result<Vec<CallApp>, AudioError> {
            Ok(Vec::new())
        }

        fn open(&self, _request: MeetingCaptureRequest) -> Result<MeetingCapture, AudioError> {
            Err(AudioError::MeetingCaptureUnavailable("test stub".into()))
        }
    }

    struct NativeMockAudio(anlg_audio_mock::MockAudio);

    impl AudioProvider for NativeMockAudio {
        fn open_capture(&self, config: CaptureConfig) -> Result<CaptureStream, AudioError> {
            self.0.open_capture(config)
        }

        fn open_speaker_capture(
            &self,
            sample_rate: u32,
            chunk_size: usize,
        ) -> Result<CaptureStream, AudioError> {
            self.0.open_speaker_capture(sample_rate, chunk_size)
        }

        fn open_mic_capture(
            &self,
            device: Option<String>,
            sample_rate: u32,
            chunk_size: usize,
        ) -> Result<CaptureStream, AudioError> {
            self.0.open_mic_capture(device, sample_rate, chunk_size)
        }

        fn default_device_name(&self) -> String {
            self.0.default_device_name()
        }

        fn list_mic_devices(&self) -> Vec<String> {
            self.0.list_mic_devices()
        }

        fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
            self.0.play_silence()
        }

        fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
            self.0.play_bytes(bytes)
        }

        fn probe_mic(&self, device: Option<String>) -> Result<(), AudioError> {
            self.0.probe_mic(device)
        }

        fn probe_speaker(&self) -> Result<(), AudioError> {
            self.0.probe_speaker()
        }

        fn meeting_engine(&self) -> Option<Arc<dyn MeetingCaptureEngine>> {
            Some(Arc::new(DefaultMicOnlyNativeEngine))
        }
    }

    fn stub_watermark(dir: &Path) -> Arc<CameraWatermark> {
        CameraWatermark::new(None, None, dir.join("camera-agent"), Arc::new(|_| {}))
    }

    fn expect_native_claim(outcome: NativeClaimOutcome) -> NativeNoticeClaim {
        match outcome {
            NativeClaimOutcome::Claimed(claim) => *claim,
            NativeClaimOutcome::Skipped => panic!("expected Claimed, got Skipped"),
            NativeClaimOutcome::Busy => panic!("expected Claimed, got Busy"),
            NativeClaimOutcome::Failed(error) => panic!("expected Claimed, got Failed({error})"),
        }
    }

    fn expect_retained(outcome: NativeYieldOutcome, context: &str) -> NativeNoticeClaim {
        match outcome {
            NativeYieldOutcome::Retained(claim) => *claim,
            NativeYieldOutcome::TakenByExtension => {
                panic!("{context}: expected Retained, got TakenByExtension")
            }
            NativeYieldOutcome::AlreadyHeld => {
                panic!("{context}: expected Retained, got AlreadyHeld")
            }
            NativeYieldOutcome::ReclaimBusy => {
                panic!("{context}: expected Retained, got ReclaimBusy")
            }
            NativeYieldOutcome::ReclaimFailed(error) => {
                panic!("{context}: expected Retained, got ReclaimFailed({error})")
            }
        }
    }

    fn confirm_meet_call(meeting: &MeetingRuntime, capture: &CaptureIdentity) {
        meeting
            .confirm(
                capture,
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
    }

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
        confirm_meet_call(&meeting, &capture);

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
        assert!(matches!(
            coordinator.claim_native(&capture, meeting.as_ref()).await,
            NativeClaimOutcome::Skipped
        ));

        // Settling as NotSent releases the claim so native can claim and send.
        coordinator
            .settle(
                &capture,
                NoticeOutcome::NotSent,
                "google_meet",
                "chat_unavailable",
            )
            .await;
        let native_claim =
            expect_native_claim(coordinator.claim_native(&capture, meeting.as_ref()).await);

        // Settling as Sent keeps the claim durably so a second attempt is refused.
        native_claim
            .settle(&capture, NoticeOutcome::Sent, "google_meet", "")
            .await;
        assert_eq!(
            coordinator
                .claim_extension(&capture, meeting.as_ref())
                .await,
            None
        );
        assert!(matches!(
            coordinator.claim_native(&capture, meeting.as_ref()).await,
            NativeClaimOutcome::Skipped
        ));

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

    #[tokio::test]
    async fn extension_takeover_during_native_retry_hands_off_disclosure_without_losing_it() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("takeover.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Meet handoff'), ('s2', 'Meet busy')".into(),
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
        confirm_meet_call(&meeting, &capture);

        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        // Native claims first (simulating sleeping between retries when extension links).
        let native_claim =
            expect_native_claim(coordinator.claim_native(&capture, meeting.as_ref()).await);
        meeting
            .link(&capture, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture.clone();
        let ext_task = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });

        native_claim.handoff_requested().await;
        assert!(
            matches!(
                native_claim
                    .yield_if_requested(&capture, "google_meet")
                    .await,
                NativeYieldOutcome::TakenByExtension
            ),
            "native should yield once extension requested handoff"
        );

        let handed_notice = ext_task.await.unwrap();
        assert_eq!(handed_notice.as_deref(), Some(MEETING_DISCLOSURE_MESSAGE));
        // Single-claim deduplication still prevents a duplicate claim while extension holds it.
        assert!(matches!(
            coordinator.claim_native(&capture, meeting.as_ref()).await,
            NativeClaimOutcome::Skipped
        ));
        meeting.finish(&capture, anlg_audio::meeting::CaptureEndReason::UserStopped);

        // If native does not yield before handoff timeout, extension returns None and native
        // retains ownership instead of dropping the disclosure.
        let capture2 = meeting.begin_recording("acct-1", "s2", None).unwrap();
        confirm_meet_call(&meeting, &capture2);
        let native_claim2 =
            expect_native_claim(coordinator.claim_native(&capture2, meeting.as_ref()).await);
        meeting
            .link(&capture2, "https://meet.google.com/abc-defg-hij")
            .unwrap();
        assert_eq!(
            coordinator
                .claim_extension(&capture2, meeting.as_ref())
                .await,
            None
        );
        let kept = expect_retained(
            native_claim2
                .yield_if_requested(&capture2, "google_meet")
                .await,
            "native must keep claim after extension timed out",
        );
        kept.settle(&capture2, NoticeOutcome::Sent, "google_meet", "")
            .await;

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn disabling_auto_disclosure_during_claim_wait_releases_claim_and_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("recheck.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Toggle test')".into(),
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
        confirm_meet_call(&meeting, &capture);

        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        // Hold the serialized DB queue so `try_claim()` waits inside SQLite submission.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        entered_rx.await.unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture.clone();
        let claim_task = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });

        // Give `claim_extension` time to pass the initial `is_enabled()` check and enqueue its DB write.
        tokio::time::sleep(Duration::from_millis(30)).await;
        coordinator.set_enabled(false);
        let _ = release_tx.send(());
        blocker.receive().await.unwrap();

        assert_eq!(claim_task.await.unwrap(), None);

        // The undispatched claim must have been released so re-enabling can claim cleanly.
        coordinator.set_enabled(true);
        assert_eq!(
            coordinator
                .claim_extension(&capture, meeting.as_ref())
                .await
                .as_deref(),
            Some(MEETING_DISCLOSURE_MESSAGE)
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn extension_start_capability_uses_effective_microphone_selection() {
        let _lock = super::super::capture::CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("mic.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let resolver: super::super::capture::StartResolver =
            Arc::new(|_| Box::pin(async { Err(failure("unused")) }));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(NativeMockAudio(anlg_audio_mock::MockAudio::new(0))),
            Arc::new(TempStorage(dir.path().to_path_buf())),
            resolver,
        )
        .unwrap();

        // Default microphone uses NativeMeeting -> extension start allowed.
        assert_eq!(
            check_extension_start_capability(&runtime, &capture).await,
            Ok(())
        );

        // Saved named microphone routes to legacy -> extension start refused before creating a note.
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings (id, value_json) VALUES ('microphone_device', '\"USB Podcast Mic\"')"
                            .into(),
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
        assert_eq!(
            check_extension_start_capability(&runtime, &capture).await,
            Err(NEEDS_CALL_RECORDER.to_string())
        );

        // Runtime selection back to System Default overrides the saved setting and restores native.
        capture.microphone(None).unwrap().await.unwrap().unwrap();
        assert_eq!(
            check_extension_start_capability(&runtime, &capture).await,
            Ok(())
        );

        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_bridge_and_capture_breaks_observer_cycle_and_releases_runtime() {
        let _lock = super::super::capture::CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("cycle.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let resolver: super::super::capture::StartResolver =
            Arc::new(|_| Box::pin(async { Err(failure("unused")) }));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(0)),
            Arc::new(TempStorage(dir.path().to_path_buf())),
            resolver,
        )
        .unwrap();
        let (bridge, rx) = MeetingBrowserBridge::new_with(
            capture.clone(),
            stub_watermark(dir.path()),
            NoticeCoordinator::new(runtime.clone()),
            SANDBOX_IDENTIFIER.to_string(),
            None,
        );
        let weak_runtime = Arc::downgrade(capture.meeting_runtime());
        let weak_starts = Arc::downgrade(bridge.starts());

        drop(bridge);
        drop(rx);
        drop(capture);

        let mut released = false;
        for _ in 0..100 {
            if weak_runtime.upgrade().is_none() && weak_starts.upgrade().is_none() {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            released,
            "dropping bridge and CaptureService must break observer cycle and release MeetingRuntime"
        );
        runtime.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disable_removes_only_manifests_written_by_this_bridge() {
        let _lock = super::super::capture::CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("manifests.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let resolver: super::super::capture::StartResolver =
            Arc::new(|_| Box::pin(async { Err(failure("unused")) }));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(0)),
            Arc::new(TempStorage(dir.path().to_path_buf())),
            resolver,
        )
        .unwrap();

        let host = host_name("com.hyprnote.stable").unwrap();
        let browsers = dir.path().join("browsers");
        let existing_hosts = browsers
            .join(BROWSER_FOLDERS[0])
            .join("NativeMessagingHosts");
        std::fs::create_dir_all(&existing_hosts).unwrap();
        let existing_manifest = existing_hosts.join(format!("{host}.json"));
        std::fs::write(&existing_manifest, r#"{"existing":true}"#).unwrap();

        // 1. Failing enable() before writing manifests (missing packaged config) must leave the
        // pre-existing Stable manifest intact when disable() runs.
        let empty_resources = dir.path().join("missing-resources");
        std::fs::create_dir_all(&empty_resources).unwrap();
        let (failing_bridge, _rx1) = MeetingBrowserBridge::new_with(
            capture.clone(),
            stub_watermark(dir.path()),
            NoticeCoordinator::new(runtime.clone()),
            "com.hyprnote.stable".to_string(),
            Some(empty_resources),
        );
        assert!(
            failing_bridge
                .enable_with(
                    PathBuf::from(
                        "/Applications/Anarlog.app/Contents/MacOS/char-chrome-native-host"
                    ),
                    Some(dir.path().join("ep1")),
                    Some(browsers.clone()),
                )
                .await
                .is_err()
        );
        failing_bridge.disable().await;
        assert_eq!(
            std::fs::read_to_string(&existing_manifest).unwrap(),
            r#"{"existing":true}"#
        );

        // 2. Partial registration failure removes only the manifests written by this attempt and
        // leaves pre-existing manifests in later folders untouched.
        let resources = dir.path().join("valid-resources");
        let cfg_path = resources.join(PACKAGED_CONFIG);
        std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg_path,
            format!(r#"{{"version":1,"extensionId":"{EXT_ID}","nativeHost":"{host}"}}"#),
        )
        .unwrap();

        // Place a regular file where BROWSER_FOLDERS[1]/NativeMessagingHosts directory would be
        // created so registration fails after writing BROWSER_FOLDERS[0].
        let second_browser = browsers.join(BROWSER_FOLDERS[1]);
        std::fs::create_dir_all(&second_browser).unwrap();
        std::fs::write(second_browser.join("NativeMessagingHosts"), "blocker").unwrap();

        let third_hosts = browsers
            .join(BROWSER_FOLDERS[2])
            .join("NativeMessagingHosts");
        std::fs::create_dir_all(&third_hosts).unwrap();
        let third_manifest = third_hosts.join(format!("{host}.json"));
        std::fs::write(&third_manifest, r#"{"keep":true}"#).unwrap();

        let (partial_bridge, _rx2) = MeetingBrowserBridge::new_with(
            capture.clone(),
            stub_watermark(dir.path()),
            NoticeCoordinator::new(runtime.clone()),
            "com.hyprnote.stable".to_string(),
            Some(resources),
        );
        assert!(
            partial_bridge
                .enable_with(
                    PathBuf::from(
                        "/Applications/Anarlog.app/Contents/MacOS/char-chrome-native-host"
                    ),
                    Some(dir.path().join("ep2")),
                    Some(browsers.clone()),
                )
                .await
                .is_err()
        );
        partial_bridge.disable().await;
        // BROWSER_FOLDERS[0] was written by this attempt -> cleaned up.
        assert!(!existing_manifest.exists());
        // BROWSER_FOLDERS[2] was never written by this attempt -> untouched.
        assert_eq!(
            std::fs::read_to_string(&third_manifest).unwrap(),
            r#"{"keep":true}"#
        );

        drop(failing_bridge);
        drop(partial_bridge);
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropped_extension_claim_releases_committed_claim_while_handed_off_claim_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("drop-claim.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Dropped claim')".into(),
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
        let capture1 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture1);

        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        // Pause inside the DB job right after `claim_meeting_notice` commits `Ok(true)`, then
        // abort the caller future (simulating the bridge connection closing mid-wait).
        let (committed_tx, committed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *coordinator.after_claim_commit_hook.lock().unwrap() = Some((committed_tx, release_rx));

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture1.clone();
        let claim_task = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });

        committed_rx.await.unwrap();
        claim_task.abort();
        let _ = claim_task.await;
        let _ = release_tx.send(());
        runtime.flush().unwrap().receive().await.unwrap();

        // The abandoned committed claim must have been released so the next recording can claim.
        meeting.finish(
            &capture1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // Also cover `ClaimAttemptGuard::drop` scheduling release AFTER `try_claim_guard` has
        // finished transitioning ownership from `Pending` to `Committed`.
        let capture_drop_after_commit = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture_drop_after_commit);
        let guard = match coordinator
            .try_claim_guard(&capture_drop_after_commit)
            .await
        {
            ClaimAttempt::Claimed(guard) => guard,
            _ => panic!("expected post-commit ClaimAttemptGuard"),
        };
        assert!(matches!(
            coordinator
                .try_claim_guard(&capture_drop_after_commit)
                .await,
            ClaimAttempt::AlreadyHeld
        ));
        drop(guard);
        runtime.flush().unwrap().receive().await.unwrap();
        meeting.finish(
            &capture_drop_after_commit,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        let capture2 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture2);

        let handed_off = coordinator
            .claim_extension(&capture2, meeting.as_ref())
            .await;
        assert_eq!(handed_off.as_deref(), Some(MEETING_DISCLOSURE_MESSAGE));

        // Once handed off, the claim must remain intact so another attempt cannot double-post.
        assert_eq!(
            coordinator
                .claim_extension(&capture2, meeting.as_ref())
                .await,
            None
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropped_extension_waiter_clears_handoff_request_and_keeps_native_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("dropped-waiter.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Waiter drop timeout'), ('s2', 'Waiter drop yielding')"
                            .into(),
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
        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        // 1. Extension waiter is cancelled while awaiting `timeout(...).await`.
        let capture1 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture1);
        let native1 =
            expect_native_claim(coordinator.claim_native(&capture1, meeting.as_ref()).await);
        meeting
            .link(&capture1, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture1.clone();
        let ext_task = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native1.handoff_requested().await;
        ext_task.abort();
        let _ = ext_task.await;

        let kept1 = expect_retained(
            native1.yield_if_requested(&capture1, "google_meet").await,
            "native must not yield after dropped extension waiter",
        );
        assert!(matches!(
            coordinator.try_claim_guard(&capture1).await,
            ClaimAttempt::AlreadyHeld
        ));
        let takeovers: i64 = runtime
            .submit(|services| async move {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM session_disclosure_deliveries WHERE session_id = 's1' AND reason = 'extension_takeover'",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(takeovers, 0);
        kept1
            .settle(&capture1, NoticeOutcome::Sent, "google_meet", "")
            .await;
        meeting.finish(
            &capture1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Extension waiter is cancelled at `notified.await` after handoff timeout while native
        // is releasing the durable claim; native sees no live waiter left and reclaims ownership.
        let capture2 = meeting.begin_recording("acct-1", "s2", None).unwrap();
        confirm_meet_call(&meeting, &capture2);
        let native2 =
            expect_native_claim(coordinator.claim_native(&capture2, meeting.as_ref()).await);
        meeting
            .link(&capture2, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture2.clone();
        let ext_task2 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native2.handoff_requested().await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        entered_rx.await.unwrap();

        let yield_capture = capture2.clone();
        let yield_task = tokio::spawn(async move {
            native2
                .yield_if_requested(&yield_capture, "google_meet")
                .await
        });
        // Wait past `NATIVE_HANDOFF_TIMEOUT` so `ext_task2` transitions into `notified.await`
        // while `native2` is blocked on the DB release.
        tokio::time::sleep(NATIVE_HANDOFF_TIMEOUT + Duration::from_millis(60)).await;
        ext_task2.abort();
        let _ = ext_task2.await;

        let _ = release_tx.send(());
        blocker.receive().await.unwrap();

        let kept2 = expect_retained(
            yield_task.await.unwrap(),
            "native must reclaim when the extension waiter drops mid-release",
        );
        let takeovers2: i64 = runtime
            .submit(|services| async move {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM session_disclosure_deliveries WHERE session_id = 's2' AND reason = 'extension_takeover'",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(takeovers2, 0);
        kept2
            .settle(&capture2, NoticeOutcome::Sent, "google_meet", "")
            .await;

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn handoff_retries_transient_busy_release_and_keeps_native_claim_when_release_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("handoff-busy.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Transient busy'), ('s2', 'Persistent busy')"
                            .into(),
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
        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        let saturate_db_queue = |runtime: &RuntimeHandle| {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let blocker = runtime
                .submit(move |_| async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok(())
                })
                .unwrap();
            (entered_rx, release_tx, blocker)
        };

        // 1. Transient Busy: release retries until queue capacity returns and handoff succeeds.
        let capture1 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture1);
        let native1 =
            expect_native_claim(coordinator.claim_native(&capture1, meeting.as_ref()).await);
        meeting
            .link(&capture1, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture1.clone();
        let ext_task = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native1.handoff_requested().await;

        let (entered_rx, release_tx, blocker) = saturate_db_queue(&runtime);
        entered_rx.await.unwrap();
        let mut fillers = Vec::new();
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            fillers.push(reply);
        }
        assert!(matches!(
            runtime.submit(|_| async { Ok(()) }),
            Err(ServiceError::Busy)
        ));

        let unblock = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = release_tx.send(());
            let _ = blocker.receive().await;
            for filler in fillers {
                let _ = filler.receive().await;
            }
        });
        assert!(
            matches!(
                native1.yield_if_requested(&capture1, "google_meet").await,
                NativeYieldOutcome::TakenByExtension
            ),
            "transient Busy must retry and complete handoff"
        );
        unblock.await.unwrap();
        assert_eq!(
            ext_task.await.unwrap().as_deref(),
            Some(MEETING_DISCLOSURE_MESSAGE)
        );
        meeting.finish(
            &capture1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Persistent Busy: release cannot complete, so native keeps ownership and extension
        // stops waiting instead of abandoning both senders.
        let capture2 = meeting.begin_recording("acct-1", "s2", None).unwrap();
        confirm_meet_call(&meeting, &capture2);
        let native2 =
            expect_native_claim(coordinator.claim_native(&capture2, meeting.as_ref()).await);
        meeting
            .link(&capture2, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture2.clone();
        let ext_task2 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native2.handoff_requested().await;

        let (entered_rx, release_tx, blocker) = saturate_db_queue(&runtime);
        entered_rx.await.unwrap();
        let mut fillers = Vec::new();
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            fillers.push(reply);
        }

        let kept = expect_retained(
            native2.yield_if_requested(&capture2, "google_meet").await,
            "native must keep claim when DB release cannot be admitted",
        );
        assert_eq!(ext_task2.await.unwrap(), None);

        let _ = release_tx.send(());
        blocker.receive().await.unwrap();
        for filler in fillers {
            filler.receive().await.unwrap();
        }
        kept.settle(&capture2, NoticeOutcome::Sent, "google_meet", "")
            .await;
        assert_eq!(
            coordinator
                .claim_extension(&capture2, meeting.as_ref())
                .await,
            None
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn automatic_extension_stops_deliver_when_command_queue_is_saturated_and_ignore_replacement()
     {
        let _lock = super::super::capture::CAPTURE_TEST_LOCK.lock().await;
        let s1 = format!("s-stop-1-{}", uuid::Uuid::new_v4());
        let s2 = format!("s-stop-2-{}", uuid::Uuid::new_v4());
        struct BlockingDevicesAudio {
            inner: anlg_audio_mock::MockAudio,
            devices_gate:
                Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        }

        impl AudioProvider for BlockingDevicesAudio {
            fn open_capture(&self, config: CaptureConfig) -> Result<CaptureStream, AudioError> {
                self.inner.open_capture(config)
            }
            fn open_speaker_capture(
                &self,
                sample_rate: u32,
                chunk_size: usize,
            ) -> Result<CaptureStream, AudioError> {
                self.inner.open_speaker_capture(sample_rate, chunk_size)
            }
            fn open_mic_capture(
                &self,
                device: Option<String>,
                sample_rate: u32,
                chunk_size: usize,
            ) -> Result<CaptureStream, AudioError> {
                self.inner.open_mic_capture(device, sample_rate, chunk_size)
            }
            fn default_device_name(&self) -> String {
                self.inner.default_device_name()
            }
            fn list_mic_devices(&self) -> Vec<String> {
                let gate = self.devices_gate.lock().unwrap().take();
                if let Some((entered, release)) = gate {
                    let _ = entered.send(());
                    let _ = release.recv();
                }
                self.inner.list_mic_devices()
            }
            fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
                self.inner.play_silence()
            }
            fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
                self.inner.play_bytes(bytes)
            }
            fn probe_mic(&self, device: Option<String>) -> Result<(), AudioError> {
                self.inner.probe_mic(device)
            }
            fn probe_speaker(&self) -> Result<(), AudioError> {
                self.inner.probe_speaker()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("urgent-stop.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (insert_s1, insert_s2) = (s1.clone(), s2.clone());
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Stop test'), (?, 'Replacement')"
                            .into(),
                        vec![serde_json::json!(insert_s1), serde_json::json!(insert_s2)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let audio = Arc::new(BlockingDevicesAudio {
            inner: anlg_audio_mock::MockAudio::new(1),
            devices_gate: Mutex::new(None),
        });
        let resolver: super::super::capture::StartResolver = Arc::new(|session| {
            Box::pin(async move {
                Ok(super::super::capture::CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: super::super::model::Retention::Forever,
                    memo: String::new(),
                    recovery: None,
                    setup: None,
                    substituted: None,
                })
            })
        });
        let capture = CaptureService::spawn(
            runtime.clone(),
            audio.clone(),
            Arc::new(TempStorage(dir.path().to_path_buf())),
            resolver,
        )
        .unwrap();
        let notices = NoticeCoordinator::new(runtime.clone());
        let (commands, _rx) = mpsc::unbounded();
        let host = GpuiStartHost {
            capture: capture.clone(),
            commands,
        };
        let starts = ExtensionStarts::new(GpuiStartHost {
            capture: capture.clone(),
            commands: mpsc::unbounded().0,
        });
        let port =
            GpuiBrowserPort::new(capture.clone(), stub_watermark(dir.path()), notices, starts);

        // Start capture 1 and saturate the bounded command queue while `devices()` holds the worker.
        capture
            .start(desktop_runtime::SessionId(s1.as_str().into()))
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let capture1 = capture.active_capture().unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *audio.devices_gate.lock().unwrap() = Some((entered_tx, release_rx));
        let first_devices = capture.devices().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let mut queued_devices = Vec::new();
        while let Ok(reply) = capture.devices() {
            queued_devices.push(reply);
        }
        assert!(matches!(
            capture.stop_capture(capture1.clone()),
            Err(ServiceError::Busy)
        ));

        // Both `GpuiStartHost::stop` and `GpuiBrowserPort::stop` must bypass the full bounded queue.
        host.stop(&capture1);
        let port_stop = tokio::spawn({
            let capture1 = capture1.clone();
            async move { port.stop(&capture1).await }
        });
        tokio::task::yield_now().await;
        let _ = release_tx.send(());
        first_devices.await.unwrap().unwrap();
        for reply in queued_devices {
            let _ = reply.await;
        }
        let port_result = port_stop.await.unwrap();
        assert!(
            matches!(port_result, Ok(()) | Err(PortError::Stale)),
            "unexpected port stop result: {port_result:?}"
        );
        assert!(
            !capture.meeting_runtime().is_current(&capture1),
            "saturated queue must not prevent stopping capture1"
        );

        // Start a replacement capture2; a delayed stop for capture1 must not stop capture2.
        let mut idle = false;
        for _ in 0..100 {
            let phase = capture.take_update(u64::MAX).phase;
            if matches!(
                phase,
                super::super::capture::Phase::Idle | super::super::capture::Phase::Failed
            ) {
                idle = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(idle, "capture1 should finish before starting replacement");
        capture
            .start(desktop_runtime::SessionId(s2.as_str().into()))
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let capture2 = capture.active_capture().unwrap();
        assert_ne!(capture1.capture_id, capture2.capture_id);

        host.stop(&capture1);
        capture.devices().unwrap().await.unwrap().unwrap();
        assert!(
            capture.meeting_runtime().is_current(&capture2),
            "delayed stop for capture1 must not affect replacement capture2"
        );

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn browser_start_carries_request_account_through_reservation_and_start_extension() {
        use futures::StreamExt;

        let _lock = super::super::capture::CAPTURE_TEST_LOCK.lock().await;
        let s1 = format!("s-acct-a-{}", uuid::Uuid::new_v4());
        let s2 = format!("s-acct-b-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("browser-account.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (insert_s1, insert_s2) = (s1.clone(), s2.clone());
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Acct A'), (?, 'Acct B')"
                            .into(),
                        vec![serde_json::json!(insert_s1), serde_json::json!(insert_s2)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let resolver: super::super::capture::StartResolver = Arc::new(|session| {
            Box::pin(async move {
                Ok(super::super::capture::CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: super::super::model::Retention::Forever,
                    memo: String::new(),
                    recovery: None,
                    setup: None,
                    substituted: None,
                })
            })
        });
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(NativeMockAudio(anlg_audio_mock::MockAudio::new(1))),
            Arc::new(TempStorage(dir.path().to_path_buf())),
            resolver,
        )
        .unwrap();
        let notices = NoticeCoordinator::new(runtime.clone());
        let (bridge, mut start_rx) = MeetingBrowserBridge::new_with(
            capture.clone(),
            stub_watermark(dir.path()),
            notices.clone(),
            SANDBOX_IDENTIFIER.to_string(),
            None,
        );
        let port = Arc::new(GpuiBrowserPort::new(
            capture.clone(),
            stub_watermark(dir.path()),
            notices,
            bridge.starts().clone(),
        ));

        let make_request = |account_id: &str| ExtensionStart {
            call_url: "https://meet.google.com/abc-defg-hij".into(),
            browser_pid: Some(42),
            browser_bundle_id: Some("com.google.Chrome".into()),
            account_id: account_id.into(),
        };

        // 1. Account switches A -> B before reservation: reservation rejects and no audio opens.
        capture.set_account(Some("acct-a".into()));
        let start_port = port.clone();
        let start_task =
            tokio::spawn(async move { start_port.start(make_request("acct-a")).await });
        let ExtensionStartCommand::Request(req) = start_rx.next().await.unwrap() else {
            panic!("expected Request command");
        };
        capture.set_account(Some("acct-b".into()));
        bridge.starts().reply(
            anlg_transcription_core::browser_meeting::StartReply::Session {
                request_id: req.request_id.clone(),
                session_id: s1.clone(),
            },
        );
        let ExtensionStartCommand::Go(go) = start_rx.next().await.unwrap() else {
            panic!("expected Go command");
        };
        assert!(!go.go);
        assert_eq!(go.account_id.as_deref(), Some("acct-a"));
        assert!(start_task.await.unwrap().is_err());
        assert!(capture.active_capture().is_none());

        // 2. Account switches A -> B after reservation (before start_extension runs): carrying A
        // in Go rejects before opening audio under B.
        capture.set_account(Some("acct-a".into()));
        let start_port = port.clone();
        let start_task =
            tokio::spawn(async move { start_port.start(make_request("acct-a")).await });
        let ExtensionStartCommand::Request(req) = start_rx.next().await.unwrap() else {
            panic!("expected Request command");
        };
        bridge.starts().reply(
            anlg_transcription_core::browser_meeting::StartReply::Session {
                request_id: req.request_id.clone(),
                session_id: s1.clone(),
            },
        );
        let ExtensionStartCommand::Go(go) = start_rx.next().await.unwrap() else {
            panic!("expected Go command");
        };
        assert!(go.go);
        assert_eq!(go.account_id.as_deref(), Some("acct-a"));

        capture.set_account(Some("acct-b".into()));
        let start_err = capture
            .start_extension(
                desktop_runtime::SessionId(go.session_id.as_str().into()),
                go.request_id.clone(),
                go.account_id.clone().unwrap(),
            )
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        bridge
            .starts()
            .reply(anlg_transcription_core::browser_meeting::StartReply::Done {
                request_id: go.request_id,
                session_id: go.session_id,
                message: Some(start_err.to_string()),
            });
        assert!(start_task.await.unwrap().is_err());
        assert!(capture.active_capture().is_none());

        // 3. Staying under acct-b proceeds and records under acct-b.
        let start_port = port.clone();
        let start_task =
            tokio::spawn(async move { start_port.start(make_request("acct-b")).await });
        let ExtensionStartCommand::Request(req) = start_rx.next().await.unwrap() else {
            panic!("expected Request command");
        };
        bridge.starts().reply(
            anlg_transcription_core::browser_meeting::StartReply::Session {
                request_id: req.request_id.clone(),
                session_id: s2.clone(),
            },
        );
        let ExtensionStartCommand::Go(go) = start_rx.next().await.unwrap() else {
            panic!("expected Go command");
        };
        assert!(go.go);
        assert_eq!(go.account_id.as_deref(), Some("acct-b"));

        capture
            .start_extension(
                desktop_runtime::SessionId(go.session_id.as_str().into()),
                go.request_id.clone(),
                go.account_id.clone().unwrap(),
            )
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active = capture
            .active_capture()
            .expect("acct-b start should be active");
        assert_eq!(active.account_id, "acct-b");
        confirm_meet_call(capture.meeting_runtime(), &active);
        let started = start_task.await.unwrap().unwrap();
        assert_eq!(started, active);

        capture.stop_and_wait_settled_for_test().await;
        drop(port);
        drop(bridge);
        drop(start_rx);
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn extension_cancel_after_native_release_and_commit_reclaims_native_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("handoff-cancel.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Cancel pre-claim'), ('s2', 'Cancel post-commit')"
                            .into(),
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
        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        let count_takeovers = |runtime: RuntimeHandle, session_id: &'static str| async move {
            runtime
                .submit(move |services| async move {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT COUNT(*) FROM session_disclosure_deliveries WHERE session_id = ? AND reason = 'extension_takeover'",
                    )
                    .bind(session_id)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        };

        // 1. Extension is cancelled AFTER native durably released and woke waiters, BEFORE
        // extension attempts its post-handoff `try_claim_guard`. Native must reclaim ownership.
        let capture1 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture1);
        let native1 =
            expect_native_claim(coordinator.claim_native(&capture1, meeting.as_ref()).await);
        meeting
            .link(&capture1, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel();
        *coordinator.after_handoff_ready_hook.lock().unwrap() = Some((ready_tx, hold_rx));

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture1.clone();
        let ext_task1 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native1.handoff_requested().await;

        let yield_capture1 = capture1.clone();
        let yield_task1 = tokio::spawn(async move {
            native1
                .yield_if_requested(&yield_capture1, "google_meet")
                .await
        });

        // Wait until native has released and extension woke up ready to claim, then cancel it.
        ready_rx.await.unwrap();
        ext_task1.abort();
        let _ = ext_task1.await;

        let kept1 = expect_retained(
            yield_task1.await.unwrap(),
            "native must reclaim when extension cancels after durable release",
        );
        assert_eq!(count_takeovers(runtime.clone(), "s1").await, 0);
        assert!(matches!(
            coordinator.try_claim_guard(&capture1).await,
            ClaimAttempt::AlreadyHeld
        ));
        kept1
            .settle(&capture1, NoticeOutcome::Sent, "google_meet", "")
            .await;
        meeting.finish(
            &capture1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Extension is cancelled mid-`try_claim_guard` AFTER its SQLite claim committed
        // (simulating bridge endpoint close mid-handoff). Its abandoned claim must be released
        // and native must reclaim continuous ownership.
        let capture2 = meeting.begin_recording("acct-1", "s2", None).unwrap();
        confirm_meet_call(&meeting, &capture2);
        let native2 =
            expect_native_claim(coordinator.claim_native(&capture2, meeting.as_ref()).await);
        meeting
            .link(&capture2, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let (ready_tx2, ready_rx2) = tokio::sync::oneshot::channel();
        let (proceed_tx2, proceed_rx2) = tokio::sync::oneshot::channel();
        *coordinator.after_handoff_ready_hook.lock().unwrap() = Some((ready_tx2, proceed_rx2));

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture2.clone();
        let ext_task2 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native2.handoff_requested().await;

        let yield_capture2 = capture2.clone();
        let yield_task2 = tokio::spawn(async move {
            native2
                .yield_if_requested(&yield_capture2, "google_meet")
                .await
        });

        // Pause after native released, arm `after_claim_commit_hook` for extension's post-handoff
        // claim, then let extension proceed to commit and cancel it mid-commit.
        ready_rx2.await.unwrap();
        let (committed_tx, committed_rx) = tokio::sync::oneshot::channel();
        let (release_commit_tx, release_commit_rx) = tokio::sync::oneshot::channel();
        *coordinator.after_claim_commit_hook.lock().unwrap() =
            Some((committed_tx, release_commit_rx));
        let _ = proceed_tx2.send(());

        committed_rx.await.unwrap();
        ext_task2.abort();
        let _ = ext_task2.await;
        let _ = release_commit_tx.send(());

        let kept2 = expect_retained(
            yield_task2.await.unwrap(),
            "native must reclaim when extension cancels after SQLite commit",
        );
        assert_eq!(count_takeovers(runtime.clone(), "s2").await, 0);
        assert!(matches!(
            coordinator.try_claim_guard(&capture2).await,
            ClaimAttempt::AlreadyHeld
        ));
        kept2
            .settle(&capture2, NoticeOutcome::Sent, "google_meet", "")
            .await;

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn extension_post_handoff_busy_retries_and_returns_ownership_to_native_when_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("handoff-post-busy.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES ('s1', 'Post-handoff transient busy'), ('s2', 'Post-handoff exhausted busy')"
                            .into(),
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
        let coordinator = NoticeCoordinator::new(runtime.clone());
        coordinator.set_enabled(true);

        let saturate_db_queue = |runtime: &RuntimeHandle| {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let blocker = runtime
                .submit(move |_| async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok(())
                })
                .unwrap();
            (entered_rx, release_tx, blocker)
        };

        // 1. Transient `ClaimAttempt::Busy` after native yields: extension retries while eligible,
        // acquires the claim, confirms takeover, and native yields cleanly.
        let capture1 = meeting.begin_recording("acct-1", "s1", None).unwrap();
        confirm_meet_call(&meeting, &capture1);
        let native1 =
            expect_native_claim(coordinator.claim_native(&capture1, meeting.as_ref()).await);
        meeting
            .link(&capture1, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let (ready_tx1, ready_rx1) = tokio::sync::oneshot::channel();
        let (proceed_tx1, proceed_rx1) = tokio::sync::oneshot::channel();
        *coordinator.after_handoff_ready_hook.lock().unwrap() = Some((ready_tx1, proceed_rx1));

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture1.clone();
        let ext_task1 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native1.handoff_requested().await;

        let yield_capture1 = capture1.clone();
        let yield_task1 = tokio::spawn(async move {
            native1
                .yield_if_requested(&yield_capture1, "google_meet")
                .await
        });

        // Wait until native durably released and woke extension, then saturate the DB queue before
        // releasing extension into its post-handoff claim.
        ready_rx1.await.unwrap();
        let (entered_rx, release_tx, blocker) = saturate_db_queue(&runtime);
        entered_rx.await.unwrap();
        let mut fillers = Vec::new();
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            fillers.push(reply);
        }
        assert!(matches!(
            runtime.submit(|_| async { Ok(()) }),
            Err(ServiceError::Busy)
        ));
        let _ = proceed_tx1.send(());

        let unblock = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            let _ = release_tx.send(());
            let _ = blocker.receive().await;
            for filler in fillers {
                let _ = filler.receive().await;
            }
        });

        assert!(
            matches!(
                yield_task1.await.unwrap(),
                NativeYieldOutcome::TakenByExtension
            ),
            "native should yield once extension succeeds after transient Busy retries"
        );
        unblock.await.unwrap();
        assert_eq!(
            ext_task1.await.unwrap().as_deref(),
            Some(MEETING_DISCLOSURE_MESSAGE)
        );
        // Existing claim remains terminal so a second sender cannot also post.
        assert_eq!(
            coordinator
                .claim_extension(&capture1, meeting.as_ref())
                .await,
            None
        );
        meeting.finish(
            &capture1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Persistent `ClaimAttempt::Busy` after native yields: extension exhausts retries and
        // returns `None`, waking native to reclaim (returning `ReclaimBusy` while the queue stays
        // full, then succeeding via `reclaim_native` once the queue drains even though the
        // extension remains linked).
        let capture2 = meeting.begin_recording("acct-1", "s2", None).unwrap();
        confirm_meet_call(&meeting, &capture2);
        let native2 =
            expect_native_claim(coordinator.claim_native(&capture2, meeting.as_ref()).await);
        meeting
            .link(&capture2, "https://meet.google.com/abc-defg-hij")
            .unwrap();

        let (ready_tx2, ready_rx2) = tokio::sync::oneshot::channel();
        let (proceed_tx2, proceed_rx2) = tokio::sync::oneshot::channel();
        *coordinator.after_handoff_ready_hook.lock().unwrap() = Some((ready_tx2, proceed_rx2));

        let ext_coordinator = coordinator.clone();
        let ext_meeting = meeting.clone();
        let ext_capture = capture2.clone();
        let ext_task2 = tokio::spawn(async move {
            ext_coordinator
                .claim_extension(&ext_capture, ext_meeting.as_ref())
                .await
        });
        native2.handoff_requested().await;

        let yield_capture2 = capture2.clone();
        let yield_task2 = tokio::spawn(async move {
            native2
                .yield_if_requested(&yield_capture2, "google_meet")
                .await
        });

        ready_rx2.await.unwrap();
        let (entered_rx, release_tx, blocker) = saturate_db_queue(&runtime);
        entered_rx.await.unwrap();
        let mut fillers = Vec::new();
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            fillers.push(reply);
        }
        let _ = proceed_tx2.send(());

        assert_eq!(ext_task2.await.unwrap(), None);
        assert!(
            matches!(yield_task2.await.unwrap(), NativeYieldOutcome::ReclaimBusy),
            "native must report ReclaimBusy (not TakenByExtension) when queue stays saturated"
        );

        let _ = release_tx.send(());
        blocker.receive().await.unwrap();
        for filler in fillers {
            filler.receive().await.unwrap();
        }

        assert!(
            meeting.extension_handles_actions(&capture2),
            "extension is still linked, so reclaim_native must recover ownership regardless"
        );
        let reclaimed = expect_native_claim(
            coordinator
                .reclaim_native(&capture2, meeting.as_ref())
                .await,
        );
        let takeovers2: i64 = runtime
            .submit(|services| async move {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM session_disclosure_deliveries WHERE session_id = 's2' AND reason = 'extension_takeover'",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(takeovers2, 0);
        reclaimed
            .settle(&capture2, NoticeOutcome::Sent, "google_meet", "")
            .await;

        runtime.shutdown().await.unwrap();
    }
}
