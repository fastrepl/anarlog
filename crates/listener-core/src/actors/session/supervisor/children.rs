use anlg_supervisor::{RestartBudget, RetryStrategy, spawn_with_retry};
use ractor::concurrency::Duration;
use ractor::{Actor, ActorCell, ActorRef};

use crate::actors::session::types::SessionContext;
use crate::actors::{
    ChannelMode, ListenerActor, ListenerArgs, RecArgs, RecMsg, RecorderActor, SourceActor,
    SourceArgs, SourceMsg,
};

use super::SessionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildKind {
    Source,
    Listener,
    Recorder,
}

const MAX_RESTARTS: u32 = 3;
const RESTART_FAILURE_WINDOW_SECS: u64 = 15;
const SOURCE_RESTART_BACKOFF_ALLOWANCE_SECS: u64 = 1 + 2 + 4;

pub(super) const SOURCE_RESTART_BUDGET: RestartBudget = RestartBudget {
    max_restarts: MAX_RESTARTS,
    max_window: Duration::from_secs(
        RESTART_FAILURE_WINDOW_SECS + SOURCE_RESTART_BACKOFF_ALLOWANCE_SECS,
    ),
    reset_after: Some(Duration::from_secs(30)),
};

pub(super) const RECORDER_RESTART_BUDGET: RestartBudget = RestartBudget {
    max_restarts: MAX_RESTARTS,
    max_window: Duration::from_secs(RESTART_FAILURE_WINDOW_SECS),
    reset_after: Some(Duration::from_secs(30)),
};

const RETRY_STRATEGY: RetryStrategy = RetryStrategy {
    max_attempts: 3,
    base_delay: Duration::from_millis(100),
};

const CHILD_STOP_TIMEOUT: Duration = Duration::from_secs(30);

fn source_restart_delay(restart_count: u32) -> Duration {
    Duration::from_secs(1 << restart_count.saturating_sub(1).min(2))
}

pub(super) fn identify_child(state: &SessionState, cell: &ActorCell) -> Option<ChildKind> {
    if state
        .source_cell
        .as_ref()
        .is_some_and(|c| c.get_id() == cell.get_id())
    {
        return Some(ChildKind::Source);
    }
    if state
        .listener_cell
        .as_ref()
        .is_some_and(|c| c.get_id() == cell.get_id())
    {
        return Some(ChildKind::Listener);
    }
    if state
        .recorder_cell
        .as_ref()
        .is_some_and(|c| c.get_id() == cell.get_id())
    {
        return Some(ChildKind::Recorder);
    }
    None
}

pub(super) async fn spawn_source(
    supervisor_cell: ActorCell,
    ctx: &SessionContext,
    recorder_cell: Option<ActorCell>,
    listener_routing: crate::actors::source::ListenerRouting,
) -> Result<ActorRef<SourceMsg>, ractor::SpawnErr> {
    let recorder = recorder_cell.map(Into::into);
    let (source_ref, _) = Actor::spawn_linked(
        Some(SourceActor::name(&ctx.params.session_id)),
        SourceActor,
        SourceArgs {
            mic_device: ctx.params.mic_device.clone(),
            onboarding: ctx.params.onboarding,
            runtime: ctx.runtime.clone(),
            audio: ctx.audio.clone(),
            session_id: ctx.params.session_id.clone(),
            listener_routing,
            recorder,
        },
        supervisor_cell,
    )
    .await?;
    Ok(source_ref)
}

pub(super) async fn spawn_recorder(
    supervisor_cell: ActorCell,
    ctx: &SessionContext,
) -> Result<ActorCell, ractor::SpawnErr> {
    let (recorder_ref, _): (ActorRef<RecMsg>, _) = Actor::spawn_linked(
        Some(RecorderActor::name(&ctx.params.session_id)),
        RecorderActor::new(),
        RecArgs {
            runtime: ctx.runtime.clone(),
            app_dir: ctx.app_dir.clone(),
            retain_audio: ctx.params.retain_audio.unwrap_or(true),
            preserve_existing_archive: ctx.params.preserve_existing_archive,
            capture_started_at: ctx.params.capture_started_at_ms.unwrap_or_else(|| {
                ctx.started_at_system
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64
            }),
            offset_ms: ctx.started_at_instant.elapsed().as_millis() as u64,
            session_id: ctx.params.session_id.clone(),
        },
        supervisor_cell,
    )
    .await?;
    Ok(recorder_ref.get_cell())
}

// Returns the listener cell and the mic-isolation verdict the provider session
// was configured with; the supervisor keeps it to spot routing changes that flip
// the verdict after the stream is already open.
pub(super) async fn spawn_listener(
    supervisor_cell: ActorCell,
    ctx: &SessionContext,
    stream_offset_secs: Option<f64>,
) -> Result<(ActorCell, bool), ractor::SpawnErr> {
    let mode = ChannelMode::determine(ctx.params.onboarding);
    let mic_isolated = source_mic_isolated(ctx).await;
    let (listener_ref, _): (ActorRef<crate::actors::ListenerMsg>, _) = Actor::spawn_linked(
        Some(ListenerActor::name(&ctx.params.session_id)),
        ListenerActor,
        ListenerArgs {
            runtime: ctx.runtime.clone(),
            languages: ctx.params.languages.clone(),
            onboarding: ctx.params.onboarding,
            model: ctx.params.model.clone(),
            base_url: ctx.params.base_url.clone(),
            api_key: ctx.params.api_key.clone(),
            keywords: ctx.params.keywords.clone(),
            transcription_mode: ctx.params.transcription_mode,
            mode,
            session_started_at: ctx.started_at_instant,
            session_started_at_unix: ctx.started_at_system,
            stream_offset_secs,
            session_id: ctx.params.session_id.clone(),
            participant_human_ids: ctx.params.participant_human_ids.clone(),
            self_human_id: ctx.params.self_human_id.clone(),
            speaker_assignments: ctx.params.speaker_assignments.clone(),
            live_transcript: ctx.live_transcript.clone(),
            mic_isolated,
        },
        supervisor_cell,
    )
    .await?;
    Ok((listener_ref.get_cell(), mic_isolated))
}

pub(super) async fn source_mic_isolated(ctx: &SessionContext) -> bool {
    if ChannelMode::determine(ctx.params.onboarding) != ChannelMode::MicAndSpeaker {
        return false;
    }
    if let Some(source) = ractor::registry::where_is(SourceActor::name(&ctx.params.session_id)) {
        let source: ActorRef<SourceMsg> = source.into();
        if let Ok(ractor::rpc::CallResult::Success(isolated)) = source
            .call(SourceMsg::GetMicIsolated, Some(Duration::from_secs(1)))
            .await
        {
            return isolated;
        }
    }
    crate::actors::source::mic_isolated(&ctx.params.mic_device, ctx.audio.as_ref())
}

pub(super) async fn try_restart_source(
    supervisor_cell: ActorCell,
    state: &mut SessionState,
    count_against_budget: bool,
) -> bool {
    if count_against_budget
        && !state
            .source_restarts
            .record_consecutive_restart(&SOURCE_RESTART_BUDGET)
    {
        return false;
    }

    if count_against_budget {
        let restart_count = state.source_restarts.count();
        let delay = source_restart_delay(restart_count);
        tracing::info!(
            restart_count,
            delay_ms = delay.as_millis() as u64,
            "source_restart_backoff"
        );
        tokio::time::sleep(delay).await;
    }

    let sup = supervisor_cell;
    let ctx = state.ctx.clone();
    let recorder_cell = state.recorder_cell.as_ref().cloned();
    let listener_routing = state.mode.listener_routing(state.listener_cell.as_ref());

    let cell = spawn_with_retry(&RETRY_STRATEGY, || {
        let sup = sup.clone();
        let ctx = ctx.clone();
        let recorder_cell = recorder_cell.clone();
        let listener_routing = listener_routing.clone();
        async move {
            let source_ref = spawn_source(sup, &ctx, recorder_cell, listener_routing).await?;
            Ok(source_ref.get_cell())
        }
    })
    .await;

    match cell {
        Some(c) => {
            state.source_cell = Some(c);
            true
        }
        None => false,
    }
}

pub(super) async fn try_restart_recorder(
    supervisor_cell: ActorCell,
    state: &mut SessionState,
) -> bool {
    if !state
        .recorder_restarts
        .record_restart(&RECORDER_RESTART_BUDGET)
    {
        return false;
    }

    let sup = supervisor_cell;
    let ctx = state.ctx.clone();

    let cell = spawn_with_retry(&RETRY_STRATEGY, || {
        let sup = sup.clone();
        let ctx = ctx.clone();
        async move { spawn_recorder(sup, &ctx).await }
    })
    .await;

    match cell {
        Some(c) => {
            state.recorder_cell = Some(c);
            sync_source_recorder(state).await;
            true
        }
        None => false,
    }
}

pub(super) async fn attach_listener_to_source(state: &SessionState) {
    if let Some(source_cell) = &state.source_cell {
        let source_ref: ActorRef<SourceMsg> = source_cell.clone().into();
        if let Err(error) = source_ref.cast(SourceMsg::SetListenerRouting(
            state.mode.listener_routing(state.listener_cell.as_ref()),
        )) {
            tracing::warn!(?error, "failed_to_attach_listener_to_source");
        }
    }
}

pub(super) async fn stop_listener(state: &mut SessionState, reason: &str) -> f64 {
    if let Some(cell) = state.listener_cell.take() {
        let replay_duration_secs = prepare_listener_refresh(state).await;
        stop_child(&cell, reason, "listener").await;
        return replay_duration_secs;
    }

    0.0
}

pub(super) async fn prepare_listener_refresh(state: &SessionState) -> f64 {
    let Some(source_cell) = &state.source_cell else {
        return 0.0;
    };

    let source_ref: ActorRef<SourceMsg> = source_cell.clone().into();
    match ractor::call_t!(source_ref, SourceMsg::PrepareListenerRefresh, 500) {
        Ok(replay) => replay.duration_secs,
        Err(error) => {
            tracing::warn!(?error, "failed_to_prepare_listener_refresh");
            if let Some(source_cell) = &state.source_cell {
                let source_ref: ActorRef<SourceMsg> = source_cell.clone().into();
                let _ = source_ref.cast(SourceMsg::SetListenerRouting(
                    state.mode.listener_routing(state.listener_cell.as_ref()),
                ));
            }
            0.0
        }
    }
}

pub(super) async fn sync_source_recorder(state: &SessionState) {
    if let Some(source_cell) = &state.source_cell {
        let source_ref: ActorRef<SourceMsg> = source_cell.clone().into();
        let recorder = state.recorder_cell.as_ref().map(|cell| cell.clone().into());
        if let Err(error) = source_ref.cast(SourceMsg::SetRecorder(recorder)) {
            tracing::warn!(?error, "failed_to_update_source_recorder");
        }
    }
}

pub(super) async fn shutdown_children(state: &mut SessionState, reason: &str) {
    if let Some(cell) = state.source_cell.take() {
        stop_child(&cell, reason, "source").await;
    }
    if let Some(cell) = state.listener_cell.take() {
        stop_child(&cell, reason, "listener").await;
    }
    if let Some(cell) = state.recorder_cell.take()
        && let Err(error) = cell.stop_and_wait(Some(reason.to_string()), None).await
    {
        tracing::warn!(?error, "recorder_stop_failed");
    }
}

async fn stop_child(cell: &ActorCell, reason: &str, child: &str) {
    if let Err(error) = cell
        .stop_and_wait(Some(reason.to_string()), Some(CHILD_STOP_TIMEOUT))
        .await
    {
        tracing::warn!(?error, %child, "child_stop_and_wait_failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_restart_backoff_is_capped() {
        assert_eq!(source_restart_delay(1), Duration::from_secs(1));
        assert_eq!(source_restart_delay(2), Duration::from_secs(2));
        assert_eq!(source_restart_delay(3), Duration::from_secs(4));
        assert_eq!(source_restart_delay(10), Duration::from_secs(4));
    }

    #[test]
    fn source_restart_budget_excludes_backoff() {
        let total_backoff = (1..=SOURCE_RESTART_BUDGET.max_restarts)
            .map(source_restart_delay)
            .sum::<Duration>();

        assert_eq!(
            SOURCE_RESTART_BUDGET.max_window,
            RECORDER_RESTART_BUDGET.max_window + total_backoff
        );
    }
}
