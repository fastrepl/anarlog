use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anlg_audio::{
    AudioProvider,
    meeting::{CaptureAuthority, CaptureEndReason, CaptureIdentity, MeetingLifecycleObserver},
};
use anlg_listener_core::{
    DegradedError, ListenerRuntime, LiveTranscriptSegment, SessionDataEvent, SessionErrorEvent,
    SessionLifecycleEvent, SessionProgressEvent, TranscriptionMode,
    actors::{RootActor, RootArgs, RootMsg, SessionParams, recorder::DELETE_ON_STOP},
};
use anlg_listener2_core::BatchFailureKind;
use anlg_storage::StorageRuntime;
use anlg_transcription_core::meeting::{MeetingAudioRouter, MeetingError, MeetingRuntime};
use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use ractor::{Actor, ActorRef};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::model::{Retention, TranscriptionError, failure};
use super::persistence::{PersistenceGroup, PersistenceLease, PersistenceRetirer};
use super::recovery::{
    CaptureTarget, Recovery, RecoveryResolver, chunk_interval, delete_transcribed,
    ensure_transcript_ready, has_inherited_recovery_audio, parse_chunk_name,
    parse_inherited_target, protected_archive_sessions, release, remove_delete_on_stop,
    resolve_chunk_target, target_marker,
};
use super::retention::{Activities, Activity, session_directory};
use super::store::{TranscriptStore, statement, string};

type SegmentChanges = BTreeMap<String, Option<Arc<LiveTranscriptSegment>>>;

pub type StartResolver =
    Arc<dyn Fn(SessionId) -> BoxFuture<'static, Result<CaptureConfig>> + Send + Sync>;

pub struct CaptureConfig {
    pub params: SessionParams,
    pub provider: String,
    pub retention: Retention,
    pub memo: String,
    pub recovery: Option<RecoveryResolver>,
    /// Why transcription can't run yet: the meeting is recorded without one, to transcribe later.
    pub setup: Option<super::config::Setup>,
    pub substituted: Option<super::config::Setup>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Loading,
    Listening,
    Finalizing,
    Failed,
}

/// Which capture channels the recorder reports working (`None` until it says either way).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Health {
    pub mic: Option<bool>,
    pub speaker: Option<bool>,
    pub unavailable: bool,
}

impl Health {
    fn is_capture_unavailable(&self) -> bool {
        self.unavailable || (self.mic == Some(false) && self.speaker == Some(false))
    }
}

#[derive(Clone)]
pub struct CaptureUpdate {
    pub session: Option<SessionId>,
    pub phase: Phase,
    pub status: Arc<str>,
    pub error: Option<ServiceError>,
    pub amplitude: (u16, u16),
    pub changes: SegmentChanges,
    pub revision: u64,
    pub health: Health,
    /// A non-channel audio error interrupted capture.
    pub audio_interrupted: bool,
    pub transcription: Transcription,
    pub degraded: Option<DegradedError>,
    pub stalled: bool,
    pub provider: Arc<str>,
    /// A saved recording whose audio stopped before the end: how far into it, in milliseconds.
    pub audio_stopped_at_ms: Option<u64>,
}

/// What the capture worker reports to the app, in the order it happened.
pub enum CaptureEvent {
    /// The status moved on, with its live segment changes and the recordings still saving.
    Changed(CaptureUpdate, Vec<SessionId>),
    /// A recording began; `setup` says why it records untranscribed, `substituted` why on-device.
    Started {
        session: SessionId,
        provider: Arc<str>,
        setup: Option<super::config::Setup>,
        substituted: Option<super::config::Setup>,
    },
    /// A recording saved, with where its audio stopped, or failed at "start", "recording" or
    /// "finalize"; `background` says a newer recording had started while it saved.
    Ended {
        session: SessionId,
        setup: Option<super::config::Setup>,
        background: bool,
        outcome: EndOutcome,
    },
}

/// Where a saved recording's audio stopped early, or the stage it failed at and why.
pub type EndOutcome = std::result::Result<Option<u64>, (&'static str, ServiceError)>;

#[derive(Clone)]
struct RepairContext {
    recovery: Recovery,
    /// Independent, cancellable repair handle for inherited targets so slow inherited batch
    /// requests never hold `recovery`, `job`, or the capture worker at Stop.
    inherited_recovery: Recovery,
    /// Without one, an incomplete transcript can't be repaired, but chunks are still released.
    resolver: Option<RecoveryResolver>,
    directory: PathBuf,
    started: u64,
    /// Older chunks below this belong to finished captures, not to a pending target.
    earliest: u64,
    /// Earlier pending captures in this note; their chunks route to their own transcripts.
    inherited: Vec<CaptureTarget>,
    /// Whether an earlier retained archive owns this session directory.
    preserve_existing_archive: bool,
    job: Arc<tokio::sync::Mutex<()>>,
}

/// Recordings started without a signed-in library still need one consistent owner.
const LOCAL_ACCOUNT: &str = "local";

/// Why Record is refused for a note whose recording is starting or listening.
pub(crate) const ALREADY_RECORDING: &str = "This note is already recording.";

/// Serializes tests that spawn `CaptureService` so `listener-core`'s process-global
/// `ractor::registry` actor names never collide under parallel `cargo test`.
#[cfg(test)]
pub(crate) static CAPTURE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPreparedCleanup {
    session: SessionId,
    transcript: Arc<str>,
    previous_marker: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepairPass {
    /// Background repair while capture is still recording; the recorder may not have flushed the
    /// chunk covering a recent incident yet.
    DuringCapture,
    /// Final repair after `SessionLifecycleEvent::Inactive` confirmed the recorder stopped and
    /// flushed all chunks it wrote.
    Finalizing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IncidentKind {
    /// Transcription/connection/fallback/stall incident where audio capture kept recording;
    /// finalizing clears once recorded chunks are repaired and no `.part` files remain.
    Transcription,
    /// Audio storage or channel/stream incident whose coverage must reach the incident timestamp.
    AudioBoundary,
    /// Recorded audio that failed to be stored: an `AudioBoundary` that an outage ending the
    /// recording doesn't waive.
    AudioStorage,
    /// Total audio-source outage (`audio_capture_unavailable` or all channels unavailable), which
    /// remains unresolved until capture resumes AND audio through the outage is repaired. One that
    /// never resumes ends the recording where the audio stopped.
    SourceOutage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RepairProgress {
    Complete,
    Pending {
        through_ms: u64,
        recovered_through_ms: u64,
        incident_observed: bool,
        repaired_since_incident: bool,
        require_boundary_coverage: bool,
        /// When an audio outage that hasn't recovered began, in capture milliseconds.
        source_outage_since: Option<u64>,
        /// How far repair must reach for audio storage failures, even once an outage ends the
        /// recording.
        storage_through_ms: u64,
        unfinalized_parts_remain: bool,
    },
}

impl RepairProgress {
    fn is_incomplete(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    fn mark_batch(&mut self) {
        if matches!(self, Self::Complete) {
            *self = Self::Pending {
                through_ms: 0,
                recovered_through_ms: 0,
                incident_observed: false,
                repaired_since_incident: false,
                require_boundary_coverage: false,
                source_outage_since: None,
                storage_through_ms: 0,
                unfinalized_parts_remain: false,
            };
        }
    }

    fn record_incident(&mut self, elapsed_ms: u64, kind: IncidentKind) {
        let require_boundary = matches!(
            kind,
            IncidentKind::AudioBoundary | IncidentKind::AudioStorage | IncidentKind::SourceOutage
        );
        let source_outage = kind == IncidentKind::SourceOutage;
        match self {
            Self::Complete => {
                *self = Self::Pending {
                    through_ms: elapsed_ms,
                    recovered_through_ms: 0,
                    incident_observed: true,
                    repaired_since_incident: false,
                    require_boundary_coverage: require_boundary,
                    source_outage_since: source_outage.then_some(elapsed_ms),
                    storage_through_ms: if kind == IncidentKind::AudioStorage {
                        elapsed_ms
                    } else {
                        0
                    },
                    unfinalized_parts_remain: false,
                };
            }
            Self::Pending {
                through_ms,
                incident_observed,
                repaired_since_incident,
                require_boundary_coverage,
                source_outage_since,
                storage_through_ms,
                ..
            } => {
                *through_ms = (*through_ms).max(elapsed_ms);
                *incident_observed = true;
                *repaired_since_incident = false;
                *require_boundary_coverage |= require_boundary;
                // Counted whatever its order: the writer can fail while flushing audio buffered
                // before the outage, after the outage was already reported.
                if kind == IncidentKind::AudioStorage {
                    *storage_through_ms = (*storage_through_ms).max(elapsed_ms);
                }
                if source_outage {
                    source_outage_since.get_or_insert(elapsed_ms);
                }
            }
        }
    }

    fn mark_source_recovered(&mut self) {
        if let Self::Pending {
            source_outage_since,
            ..
        } = self
        {
            *source_outage_since = None;
        }
    }

    /// After a finalizing pass repaired every recorded chunk, an audio outage that never recovered
    /// leaves nothing to recover unless recorded audio also failed to be stored: the capture
    /// millisecond it began.
    fn stopped_at(&self) -> Option<u64> {
        match self {
            Self::Pending {
                source_outage_since: Some(since),
                storage_through_ms,
                recovered_through_ms,
                unfinalized_parts_remain: false,
                ..
            } if recovered_through_ms >= storage_through_ms => Some(*since),
            _ => None,
        }
    }

    fn mark_unfinalized_parts(&mut self) {
        match self {
            Self::Complete => {
                *self = Self::Pending {
                    through_ms: 0,
                    recovered_through_ms: 0,
                    incident_observed: false,
                    repaired_since_incident: false,
                    require_boundary_coverage: false,
                    source_outage_since: None,
                    storage_through_ms: 0,
                    unfinalized_parts_remain: true,
                };
            }
            Self::Pending {
                unfinalized_parts_remain,
                ..
            } => {
                *unfinalized_parts_remain = true;
            }
        }
    }

    fn finish_pass(
        &mut self,
        pass: RepairPass,
        pass_recovered_through_ms: u64,
        pass_repaired_any: bool,
        batch_active: bool,
        unfinalized_parts_remain: bool,
    ) -> bool {
        if pass == RepairPass::Finalizing && unfinalized_parts_remain {
            if let Self::Pending {
                recovered_through_ms,
                repaired_since_incident,
                ..
            } = self
                && pass_repaired_any
            {
                *recovered_through_ms = (*recovered_through_ms).max(pass_recovered_through_ms);
                *repaired_since_incident = true;
            }
            self.mark_unfinalized_parts();
            return false;
        }
        let Self::Pending {
            through_ms,
            recovered_through_ms,
            incident_observed,
            repaired_since_incident,
            require_boundary_coverage,
            source_outage_since,
            unfinalized_parts_remain: parts_remain,
            ..
        } = self
        else {
            return false;
        };
        if pass_repaired_any {
            *recovered_through_ms = (*recovered_through_ms).max(pass_recovered_through_ms);
            *repaired_since_incident = true;
        }
        if pass == RepairPass::Finalizing {
            *parts_remain = false;
        }
        let resolved = match pass {
            RepairPass::DuringCapture => {
                !batch_active
                    && !unfinalized_parts_remain
                    && !*parts_remain
                    && source_outage_since.is_none()
                    && *repaired_since_incident
                    && *recovered_through_ms >= *through_ms
            }
            RepairPass::Finalizing => {
                if source_outage_since.is_some() {
                    false
                } else if *require_boundary_coverage {
                    *repaired_since_incident && *recovered_through_ms >= *through_ms
                } else if *incident_observed {
                    *repaired_since_incident
                } else {
                    true
                }
            }
        };
        if resolved {
            *self = Self::Complete;
            true
        } else {
            false
        }
    }
}

/// How a capture is transcribed: audio-only from its start when transcription needs setup,
/// otherwise as the listener's Active events say.
#[derive(Clone, Debug)]
pub enum Transcription {
    AwaitingListener,
    Live,
    /// Chosen, or fallen back to from live, with why live degraded.
    Batch {
        by_choice: bool,
        degraded: Option<DegradedError>,
    },
    /// `lost` is when its audio stopped and never came back, in capture milliseconds.
    AudioOnly {
        setup: super::config::Setup,
        lost: Option<u64>,
    },
}

impl Transcription {
    fn setup(&self) -> Option<super::config::Setup> {
        match self {
            Self::AudioOnly { setup, .. } => Some(*setup),
            _ => None,
        }
    }

    fn batch(&self) -> bool {
        matches!(self, Self::Batch { .. })
    }
}

/// What the listener reports: the requested and current mode with why live degraded, or the
/// capture millisecond the audio source went away (`None` once it is back).
enum Listener {
    Mode(TranscriptionMode, TranscriptionMode, Option<DegradedError>),
    Source(Option<u64>),
}

struct ActiveCapture {
    session: SessionId,
    capture: CaptureIdentity,
    transcript: Arc<str>,
    persistence: PersistenceLease,
    activity: Activity,
    repair: RepairContext,
    retention: Retention,
    provider: Arc<str>,
    status: Arc<str>,
    error: Option<ServiceError>,
    amplitude: (u16, u16),
    last_activity: Instant,
    last_final: Instant,
    audible: Instant,
    capture_start: Instant,
    live_at: Option<Instant>,
    first_final_at: Option<Instant>,
    stopped_at: Option<Instant>,
    repair_progress: RepairProgress,
    health: Health,
    audio_interrupted: bool,
    transcription: Transcription,
    _app_nap: crate::platform::app_nap::Guard,
}

impl ActiveCapture {
    #[allow(clippy::too_many_arguments)]
    fn new(
        session: SessionId,
        capture: CaptureIdentity,
        transcript: Arc<str>,
        persistence: PersistenceLease,
        activity: Activity,
        repair: RepairContext,
        retention: Retention,
        provider: Arc<str>,
    ) -> Self {
        let now = Instant::now();
        Self {
            session,
            capture,
            transcript,
            persistence,
            activity,
            repair,
            retention,
            provider,
            status: "Preparing recording…".into(),
            error: None,
            amplitude: (0, 0),
            last_activity: now,
            last_final: now,
            audible: now,
            capture_start: now,
            live_at: None,
            first_final_at: None,
            stopped_at: None,
            repair_progress: RepairProgress::Complete,
            health: Health::default(),
            audio_interrupted: false,
            transcription: Transcription::AwaitingListener,
            _app_nap: crate::platform::app_nap::Guard::begin("Recording a meeting"),
        }
    }

    fn matches(&self, session_id: &str, capture_id: Option<&str>) -> bool {
        self.session.0.as_ref() == session_id
            && capture_id == Some(self.capture.capture_id.as_str())
    }

    fn matches_session(&self, session_id: &str) -> bool {
        self.session.0.as_ref() == session_id
    }

    fn record_incident(&mut self, kind: IncidentKind) {
        let elapsed = self.capture_start.elapsed().as_millis() as u64;
        // A recording made without transcription has no transcript to repair, only where its
        // audio stopped.
        if self.transcription.setup().is_some() {
            if kind == IncidentKind::SourceOutage {
                self.on_listener_mode(Listener::Source(Some(elapsed)));
            }
            return;
        }
        self.repair_progress.record_incident(elapsed, kind);
        self.repair.recovery.incident();
    }

    /// Folds a listener audio or connection error into this capture.
    fn apply_listener_error(&mut self, error: &str, audio: bool) {
        let mut health = self.health;
        if audio && let Some(lost) = update_health(&mut health, error) {
            self.health = health;
            // A lost channel stays a recovery incident; only its display is a warning.
            if lost {
                let kind = if health.is_capture_unavailable() {
                    IncidentKind::SourceOutage
                } else {
                    IncidentKind::AudioBoundary
                };
                self.record_incident(kind);
            } else if !health.is_capture_unavailable() {
                self.repair_progress.mark_source_recovered();
                self.on_listener_mode(Listener::Source(None));
            }
            return;
        }
        let storage_failed = audio && error.starts_with("audio_storage_");
        self.audio_interrupted |= audio && !storage_failed;
        self.error = Some(failure(error));
        let kind = if storage_failed {
            IncidentKind::AudioStorage
        } else if audio {
            IncidentKind::AudioBoundary
        } else {
            IncidentKind::Transcription
        };
        self.record_incident(kind);
    }

    fn finish_snapshot(&self) -> FinishSnapshot {
        FinishSnapshot {
            capture_id: self.capture.capture_id.clone(),
            retirer: self.persistence.retirer(),
            transcript: self.transcript.clone(),
            retained: self.retention != Retention::Never,
            duration_seconds: self.capture_start.elapsed().as_secs(),
            provider: self.provider.clone(),
            transcription: self.transcription.clone(),
            stopped_at: self.stopped_at.unwrap_or_else(Instant::now),
            first_transcript_latency: self
                .live_at
                .zip(self.first_final_at)
                .and_then(|(live, first)| first.checked_duration_since(live)),
            repair: self.repair.clone(),
            audio_locks: self.activity.session_audio_locks(),
        }
    }

    fn apply_active_event(
        &mut self,
        requested: TranscriptionMode,
        current: TranscriptionMode,
        error: Option<DegradedError>,
        update_status: bool,
    ) {
        if update_status {
            self.status = "Listening…".into();
        }
        self.on_listener_mode(Listener::Mode(requested, current, error.clone()));
        if let Some(error) = error {
            self.error = Some(failure(format!("{error:?}")));
            self.record_incident(IncidentKind::Transcription);
        }
    }

    /// The one place the transcription changes. Audio-only keeps its mode, and its first audio
    /// loss until the audio returns; a mode the listener never reports changes nothing.
    fn on_listener_mode(&mut self, signal: Listener) {
        use Listener::{Mode, Source};
        use TranscriptionMode::{Batch, Live};
        self.transcription = match (&mut self.transcription, signal) {
            (Transcription::AudioOnly { lost, .. }, Source(at)) => {
                *lost = at.and(*lost).or(at);
                return;
            }
            (_, Source(_)) | (Transcription::AudioOnly { .. }, Mode(..)) => return,
            (_, Mode(Live, Live, None)) => Transcription::Live,
            (_, Mode(requested, Batch, degraded)) => {
                self.repair_progress.mark_batch();
                Transcription::Batch {
                    by_choice: requested == Batch,
                    degraded,
                }
            }
            (_, Mode(requested, current, _)) => {
                tracing::warn!(?requested, ?current, "ignored an impossible listener mode");
                return;
            }
        };
    }
}

struct FinishSnapshot {
    capture_id: String,
    retirer: PersistenceRetirer,
    transcript: Arc<str>,
    retained: bool,
    duration_seconds: u64,
    provider: Arc<str>,
    transcription: Transcription,
    stopped_at: Instant,
    first_transcript_latency: Option<Duration>,
    repair: RepairContext,
    audio_locks: super::retention::SessionAudioLocks,
}

enum IdleState {
    Ready {
        error: Option<ServiceError>,
    },
    Saved {
        session: SessionId,
        status: Arc<str>,
        audio_stopped_at_ms: Option<u64>,
    },
    Failed {
        session: Option<SessionId>,
        status: Arc<str>,
        error: ServiceError,
    },
}

impl IdleState {
    fn session(&self) -> Option<SessionId> {
        match self {
            Self::Ready { .. } => None,
            Self::Saved { session, .. } => Some(session.clone()),
            Self::Failed { session, .. } => session.clone(),
        }
    }

    fn status(&self) -> Arc<str> {
        match self {
            Self::Ready { .. } => "Ready".into(),
            Self::Saved { status, .. } | Self::Failed { status, .. } => status.clone(),
        }
    }
}

enum Lifecycle {
    Idle(IdleState),
    Preparing {
        session: SessionId,
        status: Arc<str>,
    },
    Starting(ActiveCapture),
    Listening(ActiveCapture),
    Finalizing(ActiveCapture),
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::Idle(IdleState::Ready { error: None })
    }
}

impl Lifecycle {
    fn phase(&self) -> Phase {
        match self {
            Self::Idle(IdleState::Ready { .. } | IdleState::Saved { .. }) => Phase::Idle,
            Self::Idle(IdleState::Failed { .. }) => Phase::Failed,
            Self::Preparing { .. } | Self::Starting(_) => Phase::Loading,
            Self::Listening(_) => Phase::Listening,
            Self::Finalizing(_) => Phase::Finalizing,
        }
    }

    fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle(_))
    }

    fn is_active_session(&self, session: &SessionId) -> bool {
        match self {
            Self::Idle(_) => false,
            Self::Preparing { session: s, .. } => s == session,
            Self::Starting(active) | Self::Listening(active) | Self::Finalizing(active) => {
                &active.session == session
            }
        }
    }

    fn is_active_transcript(&self, transcript: &Arc<str>) -> bool {
        self.active()
            .is_some_and(|active| &active.transcript == transcript)
    }

    fn is_capturing_transcript(&self, transcript: &Arc<str>) -> bool {
        match self {
            Self::Starting(active) | Self::Listening(active) => &active.transcript == transcript,
            Self::Idle(_) | Self::Preparing { .. } | Self::Finalizing(_) => false,
        }
    }

    fn active(&self) -> Option<&ActiveCapture> {
        match self {
            Self::Starting(active) | Self::Listening(active) | Self::Finalizing(active) => {
                Some(active)
            }
            Self::Idle(_) | Self::Preparing { .. } => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveCapture> {
        match self {
            Self::Starting(active) | Self::Listening(active) | Self::Finalizing(active) => {
                Some(active)
            }
            Self::Idle(_) | Self::Preparing { .. } => None,
        }
    }

    fn is_stalled(&self) -> bool {
        let Self::Listening(active) = self else {
            return false;
        };
        active.transcription.setup().is_none()
            && active.audible.elapsed() < Duration::from_secs(45)
            && (active.last_activity.elapsed() > Duration::from_secs(45)
                || active.last_final.elapsed() > Duration::from_secs(90))
    }

    fn detach_starting_for_cleanup(&mut self, session: &SessionId) -> Option<ActiveCapture> {
        let matches = matches!(self, Self::Starting(active) if &active.session == session);
        if !matches {
            return None;
        }
        let Self::Starting(active) = std::mem::take(self) else {
            unreachable!();
        };
        *self = Self::Preparing {
            session: active.session.clone(),
            status: "Recording could not start.".into(),
        };
        Some(active)
    }
}

/// How a recording that was still saving when a newer one started ended.
#[derive(Clone)]
pub struct SavedInBackground {
    pub session: SessionId,
    pub error: Option<ServiceError>,
}

/// Where one capture is. The slot holds the one in front, from Starting to Finalizing; an earlier
/// one that keeps saving after a newer recording started sits in `finishing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Starting,
    Listening,
    Finalizing,
    SavingInBackground,
}

/// What happens to one capture: listener events, a newer recording's start, and its save.
enum Event {
    Active {
        requested_transcription_mode: TranscriptionMode,
        current_transcription_mode: TranscriptionMode,
        error: Option<DegradedError>,
    },
    Finalizing,
    /// The listener ended, so saving begins.
    Inactive,
    NewerStart,
    /// Saving ended with its status and where the audio stopped, or why it failed.
    Finished(Result<(Arc<str>, Option<u64>)>),
    Failed(ServiceError),
}

/// What the caller does after [`State::on`]. It is moved once, straight out of the lock, so
/// boxing the capture would only add indirection.
#[allow(clippy::large_enum_variant)]
enum Effect {
    /// The capture still records, so the recorder stops.
    Stop,
    /// Saving begins from this snapshot.
    Finish(FinishSnapshot),
    /// The capture left the state; its leases go when the caller drops it.
    Ended(ActiveCapture),
}

#[derive(Default)]
struct State {
    lifecycle: Lifecycle,
    /// Earlier recordings that keep saving after a newer one started.
    finishing: Vec<ActiveCapture>,
    /// How those ended, newest last, so a quit that waited on them finds each note's last
    /// failure. Past 16 only those failures stay.
    ended: VecDeque<SavedInBackground>,
    #[cfg(test)]
    reported: usize,
    revision: u64,
    events: Option<futures::channel::mpsc::UnboundedSender<CaptureEvent>>,
    reports: Option<futures::channel::mpsc::UnboundedReceiver<CaptureEvent>>,
    persistence_group: Option<PersistenceGroup>,
    pending_prepared_cleanups: Vec<PendingPreparedCleanup>,
    prepared_cleanup_task_running: bool,
    #[cfg(test)]
    post_prepare_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_root_start_hook: Option<Box<dyn FnOnce() + Send>>,
    /// Stops finishing right after the recovery chunks are released, as an app exit would.
    #[cfg(test)]
    exit_after_release: bool,
    /// Holds the next finish until released, as a slow save would.
    #[cfg(test)]
    finish_gate: Option<oneshot::Receiver<()>>,
}

impl State {
    fn capture(&self, capture_id: &str) -> Option<&ActiveCapture> {
        self.lifecycle
            .active()
            .into_iter()
            .chain(&self.finishing)
            .find(|active| active.capture.capture_id == capture_id)
    }

    fn capture_mut(&mut self, capture_id: &str) -> Option<&mut ActiveCapture> {
        self.lifecycle
            .active_mut()
            .into_iter()
            .chain(&mut self.finishing)
            .find(|active| active.capture.capture_id == capture_id)
    }

    fn session_capture_mut(&mut self, session_id: &str) -> Option<&mut ActiveCapture> {
        self.lifecycle
            .active_mut()
            .into_iter()
            .chain(&mut self.finishing)
            .find(|active| active.matches_session(session_id))
    }

    fn is_active(&self, session: &SessionId) -> bool {
        self.lifecycle.is_active_session(session)
            || self
                .finishing
                .iter()
                .any(|active| &active.session == session)
    }

    /// Each note's last background save that failed, oldest first; a later save of the note
    /// clears it.
    fn failures(&self) -> impl DoubleEndedIterator<Item = &SavedInBackground> {
        self.ended
            .iter()
            .enumerate()
            .filter(|(index, saved)| {
                saved.error.is_some()
                    && !self
                        .ended
                        .range(index + 1..)
                        .any(|later| later.session == saved.session)
            })
            .map(|(_, saved)| saved)
    }

    fn stage(&self, capture_id: &str) -> Option<Stage> {
        let this = |active: &ActiveCapture| active.capture.capture_id == capture_id;
        match &self.lifecycle {
            Lifecycle::Starting(active) if this(active) => Some(Stage::Starting),
            Lifecycle::Listening(active) if this(active) => Some(Stage::Listening),
            Lifecycle::Finalizing(active) if this(active) => Some(Stage::Finalizing),
            _ => self
                .finishing
                .iter()
                .any(this)
                .then_some(Stage::SavingInBackground),
        }
    }

    /// Claims the slot for a recording in `session`. A note that already records, or still saves
    /// (Busy), is refused before anything moves.
    fn claim(&mut self, session: &SessionId) -> Result<()> {
        if self.lifecycle.is_active_session(session) && self.lifecycle.phase() != Phase::Finalizing
        {
            return Err(failure(ALREADY_RECORDING));
        }
        if self.is_active(session) {
            return Err(ServiceError::Busy);
        }
        // Saving the last recording can outlast the gap to the next meeting, so it carries on in
        // the background instead of holding up the new recording.
        if let Some(capture_id) = self
            .lifecycle
            .active()
            .map(|active| active.capture.capture_id.clone())
        {
            self.on(&capture_id, Event::NewerStart);
        }
        if self.lifecycle.is_busy() {
            return Err(ServiceError::Busy);
        }
        self.lifecycle = Lifecycle::Preparing {
            session: session.clone(),
            status: "Preparing recording…".into(),
        };
        self.changed(Default::default());
        Ok(())
    }

    /// Fails `session`'s start if it is still the one starting, handing back its capture.
    fn fail_start(&mut self, session: &SessionId, error: ServiceError) -> Option<ActiveCapture> {
        let aborted = match std::mem::take(&mut self.lifecycle) {
            Lifecycle::Preparing { session: s, .. } if &s == session => None,
            Lifecycle::Starting(active) if &active.session == session => Some(active),
            lifecycle => {
                self.lifecycle = lifecycle;
                return None;
            }
        };
        self.lifecycle = Lifecycle::Idle(IdleState::Failed {
            session: Some(session.clone()),
            status: "Recording could not start.".into(),
            error: error.clone(),
        });
        self.changed(Default::default());
        self.report(CaptureEvent::Ended {
            session: session.clone(),
            setup: aborted.as_ref().and_then(|a| a.transcription.setup()),
            background: false,
            outcome: Err(("start", error)),
        });
        aborted
    }

    /// Moves the status on and reports it with the live segments that changed.
    fn changed(&mut self, changes: SegmentChanges) {
        self.revision += 1;
        self.report_status(changes);
    }

    fn report_status(&mut self, changes: SegmentChanges) {
        let saving = self.finishing.iter().map(|active| active.session.clone());
        let saving = saving.collect();
        self.report(CaptureEvent::Changed(self.update(changes), saving));
    }

    fn report(&self, event: CaptureEvent) {
        if let Some(events) = &self.events {
            let _ = events.unbounded_send(event);
        }
    }

    /// Moves the status on past `active`, which ended, and reports how.
    fn report_end(&mut self, active: &ActiveCapture, background: bool, outcome: EndOutcome) {
        self.changed(Default::default());
        self.report(CaptureEvent::Ended {
            session: active.session.clone(),
            setup: active.transcription.setup(),
            background,
            outcome,
        });
    }

    /// The one place a capture changes stage. An event for a capture that already ended, or one
    /// its stage doesn't take, is logged and changes nothing.
    fn on(&mut self, capture_id: &str, event: Event) -> Option<Effect> {
        let Some(stage) = self.stage(capture_id) else {
            tracing::debug!(capture_id, "ignored an event for an ended capture");
            return None;
        };
        match (stage, event) {
            (
                Stage::Starting | Stage::Listening,
                Event::Active {
                    requested_transcription_mode,
                    current_transcription_mode,
                    error,
                },
            ) => {
                let mut active = self.take_front();
                if stage == Stage::Starting {
                    active.live_at.get_or_insert_with(Instant::now);
                }
                active.apply_active_event(
                    requested_transcription_mode,
                    current_transcription_mode,
                    error,
                    true,
                );
                self.lifecycle = Lifecycle::Listening(active);
                self.changed(Default::default());
            }
            (
                Stage::Finalizing | Stage::SavingInBackground,
                Event::Active {
                    requested_transcription_mode,
                    current_transcription_mode,
                    error,
                },
            ) => {
                self.capture_mut(capture_id)?.apply_active_event(
                    requested_transcription_mode,
                    current_transcription_mode,
                    error,
                    false,
                );
                if stage == Stage::Finalizing {
                    self.changed(Default::default());
                }
            }
            (Stage::Starting | Stage::Listening, Event::Finalizing) => {
                let mut active = self.take_front();
                active.status = "Finalizing transcript…".into();
                active.stopped_at = Some(Instant::now());
                self.lifecycle = Lifecycle::Finalizing(active);
                self.changed(Default::default());
            }
            (Stage::Starting | Stage::Listening, Event::Inactive) => {
                let active = self.take_front();
                let snapshot = active.finish_snapshot();
                self.lifecycle = Lifecycle::Finalizing(active);
                self.report_status(Default::default());
                return Some(Effect::Finish(snapshot));
            }
            (Stage::Finalizing | Stage::SavingInBackground, Event::Inactive) => {
                return Some(Effect::Finish(self.capture(capture_id)?.finish_snapshot()));
            }
            (Stage::Finalizing, Event::NewerStart) => {
                let active = self.take_front();
                self.finishing.push(active);
            }
            (Stage::Finalizing, Event::Finished(Ok((status, audio_stopped_at_ms)))) => {
                let active = self.take_front();
                self.lifecycle = Lifecycle::Idle(IdleState::Saved {
                    session: active.session.clone(),
                    status,
                    audio_stopped_at_ms,
                });
                self.report_end(&active, false, Ok(audio_stopped_at_ms));
                return Some(Effect::Ended(active));
            }
            (
                Stage::Starting | Stage::Listening | Stage::Finalizing,
                Event::Finished(Err(error)),
            ) => {
                let active = self.take_front();
                self.lifecycle = Lifecycle::Idle(IdleState::Failed {
                    session: Some(active.session.clone()),
                    status: active.status.clone(),
                    error: error.clone(),
                });
                // Finalizing that nobody asked for means the recorder ended where it was.
                let at = match (stage, active.live_at, active.stopped_at) {
                    (Stage::Starting, ..) | (Stage::Finalizing, None, None) => "start",
                    (Stage::Listening, ..) | (Stage::Finalizing, _, None) => "recording",
                    _ => "finalize",
                };
                self.report_end(&active, false, Err((at, error)));
                return Some(Effect::Ended(active));
            }
            (Stage::SavingInBackground, Event::Finished(outcome)) => {
                let index = self
                    .finishing
                    .iter()
                    .position(|active| active.capture.capture_id == capture_id)?;
                let active = self.finishing.remove(index);
                let outcome = outcome.map(|(_, audio_stopped_at_ms)| audio_stopped_at_ms);
                self.ended.push_back(SavedInBackground {
                    session: active.session.clone(),
                    error: outcome.as_ref().err().cloned(),
                });
                if self.ended.len() > 16 {
                    let failures: Vec<_> = self.failures().cloned().collect();
                    let skip = failures.len().saturating_sub(16);
                    self.ended = failures.into_iter().skip(skip).collect();
                }
                self.report_end(&active, true, outcome.map_err(|error| ("finalize", error)));
                return Some(Effect::Ended(active));
            }
            (stage, Event::Failed(error)) => {
                let active = self.capture_mut(capture_id)?;
                active.error = Some(error);
                active.record_incident(IncidentKind::Transcription);
                self.changed(Default::default());
                return matches!(stage, Stage::Starting | Stage::Listening).then_some(Effect::Stop);
            }
            (Stage::Starting | Stage::Listening, Event::NewerStart | Event::Finished(Ok(_)))
            | (Stage::Finalizing | Stage::SavingInBackground, Event::Finalizing)
            | (Stage::SavingInBackground, Event::NewerStart) => {
                tracing::debug!(?stage, "ignored a capture event its stage doesn't take");
            }
        }
        None
    }

    /// The status now, with `changes` to the live segments.
    fn update(&self, changes: SegmentChanges) -> CaptureUpdate {
        let stalled = self.lifecycle.is_stalled();
        let (session, status, error, audio_stopped_at_ms) = match &self.lifecycle {
            Lifecycle::Idle(IdleState::Ready { error }) => {
                (None, "Ready".into(), error.clone(), None)
            }
            Lifecycle::Idle(IdleState::Saved {
                session,
                status,
                audio_stopped_at_ms: stopped,
            }) => (Some(session.clone()), status.clone(), None, *stopped),
            Lifecycle::Idle(IdleState::Failed {
                session,
                status,
                error,
            }) => (session.clone(), status.clone(), Some(error.clone()), None),
            Lifecycle::Preparing { session, status } => {
                (Some(session.clone()), status.clone(), None, None)
            }
            Lifecycle::Starting(active)
            | Lifecycle::Listening(active)
            | Lifecycle::Finalizing(active) => {
                let persistence_error = active.persistence.error.borrow().clone();
                return CaptureUpdate {
                    session: Some(active.session.clone()),
                    phase: self.lifecycle.phase(),
                    status: active.status.clone(),
                    error: persistence_error
                        .or_else(|| active.error.clone())
                        .or_else(|| {
                            stalled.then(|| {
                                failure("Transcription has stalled; audio recovery is required.")
                            })
                        }),
                    amplitude: active.amplitude,
                    changes,
                    revision: self.revision,
                    health: active.health,
                    audio_interrupted: active.audio_interrupted,
                    transcription: active.transcription.clone(),
                    degraded: match &active.transcription {
                        Transcription::Batch { degraded, .. } => degraded.clone(),
                        _ => None,
                    },
                    stalled,
                    provider: active.provider.clone(),
                    audio_stopped_at_ms: None,
                };
            }
        };
        CaptureUpdate {
            session,
            phase: self.lifecycle.phase(),
            status,
            error,
            amplitude: (0, 0),
            changes,
            revision: self.revision,
            health: Health::default(),
            audio_interrupted: false,
            transcription: Transcription::AwaitingListener,
            degraded: None,
            stalled: false,
            provider: "".into(),
            audio_stopped_at_ms,
        }
    }

    /// Takes the capture out of the slot, where [`Self::stage`] found it.
    fn take_front(&mut self) -> ActiveCapture {
        match std::mem::take(&mut self.lifecycle) {
            Lifecycle::Starting(active)
            | Lifecycle::Listening(active)
            | Lifecycle::Finalizing(active) => active,
            Lifecycle::Idle(_) | Lifecycle::Preparing { .. } => {
                unreachable!("the slot holds no capture")
            }
        }
    }
}

struct Adapter {
    runtime: Option<RuntimeHandle>,
    storage: Arc<dyn StorageRuntime>,
    state: Arc<Mutex<State>>,
    meeting_runtime: Arc<MeetingRuntime>,
    meeting_router: Arc<MeetingAudioRouter>,
    events: mpsc::Sender<(SessionLifecycleEvent, Option<String>)>,
    overload: tokio::sync::Notify,
}

impl StorageRuntime for Adapter {
    fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
        self.storage.global_base()
    }
    fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
        self.storage.vault_base()
    }
}

impl ListenerRuntime for Adapter {
    fn capture_is_current(&self, capture_id: &str) -> bool {
        self.meeting_runtime
            .active()
            .is_some_and(|active| active.identity.capture_id == capture_id)
    }

    fn protected_audio_sessions(&self) -> std::io::Result<HashSet<String>> {
        let Some(runtime) = self.runtime.clone() else {
            return Ok(HashSet::new());
        };
        tokio::runtime::Handle::current()
            .block_on(protected_archive_sessions(&runtime))
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    fn emit_lifecycle(&self, event: SessionLifecycleEvent) {
        self.emit_capture_lifecycle(event, None);
    }

    fn emit_capture_lifecycle(&self, event: SessionLifecycleEvent, capture_id: Option<&str>) {
        match &event {
            SessionLifecycleEvent::Finalizing { .. } => {
                // The recording stopped: nothing may act for it any more, even while it finalizes.
                finish_recorded(
                    &self.meeting_router,
                    capture_id,
                    CaptureEndReason::UserStopped,
                );
            }
            SessionLifecycleEvent::Inactive { error, .. } => {
                finish_recorded(
                    &self.meeting_router,
                    capture_id,
                    if error.is_some() {
                        CaptureEndReason::CaptureFailed
                    } else {
                        CaptureEndReason::UserStopped
                    },
                );
            }
            SessionLifecycleEvent::Active { session_id, .. } => {
                // Final words can land before the worker takes this event off the queue, so the
                // capture counts as live from here.
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Lifecycle::Starting(active) = &mut state.lifecycle
                    && active.matches(session_id, capture_id)
                {
                    active.live_at.get_or_insert_with(Instant::now);
                }
            }
        }
        if self
            .events
            .try_send((event, capture_id.map(str::to_owned)))
            .is_err()
        {
            self.fail_capture(
                capture_id,
                failure("Capture lifecycle queue failed; recording is stopping for recovery."),
            );
        }
    }

    fn emit_progress(&self, event: SessionProgressEvent) {
        if let SessionProgressEvent::Connected { session_id, .. } = &event
            && let Some(capture) = self.meeting_runtime.active_for_session(session_id)
        {
            let _ = self.meeting_runtime.transcription_connected(&capture);
        }
        let (session, status) = match event {
            SessionProgressEvent::AudioInitializing { session_id } => {
                (session_id, "Initializing audio")
            }
            SessionProgressEvent::AudioReady { session_id, .. } => (session_id, "Audio ready"),
            SessionProgressEvent::Connecting { session_id } => (session_id, "Connecting"),
            SessionProgressEvent::Connected { session_id, .. } => (session_id, "Listening…"),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if matches!(
            &state.lifecycle,
            Lifecycle::Starting(active) | Lifecycle::Listening(active)
                if active.matches_session(&session)
        ) && let Some(active) = state.lifecycle.active_mut()
        {
            active.status = status.into();
            state.changed(Default::default());
        }
    }

    fn emit_error(&self, event: SessionErrorEvent) {
        let (session, error, audio) = match event {
            SessionErrorEvent::AudioError { error, .. } if error == "audio_deletion_completed" => {
                return;
            }
            SessionErrorEvent::AudioError {
                session_id, error, ..
            } => (session_id, error, true),
            SessionErrorEvent::ConnectionError { session_id, error } => (session_id, error, false),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(active) = state.session_capture_mut(&session) {
            active.apply_listener_error(&error, audio);
            state.changed(Default::default());
            return;
        }
        if audio && update_health(&mut Health::default(), &error).is_some() {
            return;
        }
        if let Lifecycle::Idle(IdleState::Ready { error: slot }) = &mut state.lifecycle {
            *slot = Some(failure(error));
            state.changed(Default::default());
        }
    }

    fn emit_data(&self, event: SessionDataEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match event {
            SessionDataEvent::AudioAmplitude {
                session_id,
                mic,
                speaker,
            } => {
                if let Some(active) = state.lifecycle.active_mut()
                    && active.matches_session(&session_id)
                {
                    active.amplitude = (mic, speaker);
                    if mic > 100 || speaker > 100 {
                        active.audible = Instant::now();
                    }
                    state.report_status(Default::default());
                }
            }
            SessionDataEvent::TranscriptDelta { session_id, delta } => {
                let Some(active) = state.session_capture_mut(&session_id) else {
                    return;
                };
                active.last_activity = Instant::now();
                if delta
                    .new_words
                    .iter()
                    .any(|word| word.state == anlg_transcript::WordState::Final)
                {
                    let now = Instant::now();
                    active.last_final = now;
                    active.first_final_at.get_or_insert(now);
                }
                let capture_id = active.capture.capture_id.clone();
                let persistence = active.persistence.handle();
                drop(state);
                if let Err(error) = persistence.try_push(*delta) {
                    self.fail_capture(
                        Some(&capture_id),
                        failure(format!(
                            "Transcript admission failed ({error}); recording is stopping. Recovery remains pending."
                        )),
                    );
                }
            }
            SessionDataEvent::TranscriptSegmentDelta { session_id, delta } => {
                if !state
                    .lifecycle
                    .active()
                    .is_some_and(|active| active.matches_session(&session_id))
                {
                    return;
                }
                let removed = delta.removed_ids.into_iter().map(|id| (id, None));
                let upserts = delta.upserts.into_iter();
                let upserts = upserts.map(|segment| (segment.id.clone(), Some(Arc::new(segment))));
                state.changed(removed.chain(upserts).collect());
            }
            SessionDataEvent::MicDropouts { session_id, .. } => {
                if let Some(active) = state.session_capture_mut(&session_id) {
                    active.error = Some(failure(
                        "Microphone dropouts detected; transcript may be incomplete.",
                    ));
                    active.record_incident(IncidentKind::Transcription);
                    state.changed(Default::default());
                }
            }
            SessionDataEvent::MicMuted { .. } | SessionDataEvent::MicIsolated { .. } => {}
        }
    }
}

/// The listener reports channel health on the audio error channel; shipping folds these into
/// `captureHealth` (`updateCaptureHealth`) instead of treating them as errors. Returns whether
/// the signal reports a lost channel, or `None` for anything else.
fn update_health(health: &mut Health, error: &str) -> Option<bool> {
    match error {
        "audio_capture_ready" => health.unavailable = false,
        "audio_capture_unavailable" => {
            health.unavailable = true;
            return Some(true);
        }
        "audio_mic_ready" => health.mic = Some(true),
        "audio_speaker_ready" => health.speaker = Some(true),
        _ if error.starts_with("audio_mic_unavailable:") => {
            health.mic = Some(false);
            return Some(true);
        }
        _ if error.starts_with("audio_speaker_unavailable:") => {
            health.speaker = Some(false);
            return Some(true);
        }
        _ => return None,
    }
    Some(false)
}

impl Adapter {
    /// Fails one capture and stops it if it is still recording. A capture that already stopped,
    /// including one still saving after a newer recording started, only keeps the error, so it
    /// can never stop the newer recording. A failure that names no capture can't say which
    /// recording it belongs to, so it is kept for recovery but stops nothing.
    fn fail_capture(&self, capture_id: Option<&str>, error: ServiceError) {
        let Some(capture_id) = capture_id else {
            return self.fail(error);
        };
        let effect = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .on(capture_id, Event::Failed(error));
        if matches!(effect, Some(Effect::Stop)) {
            self.overload.notify_one();
        }
    }

    fn fail(&self, error: ServiceError) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match &state.lifecycle {
            Lifecycle::Starting(active)
            | Lifecycle::Listening(active)
            | Lifecycle::Finalizing(active) => {
                let capture_id = active.capture.capture_id.clone();
                state.on(&capture_id, Event::Failed(error));
            }
            Lifecycle::Preparing { session, .. } => {
                let session = session.clone();
                state.fail_start(&session, error);
            }
            Lifecycle::Idle(idle) => {
                let session = idle.session();
                let status = idle.status();
                state.lifecycle = Lifecycle::Idle(IdleState::Failed {
                    session,
                    status,
                    error,
                });
                state.changed(Default::default());
            }
        }
    }
}

fn finish_recorded(
    router: &MeetingAudioRouter,
    capture_id: Option<&str>,
    reason: CaptureEndReason,
) {
    let Some(capture_id) = capture_id else {
        return;
    };
    let capture = router
        .runtime()
        .active()
        .map(|active| active.identity)
        .filter(|identity| identity.capture_id == capture_id);
    if let Some(capture) = capture {
        router.finish_capture(&capture, reason);
    }
}

#[cfg(test)]
mod callback_tests {
    use super::*;

    struct Storage;
    impl StorageRuntime for Storage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(PathBuf::new())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(PathBuf::new())
        }
    }

    fn test_meeting() -> (Arc<MeetingRuntime>, Arc<MeetingAudioRouter>) {
        let runtime = MeetingRuntime::new(PathBuf::from("/nonexistent"));
        let audio: Arc<dyn AudioProvider> = Arc::new(anlg_audio_mock::MockAudio::new(0));
        let router = MeetingAudioRouter::new(audio, runtime.clone());
        (runtime, router)
    }

    fn sync_listening_state(
        session: SessionId,
        capture_id: &str,
        activities: &Activities,
    ) -> State {
        let capture = CaptureIdentity {
            account_id: LOCAL_ACCOUNT.into(),
            session_id: session.0.to_string(),
            capture_id: capture_id.into(),
        };
        let repair = RepairContext {
            recovery: Recovery::default(),
            inherited_recovery: Recovery::default(),
            resolver: None,
            directory: PathBuf::new(),
            started: 0,
            earliest: 0,
            inherited: Vec::new(),
            preserve_existing_archive: false,
            job: Arc::new(tokio::sync::Mutex::new(())),
        };
        let active = ActiveCapture::new(
            session.clone(),
            capture,
            "fixture-transcript".into(),
            PersistenceLease::test_detached(),
            activities.acquire(session).unwrap(),
            repair,
            Retention::Forever,
            "fixture".into(),
        );
        State {
            lifecycle: Lifecycle::Listening(active),
            ..State::default()
        }
    }

    async fn prepare_listening_state(
        runtime: &RuntimeHandle,
        session: &SessionId,
        directory: PathBuf,
        capture_id: &str,
        activities: &Activities,
        incomplete: bool,
        revision: u64,
    ) -> Arc<Mutex<State>> {
        let insert_id = session.0.to_string();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT OR IGNORE INTO sessions (id, title) VALUES (?, 'Fixture')".into(),
                        vec![json!(insert_id)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        let config = CaptureConfig {
            params: SessionParams {
                session_id: session.0.to_string(),
                retain_audio: Some(true),
                languages: Vec::new(),
                onboarding: false,
                transcription_mode: TranscriptionMode::Live,
                model: "fixture".into(),
                base_url: String::new(),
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
            retention: Retention::Forever,
            memo: String::new(),
            recovery: None,
            setup: None,
            substituted: None,
        };
        let prepared = prepare(runtime, session, transcript.clone(), &config, 0)
            .await
            .unwrap();
        let group = PersistenceGroup::default();
        let persistence = group.transcript(runtime, transcript.clone()).await.unwrap();
        let capture = CaptureIdentity {
            account_id: LOCAL_ACCOUNT.into(),
            session_id: session.0.to_string(),
            capture_id: capture_id.into(),
        };
        let repair = RepairContext {
            recovery: Recovery::default(),
            inherited_recovery: Recovery::default(),
            resolver: None,
            directory,
            started: prepared.started,
            earliest: prepared.started,
            inherited: prepared.inherited,
            preserve_existing_archive: prepared.preserve_existing_archive,
            job: Arc::new(tokio::sync::Mutex::new(())),
        };
        let mut active = ActiveCapture::new(
            session.clone(),
            capture,
            transcript,
            persistence,
            activities.acquire(session.clone()).unwrap(),
            repair,
            Retention::Forever,
            "fixture".into(),
        );
        if incomplete {
            active.record_incident(IncidentKind::Transcription);
        }
        Arc::new(Mutex::new(State {
            lifecycle: Lifecycle::Listening(active),
            revision,
            ..State::default()
        }))
    }

    #[test]
    fn lifecycle_overload_never_waits_and_marks_recovery() {
        let (events, _receiver) = mpsc::channel(1);
        let activities = Activities::default();
        let state = Arc::new(Mutex::new(sync_listening_state(
            SessionId("fixture".into()),
            "cap-overload",
            &activities,
        )));
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state: state.clone(),
            meeting_runtime,
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };
        adapter.emit_lifecycle(SessionLifecycleEvent::Finalizing {
            session_id: "fixture".into(),
        });
        adapter.emit_lifecycle(SessionLifecycleEvent::Finalizing {
            session_id: "fixture".into(),
        });
        let state = state.lock().unwrap();
        let active = state.lifecycle.active().unwrap();
        assert!(active.repair_progress.is_incomplete());
        assert!(active.error.is_some());
    }

    /// A lifecycle event that names no capture can't say which recording it belongs to, so
    /// losing one must not stop the recording that runs now.
    #[test]
    fn a_failure_without_a_capture_never_stops_the_current_recording() {
        use futures::FutureExt;

        let (events, _receiver) = mpsc::channel(1);
        let activities = Activities::default();
        let state = Arc::new(Mutex::new(sync_listening_state(
            SessionId("fixture".into()),
            "cap-current",
            &activities,
        )));
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state: state.clone(),
            meeting_runtime,
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };
        for _ in 0..2 {
            adapter.emit_lifecycle(SessionLifecycleEvent::Finalizing {
                session_id: "fixture".into(),
            });
        }
        assert!(
            adapter.overload.notified().now_or_never().is_none(),
            "a failure without a capture id stopped the current recording"
        );
        assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Listening);
    }

    /// Runs one event for the slot's capture through [`State::on`], for the tests that hold only
    /// the slot.
    impl Lifecycle {
        fn on(
            &mut self,
            session_id: &str,
            capture_id: Option<&str>,
            event: Event,
        ) -> Option<Option<Effect>> {
            let capture_id = self
                .active()
                .filter(|active| active.matches(session_id, capture_id))?
                .capture
                .capture_id
                .clone();
            let mut state = State {
                lifecycle: std::mem::take(self),
                ..State::default()
            };
            let effect = state.on(&capture_id, event);
            *self = state.lifecycle;
            Some(effect)
        }

        fn on_active_event(
            &mut self,
            session_id: &str,
            capture_id: Option<&str>,
            requested_transcription_mode: TranscriptionMode,
            current_transcription_mode: TranscriptionMode,
            error: Option<DegradedError>,
        ) -> bool {
            let event = Event::Active {
                requested_transcription_mode,
                current_transcription_mode,
                error,
            };
            self.on(session_id, capture_id, event).is_some()
        }

        fn begin_finish(
            &mut self,
            session_id: &str,
            capture_id: Option<&str>,
        ) -> Option<FinishSnapshot> {
            match self.on(session_id, capture_id, Event::Inactive)? {
                Some(Effect::Finish(snapshot)) => Some(snapshot),
                _ => None,
            }
        }
    }

    /// A capture "cap" in `stage`; one saving in the background has "cap-newer" recording in front.
    fn state_in(stage: Stage, activities: &Activities) -> State {
        let mut state = sync_listening_state(SessionId("note".into()), "cap", activities);
        let active = state.take_front();
        state.lifecycle = match stage {
            Stage::Starting => Lifecycle::Starting(active),
            Stage::Listening => Lifecycle::Listening(active),
            Stage::Finalizing => Lifecycle::Finalizing(active),
            Stage::SavingInBackground => {
                state.finishing.push(active);
                sync_listening_state(SessionId("newer".into()), "cap-newer", activities).lifecycle
            }
        };
        state
    }

    /// A recorder that ends on its own fails the recording; one that was stopped fails its save.
    #[test]
    fn a_recorder_that_fails_while_listening_reports_the_recording_stage() {
        let failed_at = |stopped: bool| {
            let activities = Activities::default();
            let mut state = sync_listening_state(SessionId("note".into()), "cap", &activities);
            let (events, mut reports) = futures::channel::mpsc::unbounded();
            state.events = Some(events);
            if let Some(active) = state.lifecycle.active_mut() {
                active.live_at = Some(Instant::now());
            }
            if stopped {
                state.on("cap", Event::Finalizing);
            }
            state.on("cap", Event::Inactive);
            state.on("cap", Event::Finished(Err(failure("audio_stream_failed"))));
            std::iter::from_fn(|| reports.try_recv().ok()).find_map(|event| match event {
                CaptureEvent::Ended {
                    outcome: Err((stage, _)),
                    ..
                } => Some(stage),
                _ => None,
            })
        };
        assert_eq!(failed_at(false), Some("recording"));
        assert_eq!(failed_at(true), Some("finalize"));
    }

    /// Every stage against every event, including the pairs a stage ignores: where the capture
    /// goes, what the caller must do, and what the slot shows after.
    #[test]
    fn capture_stage_transition_table() {
        let event = |name: &str| match name {
            "Active" => Event::Active {
                requested_transcription_mode: TranscriptionMode::Live,
                current_transcription_mode: TranscriptionMode::Live,
                error: None,
            },
            "Finalizing" => Event::Finalizing,
            "Inactive" => Event::Inactive,
            "NewerStart" => Event::NewerStart,
            "Saved" => Event::Finished(Ok(("Recording saved".into(), None))),
            "SaveFailed" => Event::Finished(Err(failure("save failed"))),
            "Failed" => Event::Failed(failure("transcript admission failed")),
            _ => unreachable!(),
        };
        let mut table = Vec::new();
        for stage in [
            Stage::Starting,
            Stage::Listening,
            Stage::Finalizing,
            Stage::SavingInBackground,
        ] {
            for name in [
                "Active",
                "Finalizing",
                "Inactive",
                "NewerStart",
                "Saved",
                "SaveFailed",
                "Failed",
            ] {
                let activities = Activities::default();
                let mut state = state_in(stage, &activities);
                let effect = match state.on("cap", event(name)) {
                    None => "-",
                    Some(Effect::Stop) => "stop",
                    Some(Effect::Finish(_)) => "finish",
                    Some(Effect::Ended(_)) => "ended",
                };
                let after = state
                    .stage("cap")
                    .map_or("gone".to_string(), |stage| format!("{stage:?}"));
                let slot = state.lifecycle.phase();
                table.push(format!("{stage:?} + {name} -> {after}, {effect}, {slot:?}"));
            }
        }
        // A capture saving in the background leaves the newer recording in front as it was.
        let expected = "\
Starting + Active -> Listening, -, Listening
Starting + Finalizing -> Finalizing, -, Finalizing
Starting + Inactive -> Finalizing, finish, Finalizing
Starting + NewerStart -> Starting, -, Loading
Starting + Saved -> Starting, -, Loading
Starting + SaveFailed -> gone, ended, Failed
Starting + Failed -> Starting, stop, Loading
Listening + Active -> Listening, -, Listening
Listening + Finalizing -> Finalizing, -, Finalizing
Listening + Inactive -> Finalizing, finish, Finalizing
Listening + NewerStart -> Listening, -, Listening
Listening + Saved -> Listening, -, Listening
Listening + SaveFailed -> gone, ended, Failed
Listening + Failed -> Listening, stop, Listening
Finalizing + Active -> Finalizing, -, Finalizing
Finalizing + Finalizing -> Finalizing, -, Finalizing
Finalizing + Inactive -> Finalizing, finish, Finalizing
Finalizing + NewerStart -> SavingInBackground, -, Idle
Finalizing + Saved -> gone, ended, Idle
Finalizing + SaveFailed -> gone, ended, Failed
Finalizing + Failed -> Finalizing, -, Finalizing
SavingInBackground + Active -> SavingInBackground, -, Listening
SavingInBackground + Finalizing -> SavingInBackground, -, Listening
SavingInBackground + Inactive -> SavingInBackground, finish, Listening
SavingInBackground + NewerStart -> SavingInBackground, -, Listening
SavingInBackground + Saved -> gone, ended, Listening
SavingInBackground + SaveFailed -> gone, ended, Listening
SavingInBackground + Failed -> SavingInBackground, -, Listening";
        assert_eq!(table.join("\n"), expected);

        let activities = Activities::default();
        let mut state = state_in(Stage::Listening, &activities);
        assert!(state.on("ended-capture", event("Failed")).is_none());
        assert!(state.lifecycle.active().unwrap().error.is_none());
    }

    impl Transcription {
        /// Whether the listener last reported live, as the flag this replaced did.
        fn live_active(&self) -> Option<bool> {
            match self {
                Self::AwaitingListener => None,
                Self::Live => Some(true),
                Self::Batch { .. } | Self::AudioOnly { .. } => Some(false),
            }
        }

        fn degraded(&self) -> Option<&DegradedError> {
            match self {
                Self::Batch { degraded, .. } => degraded.as_ref(),
                _ => None,
            }
        }
    }

    /// Every transcription state against every listener report, including the ones the listener
    /// never sends: where the transcription goes, and whether batch left the repair pending.
    #[test]
    fn transcription_mode_follows_listener_events() {
        use TranscriptionMode::{Batch, Live};
        let timeout = || Some(DegradedError::ConnectionTimeout);
        let audio_only = |lost| Transcription::AudioOnly {
            setup: super::super::config::Setup::Provider,
            lost,
        };
        let states = [
            ("AwaitingListener", Transcription::AwaitingListener),
            ("Live", Transcription::Live),
            (
                "Batch",
                Transcription::Batch {
                    by_choice: true,
                    degraded: None,
                },
            ),
            (
                "Fallback",
                Transcription::Batch {
                    by_choice: false,
                    degraded: timeout(),
                },
            ),
            ("AudioOnly", audio_only(None)),
            ("AudioOnlyLost", audio_only(Some(500))),
        ];
        let signal = |name: &str| match name {
            "Live" => Listener::Mode(Live, Live, None),
            "Fallback" => Listener::Mode(Live, Batch, timeout()),
            "Batch" => Listener::Mode(Batch, Batch, None),
            "LiveWithError" => Listener::Mode(Live, Live, timeout()),
            "LiveAfterBatch" => Listener::Mode(Batch, Live, None),
            "AudioLost" => Listener::Source(Some(1_000)),
            "AudioBack" => Listener::Source(None),
            _ => unreachable!(),
        };
        let mut table = Vec::new();
        for (from, transcription) in states {
            for name in [
                "Live",
                "Fallback",
                "Batch",
                "LiveWithError",
                "LiveAfterBatch",
                "AudioLost",
                "AudioBack",
            ] {
                let activities = Activities::default();
                let mut active =
                    sync_listening_state(SessionId("note".into()), "cap", &activities).take_front();
                active.transcription = transcription.clone();
                active.on_listener_mode(signal(name));
                let repair = if active.repair_progress.is_incomplete() {
                    "pending"
                } else {
                    "complete"
                };
                table.push(format!(
                    "{from} + {name} -> {:?}, repair {repair}",
                    active.transcription
                ));
            }
        }
        let expected = "\
AwaitingListener + Live -> Live, repair complete
AwaitingListener + Fallback -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair pending
AwaitingListener + Batch -> Batch { by_choice: true, degraded: None }, repair pending
AwaitingListener + LiveWithError -> AwaitingListener, repair complete
AwaitingListener + LiveAfterBatch -> AwaitingListener, repair complete
AwaitingListener + AudioLost -> AwaitingListener, repair complete
AwaitingListener + AudioBack -> AwaitingListener, repair complete
Live + Live -> Live, repair complete
Live + Fallback -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair pending
Live + Batch -> Batch { by_choice: true, degraded: None }, repair pending
Live + LiveWithError -> Live, repair complete
Live + LiveAfterBatch -> Live, repair complete
Live + AudioLost -> Live, repair complete
Live + AudioBack -> Live, repair complete
Batch + Live -> Live, repair complete
Batch + Fallback -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair pending
Batch + Batch -> Batch { by_choice: true, degraded: None }, repair pending
Batch + LiveWithError -> Batch { by_choice: true, degraded: None }, repair complete
Batch + LiveAfterBatch -> Batch { by_choice: true, degraded: None }, repair complete
Batch + AudioLost -> Batch { by_choice: true, degraded: None }, repair complete
Batch + AudioBack -> Batch { by_choice: true, degraded: None }, repair complete
Fallback + Live -> Live, repair complete
Fallback + Fallback -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair pending
Fallback + Batch -> Batch { by_choice: true, degraded: None }, repair pending
Fallback + LiveWithError -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair complete
Fallback + LiveAfterBatch -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair complete
Fallback + AudioLost -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair complete
Fallback + AudioBack -> Batch { by_choice: false, degraded: Some(ConnectionTimeout) }, repair complete
AudioOnly + Live -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnly + Fallback -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnly + Batch -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnly + LiveWithError -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnly + LiveAfterBatch -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnly + AudioLost -> AudioOnly { setup: Provider, lost: Some(1000) }, repair complete
AudioOnly + AudioBack -> AudioOnly { setup: Provider, lost: None }, repair complete
AudioOnlyLost + Live -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + Fallback -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + Batch -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + LiveWithError -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + LiveAfterBatch -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + AudioLost -> AudioOnly { setup: Provider, lost: Some(500) }, repair complete
AudioOnlyLost + AudioBack -> AudioOnly { setup: Provider, lost: None }, repair complete";
        assert_eq!(table.join("\n"), expected);

        // Reconnecting after a fallback goes live and keeps the repair the fallback left; a report
        // the listener never sends keeps the mode but still records its error.
        let activities = Activities::default();
        let mut active =
            sync_listening_state(SessionId("note".into()), "cap", &activities).take_front();
        active.apply_active_event(Live, Batch, timeout(), true);
        active.apply_active_event(Live, Live, None, true);
        assert!(matches!(active.transcription, Transcription::Live));
        assert!(active.repair_progress.is_incomplete());
        let mut active =
            sync_listening_state(SessionId("other".into()), "cap", &activities).take_front();
        active.apply_active_event(Live, Live, None, true);
        active.apply_active_event(Live, Live, timeout(), true);
        assert!(matches!(active.transcription, Transcription::Live));
        assert!(active.error.is_some() && active.repair_progress.is_incomplete());
    }

    /// An earlier recording that fails while it saves in the background keeps the failure to
    /// itself: the newer recording neither stops nor shows it.
    #[test]
    fn a_background_save_failure_never_stops_the_current_recording() {
        use futures::FutureExt;

        let (events, _receiver) = mpsc::channel(1);
        let activities = Activities::default();
        let state = Arc::new(Mutex::new(state_in(Stage::SavingInBackground, &activities)));
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state: state.clone(),
            meeting_runtime,
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };
        adapter.fail_capture(Some("cap"), failure("Transcript admission failed"));
        let ended = state
            .lock()
            .unwrap()
            .on("cap", Event::Finished(Err(failure("save failed"))));
        assert!(matches!(ended, Some(Effect::Ended(_))));
        assert!(
            adapter.overload.notified().now_or_never().is_none(),
            "the earlier recording's failure stopped the newer one"
        );
        let state = state.lock().unwrap();
        let current = state.lifecycle.active().unwrap();
        assert_eq!(current.capture.capture_id, "cap-newer");
        assert!(current.error.is_none());
        assert_eq!(state.lifecycle.phase(), Phase::Listening);
        assert!(
            state
                .ended
                .back()
                .is_some_and(|saved| saved.error.is_some())
        );
    }

    /// Record for a note that still saves, in front or in the background, is Busy before anything
    /// moves (#8696): both saving recordings stay where they are.
    #[test]
    fn a_same_note_restart_while_saving_is_busy_and_moves_nothing() {
        let activities = Activities::default();
        let mut state = state_in(Stage::SavingInBackground, &activities);
        let newer = state.take_front();
        state.lifecycle = Lifecycle::Finalizing(newer);
        let stages = |state: &State| (state.stage("cap"), state.stage("cap-newer"));
        for note in ["note", "newer"] {
            assert!(
                matches!(
                    state.claim(&SessionId(note.into())),
                    Err(ServiceError::Busy)
                ),
                "{note}"
            );
            assert_eq!(
                stages(&state),
                (Some(Stage::SavingInBackground), Some(Stage::Finalizing))
            );
        }

        state.claim(&SessionId("third".into())).unwrap();
        assert_eq!(
            stages(&state),
            (
                Some(Stage::SavingInBackground),
                Some(Stage::SavingInBackground)
            )
        );
        assert_eq!(state.lifecycle.phase(), Phase::Loading);
    }

    /// A stale Record for a note that already records said the runtime's queue was full; it now
    /// says the note is already recording, and the recording carries on.
    #[test]
    fn a_same_note_start_while_recording_says_it_is_already_recording() {
        let (starting, listening) = (Activities::default(), Activities::default());
        let mut preparing = State::default();
        preparing.claim(&SessionId("note".into())).unwrap();
        for mut state in [
            preparing,
            state_in(Stage::Starting, &starting),
            state_in(Stage::Listening, &listening),
        ] {
            let phase = state.lifecycle.phase();
            let refused = state.claim(&SessionId("note".into())).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "This note is already recording.",
                "{phase:?}"
            );
            assert_eq!(state.lifecycle.phase(), phase);
        }
    }

    /// A quit that waited on a failed background save still sees the failure after the app took
    /// it and other notes saved since; only a later save of the same note clears it.
    #[test]
    fn a_background_failure_outlives_later_saves_of_other_notes() {
        let (sender, _commands) = mpsc::channel(1);
        let (urgent_stops, _urgent) = mpsc::unbounded_channel();
        let (meeting_runtime, meeting_router) = test_meeting();
        let capture = CaptureService {
            sender,
            urgent_stops,
            state: Arc::new(Mutex::new(State::default())),
            selected_microphone: Arc::new(Mutex::new(None)),
            activities: Activities::default(),
            meeting_runtime,
            meeting_router,
        };
        let end = |session: &str, error: Option<ServiceError>| {
            capture
                .state
                .lock()
                .unwrap()
                .ended
                .push_back(SavedInBackground {
                    session: SessionId(session.into()),
                    error,
                });
            assert_eq!(capture.take_saved_in_background().len(), 1);
        };
        let failed = [SessionId("failed".into())];
        end("failed", Some(failure("save failed")));
        for index in 0..20 {
            end(&format!("saved-{index}"), None);
        }
        assert!(capture.failed_in_background(&failed).is_some());
        end("failed", None);
        assert!(capture.failed_in_background(&failed).is_none());
    }

    /// A listener event counts only when its capture records the note it names, as before the
    /// capture stages moved into one transition.
    #[tokio::test]
    async fn a_listener_event_naming_another_note_leaves_the_capture_alone() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("db.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let activities = Activities::default();
        let state = Arc::new(Mutex::new(sync_listening_state(
            SessionId("fixture".into()),
            "cap-current",
            &activities,
        )));
        let (_meeting_runtime, meeting_router) = test_meeting();
        let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
        for event in [
            SessionLifecycleEvent::Finalizing {
                session_id: "other".into(),
            },
            SessionLifecycleEvent::Inactive {
                session_id: "other".into(),
                audio_path: None,
                error: Some("audio_stream_failed".into()),
            },
        ] {
            handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                event,
                Some("cap-current".into()),
            )
            .await
            .unwrap();
        }
        {
            let state = state.lock().unwrap();
            assert_eq!(state.lifecycle.phase(), Phase::Listening);
            assert_eq!(state.revision, 0);
        }
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn adapter_tracks_current_capture_and_finishes_on_capture_lifecycle() {
        let (events, _receiver) = mpsc::channel(4);
        let state = Arc::new(Mutex::new(State::default()));
        let (meeting_runtime, meeting_router) = test_meeting();
        let capture = meeting_runtime
            .begin_recording(LOCAL_ACCOUNT, "fixture", None)
            .unwrap();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state,
            meeting_runtime: meeting_runtime.clone(),
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };
        assert!(adapter.capture_is_current(&capture.capture_id));
        assert!(!adapter.capture_is_current("stale-capture"));

        // A late event for a different capture must not end the current one.
        adapter.emit_capture_lifecycle(
            SessionLifecycleEvent::Finalizing {
                session_id: "fixture".into(),
            },
            Some("stale-capture"),
        );
        assert!(adapter.capture_is_current(&capture.capture_id));

        adapter.emit_capture_lifecycle(
            SessionLifecycleEvent::Finalizing {
                session_id: "fixture".into(),
            },
            Some(&capture.capture_id),
        );
        assert!(!adapter.capture_is_current(&capture.capture_id));
        assert!(meeting_runtime.active().is_none());
    }

    #[test]
    fn first_transcript_latency_counts_from_the_listener_going_live() {
        let (events, mut queued) = mpsc::channel(4);
        let activities = Activities::default();
        let mut state = sync_listening_state(SessionId("fixture".into()), "cap-live", &activities);
        let Lifecycle::Listening(active) = std::mem::take(&mut state.lifecycle) else {
            unreachable!();
        };
        state.lifecycle = Lifecycle::Starting(active);
        let state = Arc::new(Mutex::new(state));
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state: state.clone(),
            meeting_runtime,
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };

        adapter.emit_capture_lifecycle(
            SessionLifecycleEvent::Active {
                session_id: "fixture".into(),
                requested_transcription_mode: TranscriptionMode::Live,
                current_transcription_mode: TranscriptionMode::Live,
                error: None,
            },
            Some("cap-live"),
        );
        std::thread::sleep(Duration::from_millis(20));
        // The first words arrive before the worker takes the Active event off the queue.
        adapter.emit_data(SessionDataEvent::TranscriptDelta {
            session_id: "fixture".into(),
            delta: Box::new(anlg_listener_core::LiveTranscriptDelta {
                new_words: vec![anlg_transcript::FinalizedWord {
                    id: "w1".into(),
                    text: "hello".into(),
                    start_ms: 0,
                    end_ms: 100,
                    channel: 0,
                    state: anlg_transcript::WordState::Final,
                    speaker_index: None,
                }],
                replaced_ids: Vec::new(),
                partials: Vec::new(),
            }),
        });
        let (
            SessionLifecycleEvent::Active {
                session_id,
                requested_transcription_mode,
                current_transcription_mode,
                error,
            },
            capture_id,
        ) = queued.try_recv().unwrap()
        else {
            unreachable!();
        };
        let mut state = state.lock().unwrap();
        assert!(state.lifecycle.on_active_event(
            &session_id,
            capture_id.as_deref(),
            requested_transcription_mode,
            current_transcription_mode,
            error,
        ));
        let snapshot = state
            .lifecycle
            .begin_finish("fixture", Some("cap-live"))
            .unwrap();
        assert!(
            snapshot
                .first_transcript_latency
                .is_some_and(|latency| latency >= Duration::from_millis(20)),
            "{:?}",
            snapshot.first_transcript_latency
        );
    }

    #[tokio::test]
    async fn a_capture_that_fails_to_finish_frees_its_note() {
        let directory =
            std::env::temp_dir().join(format!("anarlog-capture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.join("db.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let activities = Activities::default();
        let session = SessionId("fixture".into());
        let state = prepare_listening_state(
            &runtime,
            &session,
            directory.clone(),
            "cap-fail",
            &activities,
            false,
            0,
        )
        .await;
        let (_meeting_runtime, meeting_router) = test_meeting();
        let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
        // Stop handles this itself when the session ended before it drained the queue.
        let ended = SessionLifecycleEvent::Inactive {
            session_id: "fixture".into(),
            audio_path: None,
            error: Some("audio_stream_failed".into()),
        };
        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            ended,
            Some("cap-fail".into()),
        )
        .await
        .unwrap_err();
        assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Failed);
        activities.acquire(session).unwrap();
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn each_failed_finish_is_reported_to_sentry_once() {
        use tracing_subscriber::layer::SubscriberExt as _;

        fn reports(listener_error: Option<&str>, fail_final_write: bool) -> Vec<Vec<String>> {
            let captured = crate::telemetry::capture_sanitized(|| {
                let _subscriber = tracing::subscriber::set_default(
                    tracing_subscriber::registry().with(crate::telemetry::sentry_tracing_layer()),
                );
                let executor = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                executor.block_on(async {
                    let directory = std::env::temp_dir()
                        .join(format!("anarlog-capture-{}", uuid::Uuid::new_v4()));
                    std::fs::create_dir(&directory).unwrap();
                    let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                        database: directory.join("db.sqlite"),
                    })
                    .unwrap();
                    ready.receive().await.unwrap();
                    let state = prepare_listening_state(
                        &runtime,
                        &SessionId("fixture".into()),
                        directory.clone(),
                        "cap-fail",
                        &Activities::default(),
                        false,
                        0,
                    )
                    .await;
                    if fail_final_write {
                        runtime
                            .submit(|services| async move {
                                services
                                    .executor
                                    .execute(
                                        "CREATE TRIGGER finish_fails BEFORE UPDATE OF ended_at_ms ON transcripts BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END".into(),
                                        Vec::new(),
                                    )
                                    .await
                                    .map(|_| ())
                                    .map_err(failure)
                            })
                            .unwrap()
                            .receive()
                            .await
                            .unwrap();
                    }
                    let (_meeting_runtime, meeting_router) = test_meeting();
                    let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
                    let mut finishing = tokio::task::JoinSet::new();
                    let ended = SessionLifecycleEvent::Inactive {
                        session_id: "fixture".into(),
                        audio_path: None,
                        error: listener_error.map(str::to_owned),
                    };
                    dispatch_lifecycle(
                        &runtime,
                        &state,
                        &meeting_router,
                        &storage,
                        &mut finishing,
                        ended,
                        Some("cap-fail".into()),
                    )
                    .await
                    .unwrap();
                    while finishing.join_next().await.is_some() {}
                    assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Failed);
                    runtime.shutdown().await.unwrap();
                    std::fs::remove_dir_all(directory).unwrap();
                });
            });
            crate::telemetry::fingerprints(&captured)
        }

        let _consent = crate::telemetry::consent_test_guard();
        crate::telemetry::set_crash_reporting_enabled(true);
        let listener_failed = reports(Some("audio_stream_failed"), false);
        let final_write_failed = reports(None, true);
        crate::telemetry::set_crash_reporting_enabled(false);

        assert_eq!(listener_failed.len(), 1, "{listener_failed:?}");
        assert_eq!(
            listener_failed[0][0], "transcription",
            "{listener_failed:?}"
        );
        assert_eq!(final_write_failed.len(), 1, "{final_write_failed:?}");
        assert!(
            final_write_failed[0][0].starts_with("desktop_gpui::meeting::capture:"),
            "{final_write_failed:?}"
        );
    }

    #[tokio::test]
    async fn inactive_failure_sets_error_incomplete_and_revision_with_failed_phase() {
        let directory =
            std::env::temp_dir().join(format!("anarlog-capture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.join("db.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let activities = Activities::default();
        let session = SessionId("fixture".into());
        let state = prepare_listening_state(
            &runtime,
            &session,
            directory.clone(),
            "cap-inactive-err",
            &activities,
            false,
            3,
        )
        .await;
        let (sender, _commands) = mpsc::channel(1);
        let (urgent_stops, _urgent_rx) = mpsc::unbounded_channel();
        let (meeting_runtime, meeting_router) = test_meeting();
        let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
        let capture = CaptureService {
            sender,
            urgent_stops,
            state: state.clone(),
            selected_microphone: Arc::new(Mutex::new(None)),
            activities: activities.clone(),
            meeting_runtime,
            meeting_router: meeting_router.clone(),
        };
        let ended = SessionLifecycleEvent::Inactive {
            session_id: "fixture".into(),
            audio_path: None,
            error: Some("audio_stream_failed".into()),
        };
        let err = handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            ended,
            Some("cap-inactive-err".into()),
        )
        .await
        .unwrap_err();
        let update = capture.take_update(3);
        assert_eq!(update.phase, Phase::Failed);
        assert_eq!(
            update.error.as_ref().map(ToString::to_string),
            Some(err.to_string())
        );
        assert_eq!(update.revision, 4);
        assert!(!state.lock().unwrap().lifecycle.is_busy());
        let (markers, _) = count_prepared_rows(&runtime, "fixture").await;
        assert_eq!(
            markers, 1,
            "failed stop must retain pending recovery marker"
        );
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lost_channels_are_health_warnings_that_still_mark_recovery() {
        let (events, _receiver) = mpsc::channel(1);
        let activities = Activities::default();
        let state = Arc::new(Mutex::new(sync_listening_state(
            SessionId("fixture".into()),
            "cap-health",
            &activities,
        )));
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: Arc::new(Storage),
            state: state.clone(),
            meeting_runtime,
            meeting_router,
            events,
            overload: tokio::sync::Notify::new(),
        };
        let audio = |error: &str| SessionErrorEvent::AudioError {
            session_id: "fixture".into(),
            error: error.into(),
            device: None,
            is_fatal: false,
        };
        adapter.emit_error(audio("audio_speaker_ready"));
        adapter.emit_error(audio("audio_mic_unavailable: device removed"));
        {
            let state = state.lock().unwrap();
            let active = state.lifecycle.active().unwrap();
            assert_eq!(active.health.mic, Some(false));
            assert_eq!(active.health.speaker, Some(true));
            assert!(
                active.repair_progress.is_incomplete()
                    && active.error.is_none()
                    && !active.audio_interrupted
            );
        }
        adapter.emit_error(audio("audio_stream_failed"));
        let state = state.lock().unwrap();
        let active = state.lifecycle.active().unwrap();
        assert!(active.audio_interrupted && active.error.is_some());
    }

    #[tokio::test]
    async fn dropping_capture_service_closes_worker_and_releases_meeting_runtime() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("teardown.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let resolver: StartResolver =
            Arc::new(|_| Box::pin(async { Err(failure("unused in teardown test")) }));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(0)),
            Arc::new(Storage),
            resolver,
        )
        .unwrap();
        let weak_runtime = Arc::downgrade(capture.meeting_runtime());
        let weak_router = Arc::downgrade(capture.meeting_router());

        drop(capture);

        let mut released = false;
        for _ in 0..100 {
            if weak_runtime.upgrade().is_none() && weak_router.upgrade().is_none() {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            released,
            "dropping the last CaptureService must close the worker and drop MeetingRuntime"
        );
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn set_account_delivers_capture_stop_when_command_queue_is_saturated() {
        let (sender, _commands) = mpsc::channel(1);
        let (urgent_stops, mut urgent_rx) = mpsc::unbounded_channel();
        let (meeting_runtime, meeting_router) = test_meeting();
        let capture = CaptureService {
            sender,
            urgent_stops,
            state: Arc::new(Mutex::new(State::default())),
            selected_microphone: Arc::new(Mutex::new(None)),
            activities: Activities::default(),
            meeting_runtime: meeting_runtime.clone(),
            meeting_router,
        };

        capture.set_account(Some("acct-1".into()));
        let active = meeting_runtime
            .begin_recording_for_account("acct-1", LOCAL_ACCOUNT, "s1", None)
            .unwrap();

        // Saturate the bounded command queue so normal `stop_capture` returns `Busy`.
        capture.devices().unwrap();
        assert!(matches!(
            capture.stop_capture(active.clone()),
            Err(ServiceError::Busy)
        ));

        // Account switch must still deliver the exact capture-specific stop without dropping it.
        capture.set_account(Some("acct-2".into()));
        let delivered = urgent_rx
            .try_recv()
            .expect("account switch stop must survive bounded queue saturation");
        assert_eq!(delivered.capture, active);
        assert!(meeting_runtime.active().is_none());
    }

    #[test]
    fn begin_capture_refuses_stale_account_snapshot_under_lock() {
        let (meeting_runtime, meeting_router) = test_meeting();
        let session = SessionId("s1".into());

        // Signed-out state accepts LOCAL_ACCOUNT and rejects a signed-in snapshot.
        assert!(
            begin_capture(&meeting_runtime, &meeting_router, &session, "acct-1", None).is_err()
        );
        let local = begin_capture(
            &meeting_runtime,
            &meeting_router,
            &session,
            LOCAL_ACCOUNT,
            None,
        )
        .unwrap();
        assert_eq!(local.account_id, LOCAL_ACCOUNT);
        meeting_router.finish_capture(&local, CaptureEndReason::UserStopped);

        // Switching accounts invalidates an earlier account snapshot before capture starts.
        meeting_runtime.set_account(Some("acct-1".into()));
        meeting_runtime.set_account(Some("acct-2".into()));
        assert!(
            begin_capture(&meeting_runtime, &meeting_router, &session, "acct-1", None).is_err()
        );
        assert!(meeting_runtime.active().is_none());
    }

    struct DirStorage(PathBuf);
    impl StorageRuntime for DirStorage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.join("vault"))
        }
    }

    struct CountingAudio {
        inner: anlg_audio_mock::MockAudio,
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AudioProvider for CountingAudio {
        fn open_capture(
            &self,
            config: anlg_audio::CaptureConfig,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.open_capture(config)
        }
        fn open_speaker_capture(
            &self,
            sample_rate: u32,
            chunk_size: usize,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.open_speaker_capture(sample_rate, chunk_size)
        }
        fn open_mic_capture(
            &self,
            device: Option<String>,
            sample_rate: u32,
            chunk_size: usize,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.open_mic_capture(device, sample_rate, chunk_size)
        }
        fn default_device_name(&self) -> String {
            self.inner.default_device_name()
        }
        fn list_mic_devices(&self) -> Vec<String> {
            self.inner.list_mic_devices()
        }
        fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
            self.inner.play_silence()
        }
        fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
            self.inner.play_bytes(bytes)
        }
        fn probe_mic(&self, device: Option<String>) -> std::result::Result<(), anlg_audio::Error> {
            self.inner.probe_mic(device)
        }
        fn probe_speaker(&self) -> std::result::Result<(), anlg_audio::Error> {
            self.inner.probe_speaker()
        }
    }

    /// Mock audio whose captures open but never deliver a frame, so a recording leaves no chunk
    /// however long it runs.
    struct SilentAudio(anlg_audio_mock::MockAudio);

    impl AudioProvider for SilentAudio {
        fn open_capture(
            &self,
            _config: anlg_audio::CaptureConfig,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            Ok(anlg_audio::CaptureStream::new(futures::stream::pending()))
        }
        fn open_speaker_capture(
            &self,
            _sample_rate: u32,
            _chunk_size: usize,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            Ok(anlg_audio::CaptureStream::new(futures::stream::pending()))
        }
        fn open_mic_capture(
            &self,
            _device: Option<String>,
            _sample_rate: u32,
            _chunk_size: usize,
        ) -> std::result::Result<anlg_audio::CaptureStream, anlg_audio::Error> {
            Ok(anlg_audio::CaptureStream::new(futures::stream::pending()))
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
        fn probe_mic(&self, device: Option<String>) -> std::result::Result<(), anlg_audio::Error> {
            self.0.probe_mic(device)
        }
        fn probe_speaker(&self) -> std::result::Result<(), anlg_audio::Error> {
            self.0.probe_speaker()
        }
    }

    fn batch_fixture_resolver() -> StartResolver {
        Arc::new(|session| {
            Box::pin(async move {
                Ok(CaptureConfig {
                    params: SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: TranscriptionMode::Batch,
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
                    retention: Retention::Forever,
                    memo: String::new(),
                    recovery: None,
                    setup: None,
                    substituted: None,
                })
            })
        })
    }

    async fn count_prepared_rows(runtime: &RuntimeHandle, session_id: &str) -> (i64, i64) {
        let marker_key = format!("capture_lifecycle_pending:{session_id}");
        let sid = session_id.to_string();
        runtime
            .submit(move |services| async move {
                let markers = sqlx::query_scalar("SELECT COUNT(*) FROM app_settings WHERE id = ?")
                    .bind(&marker_key)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)?;
                let transcripts =
                    sqlx::query_scalar("SELECT COUNT(*) FROM transcripts WHERE session_id = ?")
                        .bind(&sid)
                        .fetch_one(services.db.pool())
                        .await
                        .map_err(failure)?;
                Ok((markers, transcripts))
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn account_change_after_prepare_cleans_up_pending_marker_and_allows_retry() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let session_id = format!("s-prepare-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("retry.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let insert_id = session_id.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Retry Note')".into(),
                        vec![json!(insert_id)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            batch_fixture_resolver(),
        )
        .unwrap();
        let session = SessionId(session_id.as_str().into());
        capture.set_account(Some("acct-1".into()));

        // Switch accounts right after `prepare` commits the transcript & pending marker, before
        // `RootMsg::StartCapture` is dispatched.
        let switch_capture = capture.clone();
        capture.state.lock().unwrap().post_prepare_hook = Some(Box::new(move || {
            switch_capture.set_account(Some("acct-2".into()));
        }));

        let err = capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            err.to_string().contains("another account"),
            "unexpected error: {err}"
        );

        let (markers, transcripts) = count_prepared_rows(&runtime, &session_id).await;
        assert_eq!(markers, 0, "aborted pre-dispatch start must clear marker");
        assert_eq!(
            transcripts, 0,
            "aborted pre-dispatch start must delete unused transcript"
        );

        // Retrying the same note under acct-2 must succeed cleanly.
        capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active = capture.active_capture().expect("retry should be active");
        assert_eq!(active.account_id, "acct-2");
        assert_eq!(active.session_id, session_id);

        // Stop and shut down cleanly.
        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn aborted_retry_start_restores_previous_pending_marker() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let session_id = format!("s-restore-marker-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("restore-marker.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let insert_id = session_id.clone();
        let prior_transcript = "prior-pending-transcript".to_string();
        let prior_marker = json!({
            "version": 1,
            "sessionId": session_id,
            "transcriptId": prior_transcript,
            "retainAudio": true,
            "startedAt": 1_000_i64,
            "createdAt": "2026-11-26T00:00:00Z",
            "ownerUserId": "",
            "memo": "",
            "provider": "deepgram",
            "model": "nova-3",
        })
        .to_string();
        let insert_marker = prior_marker.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute_transaction(vec![
                        statement(
                            "INSERT INTO sessions (id, title) VALUES (?, 'Restore Marker')",
                            vec![json!(insert_id)],
                            Some(1),
                        ),
                        statement(
                            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)",
                            vec![
                                json!(format!("capture_lifecycle_pending:{insert_id}")),
                                json!(insert_marker),
                            ],
                            Some(1),
                        ),
                    ])
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            batch_fixture_resolver(),
        )
        .unwrap();
        let session = SessionId(session_id.as_str().into());
        capture.set_account(Some("acct-1".into()));

        // Abort the retry right after `prepare` overwrites the pending marker.
        let switch_capture = capture.clone();
        capture.state.lock().unwrap().post_prepare_hook = Some(Box::new(move || {
            switch_capture.set_account(Some("acct-2".into()));
        }));
        let err = capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("another account"));

        let marker_key = format!("capture_lifecycle_pending:{session_id}");
        let stored: String = runtime
            .submit(move |services| async move {
                sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                    .bind(&marker_key)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(stored, prior_marker);
        let (_, transcripts) = count_prepared_rows(&runtime, &session_id).await;
        assert_eq!(
            transcripts, 0,
            "aborted retry must delete only its own unused transcript"
        );

        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sign_in_during_extension_prepare_cleans_up_without_opening_audio() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let session_id = format!("s-signin-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("signin.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let insert_id = session_id.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Meet Local')".into(),
                        vec![json!(insert_id)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(CountingAudio {
                inner: anlg_audio_mock::MockAudio::new(1),
                opens: opens.clone(),
            }),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            batch_fixture_resolver(),
        )
        .unwrap();
        let session = SessionId(session_id.as_str().into());

        // Signed out (`None`) reserves the Meet start under `LOCAL_ACCOUNT`.
        assert_eq!(capture.meeting_runtime().account(), None);
        capture
            .meeting_runtime()
            .reserve_extension_start_for_account(
                "req-local-signin",
                &session_id,
                LOCAL_ACCOUNT,
                LOCAL_ACCOUNT,
            )
            .unwrap();

        // Sign-in completes during `prepare` before audio opens.
        let sign_in_capture = capture.clone();
        capture.state.lock().unwrap().post_prepare_hook = Some(Box::new(move || {
            sign_in_capture.set_account(Some("acct-signed-in".into()));
        }));

        let err = capture
            .start_extension(
                session.clone(),
                "req-local-signin".into(),
                LOCAL_ACCOUNT.into(),
            )
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            err.to_string().contains("another account"),
            "unexpected error: {err}"
        );
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "signed-out Meet start invalidated by sign-in must not open audio"
        );
        assert!(capture.active_capture().is_none());

        let (markers, transcripts) = count_prepared_rows(&runtime, &session_id).await;
        assert_eq!(
            markers, 0,
            "aborted local extension start must clear marker"
        );
        assert_eq!(
            transcripts, 0,
            "aborted local extension start must delete unused transcript"
        );

        // Retrying under the newly signed-in account succeeds cleanly.
        capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active = capture.active_capture().expect("retry should be active");
        assert_eq!(active.account_id, "acct-signed-in");
        assert_eq!(active.session_id, session_id);

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn account_change_before_root_start_cleans_up_prepared_records_and_allows_retry() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let session_id = format!("s-root-ended-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("root-ended.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let insert_id = session_id.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Root Race')".into(),
                        vec![json!(insert_id)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(CountingAudio {
                inner: anlg_audio_mock::MockAudio::new(1),
                opens: opens.clone(),
            }),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            batch_fixture_resolver(),
        )
        .unwrap();
        let session = SessionId(session_id.as_str().into());
        capture.set_account(Some("acct-1".into()));

        // Switch accounts AFTER the worker's last `is_current` check so `RootActor` refuses
        // `StartCapture` with `StartSessionError::CaptureEnded` before spawning the recorder.
        let switch_capture = capture.clone();
        capture.state.lock().unwrap().before_root_start_hook = Some(Box::new(move || {
            switch_capture.set_account(Some("acct-2".into()));
        }));

        let err = capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            err.to_string().contains("another account"),
            "unexpected error: {err}"
        );
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "RootActor refusing CaptureEnded must not open audio"
        );
        assert!(capture.active_capture().is_none());

        let (markers, transcripts) = count_prepared_rows(&runtime, &session_id).await;
        assert_eq!(
            markers, 0,
            "RootActor CaptureEnded refusal must clear prepared pending marker"
        );
        assert_eq!(
            transcripts, 0,
            "RootActor CaptureEnded refusal must delete unused transcript"
        );

        // Retrying the same note under acct-2 must succeed without a duplicate-marker failure.
        capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active = capture.active_capture().expect("retry should be active");
        assert_eq!(active.account_id, "acct-2");
        assert_eq!(active.session_id, session_id);

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn busy_cleanup_after_capture_ended_stays_pending_preserves_other_markers_and_allows_retry()
     {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let s1 = format!("s-busy-bg-{}", uuid::Uuid::new_v4());
        let s2 = format!("s-busy-drain-{}", uuid::Uuid::new_v4());
        let s3 = format!("s-timeout-marker-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("busy-cleanup.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (ins1, ins2, ins3) = (s1.clone(), s2.clone(), s3.clone());
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Busy BG'), (?, 'Busy Drain'), (?, 'Timeout Marker')"
                            .into(),
                        vec![json!(ins1), json!(ins2), json!(ins3)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(CountingAudio {
                inner: anlg_audio_mock::MockAudio::new(1),
                opens: opens.clone(),
            }),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            batch_fixture_resolver(),
        )
        .unwrap();

        // 1. Saturate the runtime queue right before `RootActor` rejects with `CaptureEnded`, so
        // every inline cleanup attempt returns `ServiceError::Busy`. Cleanup must remain pending
        // and finish in the background once the DB queue drains, allowing retry on the same note.
        let session1 = SessionId(s1.as_str().into());
        capture.set_account(Some("acct-1".into()));

        let hold = Arc::new(Mutex::new(None));
        let hook_capture = capture.clone();
        let hook_runtime = runtime.clone();
        let hook_hold = hold.clone();
        capture.state.lock().unwrap().before_root_start_hook = Some(Box::new(move || {
            hook_capture.set_account(Some("acct-2".into()));
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let blocker = hook_runtime
                .submit(move |_| async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok(())
                })
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut fillers = Vec::new();
            while let Ok(reply) = hook_runtime.submit(|_| async { Ok(()) }) {
                fillers.push(reply);
            }
            assert!(matches!(
                hook_runtime.submit(|_| async { Ok(()) }),
                Err(ServiceError::Busy)
            ));
            *hook_hold.lock().unwrap() = Some((release_tx, blocker, fillers));
        }));

        let err = capture
            .start(session1.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            err.to_string().contains("another account"),
            "unexpected error: {err}"
        );
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "RootActor refusing CaptureEnded must not open audio"
        );

        // Drain the DB queue and verify the background worker cleans up the marker & transcript.
        let (release_tx, blocker, fillers) = hold.lock().unwrap().take().unwrap();
        let _ = release_tx.send(());
        blocker.receive().await.unwrap();
        for filler in fillers {
            filler.receive().await.unwrap();
        }

        let mut drained = false;
        for _ in 0..100 {
            if count_prepared_rows(&runtime, &s1).await == (0, 0) {
                drained = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            drained,
            "pending prepared cleanup must complete once the DB queue drains"
        );

        capture
            .start(session1.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active = capture
            .active_capture()
            .expect("retry after background cleanup should be active");
        assert_eq!(active.account_id, "acct-2");
        assert_eq!(active.session_id, s1);
        let _ = capture.stop().unwrap().await;
        for _ in 0..100 {
            if matches!(
                capture.take_update(u64::MAX).phase,
                Phase::Idle | Phase::Failed
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 2. Starting a recording on a session with a pending prepared cleanup drains that exact
        // `(session, transcript)` before `prepare` runs, so retrying succeeds immediately even
        // before a background timer wakes.
        let session2 = SessionId(s2.as_str().into());
        let stale_t2: Arc<str> = "stale-prepared-t2".into();
        let (s2_insert, t2_insert) = (s2.clone(), stale_t2.clone());
        runtime
            .submit(move |services| async move {
                let marker = json!({
                    "version": 1,
                    "sessionId": s2_insert,
                    "transcriptId": t2_insert,
                    "phase": "capturing"
                });
                services
                    .executor
                    .execute_transaction(vec![
                        statement(
                            "INSERT INTO transcripts (id, session_id, owner_user_id, workspace_id, source, provider, model, started_at_ms, memo)
                             SELECT ?, id, owner_user_id, workspace_id, 'live_capture', 'fixture', 'fixture-batch', 1, '' FROM sessions WHERE id = ?",
                            vec![json!(t2_insert), json!(s2_insert)],
                            Some(1),
                        ),
                        statement(
                            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)",
                            vec![
                                json!(format!("capture_lifecycle_pending:{s2_insert}")),
                                json!(marker.to_string()),
                            ],
                            Some(1),
                        ),
                    ])
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        capture
            .state
            .lock()
            .unwrap()
            .pending_prepared_cleanups
            .push(PendingPreparedCleanup {
                session: session2.clone(),
                transcript: stale_t2.clone(),
                previous_marker: None,
            });

        capture
            .start(session2.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let active2 = capture
            .active_capture()
            .expect("pre-prepare drain should allow immediate retry");
        assert_eq!(active2.session_id, s2);
        let remaining_stale_t2: i64 = runtime
            .submit(move |services| async move {
                sqlx::query_scalar("SELECT COUNT(*) FROM transcripts WHERE id = ?")
                    .bind(stale_t2.as_ref())
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(
            remaining_stale_t2, 0,
            "pre-prepare drain must delete the rejected start's unused transcript"
        );
        let _ = capture.stop().unwrap().await;
        for _ in 0..100 {
            if matches!(
                capture.take_update(u64::MAX).phase,
                Phase::Idle | Phase::Failed
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 3. Preserves the `transcriptId` predicate: a pending cleanup for an earlier rejected
        // transcript must NOT delete a recovery marker belonging to a different transcript (such
        // as one retained after a startup timeout where a recorder might have started).
        let session3 = SessionId(s3.as_str().into());
        let retained_t3 = "retained-timeout-t3".to_string();
        let (s3_insert, t3_insert) = (s3.clone(), retained_t3.clone());
        runtime
            .submit(move |services| async move {
                let marker = json!({
                    "version": 1,
                    "sessionId": s3_insert,
                    "transcriptId": t3_insert,
                    "phase": "capturing"
                });
                services
                    .executor
                    .execute_transaction(vec![
                        statement(
                            "INSERT INTO transcripts (id, session_id, owner_user_id, workspace_id, source, provider, model, started_at_ms, memo)
                             SELECT ?, id, owner_user_id, workspace_id, 'live_capture', 'fixture', 'fixture-batch', 1, '' FROM sessions WHERE id = ?",
                            vec![json!(t3_insert), json!(s3_insert)],
                            Some(1),
                        ),
                        statement(
                            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)",
                            vec![
                                json!(format!("capture_lifecycle_pending:{s3_insert}")),
                                json!(marker.to_string()),
                            ],
                            Some(1),
                        ),
                    ])
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        capture
            .state
            .lock()
            .unwrap()
            .pending_prepared_cleanups
            .push(PendingPreparedCleanup {
                session: session3.clone(),
                transcript: "different-rejected-t3".into(),
                previous_marker: None,
            });

        assert!(
            capture.start(session3).unwrap().await.unwrap().is_err(),
            "retained recovery marker for a different transcript must remain intact and block overwrite"
        );
        let (markers3, transcripts3) = count_prepared_rows(&runtime, &s3).await;
        assert_eq!(
            markers3, 1,
            "different transcript's recovery marker must stay"
        );
        assert_eq!(
            transcripts3, 1,
            "different transcript's row must remain untouched"
        );

        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recording_without_transcription_stops_cleanly_and_keeps_its_audio_to_transcribe_later()
    {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        let audio_file = audio_dir.join("audio.wav");
        std::fs::write(&audio_file, b"RIFF-audio-only-recording").unwrap();
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &session,
            audio_dir.clone(),
            "cap-audio-only",
            &activities,
            false,
            0,
        )
        .await;
        {
            let mut state = state.lock().unwrap();
            let active = state.lifecycle.active_mut().unwrap();
            active.transcription = Transcription::AudioOnly {
                setup: super::super::config::Setup::Provider,
                lost: None,
            };
            active.apply_active_event(
                TranscriptionMode::Batch,
                TranscriptionMode::Batch,
                None,
                true,
            );
            // A lost channel leaves no transcript to repair when none is being made.
            active.record_incident(IncidentKind::AudioBoundary);
            assert!(!active.repair_progress.is_incomplete());
        }
        assert_eq!(count_prepared_rows(&runtime, &session_id).await.0, 1);

        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_id.clone(),
                audio_path: Some(audio_file.to_string_lossy().into_owned()),
                error: None,
            },
            Some("cap-audio-only".into()),
        )
        .await
        .unwrap();

        assert_eq!(
            count_prepared_rows(&runtime, &session_id).await.0,
            0,
            "startup recovery has nothing to retry"
        );
        assert!(audio_file.is_file());
        let query_id = session_id.clone();
        let status = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "SELECT json_extract(metadata_json, '$.transcript_status') AS status
                         FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'"
                            .into(),
                        vec![json!(query_id)],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(
            status[0]["status"], "processing",
            "retention keeps the audio until it is transcribed"
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recording_without_transcription_reports_where_its_audio_stopped_for_good() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-outage.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        for (recovered, part_pending) in [(false, false), (true, false), (false, true)] {
            let session = runtime
                .create_note("Audio only outage".into())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .summary
                .id;
            let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
            std::fs::create_dir_all(&audio_dir).unwrap();
            let audio_file = audio_dir.join("audio.wav");
            std::fs::write(&audio_file, b"RIFF-eight-minutes-before-the-outage").unwrap();
            let activities = Activities::default();
            let state = prepare_listening_state(
                &runtime,
                &session,
                audio_dir.clone(),
                "cap-audio-only-outage",
                &activities,
                false,
                0,
            )
            .await;
            let part = {
                let mut state = state.lock().unwrap();
                let active = state.lifecycle.active_mut().unwrap();
                active.transcription = Transcription::AudioOnly {
                    setup: super::super::config::Setup::Provider,
                    lost: None,
                };
                active.apply_active_event(
                    TranscriptionMode::Batch,
                    TranscriptionMode::Batch,
                    None,
                    true,
                );
                active.capture_start = Instant::now()
                    .checked_sub(Duration::from_secs(8 * 60))
                    .unwrap_or_else(Instant::now);
                audio_dir
                    .join("audio-recovery")
                    .join(format!("{}-1000-1000.part", active.repair.started))
            };
            if part_pending {
                std::fs::create_dir_all(part.parent().unwrap()).unwrap();
                std::fs::write(&part, b"unfinalized-audio").unwrap();
            }
            let (events, _receiver) = mpsc::channel(4);
            let (meeting_runtime, meeting_router) = test_meeting();
            let adapter = Adapter {
                runtime: None,
                storage: storage.clone(),
                state: state.clone(),
                meeting_runtime,
                meeting_router: meeting_router.clone(),
                events,
                overload: tokio::sync::Notify::new(),
            };
            let audio_event = |error: &str| SessionErrorEvent::AudioError {
                session_id: session.0.to_string(),
                error: error.into(),
                device: None,
                is_fatal: false,
            };
            adapter.emit_error(audio_event("audio_capture_unavailable"));
            if recovered {
                adapter.emit_error(audio_event("audio_capture_ready"));
            }

            let stopped = handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: session.0.to_string(),
                    audio_path: Some(audio_file.to_string_lossy().into_owned()),
                    error: None,
                },
                Some("cap-audio-only-outage".into()),
            )
            .await;
            if part_pending {
                let error = stopped.unwrap_err();
                assert!(error.to_string().contains("incomplete"), "{error}");
                assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Failed);
                assert!(part.exists(), "a pending part stays for recovery");
                assert_eq!(count_prepared_rows(&runtime, session.0.as_ref()).await.0, 1);
                continue;
            }
            stopped.unwrap();

            let lifecycle = &state.lock().unwrap().lifecycle;
            if recovered {
                assert!(matches!(
                    lifecycle,
                    Lifecycle::Idle(IdleState::Saved {
                        audio_stopped_at_ms: None,
                        ..
                    })
                ));
            } else {
                assert!(matches!(
                    lifecycle,
                    Lifecycle::Idle(IdleState::Saved {
                        audio_stopped_at_ms: Some(480_000..),
                        ..
                    })
                ));
            }
        }
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recording_without_transcription_keeps_its_chunks_when_no_archive_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-no-archive.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only, no archive".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        let chunks_dir = audio_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks_dir).unwrap();
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &session,
            audio_dir.clone(),
            "cap-no-archive",
            &activities,
            false,
            0,
        )
        .await;
        let chunk = {
            let mut state = state.lock().unwrap();
            let active = state.lifecycle.active_mut().unwrap();
            active.transcription = Transcription::AudioOnly {
                setup: super::super::config::Setup::Provider,
                lost: None,
            };
            active.apply_active_event(
                TranscriptionMode::Batch,
                TranscriptionMode::Batch,
                None,
                true,
            );
            chunks_dir.join(format!("{}-0-1000-0.mp3", active.repair.started))
        };
        std::fs::write(&chunk, b"chunk").unwrap();

        let finished = handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_id.clone(),
                audio_path: None,
                error: None,
            },
            Some("cap-no-archive".into()),
        )
        .await;

        assert!(finished.is_err(), "a recording with no saved audio failed");
        assert!(chunk.is_file());
        assert_eq!(count_prepared_rows(&runtime, &session_id).await.0, 1);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recovering_an_audio_only_capture_that_stopped_before_cataloging_keeps_its_audio() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-crash.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only, crashed".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        let archive = |ms: u32| {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(audio_dir.join("audio.wav"), spec).unwrap();
            for _ in 0..ms * 16 * 2 {
                writer.write_sample(0_i16).unwrap();
            }
            writer.finalize().unwrap();
        };
        let config = CaptureConfig {
            params: SessionParams {
                session_id: session.0.to_string(),
                retain_audio: Some(true),
                languages: Vec::new(),
                onboarding: false,
                transcription_mode: TranscriptionMode::Batch,
                model: String::new(),
                base_url: String::new(),
                api_key: String::new(),
                keywords: Vec::new(),
                mic_device: None,
                participant_human_ids: Vec::new(),
                self_human_id: None,
                speaker_assignments: Vec::new(),
                capture_started_at_ms: None,
                preserve_existing_archive: false,
            },
            provider: String::new(),
            retention: Retention::Forever,
            memo: String::new(),
            recovery: None,
            setup: Some(super::super::config::Setup::Provider),
            substituted: None,
        };
        let prepared = prepare(
            &runtime,
            &session,
            uuid::Uuid::new_v4().to_string().into(),
            &config,
            0,
        )
        .await
        .unwrap();
        let chunk = audio_dir
            .join("audio-recovery")
            .join(format!("{}-0-1000-0.mp3", prepared.started));
        std::fs::create_dir_all(chunk.parent().unwrap()).unwrap();
        std::fs::write(&chunk, b"chunk").unwrap();

        let recover = async || {
            let resolver: RecoveryResolver =
                Arc::new(|_, _| Box::pin(async { Err(failure("transcription isn't set up")) }));
            super::super::recovery::recover_startup(
                &runtime,
                storage.vault_base().unwrap(),
                Activities::default(),
                resolver,
            )
            .await
            .unwrap()
        };

        // Startup turned an unfinished part into a tail the archive never saved, so it's the only
        // copy of that audio, and a retry still measures it from the attempt's first chunk.
        let tail = audio_dir
            .join("audio-recovery")
            .join(format!("{}-1000-1500-1000.mp3", prepared.started));
        std::fs::write(&tail, b"tail").unwrap();
        archive(1_000);
        for _ in 0..2 {
            let reports = recover().await;
            assert!(reports.iter().any(|report| report.result.is_err()));
            assert!(chunk.exists() && tail.exists());
            assert_eq!(count_prepared_rows(&runtime, session.0.as_ref()).await.0, 1);
        }

        archive(1_500);
        let reports = recover().await;
        assert!(reports.iter().all(|report| report.result.is_ok()));
        assert!(!chunk.exists() && !tail.exists());
        assert_eq!(count_prepared_rows(&runtime, session.0.as_ref()).await.0, 0);

        let query_id = session.0.to_string();
        let (status, untranscribed): (String, i64) = runtime
            .submit(move |services| async move {
                sqlx::query_as(
                    "SELECT json_extract(metadata_json, '$.transcript_status'),
                            json_extract(metadata_json, '$.untranscribed_audio')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!((status.as_str(), untranscribed), ("processing", 1));
        let expired = super::super::retention::cleanup(
            &runtime,
            storage.vault_base().unwrap(),
            Activities::default(),
            Retention::Days(1),
            i64::MAX,
        )
        .await
        .unwrap();
        assert!(expired.is_empty());
        assert!(audio_dir.join("audio.wav").exists());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn discarding_an_interrupted_audio_only_capture_keeps_its_archive_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-discard.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only, discarded".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let vault = storage.vault_base().unwrap();
        let audio_dir = session_directory(&vault, &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        std::fs::write(audio_dir.join("audio.wav"), b"RIFF-audio-only-recording").unwrap();
        let config = CaptureConfig {
            params: SessionParams {
                session_id: session.0.to_string(),
                retain_audio: Some(true),
                languages: Vec::new(),
                onboarding: false,
                transcription_mode: TranscriptionMode::Batch,
                model: String::new(),
                base_url: String::new(),
                api_key: String::new(),
                keywords: Vec::new(),
                mic_device: None,
                participant_human_ids: Vec::new(),
                self_human_id: None,
                speaker_assignments: Vec::new(),
                capture_started_at_ms: None,
                preserve_existing_archive: false,
            },
            provider: String::new(),
            retention: Retention::Forever,
            memo: String::new(),
            recovery: None,
            setup: Some(super::super::config::Setup::Provider),
            substituted: None,
        };
        let transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        prepare(&runtime, &session, transcript.clone(), &config, 0)
            .await
            .unwrap();

        super::super::recovery::discard(
            &runtime,
            &vault,
            session.clone(),
            transcript,
            true,
            Activities::default(),
        )
        .await
        .unwrap();

        assert_eq!(count_prepared_rows(&runtime, session.0.as_ref()).await.0, 0);
        let query_id = session.0.to_string();
        let flagged: i64 = runtime
            .submit(move |services| async move {
                sqlx::query_scalar(
                    "SELECT json_extract(metadata_json, '$.untranscribed_audio')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(flagged, 1);
        assert!(audio_dir.join("audio.wav").exists());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_exit_while_finishing_audio_only_keeps_the_archive_out_of_retention() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-exit.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only, app exits".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        let audio_file = audio_dir.join("audio.wav");
        std::fs::write(&audio_file, b"RIFF-audio-only-recording").unwrap();
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &session,
            audio_dir.clone(),
            "cap-exit",
            &activities,
            false,
            0,
        )
        .await;
        {
            let mut state = state.lock().unwrap();
            state.exit_after_release = true;
            let active = state.lifecycle.active_mut().unwrap();
            active.transcription = Transcription::AudioOnly {
                setup: super::super::config::Setup::Provider,
                lost: None,
            };
            active.apply_active_event(
                TranscriptionMode::Batch,
                TranscriptionMode::Batch,
                None,
                true,
            );
        }
        assert!(
            handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: session_id.clone(),
                    audio_path: Some(audio_file.to_string_lossy().into_owned()),
                    error: None,
                },
                Some("cap-exit".into()),
            )
            .await
            .is_err()
        );
        drop(state);
        assert_eq!(count_prepared_rows(&runtime, &session_id).await.0, 1);

        let resolver: RecoveryResolver =
            Arc::new(|_, _| Box::pin(async { Err(failure("transcription isn't set up")) }));
        super::super::recovery::recover_startup(
            &runtime,
            storage.vault_base().unwrap(),
            Activities::default(),
            resolver,
        )
        .await
        .unwrap();

        let query_id = session_id.clone();
        let status: String = runtime
            .submit(move |services| async move {
                sqlx::query_scalar(
                    "SELECT json_extract(metadata_json, '$.transcript_status')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(status, "processing");
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_later_capture_in_the_note_keeps_earlier_untranscribed_audio_processing() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-only-then-live.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Audio only, then live".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        let audio_file = audio_dir.join("audio.wav");
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        for (capture_id, setup, archive) in [
            (
                "cap-audio-only",
                Some(super::super::config::Setup::Provider),
                b"RIFF-first-part".as_slice(),
            ),
            ("cap-live", None, b"RIFF-first-part-then-second".as_slice()),
        ] {
            std::fs::write(&audio_file, archive).unwrap();
            let state = prepare_listening_state(
                &runtime,
                &session,
                audio_dir.clone(),
                capture_id,
                &activities,
                false,
                0,
            )
            .await;
            if let Some(setup) = setup {
                let mut state = state.lock().unwrap();
                let active = state.lifecycle.active_mut().unwrap();
                active.transcription = Transcription::AudioOnly { setup, lost: None };
                active.apply_active_event(
                    TranscriptionMode::Batch,
                    TranscriptionMode::Batch,
                    None,
                    true,
                );
            }
            handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: session_id.clone(),
                    audio_path: Some(audio_file.to_string_lossy().into_owned()),
                    error: None,
                },
                Some(capture_id.into()),
            )
            .await
            .unwrap();
        }
        let query_id = session_id.clone();
        let status: String = runtime
            .submit(move |services| async move {
                sqlx::query_scalar(
                    "SELECT json_extract(metadata_json, '$.transcript_status')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(
            status, "processing",
            "the live capture transcribed only its own part of the archive"
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn live_capture_finalization_catalogs_retained_audio_marks_transcription_complete_and_deletes_cleanly()
     {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("audio-lifecycle.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Live Audio Lifecycle".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let audio_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        std::fs::create_dir_all(&audio_dir).unwrap();
        let audio_file = audio_dir.join("audio.wav");
        let audio_bytes = b"RIFF-live-recording-payload";
        std::fs::write(&audio_file, audio_bytes).unwrap();

        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();

        // 1. An incomplete stop still catalogs the retained recording on disk as `processing` so
        // retention will not remove it before recovery completes.
        let incomplete_state = prepare_listening_state(
            &runtime,
            &session,
            audio_dir.clone(),
            "cap-incomplete",
            &activities,
            true,
            0,
        )
        .await;
        let ended = SessionLifecycleEvent::Inactive {
            session_id: session_id.clone(),
            audio_path: Some(audio_file.to_string_lossy().into_owned()),
            error: None,
        };
        assert!(
            handle_lifecycle(
                &runtime,
                &incomplete_state,
                &meeting_router,
                &storage,
                ended,
                Some("cap-incomplete".into()),
            )
            .await
            .is_err()
        );

        let expected_attachment_id = format!("session-audio:{session_id}");
        let query_id = session_id.clone();
        let row = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "SELECT a.id, a.source_type, a.source_id, a.filename, a.content_type,
                                a.size_bytes, a.sha256, a.deleted_at,
                                json_extract(a.metadata_json, '$.transcript_status') AS status,
                                l.availability
                         FROM session_attachments a
                         JOIN attachment_local_state l ON l.attachment_id = a.id
                         WHERE a.session_id = ?"
                            .into(),
                        vec![json!(query_id)],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(row.len(), 1);
        assert_eq!(row[0]["id"], expected_attachment_id);
        assert_eq!(row[0]["source_type"], "session_audio");
        assert_eq!(row[0]["source_id"], "primary");
        assert_eq!(row[0]["filename"], "audio.wav");
        assert_eq!(row[0]["content_type"], "audio/wav");
        assert_eq!(row[0]["size_bytes"], audio_bytes.len() as i64);
        assert_eq!(row[0]["sha256"].as_str().map(str::len), Some(64));
        assert!(row[0]["deleted_at"].is_null());
        assert_eq!(row[0]["status"], "processing");
        assert_eq!(row[0]["availability"], "present");

        // Share audio eligibility depends on the cataloged local recording, not transcription
        // completion, so it already qualifies as soon as cataloging succeeds.
        let query_id = session_id.clone();
        let share_attachments_processing = runtime
            .submit(move |services| async move {
                crate::product::cloud::shared_attachments::load_session_share_attachments(
                    services.db.pool(),
                    &query_id,
                )
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let share_audio_before_complete =
            crate::product::sharing::share_audio_item(&share_attachments_processing, &[], None)
                .expect(
                    "cataloged recording must already qualify for Share audio while processing",
                );
        assert_eq!(
            share_audio_before_complete.id.as_ref(),
            expected_attachment_id
        );
        assert_eq!(
            share_audio_before_complete.source_type.as_ref(),
            "session_audio"
        );
        assert!(share_audio_before_complete.local_present);
        assert!(share_audio_before_complete.available);
        assert!(!share_audio_before_complete.included);

        // 2. Clean finalization independently marks transcription complete while keeping the
        // recording eligible for Share popover's "Share audio" toggle.
        let complete_state = prepare_listening_state(
            &runtime,
            &session,
            audio_dir.clone(),
            "cap-complete",
            &activities,
            false,
            0,
        )
        .await;
        let ended = SessionLifecycleEvent::Inactive {
            session_id: session_id.clone(),
            audio_path: Some(audio_file.to_string_lossy().into_owned()),
            error: None,
        };
        handle_lifecycle(
            &runtime,
            &complete_state,
            &meeting_router,
            &storage,
            ended,
            Some("cap-complete".into()),
        )
        .await
        .unwrap();

        let query_id = session_id.clone();
        let (status, share_attachments) = runtime
            .submit(move |services| async move {
                let status: String = sqlx::query_scalar(
                    "SELECT json_extract(metadata_json, '$.transcript_status')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)?;
                let attachments =
                    crate::product::cloud::shared_attachments::load_session_share_attachments(
                        services.db.pool(),
                        &query_id,
                    )
                    .await
                    .map_err(failure)?;
                Ok((status, attachments))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(status, "complete");

        let share_audio = crate::product::sharing::share_audio_item(&share_attachments, &[], None)
            .expect("cataloged live recording must remain in Share audio toggle");
        assert_eq!(share_audio.id.as_ref(), expected_attachment_id);
        assert_eq!(share_audio.source_type.as_ref(), "session_audio");
        assert!(share_audio.local_present);
        assert!(share_audio.available);
        assert!(!share_audio.included);

        // 3. Manual deletion tombstones `session_attachments`, deletes the file, marks local state
        // absent, and removes the recording from "Share audio" eligibility.
        super::super::upload::delete_audio(&runtime, audio_dir, session.clone())
            .await
            .unwrap();
        assert!(!audio_file.exists());

        let query_id = session_id.clone();
        let (deleted_rows, share_attachments_after) = runtime
            .submit(move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT a.deleted_at IS NOT NULL AS tombstoned, l.availability
                         FROM session_attachments a
                         JOIN attachment_local_state l ON l.attachment_id = a.id
                         WHERE a.session_id = ?"
                            .into(),
                        vec![json!(query_id)],
                    )
                    .await
                    .map_err(failure)?;
                let attachments =
                    crate::product::cloud::shared_attachments::load_session_share_attachments(
                        services.db.pool(),
                        &query_id,
                    )
                    .await
                    .map_err(failure)?;
                Ok((rows, attachments))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(deleted_rows.len(), 1);
        assert_eq!(deleted_rows[0]["tombstoned"], 1);
        assert_eq!(deleted_rows[0]["availability"], "absent");
        assert!(
            crate::product::sharing::share_audio_item(&share_attachments_after, &[], None)
                .is_none()
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn live_capture_in_nested_vault_folder_catalogs_audio_for_sharing_and_rejects_escape() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("nested-audio.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Nested Folder Recording".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let session_id = session.0.to_string();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let nested_dir = storage
            .vault_base()
            .unwrap()
            .join("sessions")
            .join("Projects")
            .join(&session_id);
        std::fs::create_dir_all(&nested_dir).unwrap();
        let audio_file = nested_dir.join("audio.mp3");
        let audio_bytes = b"ID3-nested-recording-payload";
        std::fs::write(&audio_file, audio_bytes).unwrap();

        // An audio path outside the resolved vault session directory must be rejected.
        let outside_file = dir.path().join("audio.mp3");
        std::fs::write(&outside_file, b"outside-vault-audio").unwrap();
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        let escaped_state = prepare_listening_state(
            &runtime,
            &session,
            nested_dir.clone(),
            "cap-escaped",
            &activities,
            false,
            0,
        )
        .await;
        handle_lifecycle(
            &runtime,
            &escaped_state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_id.clone(),
                audio_path: Some(outside_file.to_string_lossy().into_owned()),
                error: None,
            },
            Some("cap-escaped".into()),
        )
        .await
        .unwrap();
        let query_id = session_id.clone();
        let escaped_count: i64 = runtime
            .submit(move |services| async move {
                sqlx::query_scalar("SELECT COUNT(*) FROM session_attachments WHERE session_id = ?")
                    .bind(&query_id)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(escaped_count, 0);

        // Finalizing with the nested vault recording catalogs `session_audio` and makes it
        // shareable via `share_audio_item`.
        let nested_state = prepare_listening_state(
            &runtime,
            &session,
            nested_dir.clone(),
            "cap-nested",
            &activities,
            false,
            0,
        )
        .await;
        handle_lifecycle(
            &runtime,
            &nested_state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_id.clone(),
                audio_path: Some(audio_file.to_string_lossy().into_owned()),
                error: None,
            },
            Some("cap-nested".into()),
        )
        .await
        .unwrap();

        let query_id = session_id.clone();
        let (filename, size_bytes, status, share_attachments) = runtime
            .submit(move |services| async move {
                let (filename, size_bytes, status): (String, i64, String) = sqlx::query_as(
                    "SELECT filename, size_bytes,
                            json_extract(metadata_json, '$.transcript_status')
                     FROM session_attachments
                     WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL",
                )
                .bind(&query_id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)?;
                let attachments =
                    crate::product::cloud::shared_attachments::load_session_share_attachments(
                        services.db.pool(),
                        &query_id,
                    )
                    .await
                    .map_err(failure)?;
                Ok((filename, size_bytes, status, attachments))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(filename, "audio.mp3");
        assert_eq!(size_bytes, audio_bytes.len() as i64);
        assert_eq!(status, "complete");

        let share_audio = crate::product::sharing::share_audio_item(&share_attachments, &[], None)
            .expect("nested vault recording must appear in Share audio toggle");
        assert_eq!(
            share_audio.id.as_ref(),
            format!("session-audio:{session_id}")
        );
        assert!(share_audio.local_present);
        assert!(share_audio.available);

        runtime.shutdown().await.unwrap();
    }

    struct ToggleFailStorage {
        dir: PathBuf,
        fail_vault: Arc<std::sync::atomic::AtomicBool>,
    }

    impl StorageRuntime for ToggleFailStorage {
        fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            Ok(self.dir.clone())
        }
        fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
            if self.fail_vault.load(std::sync::atomic::Ordering::SeqCst) {
                Err(anlg_storage::Error::DataDirUnavailable)
            } else {
                Ok(self.dir.join("vault"))
            }
        }
    }

    #[tokio::test]
    async fn late_active_event_after_failed_start_does_not_resurrect_listening_or_block_new_capture()
     {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let session_id = format!("s-late-active-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("late-active.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let insert_id = session_id.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Late Active')".into(),
                        vec![json!(insert_id)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage.clone(),
            batch_fixture_resolver(),
        )
        .unwrap();
        let session = SessionId(session_id.as_str().into());
        capture.set_account(Some("acct-1".into()));

        let aborted_capture_id = Arc::new(Mutex::new(None::<String>));
        let recorded_id = aborted_capture_id.clone();
        let switch_capture = capture.clone();
        capture.state.lock().unwrap().before_root_start_hook = Some(Box::new(move || {
            let id = switch_capture
                .active_capture()
                .expect("capture should be registered before root start")
                .capture_id;
            *recorded_id.lock().unwrap() = Some(id);
            switch_capture.set_account(Some("acct-2".into()));
        }));

        assert!(
            capture
                .start(session.clone())
                .unwrap()
                .await
                .unwrap()
                .is_err()
        );
        let aborted_id = aborted_capture_id.lock().unwrap().clone().unwrap();
        assert_eq!(capture.take_update(0).phase, Phase::Failed);
        assert!(!capture.is_active(&session));
        assert!(!(capture.active_probe())());

        // Deliver late/queued Active events for the aborted capture (both tagged and untagged):
        // neither may resurrect zombie Phase::Listening or block the next start.
        for candidate_id in [Some(aborted_id.clone()), None] {
            handle_lifecycle(
                &runtime,
                &capture.state,
                capture.meeting_router(),
                &storage,
                SessionLifecycleEvent::Active {
                    session_id: session_id.clone(),
                    requested_transcription_mode: TranscriptionMode::Live,
                    current_transcription_mode: TranscriptionMode::Live,
                    error: None,
                },
                candidate_id,
            )
            .await
            .unwrap();
            assert_eq!(capture.take_update(0).phase, Phase::Failed);
            assert!(!capture.is_active(&session));
            assert!(!(capture.active_probe())());
        }

        // Starting a fresh capture on the same session must succeed cleanly and stay immune to
        // stale lifecycle events carrying the aborted capture's id.
        capture
            .start(session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while capture.take_update(0).phase != Phase::Listening {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let current = capture
            .active_capture()
            .expect("fresh capture should be active");
        assert_ne!(current.capture_id, aborted_id);

        for stale in [
            SessionLifecycleEvent::Finalizing {
                session_id: session_id.clone(),
            },
            SessionLifecycleEvent::Inactive {
                session_id: session_id.clone(),
                audio_path: None,
                error: Some("stale_failure".into()),
            },
        ] {
            handle_lifecycle(
                &runtime,
                &capture.state,
                capture.meeting_router(),
                &storage,
                stale,
                Some(aborted_id.clone()),
            )
            .await
            .unwrap();
        }
        assert_eq!(capture.take_update(0).phase, Phase::Listening);
        assert_eq!(
            capture.active_capture().map(|c| c.capture_id),
            Some(current.capture_id)
        );

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn consecutive_failed_starts_past_persistence_cap_do_not_brick_subsequent_capture() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("persistence-cap.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let session_ids: Vec<String> = (0..19)
            .map(|index| format!("s-cap-{index}-{}", uuid::Uuid::new_v4()))
            .collect();
        let insert_ids = session_ids.clone();
        runtime
            .submit(move |services| async move {
                for id in insert_ids {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES (?, 'Cap Test')".into(),
                            vec![json!(id)],
                        )
                        .await
                        .map_err(failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let fail_vault = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(ToggleFailStorage {
                dir: dir.path().to_path_buf(),
                fail_vault: fail_vault.clone(),
            }),
            batch_fixture_resolver(),
        )
        .unwrap();

        // Trigger 18 consecutive non-CaptureEnded RootActor start failures after PersistenceGroup
        // membership has been acquired, exceeding the 16-member cap.
        for session_id in &session_ids[..18] {
            let toggle = fail_vault.clone();
            capture.state.lock().unwrap().before_root_start_hook = Some(Box::new(move || {
                toggle.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
            let err = capture
                .start(SessionId(session_id.as_str().into()))
                .unwrap()
                .await
                .unwrap()
                .unwrap_err();
            fail_vault.store(false, std::sync::atomic::Ordering::SeqCst);
            assert!(
                !matches!(err, ServiceError::Busy),
                "failed starts must retire persistence slots rather than exhausting capacity: {err}"
            );
            assert_eq!(capture.take_update(0).phase, Phase::Failed);
        }

        // The 19th start must succeed cleanly instead of being bricked by PersistenceGroup::Busy.
        let final_session = SessionId(session_ids[18].as_str().into());
        capture
            .start(final_session.clone())
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while capture.take_update(0).phase != Phase::Listening {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            capture.active_capture().map(|c| c.session_id),
            Some(session_ids[18].clone())
        );

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        runtime.shutdown().await.unwrap();
    }

    /// Back-to-back meetings: Record right after Stop failed with Busy ("queue full") until the
    /// last recording had finished saving.
    #[tokio::test]
    async fn record_starts_while_the_previous_recording_is_still_saving() {
        use crate::meeting::live::{LiveState, SessionMode};

        fn listening(capture: &CaptureService, session: &SessionId) -> bool {
            let update = capture.take_update(0);
            update.phase == Phase::Listening && update.session.as_ref() == Some(session)
        }
        async fn wait_listening(capture: &CaptureService, session: &SessionId) {
            tokio::time::timeout(Duration::from_secs(15), async {
                while !listening(capture, session) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
        async fn record_then_start(
            capture: &CaptureService,
            note: &SessionId,
            next: &SessionId,
        ) -> SavedInBackground {
            capture.start(note.clone()).unwrap().await.unwrap().unwrap();
            wait_listening(capture, note).await;
            let (release, gate) = oneshot::channel();
            capture.state.lock().unwrap().finish_gate = Some(gate);
            capture.stop().unwrap().await.unwrap().unwrap();
            let started =
                tokio::time::timeout(Duration::from_secs(5), capture.start(next.clone()).unwrap())
                    .await;
            assert!(
                matches!(started, Ok(Ok(Ok(())))),
                "Record must start while the last recording saves: {started:?}"
            );
            wait_listening(capture, next).await;
            assert_eq!(capture.saving_in_background(), vec![note.clone()]);
            let mut live = LiveState::default();
            live.refresh(capture);
            assert_eq!(
                live.session_mode(note),
                SessionMode::Finalizing,
                "the saving note must not offer Record again"
            );
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while !capture.saving_in_background().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            live.refresh(capture);
            assert_eq!(live.session_mode(note), SessionMode::Inactive);
            assert_eq!(live.session_mode(next), SessionMode::Active);
            let mut saved = capture.take_saved_in_background();
            assert_eq!(saved.len(), 1);
            assert!(
                listening(capture, next),
                "saving the last recording must not end the new one"
            );
            saved.pop().unwrap()
        }

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("back-to-back.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let [first, second, third] = ["first", "second", "third"]
            .map(|name| SessionId(format!("s-{name}-{}", uuid::Uuid::new_v4()).into()));
        let ids = [&first, &second, &third].map(|session| session.0.to_string());
        runtime
            .submit(move |services| async move {
                for id in ids {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES (?, 'Back to back')".into(),
                            vec![json!(id)],
                        )
                        .await
                        .map_err(failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        // A recording that runs long under load has audio to transcribe at Stop.
        let (provider_url, provider) = serve_transcribing_provider().await;
        let recovery = deepgram_resolver(provider_url);
        let batch = batch_fixture_resolver();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(0)),
            Arc::new(DirStorage(dir.path().to_path_buf())),
            Arc::new(move |session| {
                let config = batch(session);
                // The first recording has no batch recovery adapter, so its save fails.
                let recovery = (starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0)
                    .then(|| recovery.clone());
                Box::pin(async move {
                    let mut config = config.await?;
                    config.recovery = recovery;
                    Ok(config)
                })
            }),
        )
        .unwrap();

        let saved = record_then_start(&capture, &first, &second).await;
        assert_eq!(saved.session, first);
        assert!(saved.error.is_some());
        assert!(
            capture
                .failed_in_background(std::slice::from_ref(&first))
                .is_some()
        );
        capture.stop_and_wait_settled_for_test().await;

        // The same note saves in the background again, so a quit waiting on it must not see the
        // earlier failure.
        let saved = record_then_start(&capture, &first, &third).await;
        assert_eq!(saved.session, first);
        assert!(saved.error.is_none(), "{:?}", saved.error);
        assert!(
            capture
                .failed_in_background(std::slice::from_ref(&first))
                .is_none()
        );

        capture.stop_and_wait_settled_for_test().await;
        drop(capture);
        provider.abort();
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_repair_while_recording_is_not_rerun_every_few_seconds() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("repair-loop.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = SessionId(format!("s-repair-loop-{}", uuid::Uuid::new_v4()).into());
        let session_dir = dir.path().join("session");
        let chunks_dir = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks_dir).unwrap();
        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &session,
            session_dir,
            "cap-repair-loop",
            &activities,
            true,
            0,
        )
        .await;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = attempts.clone();
        let resolver: RecoveryResolver = Arc::new(move |_, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(failure("whisper.cpp: invalid base URL")) })
        });
        let (transcript, started) = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver);
            (active.transcript.clone(), active.repair.started)
        };
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer =
            hound::WavWriter::create(chunks_dir.join(format!("{started}-0-1000-0.mp3")), spec)
                .unwrap();
        for _ in 0..3_200 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();

        let repair = tokio::spawn(repair_while_capturing(
            runtime.clone(),
            state.clone(),
            transcript,
            Duration::from_millis(10),
        ));
        tokio::time::timeout(Duration::from_secs(5), repair)
            .await
            .expect("a failed pass ends the background repair")
            .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let guard = state.lock().unwrap();
        let error = guard.lifecycle.active().unwrap().error.as_ref().unwrap();
        assert!(error.to_string().contains("invalid base URL"), "{error}");
    }

    #[tokio::test]
    async fn zero_chunk_stop_and_exact_or_late_incident_repair_clear_incomplete() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("repair-progress.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        // 1. Zero-chunk stop in batch mode with a configured recovery adapter must finalize to
        // Phase::Idle rather than stranding the session as incomplete.
        let zero_session_id = format!("s-zero-chunk-{}", uuid::Uuid::new_v4());
        let insert_zero = zero_session_id.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO sessions (id, title) VALUES (?, 'Zero Chunk')".into(),
                        vec![json!(insert_zero)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let unused_recovery: RecoveryResolver = Arc::new(|_, _| {
            Box::pin(async { Err(failure("zero-chunk stop should not invoke batch recovery")) })
        });
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(SilentAudio(anlg_audio_mock::MockAudio::new(0))),
            storage.clone(),
            Arc::new(move |session| {
                let recovery = unused_recovery.clone();
                Box::pin(async move {
                    Ok(CaptureConfig {
                        params: SessionParams {
                            session_id: session.0.to_string(),
                            retain_audio: Some(true),
                            languages: Vec::new(),
                            onboarding: false,
                            transcription_mode: TranscriptionMode::Batch,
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
                        retention: Retention::Forever,
                        memo: String::new(),
                        recovery: Some(recovery),
                        setup: None,
                        substituted: None,
                    })
                })
            }),
        )
        .unwrap();

        let zero_session = SessionId(zero_session_id.as_str().into());
        capture.start(zero_session).unwrap().await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while capture.take_update(0).phase != Phase::Listening {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        capture.stop().unwrap().await.unwrap().unwrap();
        let saved = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let update = capture.take_update(0);
                assert_ne!(update.phase, Phase::Failed, "{:?}", update.error);
                if update.phase == Phase::Idle {
                    break update;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            saved.audio_stopped_at_ms, None,
            "a Stop after the 5 s capture watchdog saves as an audio outage instead"
        );
        let (zero_markers, _) = count_prepared_rows(&runtime, &zero_session_id).await;
        assert_eq!(zero_markers, 0);
        drop(capture);

        // 2. Exact boundary (`recovered_through == through`) clears incomplete during capture, and
        // a late incident (`through > gap.end`) clears incomplete once Finalizing drains every
        // chunk on disk.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let headers = loop {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&data[..headers]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while data.len() < headers + length {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                    }
                    let body = json!({
                        "metadata": {},
                        "results": {
                            "channels": [{
                                "alternatives": [{
                                    "transcript": "recovered",
                                    "confidence": 1.0,
                                    "words": [{
                                        "word": "recovered",
                                        "start": 0.0,
                                        "end": 0.2,
                                        "confidence": 1.0,
                                        "speaker": 0
                                    }]
                                }]
                            }]
                        }
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });

        let repair_session = SessionId(format!("s-repair-{}", uuid::Uuid::new_v4()).into());
        let session_dir =
            session_directory(&storage.vault_base().unwrap(), &repair_session).unwrap();
        let chunks_dir = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks_dir).unwrap();

        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &repair_session,
            session_dir.clone(),
            "cap-repair-bounds",
            &activities,
            false,
            0,
        )
        .await;
        let resolver_url = server_url.clone();
        let resolver: RecoveryResolver = Arc::new(move |session, path| {
            let base_url = resolver_url.clone();
            Box::pin(async move {
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        });
        let started = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver);
            active
                .repair_progress
                .record_incident(1_000, IncidentKind::Transcription);
            active.repair.started
        };

        let write_wav = |path: &std::path::Path| {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(path, spec).unwrap();
            for _ in 0..3_200 {
                writer.write_sample(0_i16).unwrap();
            }
            writer.finalize().unwrap();
        };

        // Chunk ends at exact boundary `gap.end == 1_000 == through_ms`.
        write_wav(&chunks_dir.join(format!("{started}-0-1000-0.mp3")));
        repair_current_once(&runtime, &state, RepairPass::DuringCapture)
            .await
            .unwrap();
        assert!(
            !state
                .lock()
                .unwrap()
                .lifecycle
                .active()
                .unwrap()
                .repair_progress
                .is_incomplete(),
            "recovered_through == through must clear incomplete"
        );

        // Late incident (`through_ms == 2_500 > gap.end == 2_000`) must still finalize cleanly once
        // the stopped recorder's final chunk has been repaired.
        write_wav(&chunks_dir.join(format!("{started}-1000-2000-1000.mp3")));
        {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active
                .repair_progress
                .record_incident(2_500, IncidentKind::Transcription);
            active.repair.recovery.incident();
        }
        let (_meeting_runtime, meeting_router) = test_meeting();
        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: repair_session.0.to_string(),
                audio_path: None,
                error: None,
            },
            Some("cap-repair-bounds".into()),
        )
        .await
        .unwrap();
        assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Idle);
        let (repair_markers, _) = count_prepared_rows(&runtime, repair_session.0.as_ref()).await;
        assert_eq!(repair_markers, 0);

        server_task.abort();
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn batch_fallback_during_finalizing_repairs_or_preserves_untranscribed_audio() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("finalizing-fallback.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let headers = loop {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&data[..headers]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while data.len() < headers + length {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                    }
                    let body = json!({
                        "metadata": {},
                        "results": {
                            "channels": [{
                                "alternatives": [{
                                    "transcript": "repaired",
                                    "confidence": 1.0,
                                    "words": [{
                                        "word": "repaired",
                                        "start": 0.0,
                                        "end": 0.3,
                                        "confidence": 1.0,
                                        "speaker": 0
                                    }]
                                }]
                            }]
                        }
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });

        let write_wav = |path: &std::path::Path| {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(path, spec).unwrap();
            for _ in 0..3_200 {
                writer.write_sample(0_i16).unwrap();
            }
            writer.finalize().unwrap();
        };

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();

        // 1. With a batch recovery adapter, Finalizing -> matching batch-fallback Active -> Inactive
        // stays in Finalizing without overwriting its status and repairs the untranscribed chunk.
        let repaired_session = SessionId(format!("s-fin-repair-{}", uuid::Uuid::new_v4()).into());
        let repaired_dir =
            session_directory(&storage.vault_base().unwrap(), &repaired_session).unwrap();
        let repaired_chunks = repaired_dir.join("audio-recovery");
        std::fs::create_dir_all(&repaired_chunks).unwrap();
        let state = prepare_listening_state(
            &runtime,
            &repaired_session,
            repaired_dir,
            "cap-fin-repair",
            &activities,
            false,
            0,
        )
        .await;
        let resolver_url = server_url.clone();
        let resolver: RecoveryResolver = Arc::new(move |session, path| {
            let base_url = resolver_url.clone();
            Box::pin(async move {
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        });
        let (started, transcript_id) = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver);
            (active.repair.started, active.transcript.clone())
        };
        let chunk_path = repaired_chunks.join(format!("{started}-0-1000-0.mp3"));
        write_wav(&chunk_path);

        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Finalizing {
                session_id: repaired_session.0.to_string(),
            },
            Some("cap-fin-repair".into()),
        )
        .await
        .unwrap();
        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Active {
                session_id: repaired_session.0.to_string(),
                requested_transcription_mode: TranscriptionMode::Live,
                current_transcription_mode: TranscriptionMode::Batch,
                error: Some(DegradedError::ConnectionTimeout),
            },
            Some("cap-fin-repair".into()),
        )
        .await
        .unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.lifecycle.phase(), Phase::Finalizing);
            let active = guard.lifecycle.active().unwrap();
            assert_eq!(active.status.as_ref(), "Finalizing transcript…");
            assert!(active.transcription.batch());
            assert_eq!(active.transcription.live_active(), Some(false));
            assert!(matches!(
                active.transcription.degraded(),
                Some(DegradedError::ConnectionTimeout)
            ));
            assert!(active.repair_progress.is_incomplete());
        }
        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: repaired_session.0.to_string(),
                audio_path: None,
                error: None,
            },
            Some("cap-fin-repair".into()),
        )
        .await
        .unwrap();
        assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Idle);
        let snapshot = TranscriptStore(runtime.clone())
            .snapshot(transcript_id)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(snapshot.words.len(), 1);
        assert_eq!(snapshot.words[0].text.trim(), "repaired");

        // 2. Without a batch recovery adapter, the same ordering fails finalization and preserves
        // both the untranscribed audio chunk and the recovery marker rather than releasing them.
        let preserved_session =
            SessionId(format!("s-fin-preserve-{}", uuid::Uuid::new_v4()).into());
        let preserved_dir =
            session_directory(&storage.vault_base().unwrap(), &preserved_session).unwrap();
        let preserved_chunks = preserved_dir.join("audio-recovery");
        std::fs::create_dir_all(&preserved_chunks).unwrap();
        let preserved_state = prepare_listening_state(
            &runtime,
            &preserved_session,
            preserved_dir,
            "cap-fin-preserve",
            &activities,
            false,
            0,
        )
        .await;
        let preserved_started = preserved_state
            .lock()
            .unwrap()
            .lifecycle
            .active()
            .unwrap()
            .repair
            .started;
        let preserved_chunk = preserved_chunks.join(format!("{preserved_started}-0-1000-0.mp3"));
        write_wav(&preserved_chunk);

        handle_lifecycle(
            &runtime,
            &preserved_state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Finalizing {
                session_id: preserved_session.0.to_string(),
            },
            Some("cap-fin-preserve".into()),
        )
        .await
        .unwrap();
        handle_lifecycle(
            &runtime,
            &preserved_state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Active {
                session_id: preserved_session.0.to_string(),
                requested_transcription_mode: TranscriptionMode::Live,
                current_transcription_mode: TranscriptionMode::Batch,
                error: Some(DegradedError::ConnectionTimeout),
            },
            Some("cap-fin-preserve".into()),
        )
        .await
        .unwrap();
        assert!(
            handle_lifecycle(
                &runtime,
                &preserved_state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: preserved_session.0.to_string(),
                    audio_path: None,
                    error: None,
                },
                Some("cap-fin-preserve".into()),
            )
            .await
            .is_err()
        );
        assert_eq!(
            preserved_state.lock().unwrap().lifecycle.phase(),
            Phase::Failed
        );
        assert!(
            preserved_chunk.exists(),
            "untranscribed chunk must not be released when batch fallback happens during Finalizing"
        );
        let (preserved_markers, _) =
            count_prepared_rows(&runtime, preserved_session.0.as_ref()).await;
        assert_eq!(preserved_markers, 1);

        server_task.abort();
        runtime.shutdown().await.unwrap();
    }

    type SentryReports = Arc<std::sync::Mutex<Vec<::sentry::protocol::Event<'static>>>>;

    /// A hub of the test's own, bound with `SentryFutureExt::bind_hub`, so reports from other
    /// tests running at the same time never reach this test's sink.
    fn capture_sentry_reports() -> (SentryReports, Arc<::sentry::Hub>) {
        let reports = SentryReports::default();
        let sink = reports.clone();
        let client = ::sentry::Client::from(::sentry::apply_defaults(::sentry::ClientOptions {
            dsn: "https://public@example.ingest.sentry.io/123456"
                .parse()
                .ok(),
            before_send: Some(Arc::new(move |event| {
                sink.lock().unwrap().push(event);
                None
            })),
            ..Default::default()
        }));
        let hub = Arc::new(::sentry::Hub::new(Some(Arc::new(client)), Arc::default()));
        (reports, hub)
    }

    /// A batch provider that answers every request with 503 once it has read the body.
    async fn serve_unavailable_provider() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..count]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let complete = text.find("\r\n\r\n").is_some_and(|end| {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                        request.len() >= end + 4 + length
                    });
                    if count == 0 || complete {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        (url, task)
    }

    /// A batch provider that answers every request with a one-word Deepgram transcript.
    async fn serve_transcribing_provider() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..count]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let complete = text.find("\r\n\r\n").is_some_and(|end| {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                        request.len() >= end + 4 + length
                    });
                    if count == 0 || complete {
                        break;
                    }
                }
                let body = json!({
                    "metadata": {},
                    "results": {
                        "channels": [{
                            "alternatives": [{
                                "transcript": "recovered",
                                "confidence": 1.0,
                                "words": [{
                                    "word": "recovered",
                                    "start": 0.0,
                                    "end": 0.2,
                                    "confidence": 1.0,
                                    "speaker": 0
                                }]
                            }]
                        }]
                    }
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, task)
    }

    fn deepgram_resolver(base_url: String) -> RecoveryResolver {
        Arc::new(move |session, path| {
            let base_url = base_url.clone();
            Box::pin(async move {
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        })
    }

    fn write_silent_chunk(path: PathBuf) {
        let mut writer = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..3_200 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_failed_finalizing_repair_sends_one_report_tagged_with_its_kind() {
        use ::sentry::SentryFutureExt;

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let _consent = crate::telemetry::consent_test_guard();
        let (reports, hub) = capture_sentry_reports();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("finalizing-failure.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (server_url, server_task) = serve_unavailable_provider().await;

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();
        let session = SessionId(format!("s-fin-fail-{}", uuid::Uuid::new_v4()).into());
        let session_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        let chunks = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks).unwrap();
        let state = prepare_listening_state(
            &runtime,
            &session,
            session_dir,
            "cap-fin-fail",
            &activities,
            false,
            0,
        )
        .await;
        let started = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(deepgram_resolver(server_url));
            active.repair.started
        };
        write_silent_chunk(chunks.join(format!("{started}-0-1000-0.mp3")));

        crate::telemetry::set_crash_reporting_enabled(true);
        let finished = async {
            for event in [
                SessionLifecycleEvent::Finalizing {
                    session_id: session.0.to_string(),
                },
                SessionLifecycleEvent::Active {
                    session_id: session.0.to_string(),
                    requested_transcription_mode: TranscriptionMode::Live,
                    current_transcription_mode: TranscriptionMode::Batch,
                    error: Some(DegradedError::ConnectionTimeout),
                },
            ] {
                handle_lifecycle(
                    &runtime,
                    &state,
                    &meeting_router,
                    &storage,
                    event,
                    Some("cap-fin-fail".into()),
                )
                .await
                .unwrap();
            }
            handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: session.0.to_string(),
                    audio_path: None,
                    error: None,
                },
                Some("cap-fin-fail".into()),
            )
            .await
        }
        .bind_hub(hub)
        .await;
        crate::telemetry::set_crash_reporting_enabled(false);
        server_task.abort();
        runtime.shutdown().await.unwrap();

        assert!(finished.is_err());
        let reports = std::mem::take(&mut *reports.lock().unwrap());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].message.as_deref(), Some("transcription"));
        assert_eq!(
            reports[0].tags.get("error.code").map(String::as_str),
            Some("provider_unavailable")
        );
    }

    #[test]
    fn a_batch_stopped_by_cancellation_is_a_cancellation_not_a_failure() {
        let cancelled = anlg_listener2_core::Error::from(
            anlg_listener2_core::BatchFailure::DirectRequestFailed {
                provider: "deepgram".into(),
                kind: BatchFailureKind::Cancelled,
                message: "cancelled".into(),
            },
        );
        assert!(matches!(
            TranscriptionError::from(cancelled),
            TranscriptionError {
                error: ServiceError::Cancelled,
                kind: None
            }
        ));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn inherited_repair_leaves_audio_recorded_without_transcription_for_recovery() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("inherited-audio-only.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let activities = Activities::default();
        let session = SessionId(format!("s-inh-audio-only-{}", uuid::Uuid::new_v4()).into());
        let session_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        let chunks = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks).unwrap();
        let state = prepare_listening_state(
            &runtime,
            &session,
            session_dir,
            "cap-inh-audio-only",
            &activities,
            false,
            0,
        )
        .await;
        let target = |transcript: Arc<str>, started: u64, audio_only: Option<u64>| CaptureTarget {
            transcript,
            started: started as i64,
            provider: String::new(),
            model: String::new(),
            memo: String::new(),
            created_at: None,
            owner_user_id: String::new(),
            retained: true,
            exact_chunk_stamp: true,
            allow_legacy_pre_start: false,
            audio_only,
        };
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requested.clone();
        let (repair, primary, audio_only, ordinary) = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            let audio_only = active.repair.started - 60_000;
            let ordinary = active.repair.started - 30_000;
            active.repair.resolver = Some(Arc::new(move |_, path: PathBuf| {
                seen.lock().unwrap().push(path);
                Box::pin(async { Err(failure("provider is offline")) })
            }));
            active.repair.earliest = audio_only;
            active.repair.inherited = vec![
                target(
                    format!("t-audio-only-{}", uuid::Uuid::new_v4()).into(),
                    audio_only,
                    Some(0),
                ),
                target(
                    format!("t-ordinary-{}", uuid::Uuid::new_v4()).into(),
                    ordinary,
                    None,
                ),
            ];
            let primary = target(active.transcript.clone(), active.repair.started, None);
            (active.repair.clone(), primary, audio_only, ordinary)
        };
        let audio_only_chunk = chunks.join(format!("{audio_only}-0-1000-0.mp3"));
        let ordinary_chunk = chunks.join(format!("{ordinary}-0-1000-0.mp3"));
        write_silent_chunk(audio_only_chunk.clone());
        write_silent_chunk(ordinary_chunk.clone());

        repair_inherited_once(&runtime, &session, &repair, &primary).await;

        assert_eq!(*requested.lock().unwrap(), vec![ordinary_chunk]);
        assert!(audio_only_chunk.exists());
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_failed_inherited_repair_sends_one_report_tagged_with_its_kind() {
        use ::sentry::SentryFutureExt;

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let _consent = crate::telemetry::consent_test_guard();
        let (reports, hub) = capture_sentry_reports();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("inherited-failure.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (server_url, server_task) = serve_unavailable_provider().await;

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let activities = Activities::default();
        let session = SessionId(format!("s-inh-fail-{}", uuid::Uuid::new_v4()).into());
        let session_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        let chunks = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks).unwrap();
        let state = prepare_listening_state(
            &runtime,
            &session,
            session_dir,
            "cap-inh-fail",
            &activities,
            false,
            0,
        )
        .await;
        let target = |transcript: Arc<str>, started: u64| CaptureTarget {
            transcript,
            started: started as i64,
            provider: "deepgram".into(),
            model: "nova-3".into(),
            memo: String::new(),
            created_at: None,
            owner_user_id: String::new(),
            retained: false,
            exact_chunk_stamp: true,
            allow_legacy_pre_start: false,
            audio_only: None,
        };
        let (repair, primary, earlier) = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            let earlier = active.repair.started - 60_000;
            active.repair.resolver = Some(deepgram_resolver(server_url));
            active.repair.earliest = earlier;
            active.repair.inherited = vec![target(
                format!("t-inherited-{}", uuid::Uuid::new_v4()).into(),
                earlier,
            )];
            let primary = target(active.transcript.clone(), active.repair.started);
            (active.repair.clone(), primary, earlier)
        };
        write_silent_chunk(chunks.join(format!("{earlier}-0-1000-0.mp3")));

        crate::telemetry::set_crash_reporting_enabled(true);
        repair_inherited_once(&runtime, &session, &repair, &primary)
            .bind_hub(hub)
            .await;
        crate::telemetry::set_crash_reporting_enabled(false);
        server_task.abort();
        runtime.shutdown().await.unwrap();

        let reports = std::mem::take(&mut *reports.lock().unwrap());
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0]
                .tags
                .get("anarlog.error.stage")
                .map(String::as_str),
            Some("inherited_repair")
        );
        // The repair runs on the current provider settings, not the earlier capture's provider.
        assert_eq!(reports[0].tags.get("anarlog.stt.provider.name"), None);
        assert_eq!(
            reports[0].tags.get("error.code").map(String::as_str),
            Some("provider_unavailable")
        );
    }

    #[tokio::test]
    async fn zero_chunk_stop_after_capture_outage_saves_unless_a_part_is_pending() {
        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("zero-chunk-outage.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        for part_pending in [false, true] {
            let session = SessionId(format!("s-outage-zero-{}", uuid::Uuid::new_v4()).into());
            let session_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
            let recovery_dir = session_dir.join("audio-recovery");
            std::fs::create_dir_all(&recovery_dir).unwrap();

            let activities = Activities::default();
            let state = prepare_listening_state(
                &runtime,
                &session,
                session_dir,
                "cap-outage-zero",
                &activities,
                false,
                0,
            )
            .await;
            let unused_recovery: RecoveryResolver = Arc::new(|_, _| {
                Box::pin(async { Err(failure("zero-chunk outage has no audio chunk to repair")) })
            });
            let started = {
                let mut guard = state.lock().unwrap();
                let active = guard.lifecycle.active_mut().unwrap();
                active.repair.resolver = Some(unused_recovery);
                active.repair.started
            };
            let part = recovery_dir.join(format!("{started}-1000-1000.part"));
            if part_pending {
                std::fs::write(&part, b"unfinalized-audio").unwrap();
            }

            let (events, _receiver) = mpsc::channel(4);
            let (meeting_runtime, meeting_router) = test_meeting();
            let adapter = Adapter {
                runtime: None,
                storage: storage.clone(),
                state: state.clone(),
                meeting_runtime,
                meeting_router: meeting_router.clone(),
                events,
                overload: tokio::sync::Notify::new(),
            };
            adapter.emit_error(SessionErrorEvent::AudioError {
                session_id: session.0.to_string(),
                error: "audio_capture_unavailable".into(),
                device: None,
                is_fatal: false,
            });
            {
                let guard = state.lock().unwrap();
                let active = guard.lifecycle.active().unwrap();
                assert!(active.health.unavailable);
                assert!(active.repair_progress.is_incomplete());
            }

            let stopped = handle_lifecycle(
                &runtime,
                &state,
                &meeting_router,
                &storage,
                SessionLifecycleEvent::Inactive {
                    session_id: session.0.to_string(),
                    audio_path: None,
                    error: None,
                },
                Some("cap-outage-zero".into()),
            )
            .await;
            let (markers, _) = count_prepared_rows(&runtime, session.0.as_ref()).await;
            if part_pending {
                let err = stopped.unwrap_err();
                assert!(
                    err.to_string().contains("incomplete"),
                    "unexpected error: {err}"
                );
                assert_eq!(state.lock().unwrap().lifecycle.phase(), Phase::Failed);
                assert!(part.exists(), "a pending part stays for recovery");
                assert_eq!(markers, 1, "a pending part keeps its recovery marker");
            } else {
                stopped.unwrap();
                assert!(matches!(
                    &state.lock().unwrap().lifecycle,
                    Lifecycle::Idle(IdleState::Saved {
                        audio_stopped_at_ms: Some(_),
                        ..
                    })
                ));
                assert_eq!(
                    markers, 0,
                    "a capture outage with no chunk left to repair has nothing to recover"
                );
            }
        }

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn earlier_chunk_repair_before_unresolved_audio_source_outage_saves_the_recording() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("outage-earlier-chunk.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let headers = loop {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&data[..headers]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while data.len() < headers + length {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                    }
                    let body = json!({
                        "metadata": {},
                        "results": {
                            "channels": [{
                                "alternatives": [{
                                    "transcript": "earlier",
                                    "confidence": 1.0,
                                    "words": [{
                                        "word": "earlier",
                                        "start": 0.0,
                                        "end": 0.4,
                                        "confidence": 1.0,
                                        "speaker": 0
                                    }]
                                }]
                            }]
                        }
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let session = SessionId(format!("s-outage-chunk-{}", uuid::Uuid::new_v4()).into());
        let session_dir = session_directory(&storage.vault_base().unwrap(), &session).unwrap();
        let chunks_dir = session_dir.join("audio-recovery");
        std::fs::create_dir_all(&chunks_dir).unwrap();

        let activities = Activities::default();
        let state = prepare_listening_state(
            &runtime,
            &session,
            session_dir,
            "cap-outage-chunk",
            &activities,
            false,
            0,
        )
        .await;
        let resolver_url = server_url.clone();
        let resolver: RecoveryResolver = Arc::new(move |session, path| {
            let base_url = resolver_url.clone();
            Box::pin(async move {
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        });
        let (started, transcript_id) = {
            let mut guard = state.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver);
            // Simulate 15 s elapsed when the watchdog reports audio_capture_unavailable after
            // frames stopped at 10 s.
            active.capture_start = Instant::now()
                .checked_sub(Duration::from_secs(15))
                .unwrap_or_else(Instant::now);
            (active.repair.started, active.transcript.clone())
        };

        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer =
            hound::WavWriter::create(chunks_dir.join(format!("{started}-0-10000-0.mp3")), spec)
                .unwrap();
        for _ in 0..3_200 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();

        let (events, _receiver) = mpsc::channel(4);
        let (meeting_runtime, meeting_router) = test_meeting();
        let adapter = Adapter {
            runtime: None,
            storage: storage.clone(),
            state: state.clone(),
            meeting_runtime,
            meeting_router: meeting_router.clone(),
            events,
            overload: tokio::sync::Notify::new(),
        };
        adapter.emit_error(SessionErrorEvent::AudioError {
            session_id: session.0.to_string(),
            error: "audio_capture_unavailable".into(),
            device: None,
            is_fatal: false,
        });

        handle_lifecycle(
            &runtime,
            &state,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session.0.to_string(),
                audio_path: None,
                error: None,
            },
            Some("cap-outage-chunk".into()),
        )
        .await
        .unwrap();
        assert!(matches!(
            &state.lock().unwrap().lifecycle,
            Lifecycle::Idle(IdleState::Saved {
                audio_stopped_at_ms: Some(15_000..),
                ..
            })
        ));
        let (markers, _) = count_prepared_rows(&runtime, session.0.as_ref()).await;
        assert_eq!(
            markers, 0,
            "repairing every chunk before an unresolved audio-source outage leaves nothing to recover"
        );
        let snapshot = TranscriptStore(runtime.clone())
            .snapshot(transcript_id)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            snapshot
                .words
                .iter()
                .any(|word| word.text.trim() == "earlier"),
            "earlier 0-10s chunk should still be salvaged into the transcript"
        );

        server_task.abort();
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn unrecovered_audio_source_outage_still_needs_repair_through_a_storage_failure() {
        use IncidentKind::{AudioBoundary, AudioStorage, SourceOutage};
        for (incidents, recovered_through_ms, stopped_at) in [
            (
                [(20_000, AudioStorage), (30_000, SourceOutage)],
                10_000,
                None,
            ),
            (
                [(20_000, AudioStorage), (30_000, SourceOutage)],
                20_000,
                Some(30_000),
            ),
            (
                [(30_000, SourceOutage), (31_000, AudioStorage)],
                10_000,
                None,
            ),
            (
                [(20_000, AudioBoundary), (30_000, SourceOutage)],
                10_000,
                Some(30_000),
            ),
        ] {
            let mut progress = RepairProgress::Complete;
            for (elapsed_ms, kind) in incidents {
                progress.record_incident(elapsed_ms, kind);
            }
            assert!(!progress.finish_pass(
                RepairPass::Finalizing,
                recovered_through_ms,
                true,
                false,
                false
            ));
            assert_eq!(
                progress.stopped_at(),
                stopped_at,
                "{incidents:?} {recovered_through_ms}"
            );
        }
    }

    #[tokio::test]
    async fn during_capture_repair_completion_does_not_hide_unfinalized_part_from_stop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _lock = CAPTURE_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("during-capture-unfinalized-part.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let headers = loop {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&data[..headers]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while data.len() < headers + length {
                        let mut buffer = [0; 4096];
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                    }
                    let body = json!({
                        "metadata": {},
                        "results": {
                            "channels": [{
                                "alternatives": [{
                                    "transcript": "recovered",
                                    "confidence": 1.0,
                                    "words": [{
                                        "word": "recovered",
                                        "start": 0.0,
                                        "end": 0.4,
                                        "confidence": 1.0,
                                        "speaker": 0
                                    }]
                                }]
                            }]
                        }
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });

        let write_wav = |path: &std::path::Path| {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(path, spec).unwrap();
            for _ in 0..3_200 {
                writer.write_sample(0_i16).unwrap();
            }
            writer.finalize().unwrap();
        };

        let storage: Arc<dyn StorageRuntime> = Arc::new(DirStorage(dir.path().to_path_buf()));
        let (_meeting_runtime, meeting_router) = test_meeting();
        let activities = Activities::default();

        // 1. DuringCapture finishes to the incident boundary BEFORE Stop while a same-capture
        // `.part` exists: Stop must still scan for `.part` files and preserve the recovery marker.
        let session_a = SessionId(format!("s-part-before-stop-{}", uuid::Uuid::new_v4()).into());
        let dir_a = session_directory(&storage.vault_base().unwrap(), &session_a).unwrap();
        let chunks_a = dir_a.join("audio-recovery");
        std::fs::create_dir_all(&chunks_a).unwrap();
        let state_a = prepare_listening_state(
            &runtime,
            &session_a,
            dir_a,
            "cap-part-before-stop",
            &activities,
            false,
            0,
        )
        .await;
        let resolver_url_a = server_url.clone();
        let resolver_a: RecoveryResolver = Arc::new(move |session, path| {
            let base_url = resolver_url_a.clone();
            Box::pin(async move {
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        });
        let started_a = {
            let mut guard = state_a.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver_a);
            active
                .repair_progress
                .record_incident(1_000, IncidentKind::Transcription);
            active.repair.started
        };
        write_wav(&chunks_a.join(format!("{started_a}-0-1000-0.mp3")));
        let part_a = chunks_a.join(format!("{started_a}-1000-1000.part"));
        std::fs::write(&part_a, b"unfinalized-audio").unwrap();

        repair_current_once(&runtime, &state_a, RepairPass::DuringCapture)
            .await
            .unwrap();
        assert!(
            !state_a
                .lock()
                .unwrap()
                .lifecycle
                .active()
                .unwrap()
                .repair_progress
                .is_incomplete(),
            "DuringCapture reaching the incident boundary resolves while recording"
        );
        let err_a = handle_lifecycle(
            &runtime,
            &state_a,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_a.0.to_string(),
                audio_path: None,
                error: None,
            },
            Some("cap-part-before-stop".into()),
        )
        .await
        .unwrap_err();
        assert!(
            err_a.to_string().contains("incomplete"),
            "unexpected error: {err_a}"
        );
        assert_eq!(state_a.lock().unwrap().lifecycle.phase(), Phase::Failed);
        assert!(part_a.exists());
        let (markers_a, _) = count_prepared_rows(&runtime, session_a.0.as_ref()).await;
        assert_eq!(
            markers_a, 1,
            "Stop must preserve capture_lifecycle_pending when a same-capture .part remains after DuringCapture completed"
        );

        // 2. DuringCapture finishes to the incident boundary WHILE Finalizing waits on `repair.job`,
        // followed by a stray DuringCapture pass and Stop: Finalizing must still detect the `.part`,
        // preserve `is_incomplete() == true`, and keep the recovery marker.
        let session_b = SessionId(format!("s-part-during-stop-{}", uuid::Uuid::new_v4()).into());
        let dir_b = session_directory(&storage.vault_base().unwrap(), &session_b).unwrap();
        let chunks_b = dir_b.join("audio-recovery");
        std::fs::create_dir_all(&chunks_b).unwrap();
        let state_b = prepare_listening_state(
            &runtime,
            &session_b,
            dir_b,
            "cap-part-during-stop",
            &activities,
            false,
            0,
        )
        .await;
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let resolver_url_b = server_url.clone();
        let resolver_b: RecoveryResolver = Arc::new(move |session, path| {
            let base_url = resolver_url_b.clone();
            let entered_tx = entered_tx.clone();
            let release_rx = release_rx.clone();
            Box::pin(async move {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().await.take() {
                    let _ = rx.await;
                }
                Ok(anlg_listener2_core::BatchParams {
                    session_id: session.0.to_string(),
                    provider: anlg_listener2_core::BatchProvider::Deepgram,
                    file_path: path.to_string_lossy().into_owned(),
                    model: Some("nova-3".into()),
                    base_url,
                    api_key: "fixture-key".into(),
                    languages: Vec::new(),
                    keywords: Vec::new(),
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: Vec::new(),
                })
            })
        });
        let started_b = {
            let mut guard = state_b.lock().unwrap();
            let active = guard.lifecycle.active_mut().unwrap();
            active.repair.resolver = Some(resolver_b);
            active
                .repair_progress
                .record_incident(1_000, IncidentKind::Transcription);
            active.repair.started
        };
        write_wav(&chunks_b.join(format!("{started_b}-0-1000-0.mp3")));
        let part_b = chunks_b.join(format!("{started_b}-1000-1000.part"));
        std::fs::write(&part_b, b"unfinalized-audio").unwrap();

        let during_runtime = runtime.clone();
        let during_state = state_b.clone();
        let during_task = tokio::spawn(async move {
            repair_current_once(&during_runtime, &during_state, RepairPass::DuringCapture).await
        });
        entered_rx.await.unwrap();

        let finalizing = repair_current_once(&runtime, &state_b, RepairPass::Finalizing);
        tokio::pin!(finalizing);
        assert!(futures::poll!(&mut finalizing).is_pending());

        release_tx.send(()).unwrap();
        during_task.await.unwrap().unwrap();
        finalizing.await.unwrap();

        assert!(
            state_b
                .lock()
                .unwrap()
                .lifecycle
                .active()
                .unwrap()
                .repair_progress
                .is_incomplete(),
            "Finalizing must preserve is_incomplete() when a same-capture .part exists after DuringCapture resolves"
        );

        // A stray DuringCapture pass after Finalizing observed unfinalized parts cannot clear it.
        repair_current_once(&runtime, &state_b, RepairPass::DuringCapture)
            .await
            .unwrap();
        assert!(
            state_b
                .lock()
                .unwrap()
                .lifecycle
                .active()
                .unwrap()
                .repair_progress
                .is_incomplete(),
            "DuringCapture must not clear an unfinalized-part incomplete state recorded by Finalizing"
        );

        let err_b = handle_lifecycle(
            &runtime,
            &state_b,
            &meeting_router,
            &storage,
            SessionLifecycleEvent::Inactive {
                session_id: session_b.0.to_string(),
                audio_path: None,
                error: None,
            },
            Some("cap-part-during-stop".into()),
        )
        .await
        .unwrap_err();
        assert!(
            err_b.to_string().contains("incomplete"),
            "unexpected error: {err_b}"
        );
        assert_eq!(state_b.lock().unwrap().lifecycle.phase(), Phase::Failed);
        assert!(part_b.exists());
        let (markers_b, _) = count_prepared_rows(&runtime, session_b.0.as_ref()).await;
        assert_eq!(markers_b, 1);

        server_task.abort();
        runtime.shutdown().await.unwrap();
    }
}

enum Command {
    Start {
        session: SessionId,
        account_id: String,
        extension_start: Option<String>,
        reply: oneshot::Sender<Result<()>>,
    },
    Stop(oneshot::Sender<Result<()>>),
    StopCapture(CaptureIdentity, oneshot::Sender<Result<bool>>),
    StopSessions(Vec<SessionId>, oneshot::Sender<Result<()>>),
    Devices(oneshot::Sender<Result<Devices>>),
    Microphone(Option<String>, oneshot::Sender<Result<()>>),
    AudioPath(SessionId, oneshot::Sender<Result<PathBuf>>),
}

pub struct Devices {
    pub default: String,
    pub microphones: Vec<String>,
}

struct UrgentStop {
    capture: CaptureIdentity,
    reply: Option<oneshot::Sender<Result<bool>>>,
}

/// What in-process tests record meetings with: `audio` instead of this computer's microphone
/// and speakers, and provider keys from settings alone instead of the OS keychain. Set before the
/// main window opens; debug builds only, so shipping always uses the real devices and keychain.
#[cfg(debug_assertions)]
#[derive(Clone)]
pub struct TestCapture {
    pub audio: Arc<dyn AudioProvider>,
}

#[cfg(debug_assertions)]
impl gpui::Global for TestCapture {}

#[cfg(debug_assertions)]
impl TestCapture {
    pub(crate) fn wire(
        &self,
        providers: &super::config::ProviderServices,
    ) -> (Arc<dyn AudioProvider>, StartResolver) {
        let providers = super::config::ProviderServices {
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            ..providers.clone()
        };
        (self.audio.clone(), providers.start_resolver())
    }
}

#[derive(Clone)]
pub struct CaptureService {
    sender: mpsc::Sender<Command>,
    urgent_stops: mpsc::UnboundedSender<UrgentStop>,
    state: Arc<Mutex<State>>,
    selected_microphone: Arc<Mutex<Option<Option<String>>>>,
    pub activities: Activities,
    meeting_runtime: Arc<MeetingRuntime>,
    meeting_router: Arc<MeetingAudioRouter>,
}

impl CaptureService {
    pub fn spawn(
        runtime: RuntimeHandle,
        audio: Arc<dyn AudioProvider>,
        storage: Arc<dyn StorageRuntime>,
        resolver: StartResolver,
    ) -> Result<Self> {
        let (sender, mut commands) = mpsc::channel(8);
        let (urgent_stops, mut urgent_stop_rx) = mpsc::unbounded_channel();
        let (events, reports) = futures::channel::mpsc::unbounded();
        let mut state = State::default();
        (state.events, state.reports) = (Some(events), Some(reports));
        state.report_status(Default::default());
        let state = Arc::new(Mutex::new(state));
        let shared = state.clone();
        let selected_microphone = Arc::new(Mutex::new(None));
        let worker_microphone = selected_microphone.clone();
        let activities = Activities::default();
        let capture_activities = activities.clone();
        let staging_root = storage
            .global_base()
            .map(|base| base.join("meeting-capture"))
            .unwrap_or_else(|_| std::env::temp_dir().join("anarlog-meeting-capture"));
        let meeting_runtime = MeetingRuntime::new(staging_root);
        let meeting_router = MeetingAudioRouter::new(audio, meeting_runtime.clone());

        // Weak sender: the router is owned by the worker, so a strong sender would prevent the
        // command channel from closing when the last `CaptureService` handle drops.
        let helper_stops = urgent_stops.downgrade();
        meeting_router.on_helper_end(move |capture, reason| {
            tracing::info!(?reason, "meeting_capture_ended_by_helper");
            if let Some(stops) = helper_stops.upgrade() {
                let _ = stops.send(UrgentStop {
                    capture: capture.clone(),
                    reply: None,
                });
            }
        });

        let thread_runtime = meeting_runtime.clone();
        let thread_router = meeting_router.clone();
        std::thread::Builder::new().name("meeting-capture".into()).spawn(move || {
            let executor = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build();
            let (events, mut lifecycle) = mpsc::channel(16);
            let adapter = Arc::new(Adapter {
                runtime: Some(runtime.clone()),
                storage,
                state: shared.clone(),
                meeting_runtime: thread_runtime.clone(),
                meeting_router: thread_router.clone(),
                events,
                overload: tokio::sync::Notify::new(),
            });
            let executor = match executor { Ok(executor) => executor, Err(error) => { adapter.fail(failure(error)); return; } };
            executor.block_on(async move {
                let group = match PersistenceGroup::install(&runtime).await {
                    Ok(group) => group,
                    Err(error) => { adapter.fail(error); return; }
                };
                shared.lock().unwrap_or_else(|poison| poison.into_inner()).persistence_group = Some(group);
                let (root, root_task) = match Actor::spawn(
                    None,
                    RootActor,
                    RootArgs {
                        runtime: adapter.clone(),
                        audio: thread_router.clone(),
                    },
                )
                .await
                {
                    Ok(root) => root,
                    Err(error) => { adapter.fail(failure(error)); return; }
                };
                let mut microphone: Option<Option<String>> = None;
                let mut urgent_stops_closed = false;
                let mut finishing = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        biased;
                        _ = adapter.overload.notified() => {
                            if let Err(error) = root.call(RootMsg::StopSession, Some(Duration::from_secs(30))).await {
                                adapter.fail(failure(error));
                            }
                        }
                        stop = urgent_stop_rx.recv(), if !urgent_stops_closed => match stop {
                            Some(UrgentStop { capture, reply }) => {
                                let result = stop_capture_on_worker(
                                    &runtime,
                                    &root,
                                    &shared,
                                    &thread_runtime,
                                    &thread_router,
                                    &adapter,
                                    &mut lifecycle,
                                    &mut finishing,
                                    capture,
                                )
                                .await;
                                if let Some(reply) = reply {
                                    let _ = reply.send(result);
                                }
                            }
                            None => urgent_stops_closed = true,
                        },
                        Some(_) = finishing.join_next(), if !finishing.is_empty() => {}
                        Some((event, capture_id)) = lifecycle.recv() => {
                            let _ = dispatch_lifecycle(
                                &runtime,
                                &shared,
                                &thread_router,
                                &adapter.storage,
                                &mut finishing,
                                event,
                                capture_id,
                            )
                            .await;
                        }
                        command = commands.recv() => match command {
                            Some(Command::Start { session, account_id, extension_start, reply }) => {
                                let resolver = resolver.clone();
                                let selected = microphone.clone();
                                let resolve: StartResolver = Arc::new(move |id| {
                                    let future = resolver(id);
                                    let selected = selected.clone();
                                    Box::pin(async move {
                                        let mut config = future.await?;
                                        if let Some(selected) = selected { config.params.mic_device = selected; }
                                        Ok(config)
                                    })
                                });
                                let result = start(
                                    &runtime,
                                    &root,
                                    &shared,
                                    &resolve,
                                    adapter.storage.clone(),
                                    &capture_activities,
                                    &thread_runtime,
                                    &thread_router,
                                    session,
                                    &account_id,
                                    extension_start.as_deref(),
                                )
                                .await;
                                let _ = reply.send(result);
                            }
                            Some(Command::Stop(reply)) => {
                                let mut result = root.call(RootMsg::StopSession, Some(Duration::from_secs(30))).await
                                    .map_err(failure).and_then(|reply| reply.success_or_else(|| failure("Capture stop timed out; finalization is still pending.")));
                                while let Ok((event, capture_id)) = lifecycle.try_recv() {
                                    if let Err(error) = dispatch_lifecycle(
                                        &runtime,
                                        &shared,
                                        &thread_router,
                                        &adapter.storage,
                                        &mut finishing,
                                        event,
                                        capture_id,
                                    )
                                    .await
                                    {
                                        result = Err(error);
                                    }
                                }
                                let _ = reply.send(result);
                            }
                            Some(Command::StopCapture(capture, reply)) => {
                                let result = stop_capture_on_worker(
                                    &runtime,
                                    &root,
                                    &shared,
                                    &thread_runtime,
                                    &thread_router,
                                    &adapter,
                                    &mut lifecycle,
                                    &mut finishing,
                                    capture,
                                )
                                .await;
                                let _ = reply.send(result);
                            }
                            Some(Command::StopSessions(sessions, reply)) => {
                                let active = thread_runtime.active().map(|active| active.identity).filter(|capture| {
                                    sessions.iter().any(|session| *session.0 == capture.session_id)
                                });
                                let result = match active {
                                    Some(capture) => stop_capture_on_worker(
                                        &runtime,
                                        &root,
                                        &shared,
                                        &thread_runtime,
                                        &thread_router,
                                        &adapter,
                                        &mut lifecycle,
                                        &mut finishing,
                                        capture,
                                    )
                                    .await
                                    .map(drop),
                                    None => Ok(()),
                                };
                                let _ = reply.send(result);
                            }
                            Some(Command::Devices(reply)) => {
                                let audio = thread_router.clone();
                                let result = tokio::task::spawn_blocking(move || Devices {
                                    default: audio.default_device_name(), microphones: audio.list_mic_devices(),
                                }).await.map_err(failure);
                                let _ = reply.send(result);
                            }
                            Some(Command::Microphone(selection, reply)) => {
                                let audio = thread_router.clone();
                                let device = selection.clone();
                                let result = tokio::task::spawn_blocking(move || audio.probe_mic(device).map_err(failure)).await.map_err(failure).and_then(|result| result);
                                if result.is_ok() {
                                    microphone = Some(selection.clone());
                                    *worker_microphone
                                        .lock()
                                        .unwrap_or_else(|poison| poison.into_inner()) = Some(selection);
                                }
                                let _ = reply.send(result);
                            }
                            Some(Command::AudioPath(session, reply)) => {
                                let directory = adapter.storage.vault_base().map_err(failure).and_then(|vault| session_directory(&vault, &session));
                                let result = match directory {
                                    Ok(directory) => tokio::task::spawn_blocking(move || {
                                        ["audio.mp3", "audio.wav", "audio.ogg", "audio.m4a"].into_iter()
                                            .map(|name| directory.join(name)).find(|path| path.is_file())
                                            .ok_or_else(|| failure("No saved audio for this meeting."))
                                    }).await.map_err(failure).and_then(|result| result),
                                    Err(error) => Err(error),
                                };
                                let _ = reply.send(result);
                            }
                            None => {
                                crate::log_err!(
                                    root.call(RootMsg::StopSession, Some(Duration::from_secs(30)))
                                        .await
                                        .map_err(failure)
                                        .and_then(|stopped| {
                                            stopped.success_or_else(|| {
                                                failure("The recording didn't stop before capture shut down.")
                                            })
                                        })
                                );
                                while finishing.join_next().await.is_some() {}
                                root.stop(None);
                                let _ = root_task.await;
                                break;
                            }
                        }
                    }
                }
            });
        }).map_err(failure)?;
        Ok(Self {
            sender,
            urgent_stops,
            state,
            selected_microphone,
            activities,
            meeting_runtime,
            meeting_router,
        })
    }

    pub fn meeting_runtime(&self) -> &Arc<MeetingRuntime> {
        &self.meeting_runtime
    }

    pub fn meeting_router(&self) -> &Arc<MeetingAudioRouter> {
        &self.meeting_router
    }

    pub fn selected_microphone(&self) -> Option<Option<String>> {
        self.selected_microphone
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn register_observer(&self, observer: Arc<dyn MeetingLifecycleObserver>) {
        self.meeting_runtime.register_observer(observer);
    }

    pub fn active_capture(&self) -> Option<CaptureIdentity> {
        self.meeting_runtime.active().map(|active| active.identity)
    }

    fn effective_account(&self) -> String {
        self.meeting_runtime
            .account()
            .filter(|account| !account.is_empty())
            .unwrap_or_else(|| LOCAL_ACCOUNT.to_string())
    }

    /// Updates the signed-in account on the meeting runtime; signing out or switching accounts
    /// ends any active recording for the previous account, delivering the capture-specific stop
    /// even when the bounded command queue is saturated.
    pub fn set_account(&self, account_id: Option<String>) {
        let account_id = account_id.filter(|id| !id.is_empty());
        if let Some(capture) = self.meeting_router.set_account(account_id) {
            tracing::info!("meeting_capture_ended_by_account_change");
            let _ = self.urgent_stops.send(UrgentStop {
                capture,
                reply: None,
            });
        }
    }

    /// Delivers an automatic capture-specific stop without being dropped by a full bounded
    /// command queue, preserving the capture-ID check so delayed stops cannot affect a later
    /// recording.
    pub fn enqueue_urgent_stop(&self, capture: CaptureIdentity) {
        let _ = self.urgent_stops.send(UrgentStop {
            capture,
            reply: None,
        });
    }

    /// Like [`Self::stop_capture`], but routes through the unbounded urgent-stop channel so
    /// automatic extension stops (such as tab detach or confirmation failure) still land when the
    /// bounded command queue is saturated.
    pub fn stop_capture_reliable(
        &self,
        capture: CaptureIdentity,
    ) -> Result<oneshot::Receiver<Result<bool>>> {
        let (reply, receive) = oneshot::channel();
        self.urgent_stops
            .send(UrgentStop {
                capture,
                reply: Some(reply),
            })
            .map_err(|_| ServiceError::Closed)?;
        Ok(receive)
    }

    pub fn start(&self, session: SessionId) -> Result<oneshot::Receiver<Result<()>>> {
        let account_id = self.effective_account();
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::Start {
                session,
                account_id,
                extension_start: None,
                reply,
            })
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn start_extension(
        &self,
        session: SessionId,
        request_id: String,
        account_id: String,
    ) -> Result<oneshot::Receiver<Result<()>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::Start {
                session,
                account_id,
                extension_start: Some(request_id),
                reply,
            })
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn stop(&self) -> Result<oneshot::Receiver<Result<()>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::Stop(reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    /// Holds the next recording's save until the returned sender fires or drops, as a slow save
    /// would.
    #[cfg(test)]
    pub(crate) fn hold_finish(&self) -> oneshot::Sender<()> {
        let (release, gate) = oneshot::channel();
        self.state.lock().unwrap().finish_gate = Some(gate);
        release
    }

    #[cfg(test)]
    pub(crate) async fn stop_and_wait_settled_for_test(&self) {
        if let Ok(reply) = self.stop() {
            let _ = reply.await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                self.take_update(u64::MAX).phase,
                Phase::Idle | Phase::Failed
            ) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    pub fn stop_capture(
        &self,
        capture: CaptureIdentity,
    ) -> Result<oneshot::Receiver<Result<bool>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::StopCapture(capture, reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    /// Once the worker reaches this request, after any start queued before it, stops the capture
    /// in front if it belongs to one of these notes, and leaves any other note's capture alone.
    pub fn stop_sessions(&self, sessions: Vec<SessionId>) -> Result<oneshot::Receiver<Result<()>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::StopSessions(sessions, reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn devices(&self) -> Result<oneshot::Receiver<Result<Devices>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::Devices(reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn microphone(&self, device: Option<String>) -> Result<oneshot::Receiver<Result<()>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::Microphone(device, reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn audio_path(&self, session: SessionId) -> Result<oneshot::Receiver<Result<PathBuf>>> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Command::AudioPath(session, reply))
            .map_err(|_| ServiceError::Busy)?;
        Ok(receive)
    }

    pub fn active_probe(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let state = self.state.clone();
        Arc::new(move || {
            let Ok(state) = state.lock() else {
                // Treat a poisoned lock conservatively as active so destructive model actions stay blocked.
                return true;
            };
            state.lifecycle.is_busy() || !state.finishing.is_empty()
        })
    }

    pub fn is_active(&self, session: &SessionId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_active(session)
    }

    /// Earlier recordings still saving after a newer one started.
    pub fn saving_in_background(&self) -> Vec<SessionId> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .finishing
            .iter()
            .map(|active| active.session.clone())
            .collect()
    }

    /// Why one of `sessions` failed to save in the background, if its last save there did.
    pub fn failed_in_background(&self, sessions: &[SessionId]) -> Option<ServiceError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .failures()
            .rev()
            .find(|saved| sessions.contains(&saved.session))
            .and_then(|saved| saved.error.clone())
    }

    /// How earlier recordings that saved in the background ended, since the last call.
    #[cfg(test)]
    pub(crate) fn take_saved_in_background(&self) -> Vec<SavedInBackground> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = &mut *state;
        if state.reported == state.ended.len() {
            return Vec::new();
        }
        let saved = state.ended.range(state.reported..).cloned().collect();
        let failures: Vec<_> = state.failures().cloned().collect();
        let skip = failures.len().saturating_sub(16);
        state.ended = failures.into_iter().skip(skip).collect();
        state.reported = state.ended.len();
        saved
    }

    /// What the worker reports from its start, its status first; only the first caller gets it.
    pub fn events(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<CaptureEvent>> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .reports
            .take()
    }

    /// The status now. Live segment changes reach the app only through [`Self::events`].
    pub fn take_update(&self, _after: u64) -> CaptureUpdate {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .update(SegmentChanges::new())
    }
}

/// `error_code` names the failed step where the call site knows it better than the error does.
fn report_start_failure(
    stage: &'static str,
    error_code: Option<&'static str>,
    error: &ServiceError,
    provider: Option<&str>,
) {
    if matches!(error, ServiceError::Cancelled | ServiceError::Busy) {
        return;
    }
    let properties = match error_code {
        Some(error_code) => crate::telemetry::failure_code_properties(stage, error_code),
        None => crate::telemetry::failure_properties(error, stage),
    };
    crate::telemetry::track("session_start_failed", &properties);
    crate::telemetry::capture_operational_error(
        "session_start",
        Some(stage),
        &error.to_string(),
        provider,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
async fn stop_capture_on_worker(
    runtime: &RuntimeHandle,
    root: &ActorRef<RootMsg>,
    shared: &Arc<Mutex<State>>,
    thread_runtime: &Arc<MeetingRuntime>,
    thread_router: &Arc<MeetingAudioRouter>,
    adapter: &Arc<Adapter>,
    lifecycle: &mut mpsc::Receiver<(SessionLifecycleEvent, Option<String>)>,
    finishing: &mut tokio::task::JoinSet<()>,
    capture: CaptureIdentity,
) -> Result<bool> {
    let mut result: Result<bool> = async {
        let mut stopped = root
            .call(
                |r| RootMsg::StopCaptureIfActive(capture.capture_id.clone(), r),
                Some(Duration::from_secs(30)),
            )
            .await
            .map_err(failure)
            .and_then(|reply| {
                reply.success_or_else(|| {
                    failure("Capture stop timed out; finalization is still pending.")
                })
            })?;
        if !stopped && thread_runtime.is_current(&capture) {
            thread_router.finish_capture(&capture, CaptureEndReason::UserStopped);
            stopped = root
                .call(
                    |r| RootMsg::StopCaptureIfActive(capture.capture_id.clone(), r),
                    Some(Duration::from_secs(30)),
                )
                .await
                .map_err(failure)
                .and_then(|reply| {
                    reply.success_or_else(|| {
                        failure("Capture stop timed out; finalization is still pending.")
                    })
                })?;
        }
        Ok(stopped)
    }
    .await;
    while let Ok((event, capture_id)) = lifecycle.try_recv() {
        if let Err(error) = dispatch_lifecycle(
            runtime,
            shared,
            thread_router,
            &adapter.storage,
            finishing,
            event,
            capture_id,
        )
        .await
        {
            result = Err(error);
        }
    }
    result
}

struct CaptureGuard<'a> {
    router: &'a Arc<MeetingAudioRouter>,
    capture: Option<CaptureIdentity>,
}

impl<'a> CaptureGuard<'a> {
    fn new(router: &'a Arc<MeetingAudioRouter>, capture: CaptureIdentity) -> Self {
        Self {
            router,
            capture: Some(capture),
        }
    }

    fn identity(&self) -> &CaptureIdentity {
        self.capture.as_ref().expect("capture guard still armed")
    }

    fn disarm(mut self) -> CaptureIdentity {
        self.capture.take().expect("capture guard still armed")
    }
}

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        if let Some(capture) = self.capture.take() {
            self.router
                .finish_capture(&capture, CaptureEndReason::CaptureFailed);
        }
    }
}

fn begin_capture(
    meeting_runtime: &Arc<MeetingRuntime>,
    meeting_router: &Arc<MeetingAudioRouter>,
    session: &SessionId,
    account_id: &str,
    extension_start: Option<&str>,
) -> Result<CaptureIdentity> {
    let attempt = || {
        meeting_runtime.begin_recording_for_account(
            account_id,
            LOCAL_ACCOUNT,
            &session.0,
            extension_start,
        )
    };
    match attempt() {
        Ok(capture) => Ok(capture),
        Err(MeetingError::CaptureActive) if extension_start.is_none() => {
            // A stale capture the recorder no longer runs must not block the next user recording.
            if let Some(stale) = meeting_runtime.active() {
                meeting_router.finish_capture(&stale.identity, CaptureEndReason::CaptureFailed);
            }
            attempt().map_err(failure)
        }
        Err(MeetingError::CaptureActive) => Err(ServiceError::Busy),
        Err(error) => Err(failure(error)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn start(
    runtime: &RuntimeHandle,
    root: &ActorRef<RootMsg>,
    shared: &Arc<Mutex<State>>,
    resolver: &StartResolver,
    storage: Arc<dyn StorageRuntime>,
    activities: &Activities,
    meeting_runtime: &Arc<MeetingRuntime>,
    meeting_router: &Arc<MeetingAudioRouter>,
    session: SessionId,
    account_id: &str,
    extension_start: Option<&str>,
) -> Result<()> {
    let requested = Instant::now();
    shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .claim(&session)?;
    let outcome = async {
        let mut config = match resolver(session.clone()).await {
            Ok(config) => config,
            Err(error) => {
                report_start_failure("capture_start", None, &error, None);
                return Err(error);
            }
        };
        let stt_provider = config.provider.clone();
        let stt_model = config.params.model.clone();
        let transcription_mode = match (config.setup, config.params.transcription_mode) {
            (Some(_), _) => "batch_only_setup_required",
            (None, anlg_listener_core::TranscriptionMode::Live) => "live",
            (None, anlg_listener_core::TranscriptionMode::Batch) => "batch",
        };
        let setup_reason = config.setup.map(crate::telemetry::setup_reason);
        if config.params.session_id != session.0.as_ref() {
            let error = ServiceError::Conflict;
            report_start_failure("capture_start", None, &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
        if config.retention == Retention::Never
            && config.params.transcription_mode == anlg_listener_core::TranscriptionMode::Batch
        {
            let error = ServiceError::Unsupported(super::config::NEEDS_SAVED_AUDIO.into());
            report_start_failure("capture_start", None, &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
        config.params.retain_audio = Some(config.retention != Retention::Never);
        let transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        let activity = match activities.acquire(session.clone()) {
            Ok(activity) => activity,
            Err(error) => {
                report_start_failure("capture_start", None, &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
        let directory = match storage
            .vault_base()
            .map_err(failure)
            .and_then(|base| session_directory(&base, &session))
        {
            Ok(directory) => directory,
            Err(error) => {
                report_start_failure(
                    "capture_start",
                    Some("storage"),
                    &error,
                    Some(stt_provider.as_ref()),
                );
                return Err(error);
            }
        };
        let audio_directory = directory.clone();
        let (audio_offset, existing_retained_archive, occupied_stamps) =
            match tokio::task::spawn_blocking(move || {
                let mut occupied_stamps = HashSet::new();
                match std::fs::read_dir(audio_directory.join("audio-recovery")) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(failure(error)),
                    Ok(entries) => {
                        for entry in entries {
                            let entry = entry.map_err(failure)?;
                            if let Some(name) = entry.file_name().to_str()
                                && let Some((stamp, _)) = parse_chunk_name(name)
                                && let Ok(stamp) = i64::try_from(stamp)
                            {
                                occupied_stamps.insert(stamp);
                            }
                        }
                    }
                }
                let delete_on_stop = audio_directory
                    .join(DELETE_ON_STOP)
                    .try_exists()
                    .map_err(failure)?;
                for extension in ["mp3", "wav", "ogg"] {
                    let path = audio_directory.join(format!("audio.{extension}"));
                    if path.try_exists().map_err(failure)? {
                        let offset = super::playback::decode_waveform(&path)
                            .map(|(_, duration)| duration.as_millis() as u64)?;
                        return Ok((offset, !delete_on_stop, occupied_stamps));
                    }
                }
                Ok((0, false, occupied_stamps))
            })
            .await
            .map_err(failure)
            .and_then(|result| result)
            {
                Ok(result) => result,
                Err(error) => {
                    report_start_failure(
                        "capture_start",
                        Some("storage"),
                        &error,
                        Some(stt_provider.as_ref()),
                    );
                    return Err(error);
                }
            };
        config.params.preserve_existing_archive |= existing_retained_archive;
        if let Err(error) = drain_pending_prepared_cleanups(runtime, shared, &session).await {
            report_start_failure("recovery_marker", None, &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
        let capture_guard = match begin_capture(
            meeting_runtime,
            meeting_router,
            &session,
            account_id,
            extension_start,
        ) {
            Ok(capture) => CaptureGuard::new(meeting_router, capture),
            Err(error) => {
                report_start_failure("capture_start", None, &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
        let prepared = match prepare_with_occupied(
            runtime,
            &session,
            transcript.clone(),
            &config,
            audio_offset,
            occupied_stamps,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                report_start_failure("recovery_marker", None, &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
        let started = prepared.started;
        let has_calendar_event = prepared.has_calendar_event;
        let previous_marker = prepared.previous_marker;
        let preserve_existing_archive = prepared.preserve_existing_archive;
        // The recorder stamps recovery chunks with the marker's start time so recovery can match a
        // chunk to its attempt even when the wall clock moves between attempts.
        config.params.capture_started_at_ms = Some(started);
        // Tell listener-core when an earlier retained recording owns the shared archive so a
        // "Don't save" retry never writes `.delete-audio-on-stop` or unlinks the archive at stop.
        config.params.preserve_existing_archive = preserve_existing_archive;
        let earliest = prepared
            .inherited
            .iter()
            .map(|target| target.earliest_chunk_ms().max(0) as u64)
            .min()
            .unwrap_or(started)
            .min(started);
        let _ = meeting_runtime.set_transcript_start(capture_guard.identity(), started as i64);
        let hook_directory = directory.clone();
        if let Ok(vault_base) = storage.vault_base() {
            super::hooks::before_listening_started(&vault_base, &hook_directory).await;
        }
        #[cfg(test)]
        if let Some(hook) = shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .post_prepare_hook
            .take()
        {
            hook();
        }
        if !meeting_runtime.is_current(capture_guard.identity()) {
            drop(capture_guard);
            cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
            let error = failure(MeetingError::AccountMismatch);
            report_start_failure(
                "capture_start",
                Some("account_changed"),
                &error,
                Some(stt_provider.as_ref()),
            );
            return Err(error);
        }
        let group = match shared
            .lock()
            .map_err(failure)
            .and_then(|state| state.persistence_group.clone().ok_or(ServiceError::Closed))
        {
            Ok(group) => group,
            Err(error) => {
                drop(capture_guard);
                cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker)
                    .await;
                report_start_failure("capture_start", None, &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
        let persistence = match group.transcript(runtime, transcript.clone()).await {
            Ok(persistence) => persistence,
            Err(error) => {
                drop(capture_guard);
                cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker)
                    .await;
                report_start_failure("recovery_marker", None, &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
        if !meeting_runtime.is_current(capture_guard.identity()) {
            drop(persistence);
            drop(capture_guard);
            cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
            let error = failure(MeetingError::AccountMismatch);
            report_start_failure(
                "capture_start",
                Some("account_changed"),
                &error,
                Some(stt_provider.as_ref()),
            );
            return Err(error);
        }
        let capture_identity = capture_guard.disarm();
        let capture_id = capture_identity.capture_id.clone();
        let repair_context = RepairContext {
            recovery: Recovery::default(),
            inherited_recovery: Recovery::default(),
            resolver: config.recovery,
            directory,
            started,
            earliest,
            inherited: prepared.inherited,
            preserve_existing_archive,
            job: Arc::new(tokio::sync::Mutex::new(())),
        };
        {
            let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
            let mut active = ActiveCapture::new(
                session.clone(),
                capture_identity,
                transcript.clone(),
                persistence,
                activity,
                repair_context.clone(),
                config.retention,
                config.provider.as_str().into(),
            );
            if let Some(setup) = config.setup {
                active.transcription = Transcription::AudioOnly { setup, lost: None };
            }
            state.report(CaptureEvent::Started {
                session: session.clone(),
                provider: active.provider.clone(),
                setup: config.setup,
                substituted: config.substituted,
            });
            state.lifecycle = Lifecycle::Starting(active);
            state.report_status(Default::default());
        }
        #[cfg(test)]
        if let Some(hook) = shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .before_root_start_hook
            .take()
        {
            hook();
        }
        let response = match root
            .call(
                |reply| RootMsg::StartCapture(config.params, capture_id.clone(), reply),
                Some(Duration::from_secs(30)),
            )
            .await
            .map_err(failure)
        {
            Ok(response) => response,
            Err(error) => {
                report_start_failure(
                    "capture_start",
                    Some("recorder_unreachable"),
                    &error,
                    Some(stt_provider.as_ref()),
                );
                return Err(error);
            }
        };
        let result = match response.success_or_else(|| {
            failure("Capture start timed out; its recovery marker is retained.")
        }) {
            Ok(result) => result,
            Err(error) => {
                let root = root.clone();
                let stop_id = capture_id.clone();
                tokio::spawn(async move {
                    crate::log_err!(
                        root.call(
                            |reply| RootMsg::StopCaptureIfActive(stop_id, reply),
                            Some(Duration::from_secs(5)),
                        )
                        .await
                        .map_err(failure)
                        .and_then(|stopped| {
                            stopped.success_or_else(|| {
                                failure("The capture whose start timed out didn't stop.")
                            })
                        })
                    );
                });
                report_start_failure(
                    "capture_start",
                    Some("recorder_timeout"),
                    &error,
                    Some(stt_provider.as_ref()),
                );
                return Err(error);
            }
        };
        match result {
            Ok(()) => {
                tokio::spawn(repair_while_capturing(
                    runtime.clone(),
                    shared.clone(),
                    transcript.clone(),
                    Duration::from_secs(5),
                ));
                // Process inherited chunks on an independent, cancellable task that never holds the
                // current attempt's repair lock or the capture worker. Stop cancels it immediately and
                // leaves any remaining or failed inherited chunks in the marker for startup recovery.
                if !repair_context.inherited.is_empty() && repair_context.resolver.is_some() {
                    let inherited_runtime = runtime.clone();
                    let inherited_state = shared.clone();
                    let inherited_session = session.clone();
                    let inherited_capture = transcript.clone();
                    let inherited_primary = CaptureTarget {
                        transcript: transcript.clone(),
                        started: started as i64,
                        provider: String::new(),
                        model: String::new(),
                        memo: String::new(),
                        created_at: None,
                        owner_user_id: String::new(),
                        retained: config.retention != Retention::Never,
                        exact_chunk_stamp: true,
                        allow_legacy_pre_start: false,
                        audio_only: None,
                    };
                    tokio::spawn(async move {
                        let capturing = inherited_state
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .lifecycle
                            .is_capturing_transcript(&inherited_capture);
                        if capturing
                            && !repair_context
                                .inherited_recovery
                                .cancellation
                                .is_cancelled()
                        {
                            repair_inherited_once(
                                &inherited_runtime,
                                &inherited_session,
                                &repair_context,
                                &inherited_primary,
                            )
                            .await;
                        }
                    });
                }
                let mut properties = vec![
                    ("has_calendar_event", json!(has_calendar_event)),
                    ("stt_provider", json!(stt_provider.as_str())),
                    ("stt_model", json!(stt_model)),
                    ("transcription_mode", json!(transcription_mode)),
                    (
                        "start_latency_ms",
                        json!(requested.elapsed().as_millis() as u64),
                    ),
                ];
                if let Some(setup_reason) = setup_reason {
                    properties.push(("setup_reason", json!(setup_reason)));
                }
                crate::telemetry::track("session_started", &properties);
                Ok(())
            }
            Err(anlg_listener_core::StartSessionError::CaptureEnded) => {
                // Release capture and persistence membership before deleting the prepared transcript,
                // while holding the session's activity lease until cleanup finishes.
                let detached = shared
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .lifecycle
                    .detach_starting_for_cleanup(&session);
                let _activity = detached.map(|active| {
                    active.repair.inherited_recovery.cancellation.cancel();
                    active.repair.recovery.cancellation.cancel();
                    meeting_router.finish_capture(&active.capture, CaptureEndReason::CaptureFailed);
                    drop(active.persistence);
                    active.activity
                });
                cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker)
                    .await;
                let current_account = meeting_runtime
                    .account()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| LOCAL_ACCOUNT.to_string());
                let (reason, error) = if current_account != account_id {
                    ("account_changed", failure(MeetingError::AccountMismatch))
                } else {
                    ("capture_ended", failure("Capture ended before starting."))
                };
                report_start_failure(
                    "capture_rejected",
                    Some(reason),
                    &error,
                    Some(stt_provider.as_ref()),
                );
                Err(error)
            }
            Err(error) => {
                let reason = match error {
                    anlg_listener_core::StartSessionError::SessionAlreadyRunning => {
                        "already_recording"
                    }
                    anlg_listener_core::StartSessionError::FailedToResolveSessionsDir => "storage",
                    anlg_listener_core::StartSessionError::FailedToStartSession => {
                        "recorder_start_failed"
                    }
                    anlg_listener_core::StartSessionError::CaptureEnded => "capture_ended",
                };
                let error = failure(format!(
                    "Capture failed: {error:?}; recovery marker retained."
                ));
                report_start_failure(
                    "capture_rejected",
                    Some(reason),
                    &error,
                    Some(stt_provider.as_ref()),
                );
                Err(error)
            }
        }
    }
    .await;
    if let Err(error) = &outcome {
        let aborted = shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .fail_start(&session, error.clone());
        if let Some(active) = aborted {
            active.repair.inherited_recovery.cancellation.cancel();
            active.repair.recovery.cancellation.cancel();
            meeting_router.finish_capture(&active.capture, CaptureEndReason::CaptureFailed);
            drop(active);
        }
    }
    outcome
}

pub(super) struct PreparedCapture {
    pub(super) started: u64,
    pub(super) has_calendar_event: bool,
    pub(super) inherited: Vec<CaptureTarget>,
    pub(super) previous_marker: Option<String>,
    pub(super) preserve_existing_archive: bool,
}

#[cfg(test)]
pub(super) async fn prepare(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: Arc<str>,
    config: &CaptureConfig,
    audio_offset: u64,
) -> Result<PreparedCapture> {
    prepare_with_occupied(
        runtime,
        session,
        transcript,
        config,
        audio_offset,
        HashSet::new(),
    )
    .await
}

async fn prepare_with_occupied(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: Arc<str>,
    config: &CaptureConfig,
    audio_offset: u64,
    occupied_stamps: HashSet<i64>,
) -> Result<PreparedCapture> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(failure)?
        .as_millis() as i64;
    prepare_at(
        runtime,
        session,
        transcript,
        config,
        audio_offset,
        now,
        occupied_stamps,
    )
    .await
}

pub(super) async fn prepare_at(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: Arc<str>,
    config: &CaptureConfig,
    audio_offset: u64,
    now: i64,
    mut occupied_stamps: HashSet<i64>,
) -> Result<PreparedCapture> {
    let session = session.clone();
    let provider = config.provider.clone();
    let model = config.params.model.clone();
    let memo = config.memo.clone();
    let retained = config.retention != Retention::Never;
    let existing_archive = config.params.preserve_existing_archive;
    let audio_only = config.setup.is_some();
    runtime.submit(move |services| async move {
        let rows = services.executor.execute("SELECT owner_user_id, created_at, (COALESCE(event_id, '') <> '') AS has_event_id FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))".into(), vec![json!(session), super::access::param()]).await.map_err(failure)?;
        let row = rows.first().ok_or(ServiceError::Conflict)?;
        let owner = string(row, "owner_user_id")?;
        let has_event_id = row["has_event_id"].as_i64().unwrap_or(0) != 0;
        let pending = services
            .executor
            .execute(
                "SELECT value_json FROM app_settings WHERE id = ?".into(),
                vec![json!(format!("capture_lifecycle_pending:{}", session.0))],
            )
            .await
            .map_err(failure)?;
        let mut previous_marker = None;
        let mut previous_preserve = false;
        let mut previous_untranscribed = false;
        let mut inherited_entries = Vec::new();
        if let Some(pending) = pending.first() {
            let raw = string(pending, "value_json")?;
            previous_marker = Some(raw.to_owned());
            let previous: Value = serde_json::from_str(raw).map_err(|_| {
                failure("An earlier recording's recovery marker is unreadable; recover or discard it before recording again.")
            })?;
            previous_preserve = previous["preserveExistingArchive"]
                .as_bool()
                .unwrap_or(false);
            previous_untranscribed = previous["untranscribedAudio"].as_bool().unwrap_or(false);
            if previous
                .get("inheritedCaptures")
                .is_some_and(|value| !value.is_null() && !value.is_array())
            {
                return Err(failure(
                    "An earlier recording's recovery marker is unreadable; recover or discard it before recording again.",
                ));
            }
            let mut candidates = vec![previous.clone()];
            if let Some(inherited) = previous["inheritedCaptures"].as_array() {
                candidates.extend(inherited.iter().cloned());
            }
            let mut seen = HashSet::new();
            for candidate in candidates {
                let mut target = parse_inherited_target(&candidate).ok_or_else(|| {
                    failure("An earlier recording's recovery marker is unreadable; recover or discard it before recording again.")
                })?;
                if target.transcript == transcript {
                    continue;
                }
                if !seen.insert(target.transcript.clone()) {
                    continue;
                }
                if target.owner_user_id.is_empty() {
                    target.owner_user_id = owner.to_owned();
                }
                occupied_stamps.insert(target.started);
                inherited_entries.push((target_marker(&target), target));
            }
            inherited_entries.sort_by_key(|(_, target)| target.started);
        }
        let mut started = now;
        // Guarantee a distinct chunk stamp even if the wall clock steps back to the exact same
        // millisecond as a still-pending attempt or an existing recovery chunk on disk, while
        // keeping the 4-part numeric chunk filename format downgrade-compatible with stable builds.
        while occupied_stamps.contains(&started) {
            started = started
                .checked_add(1)
                .ok_or_else(|| failure("Capture start timestamp overflowed."))?;
        }
        let (inherited_markers, inherited): (Vec<_>, Vec<_>) =
            inherited_entries.into_iter().unzip();
        let existing_archive_preserved = existing_archive || previous_preserve;
        let preserve_existing_archive =
            existing_archive_preserved || inherited.iter().any(|target| target.retained);
        let mut marker = json!({
            "version": 1, "chunkedAudio": true, "retainAudio": retained, "phase": "capturing",
            "sessionId": session, "transcriptId": transcript, "startedAt": started,
            "exactChunkStamp": true,
            "createdAt": string(row, "created_at")?, "audioOffsetMs": audio_offset,
            "preserveExistingTranscript": true, "ownerUserId": owner,
            "memo": memo, "provider": provider, "model": model,
        });
        if existing_archive_preserved {
            marker["preserveExistingArchive"] = json!(true);
        }
        if audio_only {
            marker["audioOnly"] = json!(true);
        }
        // Recovery keeps an archive holding audio recorded without transcription out of
        // retention even when the capture stopped before cataloging it.
        if audio_only || previous_untranscribed {
            marker["untranscribedAudio"] = json!(true);
        }
        if !inherited_markers.is_empty() {
            marker["inheritedCaptures"] = json!(inherited_markers);
        }
        services.executor.execute_transaction(vec![
            statement("INSERT INTO transcripts (id, session_id, owner_user_id, workspace_id, source, provider, model, started_at_ms, memo) SELECT ?, id, owner_user_id, workspace_id, 'live_capture', ?, ?, ?, ? FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))",
                vec![json!(transcript), json!(provider), json!(model), json!(started), json!(memo), json!(session), super::access::param()], Some(1)),
            statement("INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                vec![json!(format!("capture_lifecycle_pending:{}", session.0)), json!(marker.to_string())], Some(1)),
        ]).await.map_err(failure)?;
        Ok(PreparedCapture {
            started: started as u64,
            has_calendar_event: has_event_id,
            inherited,
            previous_marker,
            preserve_existing_archive,
        })
    })?.receive().await
}

async fn try_cleanup_prepared_start_once(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
    previous_marker: Option<&str>,
) -> Result<()> {
    let session_id = session.clone();
    let transcript_id = transcript.clone();
    let previous_marker = previous_marker.map(str::to_owned);
    runtime
        .submit(move |services| async move {
            let marker_key = format!("capture_lifecycle_pending:{}", session_id.0);
            let marker_statement = match previous_marker {
                Some(previous_json) => statement(
                    "UPDATE app_settings SET value_json = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ?",
                    vec![json!(previous_json), json!(marker_key), json!(transcript_id)],
                    None,
                ),
                None => statement(
                    "DELETE FROM app_settings WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ?",
                    vec![json!(marker_key), json!(transcript_id)],
                    None,
                ),
            };
            services
                .executor
                .execute_transaction(vec![
                    marker_statement,
                    statement(
                        "DELETE FROM transcripts WHERE id = ? AND session_id = ?",
                        vec![json!(transcript_id), json!(session_id)],
                        None,
                    ),
                ])
                .await
                .map(|_| ())
                .map_err(failure)
        })?
        .receive()
        .await
}

struct PreparedCleanupWorkerGuard {
    shared: Arc<Mutex<State>>,
    armed: bool,
}

impl PreparedCleanupWorkerGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreparedCleanupWorkerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.prepared_cleanup_task_running = false;
    }
}

fn enqueue_pending_prepared_cleanup(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    session: &SessionId,
    transcript: &Arc<str>,
    previous_marker: Option<String>,
) {
    let entry = PendingPreparedCleanup {
        session: session.clone(),
        transcript: transcript.clone(),
        previous_marker,
    };
    let should_spawn = {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        if !state.pending_prepared_cleanups.contains(&entry) {
            state.pending_prepared_cleanups.push(entry);
        }
        if state.prepared_cleanup_task_running {
            false
        } else {
            state.prepared_cleanup_task_running = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    let runtime = runtime.clone();
    let shared = shared.clone();
    tokio::spawn(async move {
        let mut guard = PreparedCleanupWorkerGuard {
            shared: shared.clone(),
            armed: true,
        };
        let mut delay = Duration::from_millis(25);
        loop {
            let pending = {
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                if state.pending_prepared_cleanups.is_empty() {
                    state.prepared_cleanup_task_running = false;
                    guard.disarm();
                    return;
                }
                state.pending_prepared_cleanups.clone()
            };
            let mut any_busy = false;
            for entry in pending {
                match try_cleanup_prepared_start_once(
                    &runtime,
                    &entry.session,
                    &entry.transcript,
                    entry.previous_marker.as_deref(),
                )
                .await
                {
                    Ok(()) => {
                        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                        state
                            .pending_prepared_cleanups
                            .retain(|item| item != &entry);
                    }
                    Err(ServiceError::Busy) => {
                        any_busy = true;
                        break;
                    }
                    Err(ServiceError::Closed) => return,
                    Err(error) => {
                        tracing::warn!(%error, "prepared_capture_cleanup_retry_failed");
                        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                        state
                            .pending_prepared_cleanups
                            .retain(|item| item != &entry);
                    }
                }
            }
            if !any_busy {
                delay = Duration::from_millis(25);
                continue;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    });
}

/// Drains any deferred prepared-start cleanup for `session` before preparing a new recording on it,
/// keeping the `transcriptId`-scoped check intact so an unrelated recovery marker is untouched.
async fn drain_pending_prepared_cleanups(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    session: &SessionId,
) -> Result<()> {
    let pending: Vec<PendingPreparedCleanup> = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        state
            .pending_prepared_cleanups
            .iter()
            .filter(|item| item.session == *session)
            .cloned()
            .collect()
    };
    for entry in pending {
        match try_cleanup_prepared_start_once(
            runtime,
            &entry.session,
            &entry.transcript,
            entry.previous_marker.as_deref(),
        )
        .await
        {
            Ok(()) => {
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                state
                    .pending_prepared_cleanups
                    .retain(|item| item != &entry);
            }
            Err(ServiceError::Busy) => {
                enqueue_pending_prepared_cleanup(
                    runtime,
                    shared,
                    &entry.session,
                    &entry.transcript,
                    entry.previous_marker,
                );
                return Err(ServiceError::Busy);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Transactionally removes the pending marker (or restores any prior pending marker) and unused
/// transcript created by `prepare` when a start is rejected before spawning a recorder. If the
/// database queue is saturated (`Busy`), keeps this exact `(session, transcript)` cleanup pending
/// in the background until the database accepts it (or the runtime closes) and drains it before any
/// new `prepare` on the same session.
async fn cleanup_prepared_start(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    session: &SessionId,
    transcript: &Arc<str>,
    previous_marker: Option<String>,
) {
    const MAX_ATTEMPTS: usize = 20;
    for attempt in 0..MAX_ATTEMPTS {
        match try_cleanup_prepared_start_once(
            runtime,
            session,
            transcript,
            previous_marker.as_deref(),
        )
        .await
        {
            Ok(()) => return,
            Err(ServiceError::Busy) if attempt + 1 < MAX_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(ServiceError::Busy) => {
                tracing::warn!(
                    session_id = %session.0,
                    transcript_id = %transcript,
                    "prepared_capture_cleanup_deferred_busy"
                );
                enqueue_pending_prepared_cleanup(
                    runtime,
                    shared,
                    session,
                    transcript,
                    previous_marker,
                );
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "prepared_capture_cleanup_failed");
                return;
            }
        }
    }
}

/// Saving a stopped recording can take minutes, so it runs beside the worker's command loop
/// and a new recording can start meanwhile.
async fn dispatch_lifecycle(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    finishing: &mut tokio::task::JoinSet<()>,
    event: SessionLifecycleEvent,
    capture_id: Option<String>,
) -> Result<()> {
    if !matches!(event, SessionLifecycleEvent::Inactive { .. }) {
        return handle_lifecycle(runtime, shared, meeting_router, storage, event, capture_id).await;
    }
    let (runtime, shared, meeting_router, storage) = (
        runtime.clone(),
        shared.clone(),
        meeting_router.clone(),
        storage.clone(),
    );
    finishing.spawn(async move {
        let _ = handle_lifecycle(
            &runtime,
            &shared,
            &meeting_router,
            &storage,
            event,
            capture_id,
        )
        .await;
    });
    Ok(())
}

/// Only a finish fails, and [`finish`] reports its failures, so callers may drop the result.
async fn handle_lifecycle(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    event: SessionLifecycleEvent,
    capture_id: Option<String>,
) -> Result<()> {
    let (SessionLifecycleEvent::Active { session_id, .. }
    | SessionLifecycleEvent::Finalizing { session_id }
    | SessionLifecycleEvent::Inactive { session_id, .. }) = &event;
    // An event never counts for another note's capture; State::on logs one for an ended capture.
    let Some(capture_id) = capture_id.filter(|capture_id| {
        shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .capture(capture_id)
            .is_none_or(|active| active.matches_session(session_id))
    }) else {
        return Ok(());
    };
    let event = match event {
        SessionLifecycleEvent::Active {
            requested_transcription_mode,
            current_transcription_mode,
            error,
            ..
        } => Event::Active {
            requested_transcription_mode,
            current_transcription_mode,
            error,
        },
        SessionLifecycleEvent::Finalizing { .. } => Event::Finalizing,
        SessionLifecycleEvent::Inactive {
            session_id,
            audio_path,
            error,
        } => {
            return finish(
                runtime,
                shared,
                meeting_router,
                storage,
                session_id,
                capture_id,
                audio_path,
                error,
            )
            .await;
        }
    };
    shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .on(&capture_id, event);
    Ok(())
}

fn emit_capture_finish_events(
    snapshot: &FinishSnapshot,
    error: Option<(&'static str, &str, Option<BatchFailureKind>)>,
) {
    let batch = snapshot.transcription.batch();
    let live = matches!(snapshot.transcription, Transcription::Live);
    let provider = snapshot.provider.as_ref();
    let latency_ms = json!(snapshot.stopped_at.elapsed().as_millis() as u64);
    let coverage = crate::telemetry::coverage_properties(snapshot.repair.recovery.coverage());
    crate::telemetry::track(
        "session_completed",
        &[
            ("duration_seconds", json!(snapshot.duration_seconds)),
            ("transcription_requested", json!(batch || live)),
            ("completion_reason", json!("capture_stopped")),
        ],
    );
    match error {
        None => {
            if batch {
                crate::telemetry::track(
                    "transcription_completed",
                    &[
                        &[
                            ("mode", json!("batch")),
                            ("provider", json!(provider)),
                            ("transcription_latency_ms", latency_ms),
                        ][..],
                        &coverage,
                    ]
                    .concat(),
                );
            } else if live {
                crate::telemetry::track(
                    "transcription_completed",
                    &[
                        &[
                            ("mode", json!("live")),
                            ("transcription_latency_ms", latency_ms),
                            (
                                "first_transcript_latency_ms",
                                json!(
                                    snapshot
                                        .first_transcript_latency
                                        .map(|latency| latency.as_millis() as u64)
                                ),
                            ),
                        ][..],
                        &coverage,
                    ]
                    .concat(),
                );
            }
        }
        Some((stage, message, kind)) => {
            let mode = if stage == "batch_repair" {
                "post_capture"
            } else if batch {
                "batch"
            } else {
                "live"
            };
            let [failure_stage, error_code, retryable, attempt] = match kind {
                Some(kind) => crate::telemetry::failure_code_properties(stage, kind.as_str()),
                None => crate::telemetry::failure_properties_text(message, stage),
            };
            crate::telemetry::track(
                "transcription_failed",
                &[
                    &[
                        ("mode", json!(mode)),
                        ("provider", json!(provider)),
                        ("transcription_latency_ms", latency_ms),
                        failure_stage,
                        error_code,
                        retryable,
                        attempt,
                    ][..],
                    &coverage,
                ]
                .concat(),
            );
            crate::telemetry::capture_operational_error_with_code(
                "transcription",
                Some(stage),
                message,
                Some(provider),
                kind.map(BatchFailureKind::as_str),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    session_id: String,
    capture_id: String,
    audio_path: Option<String>,
    error: Option<String>,
) -> Result<()> {
    let Some(Effect::Finish(snapshot)) = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .on(&capture_id, Event::Inactive)
    else {
        return Ok(());
    };
    #[cfg(test)]
    let gate = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .finish_gate
        .take();
    #[cfg(test)]
    if let Some(gate) = gate {
        let _ = gate.await;
    }
    let result = finish_inner(
        runtime,
        shared,
        meeting_router,
        storage,
        session_id,
        audio_path,
        error,
        &snapshot,
    )
    .await
    .map_err(|error| match error {
        FinishError::Reported(error) => error,
        FinishError::Unreported(error) => {
            // A cancelled finish isn't a failure, and quit reports one it interrupted.
            if !matches!(error, ServiceError::Cancelled | ServiceError::Closed) {
                tracing::error!(%error, "capture_finish_failed");
            }
            error
        }
    });
    if let Err(ref error) = result {
        // A capture that fails to finish must not stay busy or retain its activity/persistence leases.
        let ended = shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .on(&snapshot.capture_id, Event::Finished(Err(error.clone())));
        if let Some(Effect::Ended(active)) = ended {
            active.repair.inherited_recovery.stop().await;
            active.repair.recovery.stop().await;
        }
    }
    result
}

/// A failed finish, and whether `emit_capture_finish_events` already reported it.
enum FinishError {
    Reported(ServiceError),
    Unreported(ServiceError),
}

impl From<ServiceError> for FinishError {
    fn from(error: ServiceError) -> Self {
        Self::Unreported(error)
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_inner(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    session_id: String,
    audio_path: Option<String>,
    error: Option<String>,
    snapshot: &FinishSnapshot,
) -> std::result::Result<(), FinishError> {
    // Cancel any in-flight background inherited repair immediately so Stop never waits on slow
    // inherited batch requests; unfinished inherited chunks stay in the marker for later recovery.
    snapshot.repair.inherited_recovery.cancellation.cancel();
    let session = SessionId(session_id.as_str().into());
    snapshot.retirer.retire().await?;
    let validated_audio = if snapshot.retained
        && let Some(raw_audio_path) = audio_path.as_deref()
        && let Ok(vault) = storage.vault_base()
    {
        let session_for_audio = session.clone();
        let raw_path = PathBuf::from(raw_audio_path);
        match tokio::task::spawn_blocking(move || {
            super::retention::validate_session_audio_path(&vault, &session_for_audio, &raw_path)
        })
        .await
        .map_err(failure)
        .and_then(|result| result)
        {
            Ok(validated) => Some(validated),
            Err(validation_error) => {
                tracing::error!(
                    session_id = %session.0,
                    error = %validation_error,
                    "ignoring finalized audio path outside resolved session directory"
                );
                None
            }
        }
    } else {
        None
    };
    let mut audio_cataloged = false;
    if let Some(validated_path) = validated_audio.clone() {
        match super::upload::catalog_session_audio_file(
            runtime,
            validated_path,
            session.clone(),
            snapshot.transcription.setup().is_some(),
        )
        .await
        {
            Ok(()) => audio_cataloged = true,
            Err(catalog_error) => tracing::error!(
                session_id = %session.0,
                error = %catalog_error,
                "failed to catalog recorded audio"
            ),
        }
    }
    if let Some(error) = error {
        emit_capture_finish_events(snapshot, Some(("persist", &error, None)));
        return Err(FinishError::Reported(failure(error)));
    }
    if let Err(TranscriptionError { error, kind }) = repair_capture_once(
        runtime,
        shared,
        RepairPass::Finalizing,
        &snapshot.capture_id,
    )
    .await
    {
        if !matches!(error, ServiceError::Cancelled) {
            let stage = if snapshot.transcription.batch() {
                "provider"
            } else {
                "batch_repair"
            };
            emit_capture_finish_events(snapshot, Some((stage, &error.to_string(), kind)));
            return Err(FinishError::Reported(error));
        }
        return Err(error.into());
    }
    snapshot.repair.inherited_recovery.stop().await;
    snapshot.repair.recovery.stop().await;
    // An outage that never recovered leaves nothing to repair, so what was recorded is kept.
    let (incomplete, audio_stopped_at_ms) = {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        match state.capture_mut(&snapshot.capture_id) {
            Some(active) => {
                // Unfinished parts keep an audio-only capture for recovery, as they do others.
                let stopped_at = match active.transcription {
                    Transcription::AudioOnly { lost, .. } => {
                        lost.filter(|_| !active.repair_progress.is_incomplete())
                    }
                    _ => active.repair_progress.stopped_at(),
                };
                if stopped_at.is_some() {
                    active.repair_progress = RepairProgress::Complete;
                }
                (active.repair_progress.is_incomplete(), stopped_at)
            }
            None => (false, None),
        }
    };
    if incomplete {
        let error =
            "Recording stopped with an incomplete transcript; its audio is kept for recovery.";
        emit_capture_finish_events(snapshot, Some(("persist", error, None)));
        return Err(FinishError::Reported(failure(error)));
    }
    // Without a transcript, the recovery chunks are the only copy until the archive is cataloged.
    if snapshot.transcription.setup().is_some() && !audio_cataloged {
        let error = "Recording stopped before its audio was saved; it is kept for recovery.";
        emit_capture_finish_events(snapshot, Some(("persist", error, None)));
        return Err(FinishError::Reported(failure(error)));
    }
    release_capture_chunks(shared, &snapshot.capture_id, true).await?;
    #[cfg(test)]
    if shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .exit_after_release
    {
        return Err(ServiceError::Closed.into());
    }
    let unresolved = inherited_chunks_remain(&snapshot.repair, &snapshot.transcript).await?;
    let inherited: Vec<Arc<str>> = snapshot
        .repair
        .inherited
        .iter()
        .map(|target| target.transcript.clone())
        .collect();
    // An earlier retained attempt owns the shared archive; a "Don't save" retry must not delete
    // it. Only the retry's own recovery chunks go (released above).
    let settles_retained_inherited = snapshot
        .repair
        .inherited
        .iter()
        .any(|target| target.retained);
    let preserve_archive = snapshot.repair.preserve_existing_archive || settles_retained_inherited;
    // "Don't save" counts as saved only once its audio is gone. Earlier pending audio keeps the
    // shared archive until startup recovery finishes it.
    // Invalidate in-flight restores before unlinking local audio.
    if !snapshot.retained && !unresolved && !preserve_archive {
        let _audio_guard = snapshot.audio_locks.lock(session.0.as_ref()).await;
        let eviction_sha = super::upload::resolve_session_audio_eviction_sha(
            runtime,
            snapshot.repair.directory.clone(),
            session.clone(),
        )
        .await?;
        if let Some(ref expected_sha256) = eviction_sha {
            super::upload::begin_session_audio_unlink(
                runtime,
                session.clone(),
                expected_sha256.clone(),
            )
            .await?;
        }
        if !delete_transcribed(snapshot.repair.directory.clone(), eviction_sha.clone()).await? {
            let error =
                "Don’t save audio is still waiting for transcription; it is kept for recovery.";
            emit_capture_finish_events(snapshot, Some(("persist", error, None)));
            return Err(FinishError::Reported(failure(error)));
        }
        if let Some(expected_sha256) = eviction_sha {
            super::upload::finish_session_audio_unlink(runtime, session.clone(), expected_sha256)
                .await?;
        }
    }
    // Defense-in-depth: clear any legacy deletion marker left alongside a retained archive.
    if preserve_archive {
        let _ = remove_delete_on_stop(snapshot.repair.directory.clone()).await?;
    }
    // Only mark the primary session audio catalog row complete when this finish finalized the
    // current retained archive or settled a pending retained attempt that owned it — never merely
    // because an older (for example, discarded) archive on disk was preserved.
    // Audio recorded without transcription stays `processing`, so retention keeps it until then.
    if snapshot.transcription.setup().is_none()
        && (validated_audio.is_some() || settles_retained_inherited)
        && !unresolved
    {
        super::upload::mark_session_audio_transcription_complete(runtime, session.clone()).await?;
    }
    let transcript = snapshot.transcript.clone();
    let session_for_db = session_id.clone();
    runtime.submit(move |services| async move {
        let delete_target = transcript.clone();
        let mut statements = vec![statement(
            "UPDATE transcripts SET ended_at_ms = CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) WHERE id = ?",
            vec![json!(transcript)],
            Some(1),
        )];
        if !unresolved {
            statements.push(statement(
                "DELETE FROM app_settings WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ?",
                vec![json!(format!("capture_lifecycle_pending:{session_for_db}")), json!(delete_target)],
                Some(1),
            ));
            for inherited in inherited {
                statements.push(statement(
                    "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                    vec![json!(inherited), json!(&session_for_db)],
                    None,
                ));
            }
        }
        services.executor.execute_transaction(statements).await.map_err(failure)?;
        Ok(())
    })?.receive().await?;
    meeting_router.adopt(&session_id);
    let status: Arc<str> = if unresolved {
        "Recording saved; earlier audio is still waiting for recovery".into()
    } else {
        "Recording saved".into()
    };
    let ended = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .on(
            &snapshot.capture_id,
            Event::Finished(Ok((status, audio_stopped_at_ms))),
        );
    drop(ended);
    if let Ok(vault_base) = storage.vault_base()
        && let Ok(directory) =
            session_directory(&vault_base, &SessionId(session_id.as_str().into()))
    {
        super::hooks::spawn_after_listening_stopped(vault_base, directory);
    }
    emit_capture_finish_events(snapshot, None);
    Ok(())
}

async fn has_unfinalized_capture_parts(directory: PathBuf, started: u64) -> Result<bool> {
    tokio::task::spawn_blocking(
        move || match std::fs::read_dir(directory.join("audio-recovery")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(failure(error)),
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(failure)?;
                    if let Some(name) = entry.file_name().to_str()
                        && let Some((stamp, true)) = parse_chunk_name(name)
                        && stamp == started
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        },
    )
    .await
    .map_err(failure)?
}

async fn inherited_chunks_remain(repair: &RepairContext, transcript: &Arc<str>) -> Result<bool> {
    if repair.inherited.is_empty() {
        return Ok(false);
    }
    let primary = CaptureTarget {
        transcript: transcript.clone(),
        started: repair.started as i64,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    has_inherited_recovery_audio(
        &repair.directory,
        repair.earliest,
        &primary,
        &repair.inherited,
    )
    .await
}

/// Repairs only the active capture's chunks. Inherited targets run on a separate, cancellable
/// background task so slow or failing inherited batch requests never delay current repair or Stop.
async fn repair_current_once(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    pass: RepairPass,
) -> std::result::Result<(), TranscriptionError> {
    let capture_id = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .lifecycle
        .active()
        .map(|active| active.capture.capture_id.clone());
    match capture_id {
        Some(capture_id) => repair_capture_once(runtime, shared, pass, &capture_id).await,
        None => Ok(()),
    }
}

async fn repair_capture_once(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    pass: RepairPass,
    capture_id: &str,
) -> std::result::Result<(), TranscriptionError> {
    let (repair, session, transcript, persistence) = {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        let stalled = state.lifecycle.is_stalled()
            && state
                .lifecycle
                .active()
                .is_some_and(|active| active.capture.capture_id == capture_id);
        let Some(active) = state.capture_mut(capture_id) else {
            return Ok(());
        };
        if stalled && !active.repair_progress.is_incomplete() {
            active.record_incident(IncidentKind::Transcription);
        }
        let needs_repair = active.repair_progress.is_incomplete() || active.transcription.batch();
        if !needs_repair && pass == RepairPass::DuringCapture {
            return Ok(());
        }
        if needs_repair && active.repair.resolver.is_none() {
            return Err(failure(
                "Transcript is incomplete and this provider has no batch recovery adapter.",
            )
            .into());
        }
        (
            active.repair.clone(),
            active.session.clone(),
            active.transcript.clone(),
            active.persistence.handle(),
        )
    };
    let _job = repair.job.lock().await;
    let (still_active, should_repair, resolver) = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        match state.capture(capture_id) {
            Some(active) => (
                true,
                active.repair_progress.is_incomplete() || active.transcription.batch(),
                active.repair.resolver.clone(),
            ),
            None => (false, false, None),
        }
    };
    if !still_active || (!should_repair && pass == RepairPass::DuringCapture) {
        return Ok(());
    }
    let generation = repair.recovery.generation();
    let mut recovered_through = 0;
    let mut repaired_any = false;
    if should_repair {
        let Some(resolver) = resolver else {
            return Err(failure(
                "Transcript is incomplete and this provider has no batch recovery adapter.",
            )
            .into());
        };
        let store = TranscriptStore(runtime.clone());
        let primary = CaptureTarget {
            transcript: transcript.clone(),
            started: repair.started as i64,
            provider: String::new(),
            model: String::new(),
            memo: String::new(),
            created_at: None,
            owner_user_id: String::new(),
            retained: true,
            exact_chunk_stamp: true,
            allow_legacy_pre_start: false,
            audio_only: None,
        };
        let mut cursor: Option<(u64, u64)> = None;
        loop {
            // Advance a cursor past every examined chunk so a full page of inherited chunks cannot
            // hide the current capture's later chunks.
            let chunks = Recovery::chunks_after(repair.directory.clone(), cursor).await?;
            if chunks.is_empty() {
                break;
            }
            for chunk in chunks {
                cursor = Some((chunk.capture_started_at, chunk.start_ms));
                if chunk.capture_started_at < repair.earliest {
                    release(&repair.directory, chunk.id).await?;
                    continue;
                }
                let Some(target) = resolve_chunk_target(&chunk, &primary, &repair.inherited) else {
                    continue;
                };
                if target.transcript != transcript {
                    continue;
                }
                persistence.flush().await?;
                let gap = chunk_interval(&chunk, target.started);
                let end = gap.end.max(0) as u64;
                repair
                    .recovery
                    .repair(
                        &store,
                        session.clone(),
                        target.transcript.clone(),
                        chunk,
                        vec![gap],
                        &resolver,
                    )
                    .await?;
                recovered_through = recovered_through.max(end);
                repaired_any = true;
            }
        }
    }
    let unfinalized_parts_remain = if pass == RepairPass::Finalizing {
        has_unfinalized_capture_parts(repair.directory.clone(), repair.started).await?
    } else {
        false
    };
    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
    let generation_unchanged = repair.recovery.generation() == generation;
    if let Some(active) = state.capture_mut(capture_id) {
        if generation_unchanged {
            if active.repair_progress.finish_pass(
                pass,
                recovered_through,
                repaired_any,
                active.transcription.batch(),
                unfinalized_parts_remain,
            ) {
                active.error = None;
                state.changed(Default::default());
            }
        } else if pass == RepairPass::Finalizing && unfinalized_parts_remain {
            active.repair_progress.mark_unfinalized_parts();
        }
    }
    Ok(())
}

/// Repairs and releases recovery chunks every `interval` while `capture` records. A failed pass
/// ends it: rerunning the same chunk fails the same way for the rest of the recording, so the error
/// stays on the capture and the finalizing pass at stop transcribes what remains once.
async fn repair_while_capturing(
    runtime: RuntimeHandle,
    shared: Arc<Mutex<State>>,
    capture: Arc<str>,
    interval: Duration,
) {
    loop {
        tokio::time::sleep(interval).await;
        if !shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .lifecycle
            .is_active_transcript(&capture)
        {
            return;
        }
        let result = match repair_current_once(&runtime, &shared, RepairPass::DuringCapture).await {
            Ok(()) => release_chunks(&shared, false).await,
            Err(failed) => Err(failed.error),
        };
        match result {
            Ok(()) | Err(ServiceError::Cancelled) => {}
            Err(error) => {
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                if let Some(active) = state.lifecycle.active_mut()
                    && active.transcript == capture
                {
                    active.error = Some(error);
                    state.changed(Default::default());
                }
                return;
            }
        }
    }
}

/// Best-effort, cancellable background repair for inherited targets while a retry is recording.
/// Chunks it cannot transcribe stay in the marker for startup recovery.
async fn repair_inherited_once(
    runtime: &RuntimeHandle,
    session: &SessionId,
    repair: &RepairContext,
    primary: &CaptureTarget,
) {
    let Some(resolver) = repair.resolver.clone() else {
        return;
    };
    let cancellation = repair.inherited_recovery.cancellation.clone();
    let store = TranscriptStore(runtime.clone());
    let mut prepared = HashSet::new();
    let mut failed_targets = HashSet::new();
    let mut cursor: Option<(u64, u64)> = None;
    loop {
        if cancellation.is_cancelled() {
            return;
        }
        let chunks = tokio::select! {
            _ = cancellation.cancelled() => return,
            result = Recovery::chunks_after(repair.directory.clone(), cursor) => match result {
                Ok(chunks) => chunks,
                Err(_) => return,
            },
        };
        if chunks.is_empty() {
            break;
        }
        for chunk in chunks {
            if cancellation.is_cancelled() {
                return;
            }
            cursor = Some((chunk.capture_started_at, chunk.start_ms));
            if chunk.capture_started_at < repair.earliest {
                continue;
            }
            let Some(target) = resolve_chunk_target(&chunk, primary, &repair.inherited) else {
                continue;
            };
            // Audio recorded without transcription stays with the marker for startup recovery.
            if target.transcript == primary.transcript || target.audio_only.is_some() {
                continue;
            }
            if failed_targets.contains(&target.transcript) {
                continue;
            }
            if !prepared.contains(&target.transcript) {
                let ready = tokio::select! {
                    _ = cancellation.cancelled() => return,
                    result = ensure_transcript_ready(runtime, &store, session, target) => result,
                };
                if ready.is_err() {
                    failed_targets.insert(target.transcript.clone());
                    continue;
                }
                prepared.insert(target.transcript.clone());
            }
            let gap = chunk_interval(&chunk, target.started);
            match repair
                .inherited_recovery
                .repair(
                    &store,
                    session.clone(),
                    target.transcript.clone(),
                    chunk,
                    vec![gap],
                    &resolver,
                )
                .await
            {
                Ok(()) => {}
                Err(TranscriptionError {
                    error: ServiceError::Cancelled,
                    ..
                }) => return,
                Err(TranscriptionError { error, kind }) => {
                    crate::telemetry::capture_operational_error_with_code(
                        "transcription",
                        Some("inherited_repair"),
                        &error.to_string(),
                        None,
                        kind.map(BatchFailureKind::as_str),
                    );
                    failed_targets.insert(target.transcript.clone());
                }
            }
        }
    }
}

/// Shipping's `createCaptureAudioRecovery`: a complete capture releases each recovery chunk once
/// its speech is persisted, and the rest after its final flush (`settled`). Incomplete captures
/// keep theirs for `repair_current_once`.
async fn release_chunks(shared: &Arc<Mutex<State>>, settled: bool) -> Result<()> {
    let capture_id = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .lifecycle
        .active()
        .map(|active| active.capture.capture_id.clone());
    match capture_id {
        Some(capture_id) => release_capture_chunks(shared, &capture_id, settled).await,
        None => Ok(()),
    }
}

async fn release_capture_chunks(
    shared: &Arc<Mutex<State>>,
    capture_id: &str,
    settled: bool,
) -> Result<()> {
    let (repair, persistence, transcript) = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        let Some(active) = state.capture(capture_id) else {
            return Ok(());
        };
        if active.repair_progress.is_incomplete() || active.transcription.batch() {
            return Ok(());
        }
        (
            active.repair.clone(),
            active.persistence.handle(),
            active.transcript.clone(),
        )
    };
    let _job = repair.job.lock().await;
    let primary = CaptureTarget {
        transcript,
        started: repair.started as i64,
        provider: String::new(),
        model: String::new(),
        memo: String::new(),
        created_at: None,
        owner_user_id: String::new(),
        retained: true,
        exact_chunk_stamp: true,
        allow_legacy_pre_start: false,
        audio_only: None,
    };
    release_attempt_chunks(
        &repair.directory,
        &primary,
        &repair.inherited,
        persistence.persisted_through(),
        settled,
    )
    .await
}

pub(super) async fn release_attempt_chunks(
    directory: &std::path::Path,
    primary: &CaptureTarget,
    inherited: &[CaptureTarget],
    through: i64,
    settled: bool,
) -> Result<()> {
    let earliest = inherited
        .iter()
        .chain(std::iter::once(primary))
        .map(|target| target.earliest_chunk_ms().max(0) as u64)
        .min()
        .unwrap_or(primary.started.max(0) as u64);
    let mut cursor: Option<(u64, u64)> = None;
    loop {
        // Page with a cursor so a full page of inherited-owned chunks cannot hide the current
        // capture's chunks on later pages. Examined chunks are never re-read.
        let chunks = Recovery::chunks_after(directory.to_path_buf(), cursor).await?;
        if chunks.is_empty() {
            return Ok(());
        }
        for chunk in chunks {
            cursor = Some((chunk.capture_started_at, chunk.start_ms));
            // Classify by the owning target, not by start time alone: a backward clock
            // adjustment can make an inherited chunk's start land after the current one.
            match resolve_chunk_target(&chunk, primary, inherited) {
                Some(target) if target.transcript == primary.transcript => {
                    if !settled && chunk_interval(&chunk, primary.started).end > through {
                        continue;
                    }
                    release(directory, chunk.id).await?;
                }
                Some(_) => {
                    // An inherited target still owns this chunk; keep it for its own transcript.
                }
                None if chunk.capture_started_at < earliest => {
                    // Older than every known pending capture: a leftover from a finished one.
                    release(directory, chunk.id).await?;
                }
                None => {}
            }
        }
    }
}
