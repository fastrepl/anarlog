//! Abandonable service jobs: quit drops them at once instead of waiting out the shutdown grace,
//! except for the `shielded` sections they are inside.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{Result, ServiceError};

tokio::task_local! {
    static SHIELD: Arc<Shield>;
}

#[derive(Default)]
struct Shield {
    held: AtomicUsize,
    released: Notify,
}

impl Shield {
    async fn released(&self) {
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.held.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct Hold(Arc<Shield>);

impl Drop for Hold {
    fn drop(&mut self) {
        if self.0.held.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.released.notify_waiters();
        }
    }
}

/// Runs `section` to the end even when quit abandons the job it runs in, such as a token
/// refresh and its save. Outside an abandonable job it just runs `section`.
pub async fn shielded<F: Future>(section: F) -> F::Output {
    let _hold = SHIELD
        .try_with(|shield| {
            shield.held.fetch_add(1, Ordering::SeqCst);
            Hold(Arc::clone(shield))
        })
        .ok();
    section.await
}

/// `work` until `shutdown`, then dropped as soon as it is outside every `shielded` section.
pub(crate) async fn abandon_on_shutdown<T>(
    shutdown: CancellationToken,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let shield = Arc::new(Shield::default());
    let work = SHIELD.scope(Arc::clone(&shield), work);
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return result,
        _ = shutdown.cancelled() => {}
    }
    tokio::select! {
        biased;
        result = &mut work => result,
        _ = shield.released() => Err(ServiceError::Cancelled),
    }
}
