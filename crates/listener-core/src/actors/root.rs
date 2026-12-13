use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ractor::{
    Actor, ActorCell, ActorId, ActorProcessingErr, ActorRef, ActorStatus, MessagingErr,
    RpcReplyPort, SupervisionEvent,
};
use tracing::Instrument;

use crate::actors::session::lifecycle::{
    clear_sentry_session_context, configure_sentry_session_context, emit_session_ended,
};
use crate::actors::session::supervisor::spawn_linked_session_supervisor;
use crate::actors::{SessionConfigUpdate, SessionContext, SessionMsg, SessionParams, session_span};
use crate::{ListenerRuntime, SessionLifecycleEvent, Snapshot, StartSessionError, State};
use anlg_audio::AudioProvider;

pub enum RootMsg {
    RetryCleanup,
    StartSession(SessionParams, RpcReplyPort<Result<(), StartSessionError>>),
    UpdateSessionConfig(SessionConfigUpdate, RpcReplyPort<()>),
    StopSession(RpcReplyPort<()>),
    StopSessionIfActive(String, RpcReplyPort<bool>),
    /// `StartSession` for one capture of the session (`capture_id` is fresh per recording). Its
    /// lifecycle events carry that id, and `StopCaptureIfActive` stops only this recording.
    StartCapture(
        SessionParams,
        String,
        RpcReplyPort<Result<(), StartSessionError>>,
    ),
    /// Stops the active session only while it records this capture, so a late stop of an earlier
    /// capture never ends a newer recording of the same session.
    StopCaptureIfActive(String, RpcReplyPort<bool>),
    #[doc(hidden)]
    CompleteDeferredStart(u64),
    GetState(RpcReplyPort<State>),
    GetSnapshot(RpcReplyPort<Snapshot>),
}

pub struct RootArgs {
    pub runtime: Arc<dyn ListenerRuntime>,
    pub audio: Arc<dyn AudioProvider>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackedSessionPhase {
    Active,
    Finalizing,
}

#[derive(Clone)]
struct TrackedSupervisor {
    session_id: String,
    capture_id: Option<String>,
    supervisor: ActorCell,
}

#[derive(Default)]
struct RootSessions {
    active: Option<TrackedSupervisor>,
    finalizing: HashMap<String, TrackedSupervisor>,
}

impl RootSessions {
    fn active(&self) -> Option<&TrackedSupervisor> {
        self.active.as_ref()
    }

    fn has_active(&self) -> bool {
        self.active.is_some()
    }

    fn is_finalizing(&self, session_id: &str) -> bool {
        self.finalizing.contains_key(session_id)
    }

    fn all_session_ids(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.finalizing.keys().cloned().collect();
        if let Some(active) = &self.active {
            ids.insert(active.session_id.clone());
        }
        ids
    }

    fn finalizing_session_ids(&self) -> Vec<String> {
        self.finalizing.keys().cloned().collect()
    }

    fn start_active(
        &mut self,
        session_id: String,
        capture_id: Option<String>,
        supervisor: ActorCell,
    ) {
        self.active = Some(TrackedSupervisor {
            session_id,
            capture_id,
            supervisor,
        });
    }

    fn begin_finalizing(&mut self) -> Option<TrackedSupervisor> {
        let active = self.active.take()?;
        self.finalizing
            .insert(active.session_id.clone(), active.clone());
        Some(active)
    }

    fn complete_by_cell(
        &mut self,
        cell: &ActorCell,
    ) -> Option<(TrackedSessionPhase, TrackedSupervisor)> {
        if self
            .active
            .as_ref()
            .is_some_and(|tracked| tracked.supervisor.get_id() == cell.get_id())
        {
            return self
                .active
                .take()
                .map(|tracked| (TrackedSessionPhase::Active, tracked));
        }

        let session_id = self
            .finalizing
            .iter()
            .find(|(_, tracked)| tracked.supervisor.get_id() == cell.get_id())
            .map(|(session_id, _)| session_id.clone())?;

        self.finalizing
            .remove(&session_id)
            .map(|tracked| (TrackedSessionPhase::Finalizing, tracked))
    }

    fn stopped_actor_ids(&self) -> Vec<ActorId> {
        let mut stopped = Vec::new();
        if let Some(tracked) = self
            .active
            .as_ref()
            .filter(|tracked| tracked.supervisor.get_status() == ActorStatus::Stopped)
        {
            stopped.push(tracked.supervisor.get_id());
        }
        for tracked in self.finalizing.values() {
            if tracked.supervisor.get_status() == ActorStatus::Stopped {
                stopped.push(tracked.supervisor.get_id());
            }
        }
        stopped
    }

    fn take_stopped(
        &mut self,
        only_ids: Option<&[ActorId]>,
    ) -> Vec<(TrackedSessionPhase, TrackedSupervisor)> {
        let matches = |tracked: &TrackedSupervisor| {
            tracked.supervisor.get_status() == ActorStatus::Stopped
                && only_ids.is_none_or(|ids| ids.contains(&tracked.supervisor.get_id()))
        };
        let mut stopped = Vec::new();
        if self.active.as_ref().is_some_and(matches)
            && let Some(tracked) = self.active.take()
        {
            stopped.push((TrackedSessionPhase::Active, tracked));
        }

        let stopped_finalizing: Vec<String> = self
            .finalizing
            .iter()
            .filter(|(_, tracked)| matches(tracked))
            .map(|(session_id, _)| session_id.clone())
            .collect();
        for session_id in stopped_finalizing {
            if let Some(tracked) = self.finalizing.remove(&session_id) {
                stopped.push((TrackedSessionPhase::Finalizing, tracked));
            }
        }
        stopped
    }
}

struct DeferredStart {
    id: u64,
    params: SessionParams,
    capture_id: Option<String>,
    reply: RpcReplyPort<Result<(), StartSessionError>>,
    deferred_ids: Vec<ActorId>,
}

#[derive(Clone, Copy)]
enum CleanupFailure {
    Deleting,
    Recovering,
}

enum CleanupEvent {
    SessionEnded,
    Ran { retry: bool },
}

#[derive(Default)]
struct Cleanup {
    failures: HashMap<String, CleanupFailure>,
    retry: Option<ractor::concurrency::JoinHandle<Result<(), MessagingErr<RootMsg>>>>,
}

pub struct RootState {
    runtime: Arc<dyn ListenerRuntime>,
    audio: Arc<dyn AudioProvider>,
    sessions: RootSessions,
    pending_starts: VecDeque<DeferredStart>,
    next_deferred_start_id: u64,
    cleanup: Cleanup,
}

pub struct RootActor;

impl RootActor {
    pub fn name() -> ractor::ActorName {
        "listener_root_actor".into()
    }
}

#[ractor::async_trait]
impl Actor for RootActor {
    type Msg = RootMsg;
    type State = RootState;
    type Arguments = RootArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut cleanup = Cleanup::default();
        let retry = cleanup.pass(args.runtime.clone(), HashSet::new()).await;
        cleanup.schedule(&myself, CleanupEvent::Ran { retry });
        Ok(RootState {
            runtime: args.runtime,
            audio: args.audio,
            sessions: RootSessions::default(),
            pending_starts: VecDeque::new(),
            next_deferred_start_id: 1,
            cleanup,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            RootMsg::RetryCleanup => {
                let mut active = state.sessions.all_session_ids();
                for pending in &state.pending_starts {
                    active.insert(pending.params.session_id.clone());
                }
                let retry = state.cleanup.pass(state.runtime.clone(), active).await;
                state.cleanup.schedule(&myself, CleanupEvent::Ran { retry });
            }
            RootMsg::StartSession(params, reply) => {
                handle_start_request(&myself, params, None, reply, state).await;
            }
            RootMsg::StartCapture(params, capture_id, reply) => {
                handle_start_request(&myself, params, Some(capture_id), reply, state).await;
            }
            RootMsg::CompleteDeferredStart(id) => {
                handle_deferred_start(&myself, id, state).await;
            }
            RootMsg::UpdateSessionConfig(update, reply) => {
                update_session_config_impl(update, state).await;
                let _ = reply.send(());
            }
            RootMsg::StopSession(reply) => {
                cancel_all_pending_starts(state);
                stop_session_impl(state).await;
                let _ = reply.send(());
            }
            RootMsg::StopSessionIfActive(session_id, reply) => {
                let cancelled =
                    cancel_pending_starts(state, |pending| pending.params.session_id == session_id);
                let active = state
                    .sessions
                    .active()
                    .is_some_and(|tracked| tracked.session_id == session_id);
                if active {
                    stop_session_impl(state).await;
                }
                let _ = reply.send(active || cancelled);
            }
            RootMsg::StopCaptureIfActive(capture_id, reply) => {
                let cancelled = cancel_pending_starts(state, |pending| {
                    pending.capture_id.as_deref() == Some(capture_id.as_str())
                });
                let active = state.sessions.active().is_some_and(|tracked| {
                    tracked.capture_id.as_deref() == Some(capture_id.as_str())
                });
                if active {
                    stop_session_impl(state).await;
                }
                let _ = reply.send(active || cancelled);
            }
            RootMsg::GetState(reply) => {
                let _ = reply.send(root_snapshot(state).state);
            }
            RootMsg::GetSnapshot(reply) => {
                let _ = reply.send(root_snapshot(state));
            }
        }
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        myself: ActorRef<Self::Msg>,
        message: SupervisionEvent,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SupervisionEvent::ActorStarted(_) | SupervisionEvent::ProcessGroupChanged(_) => {
                return Ok(());
            }
            SupervisionEvent::ActorTerminated(cell, _, reason) => {
                handle_supervisor_completion(state, cell, reason, false);
            }
            SupervisionEvent::ActorFailed(cell, error) => {
                handle_supervisor_completion(state, cell, Some(format!("{:?}", error)), true);
            }
        }
        state.cleanup.schedule(&myself, CleanupEvent::SessionEnded);
        Ok(())
    }
}

impl Cleanup {
    fn schedule(&mut self, myself: &ActorRef<RootMsg>, event: CleanupEvent) {
        let arm = match (event, &self.retry) {
            (CleanupEvent::SessionEnded, Some(_)) => return,
            (CleanupEvent::SessionEnded, None) => true,
            // A finished pass was started by startup or by the timer, which has already fired.
            (CleanupEvent::Ran { retry }, _) => retry,
        };
        self.retry =
            arm.then(|| myself.send_after(Duration::from_secs(30), || RootMsg::RetryCleanup));
    }

    async fn pass(&mut self, runtime: Arc<dyn ListenerRuntime>, active: HashSet<String>) -> bool {
        let cleanup_runtime = runtime.clone();
        let mut failures = std::mem::take(&mut self.failures);
        let fallback_failures = failures.clone();
        let cleanup = tokio::task::spawn_blocking(move || {
            let result = (|| {
                let sessions_dir = cleanup_runtime
                    .vault_base()
                    .map_err(std::io::Error::other)?
                    .join("sessions");
                let protected = cleanup_runtime.protected_audio_sessions()?;
                crate::actors::recorder::recover_interrupted_captures_except(
                    &sessions_dir,
                    &active,
                    &protected,
                    &mut |session_id, deleting, result| {
                        let failure = if deleting {
                            CleanupFailure::Deleting
                        } else {
                            CleanupFailure::Recovering
                        };
                        let reported = match result {
                            Ok(()) => failures.remove(session_id).or(deleting.then_some(failure)),
                            Err(_) => {
                                failures.insert(session_id.to_string(), failure);
                                Some(failure)
                            }
                        };
                        if let Some(reported) = reported {
                            let error = result.as_ref().err().map(ToString::to_string);
                            emit_audio_cleanup(&*cleanup_runtime, session_id, reported, error);
                        }
                    },
                )
            })();
            if result.is_ok() {
                // A prior attempt may have succeeded elsewhere (for example on stop).
                for (session_id, failure) in failures.extract_if(|id, _| !active.contains(id)) {
                    emit_audio_cleanup(&*cleanup_runtime, &session_id, failure, None);
                }
            }
            (result, failures)
        })
        .await;
        let (result, failures) = match cleanup {
            Ok((result, failures)) => (result.map_err(|error| error.to_string()), failures),
            Err(error) => (Err(error.to_string()), fallback_failures),
        };
        self.failures = failures;
        match result {
            Ok(deferred) => {
                emit_audio_cleanup(
                    &*runtime,
                    "",
                    CleanupFailure::Deleting,
                    (!self.failures.is_empty())
                        .then(|| "Cleanup is deferred while the recording is in use".to_string()),
                );
                deferred || !self.failures.is_empty()
            }
            Err(error) => {
                tracing::warn!(%error, "capture_startup_cleanup_failed");
                emit_audio_cleanup(&*runtime, "", CleanupFailure::Deleting, Some(error));
                true
            }
        }
    }
}

fn emit_audio_cleanup(
    runtime: &dyn ListenerRuntime,
    session_id: &str,
    failure: CleanupFailure,
    error: Option<String>,
) {
    let operation = match failure {
        CleanupFailure::Deleting => "deletion",
        CleanupFailure::Recovering => "recovery",
    };
    runtime.emit_error(crate::SessionErrorEvent::AudioError {
        session_id: session_id.to_string(),
        error: error.map_or_else(
            || format!("audio_{operation}_completed"),
            |error| format!("audio_{operation}_failed: {error}"),
        ),
        device: None,
        is_fatal: false,
    });
}

fn root_snapshot(state: &RootState) -> Snapshot {
    let active_session_id = state
        .sessions
        .active()
        .map(|tracked| tracked.session_id.clone());
    let finalizing_session_ids = state.sessions.finalizing_session_ids();
    let state = if active_session_id.is_some() {
        State::Active
    } else if !finalizing_session_ids.is_empty() {
        State::Finalizing
    } else {
        State::Inactive
    };

    Snapshot {
        state,
        active_session_id,
        finalizing_session_ids,
    }
}

fn cancel_all_pending_starts(state: &mut RootState) {
    while let Some(pending) = state.pending_starts.pop_front() {
        let _ = pending.reply.send(Err(StartSessionError::CaptureEnded));
    }
}

fn cancel_pending_starts(
    state: &mut RootState,
    predicate: impl Fn(&DeferredStart) -> bool,
) -> bool {
    let mut cancelled = false;
    let mut retained = VecDeque::with_capacity(state.pending_starts.len());
    while let Some(pending) = state.pending_starts.pop_front() {
        if predicate(&pending) {
            cancelled = true;
            let _ = pending.reply.send(Err(StartSessionError::CaptureEnded));
        } else {
            retained.push_back(pending);
        }
    }
    state.pending_starts = retained;
    cancelled
}

fn fail_deferred_start_by_id(state: &mut RootState, id: u64, error: StartSessionError) {
    if let Some(pos) = state
        .pending_starts
        .iter()
        .position(|pending| pending.id == id)
        && let Some(pending) = state.pending_starts.remove(pos)
    {
        let _ = pending.reply.send(Err(error));
    }
}

async fn handle_start_request(
    myself: &ActorRef<RootMsg>,
    params: SessionParams,
    capture_id: Option<String>,
    reply: RpcReplyPort<Result<(), StartSessionError>>,
    state: &mut RootState,
) {
    if capture_id
        .as_deref()
        .is_some_and(|capture_id| !state.runtime.capture_is_current(capture_id))
    {
        tracing::warn!("capture_ended_before_start");
        let _ = reply.send(Err(StartSessionError::CaptureEnded));
        return;
    }

    // Yield once back to ractor's biased supervision loop so any already-queued
    // `ActorFailed` / `ActorTerminated` event reports the real stop reason before reaping.
    // Track the pending start in `RootState` so queued stops can see and cancel it before the
    // self-cast continuation runs, and preserve FIFO ordering across queued starts.
    let stopped_ids = state.sessions.stopped_actor_ids();
    if !state.pending_starts.is_empty() || !stopped_ids.is_empty() {
        let id = state.next_deferred_start_id;
        state.next_deferred_start_id += 1;
        state.pending_starts.push_back(DeferredStart {
            id,
            params,
            capture_id,
            reply,
            deferred_ids: stopped_ids,
        });
        if myself.cast(RootMsg::CompleteDeferredStart(id)).is_err() {
            fail_deferred_start_by_id(state, id, StartSessionError::FailedToStartSession);
        }
        return;
    }

    let result = start_session_impl(myself, params, capture_id, state).await;
    let _ = reply.send(result);
}

async fn handle_deferred_start(myself: &ActorRef<RootMsg>, id: u64, state: &mut RootState) {
    let Some(front_id) = state.pending_starts.front().map(|pending| pending.id) else {
        return;
    };
    if front_id != id {
        if state.pending_starts.iter().any(|pending| pending.id == id)
            && myself.cast(RootMsg::CompleteDeferredStart(id)).is_err()
        {
            fail_deferred_start_by_id(state, id, StartSessionError::FailedToStartSession);
        }
        return;
    }

    let mut deferred = state.pending_starts.pop_front().unwrap();
    reap_stopped_supervisors(myself, state, Some(&deferred.deferred_ids));
    let newly_stopped = state.sessions.stopped_actor_ids();
    if !newly_stopped.is_empty() {
        deferred.deferred_ids.extend(newly_stopped);
        state.pending_starts.push_front(deferred);
        if myself.cast(RootMsg::CompleteDeferredStart(id)).is_err() {
            fail_deferred_start_by_id(state, id, StartSessionError::FailedToStartSession);
        }
        return;
    }

    let result = start_session_impl(myself, deferred.params, deferred.capture_id, state).await;
    let _ = deferred.reply.send(result);
}

async fn start_session_impl(
    myself: &ActorRef<RootMsg>,
    mut params: SessionParams,
    capture_id: Option<String>,
    state: &mut RootState,
) -> Result<(), StartSessionError> {
    let requested_transcription_mode = params.transcription_mode;
    params.transcription_mode = params.effective_transcription_mode();
    let session_id = params.session_id.clone();
    let span = session_span(&session_id);

    async {
        // A stop that came before this start reached the root ended the capture first; one that
        // comes after queues behind this start and finds it recording.
        if capture_id
            .as_deref()
            .is_some_and(|capture_id| !state.runtime.capture_is_current(capture_id))
        {
            tracing::warn!("capture_ended_before_start");
            return Err(StartSessionError::CaptureEnded);
        }

        if state.sessions.has_active() {
            tracing::warn!("session_already_running");
            return Err(StartSessionError::SessionAlreadyRunning);
        }

        if state.sessions.is_finalizing(&params.session_id) {
            tracing::warn!("session_is_still_finalizing");
            return Err(StartSessionError::SessionAlreadyRunning);
        }

        configure_sentry_session_context(&params);

        let app_dir = match state.runtime.vault_base() {
            Ok(base) => base.join("sessions"),
            Err(e) => {
                tracing::error!(error.message = %e, "failed_to_resolve_sessions_dir");
                clear_sentry_session_context();
                return Err(StartSessionError::FailedToResolveSessionsDir);
            }
        };

        let ctx = SessionContext {
            runtime: state.runtime.clone(),
            audio: state.audio.clone(),
            capture_id: capture_id.clone(),
            requested_transcription_mode,
            params: params.clone(),
            app_dir,
            started_at_instant: Instant::now(),
            started_at_system: SystemTime::now(),
            live_transcript: Default::default(),
        };

        match spawn_linked_session_supervisor(ctx, myself.get_cell()).await {
            Ok((supervisor_cell, _handle)) => {
                if supervisor_cell.get_status() == ActorStatus::Stopped {
                    clear_sentry_session_context();
                    return Err(StartSessionError::FailedToStartSession);
                }

                state.sessions.start_active(
                    params.session_id.clone(),
                    capture_id.clone(),
                    supervisor_cell,
                );

                let evt = SessionLifecycleEvent::Active {
                    session_id: params.session_id,
                    requested_transcription_mode,
                    current_transcription_mode: params.transcription_mode,
                    error: None,
                };

                state
                    .runtime
                    .emit_capture_lifecycle(evt, capture_id.as_deref());

                tracing::info!("session_started");
                Ok(())
            }
            Err(e) => {
                tracing::error!(error.message = ?e, "failed_to_start_session");
                clear_sentry_session_context();
                Err(StartSessionError::FailedToStartSession)
            }
        }
    }
    .instrument(span)
    .await
}

async fn update_session_config_impl(update: SessionConfigUpdate, state: &mut RootState) {
    let Some(active) = state.sessions.active() else {
        return;
    };

    if active.session_id != update.session_id {
        return;
    }

    let session_ref: ActorRef<SessionMsg> = active.supervisor.clone().into();
    if let Err(error) = session_ref.cast(SessionMsg::UpdateConfig(update)) {
        tracing::warn!(?error, "failed_to_cast_session_config_update");
    }
}

fn reap_stopped_supervisors(
    myself: &ActorRef<RootMsg>,
    state: &mut RootState,
    only_ids: Option<&[ActorId]>,
) {
    let stopped = state.sessions.take_stopped(only_ids);
    if stopped.is_empty() {
        return;
    }

    for (phase, tracked) in stopped {
        tracing::warn!(
            session_id = %tracked.session_id,
            ?phase,
            "reaping_stopped_session_supervisor"
        );
        emit_tracked_session_ended(
            state,
            phase,
            tracked,
            Some("session_supervisor_stopped_unexpectedly".to_string()),
            true,
        );
    }

    state.cleanup.schedule(myself, CleanupEvent::SessionEnded);
}

async fn stop_session_impl(state: &mut RootState) {
    if let Some(tracked) = state.sessions.begin_finalizing() {
        let span = session_span(&tracked.session_id);
        let _guard = span.enter();
        tracing::info!("session_finalizing");

        state.runtime.emit_capture_lifecycle(
            SessionLifecycleEvent::Finalizing {
                session_id: tracked.session_id.clone(),
            },
            tracked.capture_id.as_deref(),
        );

        let session_ref: ActorRef<SessionMsg> = tracked.supervisor.clone().into();
        if let Err(error) = session_ref.cast(SessionMsg::Shutdown) {
            tracing::warn!(
                ?error,
                "failed_to_cast_session_shutdown_falling_back_to_stop"
            );
            tracked
                .supervisor
                .stop(Some("session_stop_cast_failed".to_string()));
        }
    }
}

fn handle_supervisor_completion(
    state: &mut RootState,
    cell: ActorCell,
    reason: Option<String>,
    failed: bool,
) {
    if let Some((phase, tracked)) = state.sessions.complete_by_cell(&cell) {
        emit_tracked_session_ended(state, phase, tracked, reason, failed);
    }
}

fn emit_tracked_session_ended(
    state: &RootState,
    phase: TrackedSessionPhase,
    tracked: TrackedSupervisor,
    reason: Option<String>,
    failed: bool,
) {
    let span = session_span(&tracked.session_id);
    let _guard = span.enter();

    match (phase, failed) {
        (TrackedSessionPhase::Active, true) => {
            tracing::warn!(?reason, "active_session_supervisor_failed");
        }
        (TrackedSessionPhase::Active, false) => {
            tracing::info!(?reason, "active_session_supervisor_terminated");
        }
        (TrackedSessionPhase::Finalizing, true) => {
            tracing::warn!(?reason, "finalizing_session_supervisor_failed");
        }
        (TrackedSessionPhase::Finalizing, false) => {
            tracing::info!(?reason, "finalizing_session_supervisor_terminated");
        }
    }

    let sessions_base = state
        .runtime
        .vault_base()
        .map(|base| base.join("sessions"))
        .unwrap_or_else(|_| std::env::temp_dir());
    emit_session_ended(
        &*state.runtime,
        &sessions_base,
        &tracked.session_id,
        tracked.capture_id.as_deref(),
        reason,
        !state.sessions.has_active(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_audio::{CaptureConfig, CaptureStream};
    use std::path::PathBuf;

    struct Runtime(PathBuf, std::sync::Mutex<Vec<(String, String)>>);
    impl anlg_storage::StorageRuntime for Runtime {
        fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
        fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.0.clone())
        }
    }
    impl ListenerRuntime for Runtime {
        fn emit_lifecycle(&self, _: SessionLifecycleEvent) {}
        fn emit_progress(&self, _: crate::SessionProgressEvent) {}
        fn emit_error(&self, event: crate::SessionErrorEvent) {
            if let crate::SessionErrorEvent::AudioError {
                session_id, error, ..
            } = event
            {
                self.1.lock().unwrap().push((session_id, error));
            }
        }
        fn emit_data(&self, _: crate::SessionDataEvent) {}
    }
    impl AudioProvider for Runtime {
        fn open_capture(&self, _: CaptureConfig) -> Result<CaptureStream, anlg_audio::Error> {
            unreachable!()
        }
        fn open_speaker_capture(
            &self,
            _: u32,
            _: usize,
        ) -> Result<CaptureStream, anlg_audio::Error> {
            unreachable!()
        }
        fn open_mic_capture(
            &self,
            _: Option<String>,
            _: u32,
            _: usize,
        ) -> Result<CaptureStream, anlg_audio::Error> {
            unreachable!()
        }
        fn default_device_name(&self) -> String {
            "test".into()
        }
        fn list_mic_devices(&self) -> Vec<String> {
            vec![]
        }
        fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
            unreachable!()
        }
        fn play_bytes(&self, _: &'static [u8]) -> std::sync::mpsc::Sender<()> {
            unreachable!()
        }
        fn probe_mic(&self, _: Option<String>) -> Result<(), anlg_audio::Error> {
            Ok(())
        }
        fn probe_speaker(&self) -> Result<(), anlg_audio::Error> {
            Ok(())
        }
    }

    async fn cleanup_interrupted_audio(
        runtime: Arc<dyn ListenerRuntime>,
        active: HashSet<String>,
        previous_failures: HashMap<String, bool>,
    ) -> (bool, HashMap<String, bool>) {
        let mut cleanup = Cleanup::default();
        for (session_id, deleting) in previous_failures {
            let failure = if deleting {
                CleanupFailure::Deleting
            } else {
                CleanupFailure::Recovering
            };
            cleanup.failures.insert(session_id, failure);
        }
        let retry = cleanup.pass(runtime, active).await;
        let failures = cleanup.failures.into_iter();
        let failures =
            failures.map(|(id, failure)| (id, matches!(failure, CleanupFailure::Deleting)));
        (retry, failures.collect())
    }

    #[tokio::test]
    async fn stopped_session_failure_starts_cleanup_after_a_clean_startup() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let args = || RootArgs {
            runtime: runtime.clone(),
            audio: runtime.clone(),
        };
        let (root, task) = Actor::spawn(None, RootActor, args()).await.unwrap();
        let mut state = RootActor.pre_start(root.clone(), args()).await.unwrap();
        assert!(state.cleanup.retry.is_none());

        let session = dir
            .path()
            .join("sessions")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join(".delete-audio-on-stop"), b"").unwrap();
        std::fs::write(session.join("audio.mp3"), b"private audio").unwrap();
        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorFailed(
                    root.get_cell(),
                    std::io::Error::other("cleanup failed").into(),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert!(state.cleanup.retry.is_some());
        RootActor
            .handle(root.clone(), RootMsg::RetryCleanup, &mut state)
            .await
            .unwrap();
        assert!(state.cleanup.retry.is_none());
        assert!(!session.join("audio.mp3").exists());
        root.stop(None);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn cleanup_retries_failed_deletions_but_preserves_active_capture_audio() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let session = dir.path().join("sessions").join(&session_id);
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join(".delete-audio-on-stop"), b"").unwrap();
        let recovery = session.join("audio-recovery");
        std::fs::write(&recovery, b"blocked directory").unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let (retry, failed) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::new(), HashMap::new()).await;
        assert!(retry);
        assert!(failed.contains_key(&session_id));
        assert!(runtime.1.lock().unwrap().iter().any(|(id, error)| id == &session_id && error.starts_with("audio_deletion_failed:")));
        std::fs::remove_file(&recovery).unwrap();
        std::fs::create_dir(&recovery).unwrap();
        std::fs::write(recovery.join("private.part"), b"private audio").unwrap();
        let (retry, failed) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::from([session_id.clone()]), failed)
                .await;
        assert!(retry);
        assert!(recovery.join("private.part").exists());
        assert!(
            runtime
                .1
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .1
                .starts_with("audio_deletion_failed:")
        );
        let (retry, failed) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::new(), failed).await;
        assert!(!retry);
        assert!(failed.is_empty());
        assert!(!recovery.exists());
        assert!(!session.join(".delete-audio-on-stop").exists());
        assert!(
            runtime
                .1
                .lock()
                .unwrap()
                .iter()
                .any(|(id, error)| id == &session_id && error == "audio_deletion_completed")
        );
    }

    #[tokio::test]
    async fn retained_recovery_failures_retry_without_reporting_audio_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let session = dir.path().join("sessions").join(&session_id);
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("audio.mp3"), b"retained").unwrap();
        let recovery = session.join("audio-recovery");
        std::fs::write(&recovery, b"blocked directory").unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let (retry, failed) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::new(), HashMap::new()).await;
        assert!(retry);
        assert_eq!(failed.get(&session_id), Some(&false));
        assert!(runtime.1.lock().unwrap().iter().any(|(id, error)| id == &session_id && error.starts_with("audio_recovery_failed:")));
        std::fs::remove_file(&recovery).unwrap();
        let (retry, failed) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::new(), failed).await;
        assert!(!retry);
        assert!(failed.is_empty());
        assert_eq!(
            std::fs::read(session.join("audio.mp3")).unwrap(),
            b"retained"
        );
        let events = runtime.1.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|(id, error)| id == &session_id && error == "audio_recovery_completed")
        );
        assert!(
            !events
                .iter()
                .any(|(id, error)| id == &session_id && error.starts_with("audio_deletion"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_cleanup_paths_do_not_clear_prior_failures() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::os::unix::fs::symlink(&sessions, &sessions).unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let (retry, failed) = cleanup_interrupted_audio(
            runtime.clone(),
            HashSet::new(),
            HashMap::from([("session".to_string(), true)]),
        )
        .await;
        assert!(retry);
        assert!(failed.contains_key("session"));
        assert!(
            runtime
                .1
                .lock()
                .unwrap()
                .iter()
                .all(|(_, error)| error.starts_with("audio_deletion_failed:"))
        );
    }

    #[tokio::test]
    async fn root_remains_available_when_startup_cleanup_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sessions"), b"unreadable directory").unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let (root, task) = Actor::spawn(
            None,
            RootActor,
            RootArgs {
                runtime: runtime.clone(),
                audio: runtime,
            },
        )
        .await
        .unwrap();
        let state = root
            .call(RootMsg::GetState, Some(std::time::Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(matches!(state, ractor::rpc::CallResult::Success(_)));
        root.stop(None);
        task.await.unwrap();
    }

    struct ProtectedRuntime {
        dir: PathBuf,
        protected: std::sync::Mutex<std::io::Result<HashSet<String>>>,
    }
    impl anlg_storage::StorageRuntime for ProtectedRuntime {
        fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.dir.clone())
        }
        fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.dir.clone())
        }
    }
    impl ListenerRuntime for ProtectedRuntime {
        fn protected_audio_sessions(&self) -> std::io::Result<HashSet<String>> {
            match &*self.protected.lock().unwrap() {
                Ok(set) => Ok(set.clone()),
                Err(error) => Err(std::io::Error::new(error.kind(), error.to_string())),
            }
        }
        fn emit_lifecycle(&self, _: SessionLifecycleEvent) {}
        fn emit_progress(&self, _: crate::SessionProgressEvent) {}
        fn emit_error(&self, _: crate::SessionErrorEvent) {}
        fn emit_data(&self, _: crate::SessionDataEvent) {}
    }

    #[tokio::test]
    async fn startup_cleanup_preserves_protected_sessions_and_retries_on_lookup_error() {
        let dir = tempfile::tempdir().unwrap();
        let protected_id = uuid::Uuid::new_v4().to_string();
        let disposable_id = uuid::Uuid::new_v4().to_string();
        let protected_dir = dir.path().join("sessions").join(&protected_id);
        let disposable_dir = dir.path().join("sessions").join(&disposable_id);
        std::fs::create_dir_all(&protected_dir).unwrap();
        std::fs::create_dir_all(&disposable_dir).unwrap();
        std::fs::write(protected_dir.join(".delete-audio-on-stop"), b"").unwrap();
        std::fs::write(protected_dir.join("audio.mp3"), b"retained").unwrap();
        std::fs::write(disposable_dir.join(".delete-audio-on-stop"), b"").unwrap();
        std::fs::write(disposable_dir.join("audio.mp3"), b"disposable").unwrap();

        let runtime = Arc::new(ProtectedRuntime {
            dir: dir.path().to_path_buf(),
            protected: std::sync::Mutex::new(Err(std::io::Error::other("sqlite unavailable"))),
        });
        let (retry, _) =
            cleanup_interrupted_audio(runtime.clone(), HashSet::new(), HashMap::new()).await;
        assert!(retry);
        assert!(protected_dir.join("audio.mp3").exists());
        assert!(disposable_dir.join("audio.mp3").exists());

        *runtime.protected.lock().unwrap() = Ok(HashSet::from([protected_id]));
        let (retry, failures) =
            cleanup_interrupted_audio(runtime, HashSet::new(), HashMap::new()).await;
        assert!(!retry);
        assert!(failures.is_empty());
        assert_eq!(
            std::fs::read(protected_dir.join("audio.mp3")).unwrap(),
            b"retained"
        );
        assert!(!protected_dir.join(".delete-audio-on-stop").exists());
        assert!(!disposable_dir.join("audio.mp3").exists());
    }

    struct LifecycleRecordingRuntime {
        dir: PathBuf,
        events: std::sync::Mutex<Vec<(SessionLifecycleEvent, Option<String>)>>,
        allow_captures: std::sync::atomic::AtomicBool,
    }

    impl anlg_storage::StorageRuntime for LifecycleRecordingRuntime {
        fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.dir.clone())
        }
        fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
            Ok(self.dir.clone())
        }
    }

    impl ListenerRuntime for LifecycleRecordingRuntime {
        fn capture_is_current(&self, _: &str) -> bool {
            self.allow_captures
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn emit_lifecycle(&self, event: SessionLifecycleEvent) {
            self.emit_capture_lifecycle(event, None);
        }
        fn emit_capture_lifecycle(&self, event: SessionLifecycleEvent, capture_id: Option<&str>) {
            self.events
                .lock()
                .unwrap()
                .push((event, capture_id.map(str::to_string)));
        }
        fn emit_progress(&self, _: crate::SessionProgressEvent) {}
        fn emit_error(&self, _: crate::SessionErrorEvent) {}
        fn emit_data(&self, _: crate::SessionDataEvent) {}
    }

    impl AudioProvider for LifecycleRecordingRuntime {
        fn open_capture(&self, _: CaptureConfig) -> Result<CaptureStream, anlg_audio::Error> {
            Ok(CaptureStream::new(futures_util::stream::pending()))
        }
        fn open_speaker_capture(
            &self,
            _: u32,
            _: usize,
        ) -> Result<CaptureStream, anlg_audio::Error> {
            unreachable!()
        }
        fn open_mic_capture(
            &self,
            _: Option<String>,
            _: u32,
            _: usize,
        ) -> Result<CaptureStream, anlg_audio::Error> {
            unreachable!()
        }
        fn default_device_name(&self) -> String {
            "test".into()
        }
        fn list_mic_devices(&self) -> Vec<String> {
            vec![]
        }
        fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
            std::sync::mpsc::channel().0
        }
        fn play_bytes(&self, _: &'static [u8]) -> std::sync::mpsc::Sender<()> {
            std::sync::mpsc::channel().0
        }
        fn probe_mic(&self, _: Option<String>) -> Result<(), anlg_audio::Error> {
            Ok(())
        }
        fn probe_speaker(&self) -> Result<(), anlg_audio::Error> {
            Ok(())
        }
    }

    struct StoppedSupervisorProbe;

    #[ractor::async_trait]
    impl Actor for StoppedSupervisorProbe {
        type Msg = ();
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }
    }

    fn batch_params(session_id: &str, retain_audio: Option<bool>) -> SessionParams {
        SessionParams {
            session_id: session_id.to_string(),
            retain_audio,
            languages: vec![],
            onboarding: false,
            transcription_mode: crate::TranscriptionMode::Batch,
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            keywords: vec![],
            mic_device: None,
            participant_human_ids: vec![],
            self_human_id: None,
            speaker_assignments: vec![],
            capture_started_at_ms: None,
            preserve_existing_archive: false,
        }
    }

    #[tokio::test]
    async fn start_defers_for_supervision_failure_and_fallback_reap_never_masks_clean_end() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(LifecycleRecordingRuntime {
            dir: dir.path().to_path_buf(),
            events: std::sync::Mutex::new(Vec::new()),
            allow_captures: std::sync::atomic::AtomicBool::new(true),
        });
        let dummy_runtime = Arc::new(LifecycleRecordingRuntime {
            dir: dir.path().to_path_buf(),
            events: std::sync::Mutex::new(Vec::new()),
            allow_captures: std::sync::atomic::AtomicBool::new(false),
        });
        let (root, root_task) = Actor::spawn(
            None,
            RootActor,
            RootArgs {
                runtime: dummy_runtime.clone(),
                audio: dummy_runtime,
            },
        )
        .await
        .unwrap();
        let mut state = RootActor
            .pre_start(
                root.clone(),
                RootArgs {
                    runtime: runtime.clone(),
                    audio: runtime.clone(),
                },
            )
            .await
            .unwrap();

        // 1. When a stopped supervisor is observed during StartCapture, handle_start_request must
        // yield to supervision first instead of reaping as a clean stop. Once ActorFailed is
        // delivered, the real failure is reported once and CompleteDeferredStart does not reap or
        // double-emit.
        let (failed_probe, failed_task) = Actor::spawn(None, StoppedSupervisorProbe, ())
            .await
            .unwrap();
        let failed_id = failed_probe.get_id();
        state.sessions.start_active(
            "session-failed".into(),
            Some("cap-failed".into()),
            failed_probe.get_cell(),
        );
        failed_probe.stop(None);
        failed_task.await.unwrap();
        assert_eq!(failed_probe.get_status(), ActorStatus::Stopped);

        let (reply_tx, reply_rx) = ractor::concurrency::oneshot();
        let next_session = format!("session-next-{}", uuid::Uuid::new_v4());
        RootActor
            .handle(
                root.clone(),
                RootMsg::StartCapture(
                    batch_params(&next_session, Some(true)),
                    "cap-next".into(),
                    RpcReplyPort::from(reply_tx),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert!(
            runtime.events.lock().unwrap().is_empty(),
            "first start pass must defer to supervision before emitting Inactive"
        );
        assert!(state.sessions.has_active());
        assert_eq!(state.pending_starts.len(), 1);
        let deferred_id = state.pending_starts[0].id;

        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorFailed(
                    failed_probe.get_cell(),
                    std::io::Error::other("supervisor_exploded").into(),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert_eq!(root_snapshot(&state).state, State::Inactive);

        // Complete the deferred start after the supervision event (with capture authority closed so
        // it exercises `CompleteDeferredStart` without spawning a side session or double-emitting).
        runtime
            .allow_captures
            .store(false, std::sync::atomic::Ordering::SeqCst);
        RootActor
            .handle(
                root.clone(),
                RootMsg::CompleteDeferredStart(deferred_id),
                &mut state,
            )
            .await
            .unwrap();
        assert!(state.pending_starts.is_empty());
        assert_eq!(
            reply_rx.await.unwrap(),
            Err(StartSessionError::CaptureEnded)
        );

        // 2. If an orphaned stopped supervisor genuinely received no supervision event even after
        // yielding, fallback reaping reports an unexpected stop error (never a clean None end) and
        // ignores late ActorFailed / ActorTerminated without double-emitting.
        let (finalizing_probe, finalizing_task) = Actor::spawn(None, StoppedSupervisorProbe, ())
            .await
            .unwrap();
        let (active_probe, active_task) = Actor::spawn(None, StoppedSupervisorProbe, ())
            .await
            .unwrap();
        let deferred_ids = vec![active_probe.get_id(), finalizing_probe.get_id()];

        state.sessions.start_active(
            "session-finalizing".into(),
            Some("cap-finalizing".into()),
            finalizing_probe.get_cell(),
        );
        assert!(state.sessions.begin_finalizing().is_some());
        state.sessions.start_active(
            "session-active".into(),
            Some("cap-active".into()),
            active_probe.get_cell(),
        );

        finalizing_probe.stop(None);
        active_probe.stop(None);
        finalizing_task.await.unwrap();
        active_task.await.unwrap();

        reap_stopped_supervisors(&root, &mut state, Some(&deferred_ids));
        assert_eq!(root_snapshot(&state).state, State::Inactive);

        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorFailed(
                    active_probe.get_cell(),
                    std::io::Error::other("late_failure").into(),
                ),
                &mut state,
            )
            .await
            .unwrap();
        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorTerminated(finalizing_probe.get_cell(), None, None),
                &mut state,
            )
            .await
            .unwrap();

        let inactive_events: Vec<(String, Option<String>, Option<String>)> = runtime
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(event, capture_id)| match event {
                SessionLifecycleEvent::Inactive {
                    session_id, error, ..
                } => Some((session_id.clone(), capture_id.clone(), error.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(inactive_events.len(), 3);
        assert!(inactive_events.iter().any(|(session, cap, err)| {
            session == "session-failed"
                && cap.as_deref() == Some("cap-failed")
                && err
                    .as_deref()
                    .is_some_and(|e| e.contains("supervisor_exploded"))
        }));
        for (expected_session, expected_cap) in [
            ("session-active", "cap-active"),
            ("session-finalizing", "cap-finalizing"),
        ] {
            assert!(inactive_events.iter().any(|(session, cap, err)| {
                session == expected_session
                    && cap.as_deref() == Some(expected_cap)
                    && err.as_deref() == Some("session_supervisor_stopped_unexpectedly")
            }));
        }
        assert_ne!(failed_id, active_probe.get_id());

        root.stop(None);
        root_task.await.unwrap();
    }

    #[tokio::test]
    async fn real_session_supervisor_post_stop_failure_reports_error_once_across_restart() {
        let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(2).await;
        let dir = tempfile::tempdir().unwrap();
        let failing_session_id = format!("session-post-stop-fail-{}", uuid::Uuid::new_v4());
        let failing_dir = dir.path().join("sessions").join(&failing_session_id);
        std::fs::create_dir_all(&failing_dir).unwrap();
        // Blocking regular file at `audio-recovery` makes `SessionActor::post_stop`'s
        // `delete_transcribed_capture_audio` return an error, emitting a real ractor `ActorFailed`.
        std::fs::write(failing_dir.join("audio-recovery"), b"not a directory").unwrap();

        let runtime = Arc::new(LifecycleRecordingRuntime {
            dir: dir.path().to_path_buf(),
            events: std::sync::Mutex::new(Vec::new()),
            allow_captures: std::sync::atomic::AtomicBool::new(true),
        });
        let (root, root_task) = Actor::spawn(
            None,
            RootActor,
            RootArgs {
                runtime: runtime.clone(),
                audio: runtime.clone(),
            },
        )
        .await
        .unwrap();

        ractor::call!(
            root,
            RootMsg::StartCapture,
            batch_params(&failing_session_id, Some(false)),
            "cap-fail".to_string()
        )
        .unwrap()
        .unwrap();
        ractor::call!(root, RootMsg::StopSession).unwrap();

        // Wait for the real post_stop ActorFailed supervision event and verify a fresh capture on
        // a second session can start cleanly without masking the failed session's Inactive error.
        let next_session_id = format!("session-after-fail-{}", uuid::Uuid::new_v4());
        ractor::call!(
            root,
            RootMsg::StartCapture,
            batch_params(&next_session_id, Some(true)),
            "cap-after".to_string()
        )
        .unwrap()
        .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let done = runtime.events.lock().unwrap().iter().any(|(event, _)| {
                    matches!(
                        event,
                        SessionLifecycleEvent::Inactive { session_id, .. }
                            if session_id == &failing_session_id
                    )
                });
                if done {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        ractor::call!(root, RootMsg::StopSession).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while ractor::call!(root, RootMsg::GetSnapshot).unwrap().state != State::Inactive {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let failed_inactives: Vec<(Option<String>, Option<String>)> = runtime
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(event, capture_id)| match event {
                SessionLifecycleEvent::Inactive {
                    session_id, error, ..
                } if session_id == &failing_session_id => Some((capture_id.clone(), error.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(failed_inactives.len(), 1);
        assert_eq!(failed_inactives[0].0.as_deref(), Some("cap-fail"));
        assert!(
            failed_inactives[0]
                .1
                .as_deref()
                .is_some_and(|err| err.contains("audio_deletion_failed")),
            "real supervisor failure must report audio_deletion_failed, got: {:?}",
            failed_inactives[0].1
        );

        let clean_inactives: Vec<(Option<String>, Option<String>)> = runtime
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(event, capture_id)| match event {
                SessionLifecycleEvent::Inactive {
                    session_id, error, ..
                } if session_id == &next_session_id => Some((capture_id.clone(), error.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(clean_inactives.len(), 1);
        assert_eq!(clean_inactives[0].0.as_deref(), Some("cap-after"));
        assert_eq!(clean_inactives[0].1, None);

        root.stop(None);
        root_task.await.unwrap();
    }

    #[tokio::test]
    async fn queued_stop_cancels_deferred_start_while_uninterrupted_deferred_start_proceeds() {
        let _writer_slots = crate::actors::recorder::reserve_test_writer_slots(1).await;
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(LifecycleRecordingRuntime {
            dir: dir.path().to_path_buf(),
            events: std::sync::Mutex::new(Vec::new()),
            allow_captures: std::sync::atomic::AtomicBool::new(true),
        });
        let dummy_runtime = Arc::new(LifecycleRecordingRuntime {
            dir: dir.path().to_path_buf(),
            events: std::sync::Mutex::new(Vec::new()),
            allow_captures: std::sync::atomic::AtomicBool::new(false),
        });
        let (root, root_task) = Actor::spawn(
            None,
            RootActor,
            RootArgs {
                runtime: dummy_runtime.clone(),
                audio: dummy_runtime,
            },
        )
        .await
        .unwrap();
        let mut state = RootActor
            .pre_start(
                root.clone(),
                RootArgs {
                    runtime: runtime.clone(),
                    audio: runtime.clone(),
                },
            )
            .await
            .unwrap();

        // 1. Previous finalizing supervisor reaches `Stopped` just before `StartSession(B)` runs.
        // `StartSession(B)` defers via self-cast `CompleteDeferredStart`, which queues behind an
        // already-queued `StopSession`. `StopSession` must cancel the pending start so
        // `CompleteDeferredStart` never starts session B afterward.
        let (prev_probe, prev_task) = Actor::spawn(None, StoppedSupervisorProbe, ())
            .await
            .unwrap();
        state
            .sessions
            .start_active("session-prev".into(), None, prev_probe.get_cell());
        assert!(state.sessions.begin_finalizing().is_some());
        prev_probe.stop(None);
        prev_task.await.unwrap();
        assert_eq!(prev_probe.get_status(), ActorStatus::Stopped);

        let cancelled_session = format!("session-cancelled-{}", uuid::Uuid::new_v4());
        let (start_tx, start_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StartSession(
                    batch_params(&cancelled_session, Some(true)),
                    RpcReplyPort::from(start_tx),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert_eq!(state.pending_starts.len(), 1);
        let cancelled_id = state.pending_starts[0].id;

        let (stop_tx, stop_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StopSession(RpcReplyPort::from(stop_tx)),
                &mut state,
            )
            .await
            .unwrap();
        stop_rx.await.unwrap();
        assert_eq!(
            start_rx.await.unwrap(),
            Err(StartSessionError::CaptureEnded)
        );
        assert!(state.pending_starts.is_empty());

        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorTerminated(prev_probe.get_cell(), None, None),
                &mut state,
            )
            .await
            .unwrap();
        RootActor
            .handle(
                root.clone(),
                RootMsg::CompleteDeferredStart(cancelled_id),
                &mut state,
            )
            .await
            .unwrap();
        assert_eq!(root_snapshot(&state).state, State::Inactive);
        assert!(root_snapshot(&state).active_session_id.is_none());
        assert!(
            !runtime.events.lock().unwrap().iter().any(|(event, _)| {
                matches!(
                    event,
                    SessionLifecycleEvent::Active { session_id, .. }
                        if session_id == &cancelled_session
                )
            }),
            "cancelled deferred session B must never start after StopSession"
        );

        // 2. Targeted `StopSessionIfActive` cancels a matching deferred start and reports `true`,
        // while leaving a deferred start with no intervening stop free to proceed cleanly.
        let (prev_probe_2, prev_task_2) = Actor::spawn(None, StoppedSupervisorProbe, ())
            .await
            .unwrap();
        state
            .sessions
            .start_active("session-prev-2".into(), None, prev_probe_2.get_cell());
        assert!(state.sessions.begin_finalizing().is_some());
        prev_probe_2.stop(None);
        prev_task_2.await.unwrap();

        let targeted_session = format!("session-targeted-{}", uuid::Uuid::new_v4());
        let (targeted_tx, targeted_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StartSession(
                    batch_params(&targeted_session, Some(true)),
                    RpcReplyPort::from(targeted_tx),
                ),
                &mut state,
            )
            .await
            .unwrap();
        let targeted_id = state.pending_starts[0].id;
        let (stop_if_tx, stop_if_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StopSessionIfActive(
                    targeted_session.clone(),
                    RpcReplyPort::from(stop_if_tx),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert!(stop_if_rx.await.unwrap());
        assert_eq!(
            targeted_rx.await.unwrap(),
            Err(StartSessionError::CaptureEnded)
        );
        RootActor
            .handle(
                root.clone(),
                RootMsg::CompleteDeferredStart(targeted_id),
                &mut state,
            )
            .await
            .unwrap();

        let proceeding_session = format!("session-proceed-{}", uuid::Uuid::new_v4());
        let (proceed_tx, proceed_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StartSession(
                    batch_params(&proceeding_session, Some(true)),
                    RpcReplyPort::from(proceed_tx),
                ),
                &mut state,
            )
            .await
            .unwrap();
        assert_eq!(state.pending_starts.len(), 1);
        let proceed_id = state.pending_starts[0].id;
        RootActor
            .handle_supervisor_evt(
                root.clone(),
                SupervisionEvent::ActorTerminated(prev_probe_2.get_cell(), None, None),
                &mut state,
            )
            .await
            .unwrap();
        RootActor
            .handle(
                root.clone(),
                RootMsg::CompleteDeferredStart(proceed_id),
                &mut state,
            )
            .await
            .unwrap();
        proceed_rx.await.unwrap().unwrap();
        assert_eq!(root_snapshot(&state).state, State::Active);
        assert_eq!(
            root_snapshot(&state).active_session_id.as_deref(),
            Some(proceeding_session.as_str())
        );

        let proceeding_supervisor = state.sessions.active().unwrap().supervisor.clone();
        let (cleanup_stop_tx, cleanup_stop_rx) = ractor::concurrency::oneshot();
        RootActor
            .handle(
                root.clone(),
                RootMsg::StopSession(RpcReplyPort::from(cleanup_stop_tx)),
                &mut state,
            )
            .await
            .unwrap();
        cleanup_stop_rx.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while proceeding_supervisor.get_status() != ActorStatus::Stopped {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        root.stop(None);
        root_task.await.unwrap();
    }

    async fn end_linked_session(root: &ActorRef<RootMsg>) {
        let (probe, probe_task) =
            Actor::spawn_linked(None, StoppedSupervisorProbe, (), root.get_cell())
                .await
                .unwrap();
        probe.stop(None);
        probe_task.await.unwrap();
    }

    async fn cleanup_passes(root: &ActorRef<RootMsg>, runtime: &Runtime) -> usize {
        ractor::call!(root, RootMsg::GetState).unwrap();
        let events = runtime.1.lock().unwrap();
        events.iter().filter(|(id, _)| id.is_empty()).count()
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_retry_transition_table_keeps_one_timer_until_audio_is_clean() {
        enum Step {
            UnblockDeletion,
            EndSession,
            Wait(u64),
        }
        let dir = tempfile::tempdir().unwrap();
        let session = dir
            .path()
            .join("sessions")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join(".delete-audio-on-stop"), b"").unwrap();
        std::fs::write(session.join("audio-recovery"), b"blocked directory").unwrap();
        let runtime = Arc::new(Runtime(dir.path().to_path_buf(), Default::default()));
        let (root, task) = Actor::spawn(
            None,
            RootActor,
            RootArgs {
                runtime: runtime.clone(),
                audio: runtime.clone(),
            },
        )
        .await
        .unwrap();

        // Each row is one trigger and the cleanup passes run so far, counting the startup pass.
        let table = [
            // Startup failure schedules a retry, and a failing retry schedules the next one.
            (Step::Wait(31), 2),
            (Step::UnblockDeletion, 2),
            // A clean retry leaves no timer behind.
            (Step::Wait(30), 3),
            (Step::Wait(60), 3),
            // A session end while clean schedules one retry.
            (Step::EndSession, 3),
            (Step::Wait(15), 3),
            // A session end while a retry is scheduled keeps that one timer.
            (Step::EndSession, 3),
            (Step::Wait(16), 4),
            (Step::Wait(60), 4),
        ];
        for (row, (step, passes)) in table.into_iter().enumerate() {
            match step {
                Step::UnblockDeletion => {
                    std::fs::remove_file(session.join("audio-recovery")).unwrap();
                }
                Step::EndSession => end_linked_session(&root).await,
                Step::Wait(secs) => tokio::time::sleep(std::time::Duration::from_secs(secs)).await,
            }
            assert_eq!(cleanup_passes(&root, &runtime).await, passes, "row {row}");
        }
        root.stop(None);
        task.await.unwrap();
    }
}
