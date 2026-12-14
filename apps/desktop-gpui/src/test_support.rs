use std::time::{Duration, Instant};

use gpui::BackgroundExecutor;

/// Runs foreground work until `done` holds, with short real waits between rounds so work on
/// other threads (the runtime, capture workers) can answer. The fake clock stays where the test
/// left it, so no timer fires early. Fails naming `what` once twenty seconds pass.
#[track_caller]
pub(crate) fn wait_until(executor: BackgroundExecutor, what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    loop {
        executor.run_until_parked();
        if done() {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never saw {what} within {:?}",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Blocks the thread until `done` holds, checking every 5 ms, for tests with no executor to
/// drive. `done` must not block. Fails naming `what` once twenty seconds pass.
#[track_caller]
pub(crate) fn block_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never saw {what} within {:?}",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Polls `done` until it holds, with short real waits between polls so work on other threads (the
/// runtime, capture workers) can land. Fails naming `what` once forty seconds pass.
pub(crate) async fn poll_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let limit = Duration::from_secs(40);
    let polled = tokio::time::timeout(limit, async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(polled.is_ok(), "never saw {what} within {limit:?}");
}
