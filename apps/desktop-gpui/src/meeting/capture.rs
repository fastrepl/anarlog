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
use anlg_storage::StorageRuntime;
use anlg_transcription_core::meeting::{MeetingAudioRouter, MeetingError, MeetingRuntime};
use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use ractor::{Actor, ActorRef};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::model::{Retention, failure};
use super::persistence::{Persistence, PersistenceGroup};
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

pub struct CaptureUpdate {
    pub session: Option<SessionId>,
    pub phase: Phase,
    pub status: Arc<str>,
    pub error: Option<ServiceError>,
    pub amplitude: (u16, u16),
    pub changes: SegmentChanges,
    pub revision: u64,
    pub resync: bool,
    pub health: Health,
    /// A non-channel audio error interrupted capture.
    pub audio_interrupted: bool,
    pub requested_live: Option<bool>,
    pub live_active: Option<bool>,
    pub degraded: Option<DegradedError>,
    pub stalled: bool,
    pub provider: Arc<str>,
    /// The live transcript is a preview: once capture ends, the saved recording is transcribed
    /// again with the selected batch model, which replaces it.
    pub final_pass: bool,
}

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

struct State {
    session: Option<SessionId>,
    capture: Option<CaptureIdentity>,
    transcript: Option<Arc<str>>,
    phase: Phase,
    status: Arc<str>,
    error: Option<ServiceError>,
    amplitude: (u16, u16),
    changes: SegmentChanges,
    history: VecDeque<(u64, Arc<SegmentChanges>)>,
    dropped_through: u64,
    revision: u64,
    persistence: Option<Persistence>,
    persistence_group: Option<PersistenceGroup>,
    last_activity: Instant,
    last_final: Instant,
    audible: Instant,
    incomplete: bool,
    repair: Option<RepairContext>,
    retention: Retention,
    capture_start: Instant,
    repair_through: u64,
    activity: Option<Activity>,
    batch: bool,
    health: Health,
    audio_interrupted: bool,
    requested_live: Option<bool>,
    live_active: Option<bool>,
    degraded: Option<DegradedError>,
    provider: Arc<str>,
    final_pass: bool,
    pending_prepared_cleanups: Vec<PendingPreparedCleanup>,
    prepared_cleanup_task_running: bool,
    #[cfg(test)]
    post_prepare_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_root_start_hook: Option<Box<dyn FnOnce() + Send>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            session: None,
            capture: None,
            transcript: None,
            phase: Phase::Idle,
            status: "Ready".into(),
            error: None,
            amplitude: (0, 0),
            changes: BTreeMap::new(),
            history: VecDeque::new(),
            dropped_through: 0,
            revision: 0,
            persistence: None,
            persistence_group: None,
            last_activity: Instant::now(),
            last_final: Instant::now(),
            audible: Instant::now(),
            incomplete: false,
            repair: None,
            retention: Retention::Forever,
            capture_start: Instant::now(),
            repair_through: 0,
            activity: None,
            batch: false,
            health: Health::default(),
            audio_interrupted: false,
            requested_live: None,
            live_active: None,
            degraded: None,
            provider: "".into(),
            final_pass: false,
            pending_prepared_cleanups: Vec::new(),
            prepared_cleanup_task_running: false,
            #[cfg(test)]
            post_prepare_hook: None,
            #[cfg(test)]
            before_root_start_hook: None,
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
            SessionLifecycleEvent::Active { .. } => {}
        }
        if self
            .events
            .try_send((event, capture_id.map(str::to_owned)))
            .is_err()
        {
            self.fail(failure(
                "Capture lifecycle queue failed; recording is stopping for recovery.",
            ));
            self.overload.notify_one();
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
        if state
            .session
            .as_ref()
            .is_some_and(|id| id.0.as_ref() == session)
        {
            state.status = status.into();
            state.revision += 1;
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
        let mut health = state.health;
        if audio && let Some(lost) = update_health(&mut health, &error) {
            if matches_session(&state, &session) {
                state.health = health;
                // A lost channel stays a recovery incident; only its display is a warning.
                if lost {
                    state.incomplete = true;
                    state.repair_through = state.capture_start.elapsed().as_millis() as u64;
                    if let Some(repair) = &state.repair {
                        repair.recovery.incident();
                    }
                }
                state.revision += 1;
            }
            return;
        }
        if state
            .session
            .as_ref()
            .is_none_or(|id| id.0.as_ref() == session)
        {
            state.audio_interrupted |= audio && !error.starts_with("audio_storage_");
            state.error = Some(failure(error));
            state.incomplete = true;
            state.repair_through = state.capture_start.elapsed().as_millis() as u64;
            if let Some(repair) = &state.repair {
                repair.recovery.incident();
            }
            state.revision += 1;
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
            } if matches_session(&state, &session_id) => {
                state.amplitude = (mic, speaker);
                if mic > 100 || speaker > 100 {
                    state.audible = Instant::now();
                }
            }
            SessionDataEvent::TranscriptDelta { session_id, delta }
                if matches_session(&state, &session_id) =>
            {
                state.last_activity = Instant::now();
                if delta
                    .new_words
                    .iter()
                    .any(|word| word.state == anlg_transcript::WordState::Final)
                {
                    state.last_final = Instant::now();
                }
                let persistence = state.persistence.clone();
                drop(state);
                match persistence {
                    Some(persistence) => {
                        if let Err(error) = persistence.try_push(*delta) {
                            self.fail(failure(format!("Transcript admission failed ({error}); recording is stopping. Recovery remains pending.")));
                            self.overload.notify_one();
                        }
                    }
                    None => self.fail(failure("No persistence owner for capture.")),
                }
            }
            SessionDataEvent::TranscriptSegmentDelta { session_id, delta }
                if matches_session(&state, &session_id) =>
            {
                for id in delta.removed_ids {
                    state.changes.insert(id, None);
                }
                for segment in delta.upserts {
                    state
                        .changes
                        .insert(segment.id.clone(), Some(Arc::new(segment)));
                }
                if state.changes.len() > 10_000 {
                    state.error = Some(failure(
                        "Transcript display backlog full; durable data remains in the journal.",
                    ));
                    state.changes.clear();
                }
                state.revision += 1;
            }
            SessionDataEvent::MicDropouts { session_id, .. }
                if matches_session(&state, &session_id) =>
            {
                state.error = Some(failure(
                    "Microphone dropouts detected; transcript may be incomplete.",
                ));
                state.incomplete = true;
                state.repair_through = state.capture_start.elapsed().as_millis() as u64;
                if let Some(repair) = &state.repair {
                    repair.recovery.incident();
                }
                state.revision += 1;
            }
            _ => {}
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
    fn fail(&self, error: ServiceError) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.error = Some(error);
        state.incomplete = true;
        state.repair_through = state.capture_start.elapsed().as_millis() as u64;
        if let Some(repair) = &state.repair {
            repair.recovery.incident();
        }
        state.revision += 1;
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

fn matches_session(state: &State, id: &str) -> bool {
    state
        .session
        .as_ref()
        .is_some_and(|session| session.0.as_ref() == id)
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

    #[test]
    fn lifecycle_overload_never_waits_and_marks_recovery() {
        let (events, _receiver) = mpsc::channel(1);
        let state = Arc::new(Mutex::new(State::default()));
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
        assert!(state.incomplete);
        assert!(state.error.is_some());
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
        let state = Arc::new(Mutex::new(State {
            session: Some(session.clone()),
            phase: Phase::Listening,
            activity: Some(activities.acquire(session.clone()).unwrap()),
            ..State::default()
        }));
        let (_meeting_runtime, meeting_router) = test_meeting();
        let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
        // Stop handles this itself when the session ended before it drained the queue.
        let ended = SessionLifecycleEvent::Inactive {
            session_id: "fixture".into(),
            audio_path: None,
            error: Some("audio_stream_failed".into()),
        };
        handle_lifecycle(&runtime, &state, &meeting_router, &storage, ended)
            .await
            .unwrap_err();
        assert_eq!(state.lock().unwrap().phase, Phase::Failed);
        activities.acquire(session).unwrap();
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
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
        let session = SessionId("fixture".into());
        let state = Arc::new(Mutex::new(State {
            session: Some(session),
            phase: Phase::Listening,
            revision: 3,
            ..State::default()
        }));
        let (sender, _commands) = mpsc::channel(1);
        let (urgent_stops, _urgent_rx) = mpsc::unbounded_channel();
        let (meeting_runtime, meeting_router) = test_meeting();
        let storage: Arc<dyn StorageRuntime> = Arc::new(Storage);
        let capture = CaptureService {
            sender,
            urgent_stops,
            state: state.clone(),
            selected_microphone: Arc::new(Mutex::new(None)),
            activities: Activities::default(),
            meeting_runtime,
            meeting_router: meeting_router.clone(),
        };
        let ended = SessionLifecycleEvent::Inactive {
            session_id: "fixture".into(),
            audio_path: None,
            error: Some("audio_stream_failed".into()),
        };
        let err = handle_lifecycle(&runtime, &state, &meeting_router, &storage, ended)
            .await
            .unwrap_err();
        let update = capture.take_update(3);
        assert_eq!(update.phase, Phase::Failed);
        assert_eq!(
            update.error.as_ref().map(ToString::to_string),
            Some(err.to_string())
        );
        assert_eq!(update.revision, 4);
        assert!(state.lock().unwrap().incomplete);
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lost_channels_are_health_warnings_that_still_mark_recovery() {
        let (events, _receiver) = mpsc::channel(1);
        let state = Arc::new(Mutex::new(State {
            session: Some(SessionId("fixture".into())),
            ..State::default()
        }));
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
            assert_eq!(state.health.mic, Some(false));
            assert_eq!(state.health.speaker, Some(true));
            assert!(state.incomplete && state.error.is_none() && !state.audio_interrupted);
        }
        adapter.emit_error(audio("audio_stream_failed"));
        let state = state.lock().unwrap();
        assert!(state.audio_interrupted && state.error.is_some());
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
                        live_preview: false,
                    },
                    provider: "fixture".into(),
                    retention: Retention::Forever,
                    memo: String::new(),
                    recovery: None,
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
        let _ = capture.stop().unwrap().await;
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

        let _ = capture.stop().unwrap().await;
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

        let _ = capture.stop().unwrap().await;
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

        // 1. An incomplete stop still catalogs the retained recording on disk as `processing` so
        // retention will not remove it before recovery completes.
        let incomplete_state = Arc::new(Mutex::new(State {
            session: Some(session.clone()),
            phase: Phase::Listening,
            retention: Retention::Forever,
            incomplete: true,
            ..State::default()
        }));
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
        let complete_state = Arc::new(Mutex::new(State {
            session: Some(session.clone()),
            phase: Phase::Listening,
            retention: Retention::Forever,
            incomplete: false,
            ..State::default()
        }));
        let ended = SessionLifecycleEvent::Inactive {
            session_id: session_id.clone(),
            audio_path: Some(audio_file.to_string_lossy().into_owned()),
            error: None,
        };
        handle_lifecycle(&runtime, &complete_state, &meeting_router, &storage, ended)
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
        let escaped_state = Arc::new(Mutex::new(State {
            session: Some(session.clone()),
            phase: Phase::Listening,
            retention: Retention::Forever,
            incomplete: false,
            ..State::default()
        }));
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
        let nested_state = Arc::new(Mutex::new(State {
            session: Some(session.clone()),
            phase: Phase::Listening,
            retention: Retention::Forever,
            incomplete: false,
            ..State::default()
        }));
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
        let state = Arc::new(Mutex::new(State::default()));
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
                                    capture,
                                )
                                .await;
                                if let Some(reply) = reply {
                                    let _ = reply.send(result);
                                }
                            }
                            None => urgent_stops_closed = true,
                        },
                        Some((event, _capture_id)) = lifecycle.recv() => {
                            if let Err(error) = handle_lifecycle(&runtime, &shared, &thread_router, &adapter.storage, event).await {
                                adapter.fail(error);
                            }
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
                                if let Err(error) = &result {
                                    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                                    if state.phase == Phase::Loading {
                                        state.phase = Phase::Failed;
                                        state.status = "Recording could not start.".into();
                                        state.error = Some(error.clone());
                                        state.revision += 1;
                                    }
                                }
                                let _ = reply.send(result);
                            }
                            Some(Command::Stop(reply)) => {
                                let mut result = root.call(RootMsg::StopSession, Some(Duration::from_secs(30))).await
                                    .map_err(failure).and_then(|reply| reply.success_or_else(|| failure("Capture stop timed out; finalization is still pending.")));
                                while let Ok((event, _capture_id)) = lifecycle.try_recv() {
                                    if let Err(error) = handle_lifecycle(&runtime, &shared, &thread_router, &adapter.storage, event).await {
                                        adapter.fail(error.clone());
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
                                    capture,
                                )
                                .await;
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
                                let _ = root.call(RootMsg::StopSession, Some(Duration::from_secs(30))).await;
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
            matches!(
                state.phase,
                Phase::Loading | Phase::Listening | Phase::Finalizing
            )
        })
    }

    pub fn is_active(&self, session: &SessionId) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.session.as_ref() == Some(session)
            && matches!(
                state.phase,
                Phase::Loading | Phase::Listening | Phase::Finalizing
            )
    }

    pub fn take_update(&self, after: u64) -> CaptureUpdate {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let persistence_error = state
            .persistence
            .as_ref()
            .and_then(|persistence| persistence.error.borrow().clone());
        let stalled = state.phase == Phase::Listening
            && state.audible.elapsed() < Duration::from_secs(45)
            && (state.last_activity.elapsed() > Duration::from_secs(45)
                || state.last_final.elapsed() > Duration::from_secs(90));
        if !state.changes.is_empty() {
            let changes = Arc::new(std::mem::take(&mut state.changes));
            let revision = state.revision;
            state.history.push_back((revision, changes));
            while state.history.len() > 16 {
                if let Some((revision, _)) = state.history.pop_front() {
                    state.dropped_through = revision;
                }
            }
        }
        let resync = after < state.dropped_through;
        let mut changes = BTreeMap::new();
        for (_, updates) in state
            .history
            .iter()
            .filter(|(revision, _)| *revision > after)
        {
            changes.extend(
                updates
                    .iter()
                    .map(|(id, segment)| (id.clone(), segment.clone())),
            );
        }
        CaptureUpdate {
            session: state.session.clone(),
            phase: state.phase,
            status: state.status.clone(),
            error: persistence_error
                .or_else(|| state.error.clone())
                .or_else(|| {
                    stalled
                        .then(|| failure("Transcription has stalled; audio recovery is required."))
                }),
            amplitude: state.amplitude,
            changes,
            revision: state.revision,
            resync,
            health: state.health,
            audio_interrupted: state.audio_interrupted,
            requested_live: state.requested_live,
            live_active: state.live_active,
            degraded: state.degraded.clone(),
            stalled,
            provider: state.provider.clone(),
            final_pass: state.final_pass,
        }
    }
}

fn report_start_failure(stage: &'static str, error: &ServiceError, provider: Option<&str>) {
    if matches!(error, ServiceError::Cancelled | ServiceError::Busy) {
        return;
    }
    crate::telemetry::track("session_start_failed", &[("failure_stage", json!(stage))]);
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
    while let Ok((event, _capture_id)) = lifecycle.try_recv() {
        if let Err(error) =
            handle_lifecycle(runtime, shared, thread_router, &adapter.storage, event).await
        {
            adapter.fail(error.clone());
            result = Err(error);
        }
    }
    result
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
    {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        if matches!(
            state.phase,
            Phase::Listening | Phase::Loading | Phase::Finalizing
        ) {
            return Err(ServiceError::Busy);
        }
        state.phase = Phase::Loading;
        state.status = "Preparing recording…".into();
        state.session = Some(session.clone());
        state.error = None;
        state.incomplete = false;
        state.health = Health::default();
        state.audio_interrupted = false;
        state.requested_live = None;
        state.live_active = None;
        state.degraded = None;
        state.final_pass = false;
        state.amplitude = (0, 0);
        state.revision += 1;
    }
    let mut config = match resolver(session.clone()).await {
        Ok(config) => config,
        Err(error) => {
            report_start_failure("capture_start", &error, None);
            return Err(error);
        }
    };
    let stt_provider = config.provider.clone();
    let stt_model = config.params.model.clone();
    if config.params.session_id != session.0.as_ref() {
        let error = ServiceError::Conflict;
        report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
        return Err(error);
    }
    if config.retention == Retention::Never
        && config.params.transcription_mode == anlg_listener_core::TranscriptionMode::Batch
    {
        let error = ServiceError::Unsupported("This provider needs saved audio for batch transcription. Choose a live provider for Don’t save.".into());
        report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
        return Err(error);
    }
    config.params.retain_audio = Some(config.retention != Retention::Never);
    let transcript: Arc<str> = uuid::Uuid::new_v4().to_string().into();
    let activity = match activities.acquire(session.clone()) {
        Ok(activity) => activity,
        Err(error) => {
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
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
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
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
                report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
                return Err(error);
            }
        };
    config.params.preserve_existing_archive |= existing_retained_archive;
    if let Err(error) = drain_pending_prepared_cleanups(runtime, shared, &session).await {
        report_start_failure("recovery_marker", &error, Some(stt_provider.as_ref()));
        return Err(error);
    }
    let capture_identity = match begin_capture(
        meeting_runtime,
        meeting_router,
        &session,
        account_id,
        extension_start,
    ) {
        Ok(capture) => capture,
        Err(error) => {
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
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
            meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
            report_start_failure("recovery_marker", &error, Some(stt_provider.as_ref()));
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
    let _ = meeting_runtime.set_transcript_start(&capture_identity, started as i64);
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
    if !meeting_runtime.is_current(&capture_identity) {
        meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
        cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
        let error = failure(MeetingError::AccountMismatch);
        report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
        return Err(error);
    }
    let group = match shared
        .lock()
        .map_err(failure)
        .and_then(|state| state.persistence_group.clone().ok_or(ServiceError::Closed))
    {
        Ok(group) => group,
        Err(error) => {
            meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
            cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
    };
    let persistence = match group.transcript(runtime, transcript.clone()).await {
        Ok(persistence) => persistence,
        Err(error) => {
            meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
            cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
            report_start_failure("recovery_marker", &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
    };
    if !meeting_runtime.is_current(&capture_identity) {
        let _ = persistence.retire().await;
        meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
        cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
        let error = failure(MeetingError::AccountMismatch);
        report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
        return Err(error);
    }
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
        state.capture = Some(capture_identity.clone());
        state.transcript = Some(transcript.clone());
        state.persistence = Some(persistence);
        state.retention = config.retention;
        state.provider = config.provider.as_str().into();
        state.final_pass = config.params.live_preview && config.retention != Retention::Never;
        state.capture_start = Instant::now();
        state.activity = Some(activity);
        state.repair = Some(repair_context.clone());
        state.changes.clear();
        state.history.clear();
        state.last_activity = Instant::now();
        state.last_final = Instant::now();
    }
    let abort_start = |shared: &Arc<Mutex<State>>| {
        meeting_router.finish_capture(&capture_identity, CaptureEndReason::CaptureFailed);
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        state.capture = None;
        state.activity = None;
    };
    #[cfg(test)]
    if let Some(hook) = shared
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .before_root_start_hook
        .take()
    {
        hook();
    }
    let capture_id = capture_identity.capture_id.clone();
    let response = match root
        .call(
            |reply| RootMsg::StartCapture(config.params, capture_id, reply),
            Some(Duration::from_secs(30)),
        )
        .await
        .map_err(failure)
    {
        Ok(response) => response,
        Err(error) => {
            abort_start(shared);
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
    };
    let result = match response
        .success_or_else(|| failure("Capture start timed out; its recovery marker is retained."))
    {
        Ok(result) => result,
        Err(error) => {
            abort_start(shared);
            report_start_failure("capture_start", &error, Some(stt_provider.as_ref()));
            return Err(error);
        }
    };
    match result {
        Ok(()) => {
            let background_state = shared.clone();
            let background_runtime = runtime.clone();
            let capture = transcript.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    {
                        let state = background_state
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        if state.transcript.as_ref() != Some(&capture)
                            || matches!(state.phase, Phase::Idle | Phase::Failed)
                        {
                            break;
                        }
                    }
                    let result =
                        match repair_current_once(&background_runtime, &background_state).await {
                            Ok(()) => release_chunks(&background_state, false).await,
                            error => error,
                        };
                    if let Err(error) = result
                        && !matches!(error, ServiceError::Cancelled)
                    {
                        let mut state = background_state
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        state.error = Some(error);
                        state.revision += 1;
                    }
                }
            });
            // Process inherited chunks on an independent, cancellable task that never holds the
            // current attempt's repair lock or the capture worker. Stop cancels it immediately and
            // leaves any remaining inherited chunks in the marker for startup recovery.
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
                };
                tokio::spawn(async move {
                    loop {
                        {
                            let state = inherited_state
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            if state.transcript.as_ref() != Some(&inherited_capture)
                                || matches!(
                                    state.phase,
                                    Phase::Idle | Phase::Failed | Phase::Finalizing
                                )
                            {
                                break;
                            }
                        }
                        if repair_context
                            .inherited_recovery
                            .cancellation
                            .is_cancelled()
                        {
                            break;
                        }
                        if !repair_inherited_once(
                            &inherited_runtime,
                            &inherited_session,
                            &repair_context,
                            &inherited_primary,
                        )
                        .await
                        {
                            break;
                        }
                        tokio::select! {
                            _ = repair_context.inherited_recovery.cancellation.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        }
                    }
                });
            }
            crate::telemetry::track(
                "session_started",
                &[
                    ("has_calendar_event", json!(has_calendar_event)),
                    ("stt_provider", json!(stt_provider.as_str())),
                    ("stt_model", json!(stt_model)),
                ],
            );
            Ok(())
        }
        Err(anlg_listener_core::StartSessionError::CaptureEnded) => {
            let persistence = {
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                state.transcript = None;
                state.repair = None;
                state.persistence.take()
            };
            abort_start(shared);
            if let Some(persistence) = persistence {
                let _ = persistence.retire().await;
            }
            cleanup_prepared_start(runtime, shared, &session, &transcript, previous_marker).await;
            let current_account = meeting_runtime
                .account()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| LOCAL_ACCOUNT.to_string());
            let error = if current_account != account_id {
                failure(MeetingError::AccountMismatch)
            } else {
                failure("Capture ended before starting.")
            };
            report_start_failure("capture_rejected", &error, Some(stt_provider.as_ref()));
            Err(error)
        }
        Err(error) => {
            let error = failure(format!(
                "Capture failed: {error:?}; recovery marker retained."
            ));
            abort_start(shared);
            report_start_failure("capture_rejected", &error, Some(stt_provider.as_ref()));
            Err(error)
        }
    }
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

async fn handle_lifecycle(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    event: SessionLifecycleEvent,
) -> Result<()> {
    match event {
        SessionLifecycleEvent::Active {
            session_id,
            error,
            requested_transcription_mode,
            current_transcription_mode,
        } => {
            let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
            if matches_session(&state, &session_id) {
                state.phase = Phase::Listening;
                state.status = "Listening…".into();
                state.requested_live =
                    Some(requested_transcription_mode == TranscriptionMode::Live);
                state.live_active = Some(current_transcription_mode == TranscriptionMode::Live);
                state.degraded = error.clone();
                state.batch = current_transcription_mode == TranscriptionMode::Batch;
                state.incomplete |= state.batch;
                if let Some(error) = error {
                    state.error = Some(failure(format!("{error:?}")));
                    state.incomplete = true;
                }
                state.revision += 1;
            }
        }
        SessionLifecycleEvent::Finalizing { session_id } => {
            let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
            if matches_session(&state, &session_id) {
                state.phase = Phase::Finalizing;
                state.status = "Finalizing transcript…".into();
                state.revision += 1;
            }
        }
        SessionLifecycleEvent::Inactive {
            session_id,
            audio_path,
            error,
        } => {
            let result = finish(
                runtime,
                shared,
                meeting_router,
                storage,
                session_id,
                audio_path,
                error,
            )
            .await;
            // A capture that fails to finish must not stay busy or expose Phase::Failed without its error.
            if let Err(ref error) = result {
                let repair = {
                    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                    state.phase = Phase::Failed;
                    state.error = Some(error.clone());
                    state.incomplete = true;
                    state.capture = None;
                    state.revision += 1;
                    state.activity.take();
                    state.repair.clone()
                };
                if let Some(repair) = repair {
                    repair.inherited_recovery.stop().await;
                    repair.recovery.stop().await;
                }
            }
            return result;
        }
    }
    Ok(())
}

fn emit_capture_finish_events(
    duration_seconds: u64,
    transcription_requested: bool,
    provider: &str,
    batch: bool,
    live_active: bool,
    error: Option<(&'static str, &str)>,
) {
    crate::telemetry::track(
        "session_completed",
        &[
            ("duration_seconds", json!(duration_seconds)),
            ("transcription_requested", json!(transcription_requested)),
            ("completion_reason", json!("capture_stopped")),
        ],
    );
    match error {
        None => {
            if batch {
                crate::telemetry::track(
                    "transcription_completed",
                    &[("mode", json!("batch")), ("provider", json!(provider))],
                );
            } else if live_active || transcription_requested {
                crate::telemetry::track("transcription_completed", &[("mode", json!("live"))]);
            }
        }
        Some((stage, message)) => {
            let mode = if stage == "batch_repair" {
                "post_capture"
            } else if batch {
                "batch"
            } else {
                "live"
            };
            crate::telemetry::track(
                "transcription_failed",
                &[
                    ("mode", json!(mode)),
                    ("failure_stage", json!(stage)),
                    ("provider", json!(provider)),
                ],
            );
            crate::telemetry::capture_operational_error(
                "transcription",
                Some(stage),
                message,
                Some(provider),
                None,
            );
        }
    }
}

async fn finish(
    runtime: &RuntimeHandle,
    shared: &Arc<Mutex<State>>,
    meeting_router: &Arc<MeetingAudioRouter>,
    storage: &Arc<dyn StorageRuntime>,
    session_id: String,
    audio_path: Option<String>,
    error: Option<String>,
) -> Result<()> {
    let (
        persistence,
        transcript,
        retained,
        duration_seconds,
        provider,
        batch,
        live_active,
        requested_live,
        initial_repair,
    ) = {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        if !matches_session(&state, &session_id) {
            if let Some(error) = error {
                state.error = Some(failure(error));
                state.revision += 1;
            }
            return Ok(());
        }
        state.phase = Phase::Finalizing;
        (
            state.persistence.clone(),
            state.transcript.clone(),
            state.retention != Retention::Never,
            state.capture_start.elapsed().as_secs(),
            state.provider.clone(),
            state.batch,
            state.live_active == Some(true),
            state.requested_live == Some(true),
            state.repair.clone(),
        )
    };
    // Cancel any in-flight background inherited repair immediately so Stop never waits on slow
    // inherited batch requests; unfinished inherited chunks stay in the marker for later recovery.
    if let Some(repair) = &initial_repair {
        repair.inherited_recovery.cancellation.cancel();
    }
    let session = SessionId(session_id.as_str().into());
    let transcription_requested = live_active || requested_live || batch;
    if let Some(persistence) = persistence {
        persistence.retire().await?;
    }
    let validated_audio = if retained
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
                tracing::warn!(
                    session_id = %session.0,
                    %validation_error,
                    "ignoring finalized audio path outside resolved session directory"
                );
                None
            }
        }
    } else {
        None
    };
    if let Some(validated_path) = validated_audio.clone()
        && let Err(catalog_error) =
            super::upload::catalog_session_audio_file(runtime, validated_path, session.clone())
                .await
    {
        tracing::warn!(
            session_id = %session.0,
            %catalog_error,
            "failed to catalog recorded audio"
        );
    }
    if let Some(error) = error {
        emit_capture_finish_events(
            duration_seconds,
            transcription_requested,
            provider.as_ref(),
            batch,
            live_active,
            Some(("persist", &error)),
        );
        return Err(failure(error));
    }
    if let Err(error) = repair_current_once(runtime, shared).await {
        if !matches!(error, ServiceError::Cancelled) {
            let stage = if batch { "provider" } else { "batch_repair" };
            emit_capture_finish_events(
                duration_seconds,
                transcription_requested,
                provider.as_ref(),
                batch,
                live_active,
                Some((stage, &error.to_string())),
            );
        }
        return Err(error);
    }
    let (incomplete, recovery) = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        (state.incomplete, state.repair.clone())
    };
    if let Some(repair) = &recovery {
        repair.inherited_recovery.stop().await;
        repair.recovery.stop().await;
    }
    if incomplete {
        let error =
            "Recording stopped with an incomplete transcript; its audio is kept for recovery.";
        emit_capture_finish_events(
            duration_seconds,
            transcription_requested,
            provider.as_ref(),
            batch,
            live_active,
            Some(("persist", error)),
        );
        return Err(failure(error));
    }
    release_chunks(shared, true).await?;
    let unresolved = match (recovery.as_ref(), transcript.as_ref()) {
        (Some(repair), Some(transcript)) => inherited_chunks_remain(repair, transcript).await?,
        _ => false,
    };
    let inherited: Vec<Arc<str>> = recovery
        .as_ref()
        .map(|repair| {
            repair
                .inherited
                .iter()
                .map(|target| target.transcript.clone())
                .collect()
        })
        .unwrap_or_default();
    // An earlier retained attempt owns the shared archive; a "Don't save" retry must not delete
    // it. Only the retry's own recovery chunks go (released above).
    let settles_retained_inherited = recovery
        .as_ref()
        .is_some_and(|repair| repair.inherited.iter().any(|target| target.retained));
    let preserve_archive = recovery
        .as_ref()
        .is_some_and(|repair| repair.preserve_existing_archive)
        || settles_retained_inherited;
    // "Don't save" counts as saved only once its audio is gone. Earlier pending audio keeps the
    // shared archive until startup recovery finishes it.
    // Invalidate in-flight restores before unlinking local audio.
    if !retained
        && !unresolved
        && !preserve_archive
        && let Some(repair) = recovery.as_ref()
    {
        let audio_locks = shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .activity
            .as_ref()
            .map(super::retention::Activity::session_audio_locks);
        let _audio_guard = match audio_locks {
            Some(locks) => Some(locks.lock(session.0.as_ref()).await),
            None => None,
        };
        let eviction_sha = super::upload::resolve_session_audio_eviction_sha(
            runtime,
            repair.directory.clone(),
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
        if !delete_transcribed(repair.directory.clone(), eviction_sha.clone()).await? {
            let error =
                "Don’t save audio is still waiting for transcription; it is kept for recovery.";
            emit_capture_finish_events(
                duration_seconds,
                transcription_requested,
                provider.as_ref(),
                batch,
                live_active,
                Some(("persist", error)),
            );
            return Err(failure(error));
        }
        if let Some(expected_sha256) = eviction_sha {
            super::upload::finish_session_audio_unlink(runtime, session.clone(), expected_sha256)
                .await?;
        }
    }
    // Defense-in-depth: clear any legacy deletion marker left alongside a retained archive.
    if preserve_archive && let Some(repair) = recovery.as_ref() {
        let _ = remove_delete_on_stop(repair.directory.clone()).await?;
    }
    // Only mark the primary session audio catalog row complete when this finish finalized the
    // current retained archive or settled a pending retained attempt that owned it — never merely
    // because an older (for example, discarded) archive on disk was preserved.
    if (validated_audio.is_some() || settles_retained_inherited) && !unresolved {
        super::upload::mark_session_audio_transcription_complete(runtime, session.clone()).await?;
    }
    if let Some(transcript) = transcript {
        let session = session_id.clone();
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
                    vec![json!(format!("capture_lifecycle_pending:{session}")), json!(delete_target)],
                    Some(1),
                ));
                for inherited in inherited {
                    statements.push(statement(
                        "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                        vec![json!(inherited), json!(&session)],
                        None,
                    ));
                }
            }
            services.executor.execute_transaction(statements).await.map_err(failure)?;
            Ok(())
        })?.receive().await?;
    }
    meeting_router.adopt(&session_id);
    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
    state.phase = Phase::Idle;
    state.capture = None;
    state.activity = None;
    state.status = if unresolved {
        "Recording saved; earlier audio is still waiting for recovery".into()
    } else {
        "Recording saved".into()
    };
    state.persistence = None;
    state.repair = None;
    state.revision += 1;
    drop(state);
    if let Ok(vault_base) = storage.vault_base()
        && let Ok(directory) =
            session_directory(&vault_base, &SessionId(session_id.as_str().into()))
    {
        super::hooks::spawn_after_listening_stopped(vault_base, directory);
    }
    emit_capture_finish_events(
        duration_seconds,
        transcription_requested,
        provider.as_ref(),
        batch,
        live_active,
        None,
    );
    Ok(())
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
async fn repair_current_once(runtime: &RuntimeHandle, shared: &Arc<Mutex<State>>) -> Result<()> {
    let (repair, resolver, session, transcript, persistence, through) = {
        let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        let stalled = state.phase == Phase::Listening
            && state.audible.elapsed() < Duration::from_secs(45)
            && (state.last_activity.elapsed() > Duration::from_secs(45)
                || state.last_final.elapsed() > Duration::from_secs(90));
        if stalled && !state.incomplete {
            state.incomplete = true;
            state.repair_through = state.capture_start.elapsed().as_millis() as u64;
            if let Some(repair) = &state.repair {
                repair.recovery.incident();
            }
        }
        if !state.incomplete && !state.batch {
            return Ok(());
        }
        let (Some(repair), Some(session), Some(transcript), Some(persistence)) = (
            state.repair.clone(),
            state.session.clone(),
            state.transcript.clone(),
            state.persistence.clone(),
        ) else {
            return Err(failure(
                "Transcript is incomplete and this provider has no batch recovery adapter.",
            ));
        };
        let Some(resolver) = repair.resolver.clone() else {
            return Err(failure(
                "Transcript is incomplete and this provider has no batch recovery adapter.",
            ));
        };
        (
            repair,
            resolver,
            session,
            transcript,
            persistence,
            state.repair_through,
        )
    };
    let _job = repair.job.lock().await;
    let (incomplete, batch) = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        (state.incomplete, state.batch)
    };
    if !incomplete && !batch {
        return Ok(());
    }
    let generation = repair.recovery.generation();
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
    };
    let mut recovered_through = 0;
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
        }
    }
    let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
    if recovered_through > through && repair.recovery.generation() == generation {
        state.incomplete = false;
        state.error = None;
        state.revision += 1;
    }
    Ok(())
}

/// Best-effort, cancellable background repair for inherited targets while a retry is recording.
/// Returns `true` when unresolved inherited chunks failed and should be retried later; returns
/// `false` once cancelled or once no inherited chunks remain.
async fn repair_inherited_once(
    runtime: &RuntimeHandle,
    session: &SessionId,
    repair: &RepairContext,
    primary: &CaptureTarget,
) -> bool {
    let Some(resolver) = repair.resolver.clone() else {
        return false;
    };
    let cancellation = repair.inherited_recovery.cancellation.clone();
    let store = TranscriptStore(runtime.clone());
    let mut prepared = HashSet::new();
    let mut failed_targets = HashSet::new();
    let mut cursor: Option<(u64, u64)> = None;
    let mut any_failed = false;
    loop {
        if cancellation.is_cancelled() {
            return false;
        }
        let chunks = tokio::select! {
            _ = cancellation.cancelled() => return false,
            result = Recovery::chunks_after(repair.directory.clone(), cursor) => match result {
                Ok(chunks) => chunks,
                Err(_) => return true,
            },
        };
        if chunks.is_empty() {
            break;
        }
        for chunk in chunks {
            if cancellation.is_cancelled() {
                return false;
            }
            cursor = Some((chunk.capture_started_at, chunk.start_ms));
            if chunk.capture_started_at < repair.earliest {
                continue;
            }
            let Some(target) = resolve_chunk_target(&chunk, primary, &repair.inherited) else {
                continue;
            };
            if target.transcript == primary.transcript {
                continue;
            }
            if failed_targets.contains(&target.transcript) {
                any_failed = true;
                continue;
            }
            if !prepared.contains(&target.transcript) {
                let ready = tokio::select! {
                    _ = cancellation.cancelled() => return false,
                    result = ensure_transcript_ready(runtime, &store, session, target) => result,
                };
                if ready.is_err() {
                    failed_targets.insert(target.transcript.clone());
                    any_failed = true;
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
                Err(ServiceError::Cancelled) => return false,
                Err(_) => {
                    failed_targets.insert(target.transcript.clone());
                    any_failed = true;
                }
            }
        }
    }
    any_failed
}

/// Shipping's `createCaptureAudioRecovery`: a complete capture releases each recovery chunk once
/// its speech is persisted, and the rest after its final flush (`settled`). Incomplete captures
/// keep theirs for `repair_current_once`.
async fn release_chunks(shared: &Arc<Mutex<State>>, settled: bool) -> Result<()> {
    let (repair, persistence, transcript) = {
        let state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        if state.incomplete || state.batch {
            return Ok(());
        }
        let (Some(repair), Some(persistence), Some(transcript)) = (
            state.repair.clone(),
            state.persistence.clone(),
            state.transcript.clone(),
        ) else {
            return Ok(());
        };
        (repair, persistence, transcript)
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
