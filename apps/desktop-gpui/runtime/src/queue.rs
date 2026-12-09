use std::{panic::AssertUnwindSafe, time::Duration};

use futures::FutureExt;
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Command, QUEUE_CAPACITY, Result, RuntimeState, ServiceError, Services, ShutdownPhase, Work,
    shutdown::Participant, types::failure,
};

const SERVICE_SHUTDOWN_GRACE: Duration = Duration::from_secs(4);
const SERVICE_FINALIZE_GRACE: Duration = Duration::from_secs(1);
const ABORT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const POOL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub(crate) struct ShutdownLimits {
    pub(crate) service_grace: Duration,
    pub(crate) service_finalize_grace: Duration,
    pub(crate) phase_budget_override: Option<Duration>,
    pub(crate) phase_cap_extension_override: Option<Duration>,
    pub(crate) abort_drain_timeout: Duration,
    pub(crate) pool_close_timeout: Duration,
}

impl Default for ShutdownLimits {
    fn default() -> Self {
        Self {
            service_grace: SERVICE_SHUTDOWN_GRACE,
            service_finalize_grace: SERVICE_FINALIZE_GRACE,
            phase_budget_override: None,
            phase_cap_extension_override: None,
            abort_drain_timeout: ABORT_DRAIN_TIMEOUT,
            pool_close_timeout: POOL_CLOSE_TIMEOUT,
        }
    }
}

impl ShutdownLimits {
    fn phase_budget(self, phase: ShutdownPhase) -> Duration {
        self.phase_budget_override.unwrap_or_else(|| phase.budget())
    }

    fn phase_cap_extension(self, phase: ShutdownPhase) -> Duration {
        self.phase_cap_extension_override
            .unwrap_or_else(|| phase.hard_cap_extension())
    }
}

pub(crate) async fn run_with_limits(
    receiver: mpsc::Receiver<Command>,
    background_receiver: mpsc::Receiver<Work>,
    service_receiver: mpsc::Receiver<Work>,
    services: Services,
    state: &watch::Sender<RuntimeState>,
    limits: ShutdownLimits,
) -> Result<()> {
    let services_ended = CancellationToken::new();
    // Keep the service queue and background search indexer on separate Tokio tasks so
    // synchronous disk commits never stall foreground database reads or writes.
    let service_task = tokio::spawn(service_queue(
        service_receiver,
        services.clone(),
        limits.service_grace,
        limits.service_finalize_grace,
        limits.abort_drain_timeout,
    ));
    let indexer_task = tokio::spawn(crate::search::run_indexer(services.clone()));
    let ended = services_ended.clone();
    let jobs_task = tokio::spawn(async move {
        let (jobs, indexer) = tokio::join!(service_task, indexer_task);
        ended.cancel();
        let mut task_errors = Vec::new();
        match jobs {
            Ok(Ok(())) => {}
            Ok(Err(error)) => task_errors.push(error.to_string()),
            Err(error) => task_errors.push(format!("Service queue panicked: {error}")),
        }
        if let Err(error) = indexer {
            task_errors.push(format!("Search indexer panicked: {error}"));
        }
        if task_errors.is_empty() {
            Ok(())
        } else {
            Err(failure(task_errors.join("; ")))
        }
    });
    let mut participants = database_queue(
        receiver,
        background_receiver,
        services.clone(),
        services_ended,
        state,
    )
    .await;
    let jobs = match jobs_task.await {
        Ok(result) => result,
        Err(error) => Err(failure(format!("Runtime services task panicked: {error}"))),
    };
    state.send_replace(RuntimeState::Flushing);
    let mut errors = Vec::new();
    if let Err(error) = jobs {
        errors.push(error.to_string());
    }
    participants.sort_by_key(|participant| participant.phase);
    for phase in [
        ShutdownPhase::PendingDeletions,
        ShutdownPhase::ApplicationState,
        ShutdownPhase::DatabaseFallback,
        ShutdownPhase::StopServices,
    ] {
        let mut phase_tasks = JoinSet::new();
        while participants
            .first()
            .is_some_and(|participant| participant.phase == phase)
        {
            let participant = participants.remove(0).run;
            phase_tasks.spawn(async move {
                AssertUnwindSafe(async move { participant().await })
                    .catch_unwind()
                    .await
            });
        }
        if phase_tasks.is_empty() {
            continue;
        }
        let record_join = |errors: &mut Vec<String>,
                           joined: std::result::Result<
            std::result::Result<Result<()>, Box<dyn std::any::Any + Send>>,
            tokio::task::JoinError,
        >| match joined {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => errors.push(error.to_string()),
            Ok(Err(_)) | Err(_) => errors.push("Shutdown participant panicked".into()),
        };
        let phase_deadline = tokio::time::sleep(limits.phase_budget(phase));
        tokio::pin!(phase_deadline);
        let mut delayed = false;
        while !phase_tasks.is_empty() {
            tokio::select! {
                biased;
                Some(joined) = phase_tasks.join_next() => {
                    record_join(&mut errors, joined);
                }
                _ = &mut phase_deadline => {
                    if !delayed {
                        delayed = true;
                        state.send_replace(RuntimeState::Delayed(phase));
                        phase_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + limits.phase_cap_extension(phase));
                    } else {
                        let timed_out = phase_tasks.len();
                        phase_tasks.abort_all();
                        let _ = tokio::time::timeout(limits.abort_drain_timeout, async {
                            while let Some(joined) = phase_tasks.join_next().await {
                                match joined {
                                    Err(error) if error.is_cancelled() => {}
                                    other => record_join(&mut errors, other),
                                }
                            }
                        })
                        .await;
                        let unaborted = phase_tasks.len();
                        tracing::error!(
                            ?phase,
                            timed_out,
                            unaborted,
                            "shutdown phase exceeded hard cap; aborting remaining participants"
                        );
                        errors.push(format!(
                            "Shutdown phase {phase:?} timed out with {timed_out} participant(s) still running"
                        ));
                        break;
                    }
                }
            }
        }
    }
    // Close Tantivy before releasing the profile lease so a subsequent launch does not hit a
    // stale writer lock on `<vault>/search_index`.
    services.search.close().await;
    services.watches.close().await;
    if tokio::time::timeout(limits.pool_close_timeout, services.db.pool().close())
        .await
        .is_err()
    {
        tracing::error!(
            timeout_ms = limits.pool_close_timeout.as_millis() as u64,
            "timed out closing database pool during shutdown"
        );
        errors.push("Timed out closing database pool during shutdown".into());
    }
    services.library.lock().await.close().await;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(failure(errors.join("; ")))
    }
}

enum DbItem {
    Command(Command),
    Background(Work),
}

/// Shutdown stops admitting handle work at once, but the queue closes only after the service
/// jobs ended: they may still record their outcomes through `Services::submit`.
async fn database_queue(
    mut receiver: mpsc::Receiver<Command>,
    mut background_receiver: mpsc::Receiver<Work>,
    services: Services,
    services_ended: CancellationToken,
    state: &watch::Sender<RuntimeState>,
) -> Vec<Participant> {
    let mut participants = Vec::new();
    let mut draining = false;
    let mut closed = false;
    let mut receiver_done = false;
    let mut background_done = false;
    while !receiver_done || !background_done {
        let item = tokio::select! {
            biased;
            _ = services.shutdown_requested.cancelled(), if !draining => {
                draining = true;
                state.send_replace(RuntimeState::Draining);
                continue;
            }
            _ = services_ended.cancelled(), if !closed => {
                closed = true;
                receiver.close();
                background_receiver.close();
                continue;
            }
            command = receiver.recv(), if !receiver_done => match command {
                Some(command) => DbItem::Command(command),
                None => {
                    receiver_done = true;
                    continue;
                }
            },
            work = background_receiver.recv(), if !background_done => match work {
                Some(work) => DbItem::Background(work),
                None => {
                    background_done = true;
                    continue;
                }
            },
        };
        match item {
            DbItem::Command(Command::Work(work)) | DbItem::Background(work) => {
                work(services.clone()).await
            }
            DbItem::Command(Command::Register(participant, reply)) => {
                participants.retain(Participant::live);
                if participants.len() == QUEUE_CAPACITY {
                    let _ = reply.send(Err(ServiceError::Busy));
                } else {
                    participants.push(participant);
                    let _ = reply.send(Ok(()));
                }
            }
        }
    }
    services.shutdown_requested.cancel();
    participants
}

enum ServiceDrainStage {
    Running,
    Grace,
    Finalizing,
}

async fn service_queue(
    mut receiver: mpsc::Receiver<Work>,
    services: Services,
    grace: Duration,
    finalize_grace: Duration,
    abort_drain_timeout: Duration,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    let mut stage = ServiceDrainStage::Running;
    let mut ended = false;
    let mut dropped = 0usize;
    let mut errors = Vec::new();
    let grace_timer = tokio::time::sleep(Duration::MAX);
    tokio::pin!(grace_timer);
    while !ended || !jobs.is_empty() {
        tokio::select! {
            biased;
            _ = services.shutdown_requested.cancelled(), if matches!(stage, ServiceDrainStage::Running) => {
                *crate::DIAG_SHUTDOWN.lock().unwrap() = Some(std::time::Instant::now());
                eprintln!("DIAG shutdown requested, in-flight: {:?}, queued: {}", crate::DIAG_INFLIGHT.lock().unwrap(), receiver.len());
                stage = ServiceDrainStage::Grace;
                receiver.close();
                grace_timer
                    .as_mut()
                    .reset(tokio::time::Instant::now() + grace);
            }
            _ = &mut grace_timer, if !matches!(stage, ServiceDrainStage::Running) => {
                match stage {
                    ServiceDrainStage::Running => {}
                    ServiceDrainStage::Grace => {
                        stage = ServiceDrainStage::Finalizing;
                        // Stop starting queued jobs and tell durable producers to cancel in-flight
                        // I/O and persist their terminal state before `database_queue` closes.
                        while receiver.try_recv().is_ok() {
                            dropped += 1;
                        }
                        ended = true;
                        services.shutdown_cutoff.cancel();
                        if jobs.is_empty() {
                            break;
                        }
                        grace_timer
                            .as_mut()
                            .reset(tokio::time::Instant::now() + finalize_grace);
                    }
                    ServiceDrainStage::Finalizing => {
                        eprintln!("DIAG stalled service jobs: {:?}", crate::DIAG_INFLIGHT.lock().unwrap());
                        let aborted = jobs.len();
                        jobs.abort_all();
                        let _ = tokio::time::timeout(abort_drain_timeout, async {
                            while let Some(result) = jobs.join_next().await {
                                if let Err(error) = result
                                    && !error.is_cancelled()
                                {
                                    errors.push(error.to_string());
                                }
                            }
                        })
                        .await;
                        let unaborted = jobs.len();
                        if aborted > 0 || dropped > 0 {
                            tracing::warn!(
                                aborted,
                                unaborted,
                                dropped,
                                grace_ms = grace.as_millis() as u64,
                                finalize_grace_ms = finalize_grace.as_millis() as u64,
                                "aborted stalled service jobs during shutdown drain"
                            );
                            errors.push(format!(
                                "Timed out draining {aborted} service job(s) during shutdown"
                            ));
                        }
                        break;
                    }
                }
            }
            result = jobs.join_next(), if !jobs.is_empty() => {
                if let Some(Err(error)) = result { errors.push(error.to_string()); }
            }
            work = receiver.recv(), if !ended && jobs.len() < 4 => {
                match work {
                    Some(work) => { jobs.spawn(work(services.clone())); }
                    None => ended = true,
                }
            }
        }
    }
    if dropped > 0 && errors.is_empty() {
        tracing::warn!(
            dropped,
            grace_ms = grace.as_millis() as u64,
            "dropped queued service jobs after shutdown grace cutoff"
        );
        errors.push(format!(
            "Dropped {dropped} queued service job(s) during shutdown"
        ));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(failure(errors.join("; ")))
    }
}
