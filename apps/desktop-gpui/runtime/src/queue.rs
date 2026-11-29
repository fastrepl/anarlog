use std::panic::AssertUnwindSafe;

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

pub(crate) async fn run(
    receiver: mpsc::Receiver<Command>,
    background_receiver: mpsc::Receiver<Work>,
    service_receiver: mpsc::Receiver<Work>,
    services: Services,
    state: &watch::Sender<RuntimeState>,
) -> Result<()> {
    let services_ended = CancellationToken::new();
    // Keep the service queue and background search indexer on separate Tokio tasks so
    // synchronous disk commits never stall foreground database reads or writes.
    let service_task = tokio::spawn(service_queue(service_receiver, services.clone()));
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
        let mut pending = Vec::new();
        while participants
            .first()
            .is_some_and(|participant| participant.phase == phase)
        {
            let participant = participants.remove(0).run;
            pending.push(AssertUnwindSafe(async move { participant().await }).catch_unwind());
        }
        let all = futures::future::join_all(pending);
        tokio::pin!(all);
        let results = match tokio::time::timeout(phase.budget(), &mut all).await {
            Ok(results) => results,
            Err(_) => {
                state.send_replace(RuntimeState::Delayed(phase));
                all.await
            }
        };
        for result in results {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => errors.push(error.to_string()),
                Err(_) => errors.push("Shutdown participant panicked".into()),
            }
        }
    }
    // Close Tantivy before releasing the profile lease so a subsequent launch does not hit a
    // stale writer lock on `<vault>/search_index`.
    services.search.close().await;
    services.watches.close().await;
    services.db.pool().close().await;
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

async fn service_queue(mut receiver: mpsc::Receiver<Work>, services: Services) -> Result<()> {
    let mut jobs = JoinSet::new();
    let mut draining = false;
    let mut ended = false;
    let mut errors = Vec::new();
    while !ended || !jobs.is_empty() {
        tokio::select! {
            biased;
            _ = services.shutdown_requested.cancelled(), if !draining => {
                draining = true;
                receiver.close();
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
    if errors.is_empty() {
        Ok(())
    } else {
        Err(failure(errors.join("; ")))
    }
}
