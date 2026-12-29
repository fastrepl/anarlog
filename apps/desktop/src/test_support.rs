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

pub(crate) fn block_queue(
    runtime: &desktop_runtime::RuntimeHandle,
    sql: String,
    full: bool,
) -> impl FnOnce() {
    let (started, running) = futures::channel::oneshot::channel();
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let blocker = runtime
        .submit(move |services| async move {
            let _ = started.send(());
            let _ = held.await;
            services
                .executor
                .execute(sql, vec![])
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    futures::executor::block_on(running).unwrap();
    let waiting =
        std::iter::from_fn(|| full.then(|| runtime.flush().ok()).flatten()).collect::<Vec<_>>();
    move || {
        release.send(()).unwrap();
        futures::executor::block_on(async {
            blocker.receive().await.unwrap();
            for reply in waiting {
                reply.receive().await.unwrap();
            }
        });
    }
}

#[track_caller]
pub(crate) fn run_queued(
    executor: BackgroundExecutor,
    runtime: &desktop_runtime::RuntimeHandle,
) -> u64 {
    let accepted = || runtime.metrics().accepted;
    let (before, mut flushes) = (accepted(), 0);
    wait_until(executor.clone(), "the queued work settle", || {
        let sent = accepted();
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        flushes += 1;
        executor.run_until_parked();
        accepted() == sent + 1
    });
    accepted() - before - flushes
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
