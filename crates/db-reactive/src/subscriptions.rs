use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anlg_db_execute::DbExecutor;

use crate::watch::{DependencyWatchIndex, WatchId};
use crate::{DependencyAnalysis, DependencyTarget, QueryEventSink, SubscriptionRegistration};

struct Subscription<S> {
    analysis: DependencyAnalysis,
    state: SubscriptionState<S>,
}

enum ReactiveLifecycle {
    Initializing,
    Active { ignore_through_seq: u64 },
    Closing(ClosingReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClosingReason {
    Unsubscribe,
    SinkFailure,
}

enum SubscriptionState<S> {
    Reactive(ReactiveSubscription<S>),
    NonReactive,
}

struct ReactiveSubscription<S> {
    watch_id: WatchId,
    sql: String,
    params: Vec<serde_json::Value>,
    sink: S,
    lifecycle: ReactiveLifecycle,
    detached: bool,
    in_flight_refreshes: usize,
    idle_notify: Arc<tokio::sync::Notify>,
}

struct Inner<S> {
    deps: DependencyWatchIndex,
    subscriptions: std::collections::HashMap<String, Subscription<S>>,
    watch_ids: std::collections::HashMap<WatchId, String>,
}

impl<S> Default for Inner<S> {
    fn default() -> Self {
        Self {
            deps: DependencyWatchIndex::default(),
            subscriptions: std::collections::HashMap::new(),
            watch_ids: std::collections::HashMap::new(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Registry<S> {
    inner: Arc<tokio::sync::Mutex<Inner<S>>>,
}

impl<S> Default for Registry<S> {
    fn default() -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(Inner::default())),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RefreshJob {
    pub(crate) watch_id: WatchId,
    pub(crate) sql: String,
    pub(crate) params: Vec<serde_json::Value>,
}

pub(crate) struct RegisteredSubscription {
    pub(crate) registration: SubscriptionRegistration,
    pub(crate) reactive_watch_id: Option<WatchId>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum QueryEventPayload {
    Result(Vec<serde_json::Value>),
    Error(String),
}

impl QueryEventPayload {
    pub(crate) async fn load(
        executor: &DbExecutor,
        sql: &str,
        params: &[serde_json::Value],
    ) -> Self {
        match executor.execute(sql.to_string(), params.to_vec()).await {
            Ok(rows) => Self::Result(rows),
            Err(error) => Self::Error(error.to_string()),
        }
    }

    pub(crate) fn send_to<S: QueryEventSink>(&self, sink: &S) -> std::result::Result<(), String> {
        match self {
            Self::Result(rows) => sink.send_result(rows.clone()),
            Self::Error(error) => sink.send_error(error.clone()),
        }
    }
}

impl<S> Registry<S> {
    pub(crate) async fn register(
        &self,
        sql: String,
        params: Vec<serde_json::Value>,
        sink: S,
        analysis: DependencyAnalysis,
    ) -> RegisteredSubscription {
        let subscription_id = uuid::Uuid::new_v4().to_string();
        let mut inner = self.inner.lock().await;
        let state = match &analysis {
            DependencyAnalysis::Reactive { targets } => {
                let watch_id = inner.deps.register(targets.clone());
                inner.watch_ids.insert(watch_id, subscription_id.clone());
                SubscriptionState::Reactive(ReactiveSubscription {
                    watch_id,
                    sql,
                    params,
                    sink,
                    lifecycle: ReactiveLifecycle::Initializing,
                    detached: false,
                    in_flight_refreshes: 0,
                    idle_notify: Arc::new(tokio::sync::Notify::new()),
                })
            }
            DependencyAnalysis::NonReactive { .. } => SubscriptionState::NonReactive,
        };
        let reactive_watch_id = state.watch_id();

        inner.subscriptions.insert(
            subscription_id.clone(),
            Subscription {
                analysis: analysis.clone(),
                state,
            },
        );

        RegisteredSubscription {
            registration: SubscriptionRegistration {
                id: subscription_id,
                analysis,
            },
            reactive_watch_id,
        }
    }

    pub(crate) async fn unregister(&self, subscription_id: &str) -> bool {
        loop {
            let notified = {
                let mut inner = self.inner.lock().await;
                match begin_unsubscribe(&mut inner, subscription_id) {
                    Some(UnregisterState::Done) => return true,
                    Some(UnregisterState::Wait(wait_for_idle)) => {
                        let mut notified = Box::pin(wait_for_idle.notified_owned());
                        notified.as_mut().enable();
                        notified
                    }
                    None => return false,
                }
            };

            notified.await;
        }
    }

    pub(crate) async fn dependency_analysis(
        &self,
        subscription_id: &str,
    ) -> Option<DependencyAnalysis> {
        self.inner
            .lock()
            .await
            .subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.analysis.clone())
    }

    pub(crate) async fn collect_jobs(
        &self,
        changed_targets: &HashMap<DependencyTarget, u64>,
    ) -> Vec<RefreshJob> {
        let inner = self.inner.lock().await;
        let targets = changed_targets.keys().cloned().collect::<HashSet<_>>();
        inner
            .deps
            .affected(&targets)
            .into_iter()
            .filter_map(|watch_id| {
                let subscription_id = inner.watch_ids.get(&watch_id)?;
                let subscription = inner.subscriptions.get(subscription_id)?;
                try_build_targeted_job(subscription, changed_targets)
            })
            .collect()
    }

    pub(crate) async fn collect_all_jobs(&self, trigger_seq: u64) -> Vec<RefreshJob> {
        let inner = self.inner.lock().await;
        inner
            .subscriptions
            .values()
            .filter_map(|subscription| try_build_job(subscription, trigger_seq))
            .collect()
    }

    pub(crate) async fn activate(&self, watch_id: WatchId, ignore_through_seq: u64) -> bool {
        let mut inner = self.inner.lock().await;
        let Some(subscription_id) = inner.watch_ids.get(&watch_id).cloned() else {
            return false;
        };
        let Some(subscription) = inner.subscriptions.get_mut(&subscription_id) else {
            return false;
        };

        match &mut subscription.state {
            SubscriptionState::Reactive(reactive) => match reactive.lifecycle {
                ReactiveLifecycle::Initializing => {
                    reactive.lifecycle = ReactiveLifecycle::Active { ignore_through_seq };
                    true
                }
                ReactiveLifecycle::Active { .. } | ReactiveLifecycle::Closing(_) => false,
            },
            SubscriptionState::NonReactive => false,
        }
    }
}

impl<S: QueryEventSink> Registry<S> {
    pub(crate) async fn refresh(
        &self,
        executor: &DbExecutor,
        job: RefreshJob,
        suppress_if_equal: Option<&QueryEventPayload>,
    ) {
        let payload = QueryEventPayload::load(executor, &job.sql, &job.params).await;

        let Some((subscription_id, sink)) = self
            .begin_refresh_delivery(job.watch_id, suppress_if_equal, &payload)
            .await
        else {
            return;
        };
        let send_result = payload.send_to(&sink);
        self.finish_refresh_delivery(&subscription_id, send_result.is_err())
            .await;
    }

    async fn begin_refresh_delivery(
        &self,
        watch_id: WatchId,
        suppress_if_equal: Option<&QueryEventPayload>,
        payload: &QueryEventPayload,
    ) -> Option<(String, S)> {
        let mut inner = self.inner.lock().await;
        let subscription_id = inner.watch_ids.get(&watch_id).cloned()?;
        let subscription = inner.subscriptions.get_mut(&subscription_id)?;
        let SubscriptionState::Reactive(reactive) = &mut subscription.state else {
            return None;
        };

        if !matches!(reactive.lifecycle, ReactiveLifecycle::Active { .. }) {
            return None;
        }

        if suppress_if_equal == Some(payload) {
            return None;
        }

        reactive.in_flight_refreshes += 1;
        Some((subscription_id, reactive.sink.clone()))
    }

    async fn finish_refresh_delivery(&self, subscription_id: &str, send_failed: bool) {
        let mut inner = self.inner.lock().await;
        let Some((watch_id, should_detach, notify_idle, remove_now)) = ({
            let Some(subscription) = inner.subscriptions.get_mut(subscription_id) else {
                return;
            };
            let SubscriptionState::Reactive(reactive) = &mut subscription.state else {
                return;
            };

            reactive.in_flight_refreshes = reactive.in_flight_refreshes.saturating_sub(1);

            let mut should_detach = false;
            let watch_id = reactive.watch_id;
            if send_failed {
                should_detach = !reactive.detached;
                reactive.lifecycle = ReactiveLifecycle::Closing(ClosingReason::SinkFailure);
                reactive.detached = true;
            }

            let notify_idle = reactive.in_flight_refreshes == 0;
            let remove_now = notify_idle
                && matches!(
                    reactive.lifecycle,
                    ReactiveLifecycle::Closing(ClosingReason::SinkFailure)
                );

            Some((watch_id, should_detach, notify_idle, remove_now))
        }) else {
            return;
        };

        if should_detach {
            inner.watch_ids.remove(&watch_id);
            inner.deps.unregister(watch_id);
        }

        if notify_idle {
            if let Some(subscription) = inner.subscriptions.get(subscription_id) {
                if let SubscriptionState::Reactive(reactive) = &subscription.state {
                    reactive.idle_notify.notify_waiters();
                }
            }
        }

        if remove_now {
            remove_subscription(&mut inner, subscription_id);
        }
    }
}

impl<S> SubscriptionState<S> {
    fn watch_id(&self) -> Option<WatchId> {
        match self {
            Self::Reactive(reactive) => Some(reactive.watch_id),
            Self::NonReactive => None,
        }
    }
}

fn try_build_job<S>(subscription: &Subscription<S>, trigger_seq: u64) -> Option<RefreshJob> {
    let SubscriptionState::Reactive(reactive) = &subscription.state else {
        return None;
    };

    match reactive.lifecycle {
        ReactiveLifecycle::Active { ignore_through_seq } if trigger_seq > ignore_through_seq => {
            Some(RefreshJob {
                watch_id: reactive.watch_id,
                sql: reactive.sql.clone(),
                params: reactive.params.clone(),
            })
        }
        _ => None,
    }
}

fn try_build_targeted_job<S>(
    subscription: &Subscription<S>,
    changed_targets: &HashMap<DependencyTarget, u64>,
) -> Option<RefreshJob> {
    let SubscriptionState::Reactive(reactive) = &subscription.state else {
        return None;
    };
    let ReactiveLifecycle::Active { ignore_through_seq } = reactive.lifecycle else {
        return None;
    };
    let DependencyAnalysis::Reactive { targets } = &subscription.analysis else {
        return None;
    };
    targets
        .iter()
        .any(|target| {
            changed_targets
                .get(target)
                .is_some_and(|seq| *seq > ignore_through_seq)
        })
        .then(|| RefreshJob {
            watch_id: reactive.watch_id,
            sql: reactive.sql.clone(),
            params: reactive.params.clone(),
        })
}

fn remove_subscription<S>(inner: &mut Inner<S>, subscription_id: &str) -> bool {
    let Some(subscription) = inner.subscriptions.remove(subscription_id) else {
        return false;
    };

    if let SubscriptionState::Reactive(reactive) = subscription.state {
        if !reactive.detached {
            inner.watch_ids.remove(&reactive.watch_id);
            inner.deps.unregister(reactive.watch_id);
        }
    }

    true
}

enum UnregisterState {
    Done,
    Wait(Arc<tokio::sync::Notify>),
}

fn begin_unsubscribe<S>(inner: &mut Inner<S>, subscription_id: &str) -> Option<UnregisterState> {
    let (watch_id, should_detach, in_flight_refreshes, idle_notify) = {
        let subscription = inner.subscriptions.get_mut(subscription_id)?;
        let SubscriptionState::Reactive(reactive) = &mut subscription.state else {
            remove_subscription(inner, subscription_id);
            return Some(UnregisterState::Done);
        };

        reactive.lifecycle = ReactiveLifecycle::Closing(ClosingReason::Unsubscribe);
        let watch_id = reactive.watch_id;
        let should_detach = !reactive.detached;
        reactive.detached = true;
        (
            watch_id,
            should_detach,
            reactive.in_flight_refreshes,
            Arc::clone(&reactive.idle_notify),
        )
    };

    if should_detach {
        inner.watch_ids.remove(&watch_id);
        inner.deps.unregister(watch_id);
    }

    if in_flight_refreshes == 0 {
        remove_subscription(inner, subscription_id);
        Some(UnregisterState::Done)
    } else {
        Some(UnregisterState::Wait(idle_notify))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct TestSink;

    impl QueryEventSink for TestSink {
        fn send_result(&self, _rows: Vec<serde_json::Value>) -> std::result::Result<(), String> {
            Ok(())
        }

        fn send_error(&self, _error: String) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn activation_ignores_stale_broadcasts_and_enqueues_newer_ones() {
        let registry = Registry::<TestSink>::default();
        let registered = registry
            .register(
                "SELECT id FROM daily_notes".to_string(),
                vec![],
                TestSink,
                DependencyAnalysis::Reactive {
                    targets: HashSet::from([DependencyTarget::Table("daily_notes".to_string())]),
                },
            )
            .await;
        let watch_id = registered.reactive_watch_id.unwrap();

        assert!(registry.activate(watch_id, 11).await);

        let jobs = registry
            .collect_jobs(&HashMap::from([(
                DependencyTarget::Table("daily_notes".to_string()),
                11,
            )]))
            .await;

        assert!(jobs.is_empty());

        let jobs = registry
            .collect_jobs(&HashMap::from([(
                DependencyTarget::Table("daily_notes".to_string()),
                12,
            )]))
            .await;

        assert_eq!(jobs.len(), 1);
    }

    #[tokio::test]
    async fn non_reactive_registrations_report_reason_and_unregister_cleanly() {
        let registry = Registry::<TestSink>::default();
        let registered = registry
            .register(
                "SELECT 1".to_string(),
                vec![],
                TestSink,
                DependencyAnalysis::NonReactive {
                    reason: "query has no reactive dependencies".to_string(),
                },
            )
            .await;

        assert!(registered.reactive_watch_id.is_none());
        assert_eq!(
            registry
                .dependency_analysis(&registered.registration.id)
                .await,
            Some(DependencyAnalysis::NonReactive {
                reason: "query has no reactive dependencies".to_string(),
            })
        );

        assert!(registry.unregister(&registered.registration.id).await);
        assert!(
            registry
                .dependency_analysis(&registered.registration.id)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn collect_all_jobs_only_returns_active_subscriptions() {
        let registry = Registry::<TestSink>::default();
        let initializing = registry
            .register(
                "SELECT id FROM daily_notes".to_string(),
                vec![],
                TestSink,
                DependencyAnalysis::Reactive {
                    targets: HashSet::from([DependencyTarget::Table("daily_notes".to_string())]),
                },
            )
            .await;
        let active = registry
            .register(
                "SELECT id FROM daily_summaries".to_string(),
                vec![],
                TestSink,
                DependencyAnalysis::Reactive {
                    targets: HashSet::from([DependencyTarget::Table(
                        "daily_summaries".to_string(),
                    )]),
                },
            )
            .await;
        let active_watch_id = active.reactive_watch_id.unwrap();

        assert!(registry.activate(active_watch_id, 3).await);

        let jobs = registry.collect_all_jobs(4).await;

        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].watch_id, active_watch_id);
        assert_eq!(jobs[0].sql, "SELECT id FROM daily_summaries");
        assert!(jobs[0].params.is_empty());
        assert_ne!(initializing.reactive_watch_id, Some(active_watch_id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unregister_does_not_miss_idle_wakeup_when_refresh_finishes_concurrently() {
        let payload = QueryEventPayload::Result(vec![]);
        for _ in 0..500 {
            let registry = Registry::<TestSink>::default();
            let registered = registry
                .register(
                    "SELECT id FROM sessions".to_string(),
                    vec![],
                    TestSink,
                    DependencyAnalysis::Reactive {
                        targets: HashSet::from([DependencyTarget::Table("sessions".to_string())]),
                    },
                )
                .await;
            let watch_id = registered.reactive_watch_id.unwrap();
            assert!(registry.activate(watch_id, 0).await);
            let (subscription_id, _) = registry
                .begin_refresh_delivery(watch_id, None, &payload)
                .await
                .expect("in-flight refresh");

            let finish_registry = registry.clone();
            let finish_id = subscription_id.clone();
            let unregister_registry = registry.clone();
            let unregister_id = subscription_id.clone();

            let (removed, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let unregister_task =
                    tokio::spawn(
                        async move { unregister_registry.unregister(&unregister_id).await },
                    );
                let finish_task = tokio::spawn(async move {
                    finish_registry
                        .finish_refresh_delivery(&finish_id, false)
                        .await;
                });
                let (removed, finished) = tokio::join!(unregister_task, finish_task);
                (removed.unwrap(), finished.unwrap())
            })
            .await
            .expect("unregister must not hang when refresh finishes concurrently");

            assert!(removed);
            assert!(
                registry
                    .dependency_analysis(&subscription_id)
                    .await
                    .is_none()
            );
        }
    }
}
