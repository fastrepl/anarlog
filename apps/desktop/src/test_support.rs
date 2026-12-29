use std::time::{Duration, Instant};

use gpui::BackgroundExecutor;

#[cfg(target_os = "linux")]
pub(crate) mod glyphs;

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
