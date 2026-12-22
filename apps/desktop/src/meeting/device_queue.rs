use std::{future::Future, sync::Arc, time::Duration};

use anlg_listener2_core::{BatchFailureKind, BatchParams, BatchRunOutput, BatchRuntime, run_batch};
use desktop_runtime::ServiceError;
use tokio::sync::Semaphore;

use super::model::{TranscriptionError, failure};

const QUEUE_FULL: &str = "Other recordings are still being transcribed. This recording is saved, so transcribe it once they finish.";
const STILL_WORKING: &str =
    "Anarlog is still working on this recording. Its transcript appears when it finishes.";
const WAITING: usize = 16;
pub const PLACES: usize = WAITING + 1;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const ENGINE_BUSY_DELAY: Duration = Duration::from_secs(1);

static QUEUE: Queue = Queue::new(WAITING);

struct Queue {
    places: Semaphore,
    turn: Semaphore,
}

impl Queue {
    const fn new(waiting: usize) -> Self {
        Self {
            places: Semaphore::const_new(waiting + 1),
            turn: Semaphore::const_new(1),
        }
    }

    async fn run<T, Work>(&self, mut work: impl FnMut() -> Work) -> Result<T, TranscriptionError>
    where
        Work: Future<Output = Result<T, TranscriptionError>>,
    {
        let _place = self.places.try_acquire().map_err(|_| failure(QUEUE_FULL))?;
        let _turn = self.turn.acquire().await.map_err(failure)?;
        loop {
            match work().await {
                Err(busy) if busy.kind == Some(BatchFailureKind::RateLimited) => {
                    tokio::time::sleep(ENGINE_BUSY_DELAY).await;
                }
                result => return result,
            }
        }
    }
}

pub(super) fn still_working(error: ServiceError) -> ServiceError {
    match error {
        ServiceError::Busy if crate::device_only::is_enforced() => failure(STILL_WORKING),
        error => error,
    }
}

pub(super) fn response_timeout() -> Duration {
    if crate::device_only::is_enforced() {
        RESPONSE_TIMEOUT
    } else {
        anlg_listener2_core::RESPONSE_TIMEOUT
    }
}

pub(super) async fn transcribe(
    runtime: Arc<dyn BatchRuntime>,
    params: BatchParams,
) -> Result<BatchRunOutput, TranscriptionError> {
    if !crate::device_only::is_enforced() {
        return Ok(run_batch(runtime, params).await?);
    }
    QUEUE
        .run(|| {
            let batch = run_batch(runtime.clone(), params.clone());
            async { Ok(batch.await?) }
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use futures::{FutureExt, future::pending};

    use super::*;

    fn stuck() -> impl Future<Output = Result<(), TranscriptionError>> {
        pending()
    }

    #[tokio::test]
    async fn recordings_wait_in_line_and_a_removed_one_frees_its_place() {
        let queue = Queue::new(1);
        let mut running = Box::pin(queue.run(stuck));
        assert!(running.as_mut().now_or_never().is_none());
        let started = Cell::new(false);
        let work = || async {
            started.set(true);
            Ok(())
        };
        let mut removed = Box::pin(queue.run(work));
        assert!(removed.as_mut().now_or_never().is_none());

        let refused = queue.run(work).await.unwrap_err();
        assert!(refused.error.to_string().contains(QUEUE_FULL));

        drop(removed);
        let mut next = Box::pin(queue.run(work));
        assert!(next.as_mut().now_or_never().is_none());
        assert!(!started.get());

        drop(running);
        next.await.unwrap();
        assert!(started.get());
    }

    #[tokio::test]
    async fn a_recording_waits_for_the_engine_to_finish_other_work() {
        let queue = Queue::new(0);
        let attempts = Cell::new(0);
        queue
            .run(|| {
                attempts.set(attempts.get() + 1);
                let busy = attempts.get() < 2;
                async move {
                    if busy {
                        return Err(TranscriptionError {
                            error: failure("busy"),
                            kind: Some(BatchFailureKind::RateLimited),
                        });
                    }
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert_eq!(attempts.get(), 2);
    }
}
