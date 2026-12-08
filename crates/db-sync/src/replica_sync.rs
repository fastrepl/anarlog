use std::sync::Arc;

use anlg_db_core::Db;

use super::e2ee_sync::{E2eeSyncHook, ReplicaSyncEvent, ReplicaSyncOutcome, ReplicaSyncTrigger};

const REPLICA_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const REPLICA_SYNC_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
const REPLICA_SYNC_LOCAL_WORK_CHECK: std::time::Duration = std::time::Duration::from_secs(3);
const REPLICA_SYNC_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
const REPLICA_SYNC_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(300);
const REPLICA_SYNC_PACING: std::time::Duration = std::time::Duration::from_millis(50);

const REPLICA_SYNC_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub struct ReplicaSyncTask {
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl ReplicaSyncTask {
    /// Signals shutdown and waits for the background replica sync task to stop, aborting it if
    /// the in-flight round does not exit promptly so no SQLx connection stays checked out.
    pub async fn stop(mut self) {
        drop(self.shutdown_tx.take());
        if let Some(mut join) = self.join.take()
            && tokio::time::timeout(REPLICA_SYNC_STOP_TIMEOUT, &mut join)
                .await
                .is_err()
        {
            join.abort();
            let _ = join.await;
        }
    }
}

impl Drop for ReplicaSyncTask {
    fn drop(&mut self) {
        drop(self.shutdown_tx.take());
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

pub fn spawn_replica_sync(db: Arc<Db>, hook: Arc<E2eeSyncHook>) -> ReplicaSyncTask {
    spawn_replica_sync_with_intervals(
        db,
        hook,
        REPLICA_SYNC_INTERVAL,
        REPLICA_SYNC_HEARTBEAT_INTERVAL,
    )
}

pub(crate) fn spawn_replica_sync_with_intervals(
    db: Arc<Db>,
    hook: Arc<E2eeSyncHook>,
    fallback_interval: std::time::Duration,
    heartbeat_interval: std::time::Duration,
) -> ReplicaSyncTask {
    spawn_replica_sync_with_test_intervals(
        db,
        hook,
        fallback_interval,
        heartbeat_interval,
        REPLICA_SYNC_LOCAL_WORK_CHECK,
        REPLICA_SYNC_RETRY,
    )
}

pub(crate) fn spawn_replica_sync_with_test_intervals(
    db: Arc<Db>,
    hook: Arc<E2eeSyncHook>,
    fallback_interval: std::time::Duration,
    heartbeat_interval: std::time::Duration,
    local_work_check_interval: std::time::Duration,
    retry_base: std::time::Duration,
) -> ReplicaSyncTask {
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let join = super::spawn_background(async move {
        let mut legacy_cloudsync_retired = !db.cloudsync_enabled();
        let mut waiting_for_remote = false;
        let mut active_trigger: Option<ReplicaSyncTrigger> = None;
        let mut active_transferred = false;
        let mut active_elapsed = std::time::Duration::ZERO;
        let mut failure_streak: u32 = 0;
        loop {
            let witness_changed = hook.witness_changed.notified();
            tokio::pin!(witness_changed);
            witness_changed.as_mut().enable();
            if !hook.replica_transport_configured() {
                active_trigger = None;
                active_transferred = false;
                failure_streak = 0;
                tokio::select! {
                    _ = &mut shutdown_rx => return,
                    () = &mut witness_changed => {}
                }
                continue;
            }

            if hook.activity_paused() {
                tokio::select! {
                    _ = &mut shutdown_rx => return,
                    () = &mut witness_changed => {}
                    () = hook.wait_until_activity_resumed() => {}
                }
                continue;
            }

            let requested = hook.replica_sync_requested.notified();
            tokio::pin!(requested);
            requested.as_mut().enable();
            let mut witness_reset = false;
            let wait_started = tokio::time::Instant::now();
            loop {
                let health_changed = hook.watch_health_changed.notified();
                tokio::pin!(health_changed);
                health_changed.as_mut().enable();
                // /wait delivers prompt remote change notifications; relax periodic polling to a
                // heartbeat once connected while still picking up local SQLite writes promptly.
                let interval = if hook.witness_watch_healthy() {
                    heartbeat_interval
                } else {
                    fallback_interval
                };
                let remaining = interval.saturating_sub(wait_started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let local_check_step = if waiting_for_remote {
                    remaining
                } else {
                    local_work_check_interval.min(remaining)
                };
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => return,
                    () = &mut witness_changed => {
                        witness_reset = true;
                        break;
                    }
                    () = &mut requested => break,
                    () = &mut health_changed => continue,
                    () = tokio::time::sleep(local_check_step) => {
                        let should_sync = if wait_started.elapsed() >= interval {
                            true
                        } else if !waiting_for_remote {
                            tokio::select! {
                                biased;
                                _ = &mut shutdown_rx => return,
                                has_work = hook.has_local_replica_work(db.pool()) => has_work,
                            }
                        } else {
                            false
                        };
                        if should_sync {
                            break;
                        }
                    }
                }
            }
            if witness_reset {
                waiting_for_remote = false;
                active_trigger = None;
                active_transferred = false;
                continue;
            }

            let generation = hook.config_generation();
            if hook.take_manual_sync_requested() {
                active_trigger = Some(ReplicaSyncTrigger::Manual);
                active_elapsed = std::time::Duration::ZERO;
            } else if active_trigger.is_none() {
                active_trigger = Some(ReplicaSyncTrigger::Background);
                active_elapsed = std::time::Duration::ZERO;
            }
            hook.replica_sync_started();
            let pass_started = tokio::time::Instant::now();
            let result = tokio::select! {
                biased;
                _ = &mut shutdown_rx => return,
                result = hook.sync_replica_transport_with_activity(db.pool()) => result,
            };
            active_elapsed += pass_started.elapsed();
            let duration_ms = u64::try_from(active_elapsed.as_millis()).unwrap_or(u64::MAX);
            if !hook.replica_transport_configured() || hook.config_generation() != generation {
                waiting_for_remote = false;
                active_trigger = None;
                active_transferred = false;
                continue;
            }
            if result.is_ok() {
                failure_streak = 0;
            }
            match result {
                Ok((ReplicaSyncOutcome::MoreWork, transferred)) => {
                    waiting_for_remote = false;
                    active_transferred |= transferred;
                    hook.replica_sync_pending();
                    tokio::select! {
                        _ = &mut shutdown_rx => return,
                        () = tokio::time::sleep(REPLICA_SYNC_PACING) => {
                            hook.request_replica_sync();
                        }
                    }
                }
                Ok((ReplicaSyncOutcome::Settled, transferred)) => {
                    waiting_for_remote = false;
                    let did_transfer = active_transferred || transferred;
                    active_transferred = false;
                    if !legacy_cloudsync_retired {
                        let retired = tokio::select! {
                            biased;
                            _ = &mut shutdown_rx => return,
                            result = anlg_db_app::retire_legacy_cloudsync_tables(&db) => result,
                        };
                        match retired {
                            Ok(retired) => {
                                if retired > 0 {
                                    tracing::info!(
                                        retired,
                                        "retired legacy cloudsync table metadata"
                                    );
                                }
                                legacy_cloudsync_retired = true;
                            }
                            Err(error) => {
                                tracing::debug!(
                                    %error,
                                    "deferred legacy cloudsync table retirement"
                                );
                            }
                        }
                    }
                    let trigger = active_trigger
                        .take()
                        .unwrap_or(ReplicaSyncTrigger::Background);
                    hook.replica_sync_succeeded();
                    if trigger == ReplicaSyncTrigger::Manual || did_transfer {
                        hook.emit_replica_event(ReplicaSyncEvent::Completed {
                            trigger,
                            duration_ms,
                        });
                    }
                }
                Ok((ReplicaSyncOutcome::WaitingForRemote, transferred)) => {
                    waiting_for_remote = true;
                    active_transferred |= transferred;
                    hook.replica_sync_pending();
                }
                Ok((ReplicaSyncOutcome::Paused, _)) => {
                    waiting_for_remote = false;
                    hook.replica_sync_paused();
                }
                Err(error) => {
                    waiting_for_remote = false;
                    active_transferred = false;
                    failure_streak = failure_streak.saturating_add(1);
                    let trigger = active_trigger
                        .take()
                        .unwrap_or(ReplicaSyncTrigger::Background);
                    hook.replica_sync_failed(&error);
                    let first_in_streak = failure_streak == 1;
                    if trigger == ReplicaSyncTrigger::Manual || first_in_streak {
                        hook.emit_replica_event(ReplicaSyncEvent::Failed {
                            trigger,
                            message: error.to_string(),
                            duration_ms,
                            first_in_streak,
                        });
                    }
                    tracing::warn!(%error, failure_streak, "encrypted replica sync failed");
                    let retry = retry_base
                        .saturating_mul(2_u32.saturating_pow(failure_streak - 1))
                        .min(REPLICA_SYNC_RETRY_MAX);
                    // `requested` may have fired already and would stay ready; a fresh one still
                    // sees a request made during the failed round.
                    requested.set(hook.replica_sync_requested.notified());
                    tokio::select! {
                        _ = &mut shutdown_rx => return,
                        () = tokio::time::sleep(retry) => {
                            hook.request_replica_sync();
                        }
                        () = &mut witness_changed => {}
                        () = &mut requested => {
                            hook.request_replica_sync();
                        }
                    }
                }
            }
        }
    });
    ReplicaSyncTask {
        shutdown_tx: Some(shutdown_tx),
        join: Some(join),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::oneshot;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::*;
    use crate::{E2eeWitnessClient, E2eeWitnessConfig};

    #[tokio::test]
    async fn replica_sync_stop_cancels_in_flight_sync_and_unblocks_pool_close() {
        let db = Arc::new(anlg_db_core::Db::connect_memory_plain().await.unwrap());
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
        let hook = Arc::new(E2eeSyncHook::default());
        hook.set_personal_workspace("user-a", &recovery_key)
            .unwrap();

        let server = MockServer::start().await;
        let (in_flight_tx, in_flight_rx) = oneshot::channel::<()>();
        let in_flight_tx = Arc::new(Mutex::new(Some(in_flight_tx)));
        Mock::given(method("GET"))
            .and(path("/sync/e2ee/witness/user-a"))
            .respond_with(move |_: &wiremock::Request| {
                if let Some(tx) = in_flight_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .mount(&server)
            .await;

        let witness = E2eeWitnessClient::new(
            E2eeWitnessConfig {
                endpoint: format!("{}/sync/e2ee/witness/user-a", server.uri()),
                access_token: "test-token".into(),
            },
            "user-a",
        )
        .unwrap();
        hook.set_replica_witness(witness);

        let task = spawn_replica_sync(Arc::clone(&db), Arc::clone(&hook));
        hook.request_replica_sync();
        tokio::time::timeout(Duration::from_secs(5), in_flight_rx)
            .await
            .expect("replica sync should start an in-flight witness request")
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), task.stop())
            .await
            .expect("stop() must cancel an in-flight replica sync promptly");
        tokio::time::timeout(Duration::from_secs(2), db.pool().close())
            .await
            .expect("db pool close must not hang after replica sync stop");
    }

    #[tokio::test]
    async fn persistent_sync_failure_reports_once_and_backs_off_without_delaying_sync_now() {
        let db = Arc::new(anlg_db_core::Db::connect_memory_plain().await.unwrap());
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
        let hook = Arc::new(E2eeSyncHook::default());
        hook.set_personal_workspace("user-a", &recovery_key)
            .unwrap();

        let server = MockServer::start().await;
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let attempts_ref = Arc::clone(&attempts);
        Mock::given(method("GET"))
            .and(path("/sync/e2ee/witness/user-a/accepted"))
            .respond_with(move |_: &wiremock::Request| {
                attempts_ref.lock().unwrap().push(std::time::Instant::now());
                ResponseTemplate::new(500)
            })
            .mount(&server)
            .await;
        hook.set_replica_witness(
            E2eeWitnessClient::new(
                E2eeWitnessConfig {
                    endpoint: format!("{}/sync/e2ee/witness/user-a", server.uri()),
                    access_token: "test-token".into(),
                },
                "user-a",
            )
            .unwrap(),
        );

        let mut events = hook.subscribe_replica_events();
        let retry_base = Duration::from_millis(50);
        let task = spawn_replica_sync_with_test_intervals(
            Arc::clone(&db),
            Arc::clone(&hook),
            Duration::from_secs(30),
            Duration::from_secs(300),
            Duration::from_secs(30),
            retry_base,
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while attempts.lock().unwrap().len() < 4 {
            assert!(
                std::time::Instant::now() < deadline,
                "a failing sync should keep retrying"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let attempts = attempts.lock().unwrap().clone();
        for (retry, pair) in attempts.windows(2).enumerate() {
            let expected = retry_base * 2_u32.pow(retry as u32);
            assert!(
                pair[1] - pair[0] >= expected,
                "retry {retry} came after {:?}, expected at least {expected:?}",
                pair[1] - pair[0]
            );
        }
        assert!(matches!(
            events.try_recv(),
            Ok(ReplicaSyncEvent::Failed {
                trigger: ReplicaSyncTrigger::Background,
                ..
            })
        ));
        assert!(
            events.try_recv().is_err(),
            "retries within one failure streak must not report again"
        );
        task.stop().await;

        let _task = spawn_replica_sync_with_test_intervals(
            Arc::clone(&db),
            Arc::clone(&hook),
            Duration::from_secs(30),
            Duration::from_secs(300),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        hook.request_replica_sync();
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("timed out waiting for the background failure")
            .unwrap();
        assert!(matches!(
            event,
            ReplicaSyncEvent::Failed {
                trigger: ReplicaSyncTrigger::Background,
                first_in_streak: true,
                ..
            }
        ));
        hook.request_manual_replica_sync();
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("Sync now must not wait for the retry backoff")
            .unwrap();
        assert!(matches!(
            event,
            ReplicaSyncEvent::Failed {
                trigger: ReplicaSyncTrigger::Manual,
                first_in_streak: false,
                ..
            }
        ));
    }
}
