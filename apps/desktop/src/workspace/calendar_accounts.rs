use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anlg_calendar::CalendarProviderType;
use chrono::{DateTime, NaiveDate, Utc};
use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use gpui::{Context, Task};
use serde_json::Value;

use super::{calendar_sidebar::Provider, mutations::failure};
use crate::{
    platform::permissions::{Permission, Status},
    product::{
        cloud::CloudServices,
        local::{
            LocalServices,
            calendar::{CalendarSyncIssue, ServerConnection, ServerConnections},
        },
    },
};

#[derive(Clone, Debug, PartialEq)]
pub struct Connection {
    pub provider: Provider,
    pub id: Arc<str>,
    pub account_identity: Option<Arc<str>>,
    pub reconnect_required: bool,
    pub error: Option<Arc<str>>,
}

pub fn connections(entries: &[Value]) -> Vec<Connection> {
    entries
        .iter()
        .filter_map(|entry| {
            let provider = match entry["integration_id"].as_str()? {
                "google-calendar" => Provider::Google,
                "outlook" => Provider::Outlook,
                _ => return None,
            };
            Some(Connection {
                provider,
                id: entry["connection_id"].as_str()?.into(),
                account_identity: entry["account_identity"]
                    .as_str()
                    .filter(|identity| !identity.is_empty())
                    .map(Into::into),
                reconnect_required: entry["status"] == "reconnect_required",
                error: entry["last_error_description"]
                    .as_str()
                    .filter(|error| !error.is_empty())
                    .map(Into::into),
            })
        })
        .collect()
}

pub fn connection_key(connections: &[Connection]) -> Vec<Arc<str>> {
    let mut key = connections
        .iter()
        .map(|connection| connection.id.clone())
        .collect::<Vec<_>>();
    key.sort();
    key
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Connect,
    Reconnect,
    Disconnect,
}

impl Flow {
    fn action(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Reconnect => "reconnect",
            Self::Disconnect => "disconnect",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleAccess {
    Authorized,
    Denied,
    NotDetermined,
}

pub trait CalendarAccounts: Send + Sync {
    fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>>;
    fn open(
        &self,
        provider: Provider,
        flow: Flow,
        connection: Option<Arc<str>>,
    ) -> BoxFuture<'static, Result<()>>;
    fn apple_access(&self) -> AppleAccess;
    fn request_apple(&self) -> BoxFuture<'static, Result<()>>;
    fn open_apple_settings(&self) -> Result<()>;
    fn disconnect_apple(&self) -> BoxFuture<'static, Result<()>>;
    fn sync(&self, range: Option<(DateTime<Utc>, DateTime<Utc>)>)
    -> BoxFuture<'static, Result<()>>;
    fn sync_issues(&self) -> BTreeMap<String, CalendarSyncIssue> {
        BTreeMap::new()
    }
}

pub struct HostCalendarAccounts {
    runtime: RuntimeHandle,
    local: Arc<LocalServices>,
    cloud: Option<CloudServices>,
    apple_disconnected: Arc<AtomicBool>,
}

impl HostCalendarAccounts {
    pub fn new(
        runtime: RuntimeHandle,
        local: Arc<LocalServices>,
        cloud: Option<CloudServices>,
    ) -> Self {
        Self {
            runtime,
            local,
            cloud,
            apple_disconnected: Arc::default(),
        }
    }
}

fn system_apple_access() -> AppleAccess {
    #[cfg(target_os = "macos")]
    {
        match anlg_apple_calendar::Handle::authorization_status() {
            anlg_apple_calendar::CalendarAuthStatus::Authorized => AppleAccess::Authorized,
            anlg_apple_calendar::CalendarAuthStatus::Denied => AppleAccess::Denied,
            anlg_apple_calendar::CalendarAuthStatus::NotDetermined => AppleAccess::NotDetermined,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        AppleAccess::NotDetermined
    }
}

impl CalendarAccounts for HostCalendarAccounts {
    fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>> {
        let cloud = self.cloud.clone();
        let runtime = self.runtime.clone();
        let calendar = self.local.calendar.clone();
        Box::pin(async move {
            let cloud = cloud.ok_or_else(|| failure("Cloud sign-in is not configured"))?;
            let (account_id, entries) = cloud.integration_connections_with_account().await?;
            let parsed = connections(&entries);
            let snapshot = ServerConnections {
                account_id: Some(account_id.to_string()),
                connections: parsed
                    .iter()
                    .filter_map(|conn| {
                        let provider = match conn.provider {
                            Provider::Google => CalendarProviderType::Google,
                            Provider::Outlook => CalendarProviderType::Outlook,
                            Provider::Apple => return None,
                        };
                        Some(ServerConnection {
                            provider,
                            connection_id: conn.id.to_string(),
                            account_identity: conn.account_identity.as_deref().map(str::to_owned),
                        })
                    })
                    .collect(),
            };
            let _ = calendar.record_connection_owners(&runtime, &snapshot).await;
            Ok(parsed)
        })
    }

    fn open(
        &self,
        provider: Provider,
        flow: Flow,
        connection: Option<Arc<str>>,
    ) -> BoxFuture<'static, Result<()>> {
        let cloud = self.cloud.clone();
        Box::pin(async move {
            let integration = match provider {
                Provider::Google => "google-calendar",
                Provider::Outlook => "outlook",
                Provider::Apple => return Err(ServiceError::Conflict),
            };
            cloud
                .ok_or_else(|| failure("Cloud sign-in is not configured"))?
                .open_integration(
                    integration.into(),
                    flow.action(),
                    connection.map(|id| id.to_string()),
                    Some("calendar"),
                )
                .await
        })
    }

    fn apple_access(&self) -> AppleAccess {
        if self.apple_disconnected.load(Ordering::Acquire) {
            AppleAccess::NotDetermined
        } else {
            system_apple_access()
        }
    }

    fn request_apple(&self) -> BoxFuture<'static, Result<()>> {
        self.apple_disconnected.store(false, Ordering::Release);
        let permissions = self.local.permissions.clone();
        let job = self.runtime.service(move |_| async move {
            let status =
                tokio::task::spawn_blocking(move || permissions.request(Permission::Calendar))
                    .await
                    .map_err(failure)?;
            match status {
                Status::Denied(error) => Err(failure(error)),
                _ => Ok(()),
            }
        });
        Box::pin(async move { job?.receive().await })
    }

    fn open_apple_settings(&self) -> Result<()> {
        self.local.permissions.open_settings(Permission::Calendar)
    }

    fn disconnect_apple(&self) -> BoxFuture<'static, Result<()>> {
        self.apple_disconnected.store(true, Ordering::Release);
        self.local
            .calendar
            .set_sync_issue(CalendarProviderType::Apple, "apple", None);
        let job = self.runtime.submit(|services| async move {
            services
                .executor
                .execute_transaction(vec![
                    anlg_db_execute::TransactionStatement {
                        sql: "UPDATE events SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE calendar_id IN (SELECT id FROM calendars WHERE provider='apple') AND deleted_at IS NULL".into(),
                        params: vec![],
                        expected_rows_affected: None,
                    },
                    anlg_db_execute::TransactionStatement {
                        sql: "UPDATE calendars SET enabled=0,deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE provider='apple' AND deleted_at IS NULL".into(),
                        params: vec![],
                        expected_rows_affected: None,
                    },
                ])
                .await
                .map_err(failure)?;
            Ok(())
        });
        Box::pin(async move { job?.receive().await })
    }

    fn sync(
        &self,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> BoxFuture<'static, Result<()>> {
        let calendar = self.local.calendar.clone();
        let runtime = self.runtime.clone();
        let cloud = self.cloud.is_some();
        let apple = !self.apple_disconnected.load(Ordering::Acquire)
            && system_apple_access() == AppleAccess::Authorized;
        let job =
            self.runtime.service(move |services| async move {
                let cancel = services.shutdown_requested;
                let mut accounts = Vec::new();
                if apple {
                    accounts.push((CalendarProviderType::Apple, "apple".to_owned(), None));
                }
                if cloud && let Ok(snapshot) = calendar.server_connections(cancel.clone()).await {
                    let (ready, deferred) = calendar
                        .retire_missing_and_filter_connections(&runtime, &snapshot)
                        .await?;
                    for (provider, error) in deferred {
                        tracing::warn!(
                            ?provider,
                            %error,
                            "deferring calendar discovery until connection retirement succeeds"
                        );
                    }
                    accounts.extend(ready.into_iter().map(|entry| {
                        (entry.provider, entry.connection_id, entry.account_identity)
                    }));
                }
                calendar
                    .sync_accounts_with_identities(&runtime, accounts, range, cancel)
                    .await
            });
        Box::pin(async move { job?.receive().await })
    }

    fn sync_issues(&self) -> BTreeMap<String, CalendarSyncIssue> {
        self.local.calendar.sync_issues()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyncStatus {
    #[default]
    Idle,
    Scheduled,
    Syncing,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Accounts {
    #[default]
    Loading,
    Ready(Arc<[Connection]>),
    Failed,
}

const DEBOUNCE: Duration = Duration::from_secs(5);
const POLL_EVERY: Duration = Duration::from_millis(1500);
const POLL_FOR: Duration = Duration::from_secs(45);
const RANGE_STALE: Duration = Duration::from_secs(60);

type Days = (NaiveDate, NaiveDate);

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Scheduled(Task<()>),
    Syncing(Option<Task<()>>, Option<Days>),
}

enum Step {
    Debounce(Option<Task<()>>),
    Start(Option<Days>),
    Finish,
}

#[derive(Default)]
pub struct CalendarSync {
    services: Option<Arc<dyn CalendarAccounts>>,
    phase: Phase,
    pub accounts: Accounts,
    poll: Option<Task<()>>,
    ranges: HashMap<Days, Instant>,
}

impl CalendarSync {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn services(&self) -> Option<Arc<dyn CalendarAccounts>> {
        self.services.clone()
    }

    pub fn set_services(
        &mut self,
        services: Option<Arc<dyn CalendarAccounts>>,
        cx: &mut Context<Self>,
    ) {
        self.services = services;
        self.accounts = Accounts::Loading;
        self.ranges.clear();
        cx.notify();
    }

    pub fn status(&self) -> SyncStatus {
        match self.phase {
            Phase::Idle => SyncStatus::Idle,
            Phase::Scheduled(_) => SyncStatus::Scheduled,
            Phase::Syncing(..) => SyncStatus::Syncing,
        }
    }

    fn advance(&mut self, step: Step, cx: &mut Context<Self>) -> bool {
        use Phase::{Idle, Scheduled, Syncing};
        let (next, changed, queued) = match (std::mem::take(&mut self.phase), step) {
            (Syncing(d, q), Step::Debounce(t)) => (Syncing(t, q), d.is_some(), None),
            (Syncing(d, q), Step::Start(days)) => (Syncing(d, days.or(q)), false, None),
            (Syncing(d, q), Step::Finish) => (d.map_or(Idle, Scheduled), true, q),
            (p, Step::Debounce(t)) => (t.map_or(Idle, Scheduled), matches!(p, Scheduled(_)), None),
            (Scheduled(t), Step::Start(_)) => (Syncing(Some(t), None), true, None),
            (_, Step::Start(_)) => (Syncing(None, None), true, None),
            (p, Step::Finish) => (p, false, None),
        };
        self.phase = next;
        if queued.is_some() {
            self.run(queued, cx);
        }
        changed
    }

    pub fn sync_issues(&self) -> BTreeMap<String, CalendarSyncIssue> {
        self.services
            .as_ref()
            .map(|services| services.sync_issues())
            .unwrap_or_default()
    }

    pub fn schedule(&mut self, cx: &mut Context<Self>) {
        self.ranges.clear();
        self.run(None, cx);
    }

    pub fn sync_range(&mut self, from: NaiveDate, to: NaiveDate, cx: &mut Context<Self>) {
        self.run(Some((from, to)), cx);
    }

    fn run(&mut self, days: Option<Days>, cx: &mut Context<Self>) {
        let fresh = days
            .and_then(|days| self.ranges.get(&days))
            .is_some_and(|synced| synced.elapsed() < RANGE_STALE);
        let Some(services) = self.services.clone().filter(|_| !fresh) else {
            return;
        };
        if !self.advance(Step::Start(days), cx) {
            return;
        }
        cx.notify();
        let midnight = |day: NaiveDate| day.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc();
        let job = services.sync(days.map(|(from, to)| {
            self.ranges.insert((from, to), Instant::now());
            let start = midnight(from - chrono::Days::new(1));
            let end = midnight(to + chrono::Days::new(2));
            (start, end)
        }));
        cx.spawn(async move |this, cx| {
            let _ = job.await;
            let _ = this.update(cx, |this, cx| {
                cx.notify();
                this.advance(Step::Finish, cx);
            });
        })
        .detach();
    }

    pub fn schedule_debounced(&mut self, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.advance(Step::Debounce(None), cx);
                this.schedule(cx);
            });
        });
        self.advance(Step::Debounce(Some(task)), cx);
        cx.notify();
    }

    pub fn cancel_debounced(&mut self, cx: &mut Context<Self>) {
        if self.advance(Step::Debounce(None), cx) {
            cx.notify();
        }
    }

    pub fn refresh_accounts(&mut self, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let job = services.connections();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.replace_accounts(result, cx));
        })
        .detach();
    }

    fn replace_accounts(&mut self, result: Result<Vec<Connection>>, cx: &mut Context<Self>) {
        let next = match result {
            Ok(connections) => Accounts::Ready(connections.into()),
            Err(_) => Accounts::Failed,
        };
        if let (Accounts::Ready(before), Accounts::Ready(after)) = (&self.accounts, &next)
            && connection_key(before) != connection_key(after)
        {
            self.schedule(cx);
        }
        if self.accounts != next {
            self.accounts = next;
            cx.notify();
        }
    }

    pub fn watch_for_new_connection(&mut self, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let start = match &self.accounts {
            Accounts::Ready(connections) => Some(connection_key(connections)),
            _ => None,
        };
        let until = Instant::now() + POLL_FOR;
        self.poll = Some(cx.spawn(async move |this, cx| {
            while Instant::now() < until {
                cx.background_executor().timer(POLL_EVERY).await;
                let result = services.connections().await;
                let changed = result
                    .as_ref()
                    .is_ok_and(|connections| Some(connection_key(connections)) != start);
                if this
                    .update(cx, |this, cx| this.replace_accounts(result, cx))
                    .is_err()
                    || changed
                {
                    break;
                }
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use gpui::AppContext;
    use serde_json::json;

    use super::*;

    #[test]
    fn calendar_accounts_keep_only_calendar_integrations_and_their_status() {
        let parsed = connections(&[
            json!({"integration_id":"google-calendar","connection_id":"g1","account_identity":"me@example.com","status":"reconnect_required","last_error_description":"Token expired"}),
            json!({"integration_id":"outlook","connection_id":"o1","status":"ok","last_error_description":""}),
            json!({"integration_id":"slack","connection_id":"s1"}),
            json!({"integration_id":"google-calendar"}),
        ]);
        assert_eq!(
            parsed,
            [
                Connection {
                    provider: Provider::Google,
                    id: "g1".into(),
                    account_identity: Some("me@example.com".into()),
                    reconnect_required: true,
                    error: Some("Token expired".into()),
                },
                Connection {
                    provider: Provider::Outlook,
                    id: "o1".into(),
                    account_identity: None,
                    reconnect_required: false,
                    error: None,
                },
            ]
        );
        assert_eq!(
            connection_key(&parsed),
            connection_key(&[parsed[1].clone(), parsed[0].clone()])
        );
    }

    type Range = Option<(DateTime<Utc>, DateTime<Utc>)>;

    #[derive(Default)]
    struct Gated(std::sync::Mutex<Vec<(Range, futures::channel::oneshot::Sender<()>)>>);

    impl Gated {
        fn finish(&self, index: usize) -> Range {
            let (range, done) = self.0.lock().unwrap().remove(index);
            done.send(()).unwrap();
            range
        }
    }

    impl CalendarAccounts for Gated {
        fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn open(
            &self,
            _: Provider,
            _: Flow,
            _: Option<Arc<str>>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn apple_access(&self) -> AppleAccess {
            AppleAccess::NotDetermined
        }
        fn request_apple(&self) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open_apple_settings(&self) -> Result<()> {
            Ok(())
        }
        fn disconnect_apple(&self) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn sync(&self, range: Range) -> BoxFuture<'static, Result<()>> {
            let (done, finished) = futures::channel::oneshot::channel();
            self.0.lock().unwrap().push((range, done));
            Box::pin(async move {
                let _ = finished.await;
                Ok(())
            })
        }
    }

    #[gpui::test]
    fn a_range_requested_mid_sync_runs_next_and_a_pending_debounce_outlives_both(
        cx: &mut gpui::TestAppContext,
    ) {
        let accounts = Arc::new(Gated::default());
        let sync = cx.new(|_| CalendarSync::new());
        sync.update(cx, |sync, cx| sync.set_services(Some(accounts.clone()), cx));
        let status = |cx: &mut gpui::TestAppContext| sync.read_with(cx, |sync, _| sync.status());
        let day = |d| NaiveDate::from_ymd_opt(2026, 3, d).unwrap();
        let midnight = |d| Some(day(d).and_hms_opt(0, 0, 0).unwrap().and_utc());
        assert_eq!(status(cx), SyncStatus::Idle);

        sync.update(cx, |sync, cx| sync.schedule_debounced(cx));
        cx.executor()
            .advance_clock(DEBOUNCE - Duration::from_millis(1));
        assert_eq!(status(cx), SyncStatus::Scheduled);
        assert!(accounts.0.lock().unwrap().is_empty());

        sync.update(cx, |sync, cx| {
            sync.sync_range(day(2), day(8), cx);
            sync.sync_range(day(9), day(15), cx);
            sync.sync_range(day(16), day(22), cx);
        });
        assert_eq!(status(cx), SyncStatus::Syncing);
        assert_eq!(accounts.0.lock().unwrap().len(), 1);

        let first = accounts.finish(0);
        cx.run_until_parked();
        assert_eq!(first.map(|range| Some(range.0)), Some(midnight(1)));
        assert_eq!(status(cx), SyncStatus::Syncing);
        let queued = accounts.finish(0);
        cx.run_until_parked();
        assert_eq!(
            queued.map(|range| (Some(range.0), Some(range.1))),
            Some((midnight(15), midnight(24)))
        );
        assert_eq!(status(cx), SyncStatus::Scheduled);

        cx.executor().advance_clock(Duration::from_millis(1));
        assert_eq!(status(cx), SyncStatus::Syncing);
        assert_eq!(accounts.finish(0), None);
        cx.run_until_parked();
        assert_eq!(status(cx), SyncStatus::Idle);

        sync.update(cx, |sync, cx| {
            sync.schedule_debounced(cx);
            sync.cancel_debounced(cx);
        });
        cx.executor().advance_clock(DEBOUNCE);
        assert_eq!(status(cx), SyncStatus::Idle);
        assert!(accounts.0.lock().unwrap().is_empty());
    }
}
