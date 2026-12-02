use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use anlg_calendar::{CalendarEvent, CalendarListItem, CalendarProviderType, EventFilter};
use anlg_calendar_interface::{AttendeeRole, EventStatus};
use anlg_db_execute::TransactionStatement as DbStatement;
use chrono::{DateTime, Utc};
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use uuid::Uuid;

use super::failure;
use crate::product::services::Scope;

pub struct AccessToken(String);

impl AccessToken {
    pub fn new(value: String) -> Self {
        Self(value)
    }
}

pub trait CalendarAuth: Send + Sync {
    fn token(&self, cancel: CancellationToken) -> BoxFuture<'static, Result<AccessToken>>;
    fn connect(
        &self,
        provider: CalendarProviderType,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<()>>;
    fn disconnect(
        &self,
        provider: CalendarProviderType,
        connection: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<()>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarSyncIssue {
    OutlookMailboxUnavailable,
    ReconnectRequired,
    SyncFailed,
}

impl CalendarSyncIssue {
    pub fn from_error(error: &ServiceError) -> Self {
        match error {
            ServiceError::Failed(message) if message.as_ref() == "outlook_mailbox_unavailable" => {
                Self::OutlookMailboxUnavailable
            }
            ServiceError::Failed(message) if message.as_ref() == "reconnect_required" => {
                Self::ReconnectRequired
            }
            _ => Self::SyncFailed,
        }
    }

    pub fn merge(current: Option<Self>, next: Option<Self>) -> Option<Self> {
        match (current, next) {
            (None, next) => next,
            (Some(Self::SyncFailed), Some(next)) => Some(next),
            (Some(current), _) => Some(current),
        }
    }

    pub fn message(self) -> &'static str {
        let locale = crate::i18n::active_locale();
        match self {
            Self::OutlookMailboxUnavailable => crate::i18n::t_static(
                locale,
                "This Outlook account needs an active cloud mailbox. Ask your Microsoft 365 administrator to enable Exchange Online, or connect another account.",
            ),
            Self::ReconnectRequired => {
                crate::i18n::t_static(locale, "Reconnect your calendar account to resume syncing.")
            }
            Self::SyncFailed => crate::i18n::t_static(
                locale,
                "Some calendars could not sync. Refresh to try again.",
            ),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SyncAccountsOutcome {
    synced_any: bool,
    first_issue: Option<CalendarSyncIssue>,
}

#[derive(Clone, Debug, Default)]
struct ConnectionSyncIssues {
    discovery: Option<CalendarSyncIssue>,
    calendars: BTreeMap<String, CalendarSyncIssue>,
}

impl ConnectionSyncIssues {
    fn effective(&self) -> Option<CalendarSyncIssue> {
        self.calendars
            .values()
            .copied()
            .fold(self.discovery, |acc, issue| {
                CalendarSyncIssue::merge(acc, Some(issue))
            })
    }

    fn is_empty(&self) -> bool {
        self.discovery.is_none() && self.calendars.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConnection {
    pub provider: CalendarProviderType,
    pub connection_id: String,
    pub account_identity: Option<String>,
}

#[derive(Clone, Debug)]
struct RetiredCalendar {
    tracking_id_calendar: String,
    source: String,
    enabled: bool,
}

#[derive(Clone, Debug)]
struct RetiredConnection {
    provider: CalendarProviderType,
    account_identity: Option<String>,
    calendars: Vec<RetiredCalendar>,
}

#[derive(Clone)]
pub struct CalendarService {
    pub api_base: Arc<str>,
    pub auth: Arc<dyn CalendarAuth>,
    page: Arc<Mutex<(Scope, usize)>>,
    sync_issues: Arc<Mutex<BTreeMap<String, ConnectionSyncIssues>>>,
    retired_connections: Arc<Mutex<BTreeMap<String, RetiredConnection>>>,
    connection_identities: Arc<Mutex<BTreeMap<String, String>>>,
}

impl CalendarService {
    pub fn connection_key(provider: CalendarProviderType, connection: &str) -> String {
        format!("{}:{connection}", super::provider_id(provider))
    }

    pub fn set_sync_issue(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        issue: Option<CalendarSyncIssue>,
    ) {
        let mut issues = self
            .sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = Self::connection_key(provider, connection);
        match issue {
            Some(issue) => {
                issues.entry(key).or_default().discovery = Some(issue);
            }
            None => {
                issues.remove(&key);
            }
        }
    }

    pub fn set_discovery_issue(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        issue: Option<CalendarSyncIssue>,
    ) {
        let mut issues = self
            .sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = Self::connection_key(provider, connection);
        match issue {
            Some(issue) => {
                issues.entry(key).or_default().discovery = Some(issue);
            }
            None => {
                if let Some(entry) = issues.get_mut(&key) {
                    entry.discovery = None;
                    if entry.is_empty() {
                        issues.remove(&key);
                    }
                }
            }
        }
    }

    pub fn set_calendar_issue(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        calendar_id: &str,
        issue: Option<CalendarSyncIssue>,
    ) {
        let mut issues = self
            .sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = Self::connection_key(provider, connection);
        match issue {
            Some(issue) => {
                issues
                    .entry(key)
                    .or_default()
                    .calendars
                    .insert(calendar_id.to_owned(), issue);
            }
            None => {
                if let Some(entry) = issues.get_mut(&key) {
                    entry.calendars.remove(calendar_id);
                    if entry.is_empty() {
                        issues.remove(&key);
                    }
                }
            }
        }
    }

    pub fn prune_calendar_issues(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        enabled_ids: &[String],
    ) {
        let mut issues = self
            .sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = Self::connection_key(provider, connection);
        if let Some(entry) = issues.get_mut(&key) {
            let active: BTreeSet<&str> = enabled_ids.iter().map(String::as_str).collect();
            entry
                .calendars
                .retain(|calendar_id, _| active.contains(calendar_id.as_str()));
            if entry.is_empty() {
                issues.remove(&key);
            }
        }
    }

    pub fn record_discovery_success(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        calendars: &[Value],
    ) {
        self.set_discovery_issue(provider, connection, None);
        let enabled_ids: Vec<String> = calendars
            .iter()
            .filter(|calendar| calendar["enabled"].as_bool().unwrap_or(false))
            .filter_map(|calendar| calendar["id"].as_str().map(str::to_owned))
            .collect();
        self.prune_calendar_issues(provider, connection, &enabled_ids);
    }

    pub fn sync_issue(
        &self,
        provider: CalendarProviderType,
        connection: &str,
    ) -> Option<CalendarSyncIssue> {
        let issues = self
            .sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        issues
            .get(&Self::connection_key(provider, connection))
            .and_then(ConnectionSyncIssues::effective)
    }

    pub fn sync_issues(&self) -> BTreeMap<String, CalendarSyncIssue> {
        self.sync_issues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .filter_map(|(key, entry)| entry.effective().map(|issue| (key.clone(), issue)))
            .collect()
    }

    async fn enabled_calendar_ids(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        connection: String,
    ) -> Result<Vec<String>> {
        let provider = super::provider_id(provider);
        runtime
            .submit(move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT id FROM calendars WHERE provider=? AND connection_id=? AND enabled=1 AND deleted_at IS NULL ORDER BY id".into(),
                        vec![json!(provider), json!(connection)],
                    )
                    .await
                    .map_err(failure)?;
                Ok(rows
                    .into_iter()
                    .filter_map(|row| row["id"].as_str().map(str::to_owned))
                    .collect())
            })?
            .receive()
            .await
    }

    /// Discovers calendars and refreshes enabled calendars across `accounts`, keeping healthy
    /// accounts and calendars syncing when an individual read fails and preserving cached events
    /// for failed reads.
    pub async fn sync_accounts(
        &self,
        runtime: &RuntimeHandle,
        accounts: Vec<(CalendarProviderType, String)>,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let accounts = accounts
            .into_iter()
            .map(|(provider, connection)| (provider, connection, None))
            .collect();
        self.sync_accounts_report(runtime, accounts, range, cancel)
            .await
            .map(|_| ())
    }

    pub async fn sync_accounts_with_identities(
        &self,
        runtime: &RuntimeHandle,
        accounts: Vec<(CalendarProviderType, String, Option<String>)>,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.sync_accounts_report(runtime, accounts, range, cancel)
            .await
            .map(|_| ())
    }

    async fn sync_accounts_report(
        &self,
        runtime: &RuntimeHandle,
        accounts: Vec<(CalendarProviderType, String, Option<String>)>,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        cancel: CancellationToken,
    ) -> Result<SyncAccountsOutcome> {
        let mut outcome = SyncAccountsOutcome::default();
        for (provider, connection, account_identity) in accounts {
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            let (discovered_ok, mut discovery_issue) = match self
                .discover_with_identity(
                    runtime,
                    provider,
                    connection.clone(),
                    account_identity,
                    cancel.clone(),
                )
                .await
            {
                Ok(_) => (true, None),
                Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                Err(error) => (false, Some(CalendarSyncIssue::from_error(&error))),
            };
            let (enabled_ok, enabled_ids) = match self
                .enabled_calendar_ids(runtime, provider, connection.clone())
                .await
            {
                Ok(ids) => {
                    self.prune_calendar_issues(provider, &connection, &ids);
                    (true, ids)
                }
                Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                Err(error) => {
                    discovery_issue = CalendarSyncIssue::merge(
                        discovery_issue,
                        Some(CalendarSyncIssue::from_error(&error)),
                    );
                    (false, Vec::new())
                }
            };
            self.set_discovery_issue(provider, &connection, discovery_issue);
            if outcome.first_issue.is_none() {
                outcome.first_issue = discovery_issue;
            }
            if discovered_ok && enabled_ok && enabled_ids.is_empty() {
                outcome.synced_any = true;
            }
            for id in enabled_ids {
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                match self
                    .refresh(runtime, id.clone(), range, cancel.clone())
                    .await
                {
                    Ok(()) => {
                        self.set_calendar_issue(provider, &connection, &id, None);
                        outcome.synced_any = true;
                    }
                    Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                    Err(error) => {
                        let issue = CalendarSyncIssue::from_error(&error);
                        self.set_calendar_issue(provider, &connection, &id, Some(issue));
                        if outcome.first_issue.is_none() {
                            outcome.first_issue = Some(issue);
                        }
                    }
                }
            }
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
        }
        Ok(outcome)
    }

    pub async fn retire_disconnected_connection(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        connection: String,
    ) -> Result<()> {
        let key = Self::connection_key(provider, &connection);
        self.set_sync_issue(provider, &connection, None);
        self.retired_connections
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&key);
        self.connection_identities
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&key);
        let name = super::provider_id(provider);
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute_transaction(vec![
                        DbStatement {
                            sql: "UPDATE events SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE calendar_id IN (SELECT id FROM calendars WHERE provider=? AND connection_id=?) AND deleted_at IS NULL".into(),
                            params: vec![json!(name), json!(connection)],
                            expected_rows_affected: None,
                        },
                        DbStatement {
                            sql: "UPDATE calendars SET enabled=0,deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE provider=? AND connection_id=?".into(),
                            params: vec![json!(name), json!(connection)],
                            expected_rows_affected: None,
                        },
                    ])
                    .await
                    .map_err(failure)?;
                Ok(())
            })?
            .receive()
            .await
    }

    /// Reconciles local calendars for `provider` against an authoritative server connection list,
    /// retiring only connections missing from `active_connection_ids` and snapshotting their
    /// calendar selections so a verified same-mailbox replacement can preserve them.
    pub async fn retire_missing_connections(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        active_connection_ids: &[String],
    ) -> Result<()> {
        if provider == CalendarProviderType::Apple {
            return Ok(());
        }
        let active: BTreeSet<String> = active_connection_ids.iter().cloned().collect();
        let provider_name = super::provider_id(provider);
        let this = self.clone();
        runtime
            .submit(move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT connection_id, tracking_id_calendar, source, enabled FROM calendars WHERE provider=? AND connection_id<>'' AND deleted_at IS NULL ORDER BY connection_id, id".into(),
                        vec![json!(provider_name)],
                    )
                    .await
                    .map_err(failure)?;
                let mut missing = BTreeMap::<String, Vec<RetiredCalendar>>::new();
                for row in rows {
                    let Some(conn_id) = row["connection_id"].as_str() else {
                        continue;
                    };
                    if active.contains(conn_id) {
                        continue;
                    }
                    missing
                        .entry(conn_id.to_owned())
                        .or_default()
                        .push(RetiredCalendar {
                            tracking_id_calendar: row["tracking_id_calendar"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            source: row["source"].as_str().unwrap_or_default().to_owned(),
                            enabled: row["enabled"].as_i64() == Some(1),
                        });
                }
                if missing.is_empty() {
                    return Ok(());
                }
                let mut statements = Vec::with_capacity(missing.len() * 2);
                for conn_id in missing.keys() {
                    statements.push(DbStatement {
                        sql: "UPDATE events SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE calendar_id IN (SELECT id FROM calendars WHERE provider=? AND connection_id=?) AND deleted_at IS NULL".into(),
                        params: vec![json!(provider_name), json!(conn_id)],
                        expected_rows_affected: None,
                    });
                    statements.push(DbStatement {
                        sql: "UPDATE calendars SET enabled=0,deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE provider=? AND connection_id=? AND deleted_at IS NULL".into(),
                        params: vec![json!(provider_name), json!(conn_id)],
                        expected_rows_affected: None,
                    });
                }
                services
                    .executor
                    .execute_transaction(statements)
                    .await
                    .map_err(failure)?;
                for (conn_id, calendars) in missing {
                    let key = Self::connection_key(provider, &conn_id);
                    this.set_sync_issue(provider, &conn_id, None);
                    let account_identity = this
                        .connection_identities
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(&key);
                    this.retired_connections
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .insert(
                            key,
                            RetiredConnection {
                                provider,
                                account_identity,
                                calendars,
                            },
                        );
                }
                Ok(())
            })?
            .receive()
            .await
    }

    pub async fn reconcile(
        &self,
        runtime: &RuntimeHandle,
        callback: desktop_runtime::deeplink::IntegrationCallback,
        cancel: CancellationToken,
    ) -> Result<()> {
        if callback.status != "success" {
            return Err(failure("Calendar connection was not completed"));
        }
        let provider = match callback.integration_id.as_str() {
            "google-calendar" => CalendarProviderType::Google,
            "outlook" => CalendarProviderType::Outlook,
            _ => return Ok(()),
        };
        if let Some(connection) = callback.disconnected_connection_id {
            self.retire_disconnected_connection(runtime, provider, connection)
                .await?;
        } else {
            let accounts: Vec<(CalendarProviderType, String, Option<String>)> = self
                .server_connections(cancel.clone())
                .await?
                .into_iter()
                .filter(|entry| entry.provider == provider)
                .map(|entry| (entry.provider, entry.connection_id, entry.account_identity))
                .collect();
            let active_ids: Vec<String> = accounts.iter().map(|(_, id, _)| id.clone()).collect();
            self.retire_missing_connections(runtime, provider, &active_ids)
                .await?;
            let outcome = self
                .sync_accounts_report(runtime, accounts.clone(), None, cancel)
                .await?;
            if !accounts.is_empty()
                && !outcome.synced_any
                && let Some(issue) = outcome.first_issue
            {
                return Err(failure(issue.message()));
            }
        }
        Ok(())
    }
    pub fn new(api_base: Arc<str>, auth: Arc<dyn CalendarAuth>) -> Self {
        Self {
            api_base,
            auth,
            page: Arc::new(Mutex::new((Scope::default(), 0))),
            sync_issues: Arc::new(Mutex::new(BTreeMap::new())),
            retired_connections: Arc::new(Mutex::new(BTreeMap::new())),
            connection_identities: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn page(&self, scope: &Scope) -> Result<usize> {
        let mut state = self.page.lock().map_err(|_| ServiceError::Closed)?;
        if &state.0 != scope {
            *state = (scope.clone(), 0);
        }
        Ok(state.1)
    }

    pub fn set_page(&self, scope: Scope, offset: usize) -> Result<()> {
        *self.page.lock().map_err(|_| ServiceError::Closed)? = (scope, offset);
        Ok(())
    }

    fn find_verified_retired_match(
        &self,
        provider: CalendarProviderType,
        new_identity: Option<&str>,
        new_calendars: &[CalendarListItem],
    ) -> Option<(String, BTreeSet<String>)> {
        let retired = self
            .retired_connections
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut matches = retired
            .iter()
            .filter(|(_, entry)| same_mailbox(provider, entry, new_identity, new_calendars));
        let (key, matched) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let enabled = matched
            .calendars
            .iter()
            .filter(|cal| cal.enabled)
            .map(|cal| cal.tracking_id_calendar.clone())
            .collect();
        Some((key.clone(), enabled))
    }

    pub async fn discover(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        connection: String,
        cancel: CancellationToken,
    ) -> Result<Vec<Value>> {
        self.discover_with_identity(runtime, provider, connection, None, cancel)
            .await
    }

    pub async fn discover_with_identity(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        connection: String,
        account_identity: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Vec<Value>> {
        let calendars = self
            .calendars(provider, &connection, cancel.clone())
            .await?;
        let this = self.clone();
        runtime.submit(move |services| async move {
            let provider_name = super::provider_id(provider);
            let existing_live = services
                .executor
                .execute(
                    "SELECT 1 FROM calendars WHERE provider=? AND connection_id=? AND deleted_at IS NULL LIMIT 1".into(),
                    vec![json!(provider_name), json!(connection)],
                )
                .await
                .map_err(failure)?;
            let inherited = if existing_live.is_empty() && provider != CalendarProviderType::Apple {
                this.find_verified_retired_match(provider, account_identity.as_deref(), &calendars)
            } else {
                None
            };
            let mut rows = Vec::new();
            let mut statements = Vec::new();
            let ids = serde_json::to_string(&calendars.iter().map(|calendar| &calendar.id).collect::<Vec<_>>()).map_err(failure)?;
            statements.push(DbStatement{expected_rows_affected:None,sql:"UPDATE calendars SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE provider=? AND connection_id=? AND deleted_at IS NULL AND tracking_id_calendar NOT IN (SELECT value FROM json_each(?))".into(),params:vec![json!(provider_name),json!(connection),json!(ids)]});
            statements.push(DbStatement{expected_rows_affected:None,sql:"UPDATE events SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE calendar_id IN (SELECT id FROM calendars WHERE provider=? AND connection_id=? AND deleted_at IS NOT NULL) AND deleted_at IS NULL".into(),params:vec![json!(provider_name),json!(connection)]});
            for calendar in calendars {
                if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
                let existing=services.executor.execute("SELECT * FROM calendars WHERE provider=? AND connection_id=? AND tracking_id_calendar=?".into(),vec![json!(provider_name),json!(connection),json!(calendar.id)]).await.map_err(failure)?;
                if existing.len()>1 {return Err(ServiceError::Conflict);}
                let id=existing.first().and_then(|row|row["id"].as_str()).map(str::to_owned).unwrap_or_else(||Uuid::new_v4().to_string());
                let enabled=existing.first().is_some_and(|row|row["deleted_at"].is_null() && row["enabled"].as_i64()==Some(1))
                    || inherited.as_ref().is_some_and(|(_, enabled_ids)| enabled_ids.contains(&calendar.id));
                statements.push(DbStatement {expected_rows_affected:None,sql:"INSERT INTO calendars (id,tracking_id_calendar,name,enabled,provider,source,color,connection_id) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,source=excluded.source,color=excluded.color,enabled=excluded.enabled,deleted_at=NULL,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')".into(),params:vec![json!(id),json!(calendar.id),json!(calendar.title),json!(enabled as i64),json!(provider_name),json!(calendar.source.unwrap_or_default()),json!(calendar.color.unwrap_or_else(||"#888".into())),json!(connection)]});
                rows.push(json!({"id":id,"name":calendar.title,"enabled":enabled,"provider":provider_name,"connection":connection}));
            }
            if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
            services.executor.execute_transaction(statements).await.map_err(failure)?;
            if let Some((retired_key, _)) = inherited {
                this.retired_connections
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&retired_key);
            }
            Ok(rows)
        })?.receive().await
    }

    pub async fn toggle(
        &self,
        runtime: &RuntimeHandle,
        id: String,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.apply_selection(runtime, id, None, None, cancel).await
    }

    /// Refetches the calendar's events in `range`, or a week back and a month ahead.
    pub async fn refresh(
        &self,
        runtime: &RuntimeHandle,
        id: String,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.apply_selection(runtime, id, Some(true), range, cancel)
            .await
    }

    async fn apply_selection(
        &self,
        runtime: &RuntimeHandle,
        id: String,
        desired: Option<bool>,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let lookup = id.clone();
        let row = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "SELECT * FROM calendars WHERE id=? AND deleted_at IS NULL".into(),
                        vec![json!(lookup)],
                    )
                    .await
                    .map_err(failure)?
                    .into_iter()
                    .next()
                    .ok_or(ServiceError::Conflict)
            })?
            .receive()
            .await?;
        let previous = row["enabled"].as_i64() == Some(1);
        if desired.is_some() && !previous {
            return Err(ServiceError::Conflict);
        }
        let enabled = desired.unwrap_or(!previous);
        let provider = super::parse_provider(row["provider"].as_str().unwrap_or(""))?;
        let (from, to) = range.unwrap_or_else(|| {
            let from = Utc::now() - chrono::Duration::days(7);
            (from, from + chrono::Duration::days(37))
        });
        let events = if enabled {
            self.events(
                provider,
                row["connection_id"].as_str().unwrap_or(""),
                EventFilter {
                    from,
                    to,
                    calendar_tracking_id: row["tracking_id_calendar"]
                        .as_str()
                        .ok_or(ServiceError::Conflict)?
                        .into(),
                },
                cancel.clone(),
            )
            .await?
        } else {
            Vec::new()
        };
        // Shipping's `fetchIncomingEvents`: declined events are not kept, and the attendance
        // observed now gates automatic recording.
        let observed = chrono::Utc::now();
        let events: Vec<_> = events
            .into_iter()
            .filter(|event| {
                event
                    .attendance
                    .as_ref()
                    .map(|attendance| attendance.self_status)
                    != Some(anlg_calendar_interface::SelfAttendanceStatus::Declined)
            })
            .collect();
        runtime.submit(move |services| async move {
            let now=chrono::Utc::now().to_rfc3339();
            let mut statements=vec![DbStatement {expected_rows_affected:Some(1),sql:"UPDATE calendars SET enabled=?,updated_at=? WHERE id=? AND deleted_at IS NULL AND enabled=?".into(),params:vec![json!(enabled as i64),json!(now),json!(id),json!(previous as i64)]}];
            if enabled {
                let identities=events.iter().flat_map(|event|std::iter::once(&event.id).chain(event.legacy_ids.iter())).collect::<Vec<_>>();
                statements.push(DbStatement{expected_rows_affected:None,sql:"UPDATE events SET deleted_at=?,updated_at=? WHERE calendar_id=? AND deleted_at IS NULL AND julianday(started_at)<=julianday(?) AND julianday(COALESCE(NULLIF(ended_at,''),started_at))>=julianday(?) AND tracking_id_event NOT IN (SELECT value FROM json_each(?))".into(),params:vec![json!(now),json!(now),json!(id),json!(to.to_rfc3339()),json!(from.to_rfc3339()),json!(serde_json::to_string(&identities).map_err(failure)?)]});
                if let Some(migration)=migrate_ignored(&events,&now)? {statements.push(migration);}
            }
            if !enabled {
                statements.push(DbStatement {expected_rows_affected:None,sql:"UPDATE events SET deleted_at=?,updated_at=? WHERE calendar_id=? AND deleted_at IS NULL".into(),params:vec![json!(now),json!(now),json!(id)]});
            }
            for event in events {
                if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
                let mut identities=event.legacy_ids;
                identities.push(event.id.clone());
                let mut existing_ids=Vec::new();
                for tracking_id in identities {
                    let found=services.executor.execute("SELECT id FROM events WHERE calendar_id=? AND tracking_id_event=?".into(),vec![json!(id),json!(tracking_id)]).await.map_err(failure)?;
                    existing_ids.extend(found.into_iter().filter_map(|row|row["id"].as_str().map(str::to_owned)));
                }
                existing_ids.sort();existing_ids.dedup();
                if existing_ids.len()>1 {return Err(ServiceError::Conflict);}
                if existing_ids.is_empty() && event.status==EventStatus::Cancelled {continue;}
                let event_id=existing_ids.pop().unwrap_or_else(||Uuid::new_v4().to_string());
                let organizer_email=event.organizer.as_ref().and_then(|person|person.email.as_ref()).map(|email|email.to_lowercase());
                let mut participants=Vec::new();
                if let Some(person)=event.organizer {participants.push(json!({"name":person.name,"email":person.email,"is_organizer":true,"is_current_user":person.is_current_user}));}
                for person in event.attendees {
                    if person.role==AttendeeRole::NonParticipant || (organizer_email.is_some() && person.email.as_ref().map(|email|email.to_lowercase())==organizer_email) {continue;}
                    participants.push(json!({"name":person.name,"email":person.email,"is_organizer":false,"is_current_user":person.is_current_user}));
                }
                let deleted=if event.status==EventStatus::Cancelled {json!(now)} else {Value::Null};
                let attendance=event.attendance.as_ref().and_then(|attendance|crate::meeting::schedule::attendance::snapshot_json(attendance,observed));
                statements.push(DbStatement {expected_rows_affected:None,sql:"INSERT INTO events (id,tracking_id_event,calendar_id,title,started_at,ended_at,location,meeting_link,description,recurrence_series_id,has_recurrence_rules,is_all_day,provider,participants_json,deleted_at,attendance_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET tracking_id_event=excluded.tracking_id_event,title=excluded.title,started_at=excluded.started_at,ended_at=excluded.ended_at,location=excluded.location,meeting_link=excluded.meeting_link,description=excluded.description,recurrence_series_id=excluded.recurrence_series_id,has_recurrence_rules=excluded.has_recurrence_rules,is_all_day=excluded.is_all_day,participants_json=excluded.participants_json,deleted_at=excluded.deleted_at,attendance_json=excluded.attendance_json,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')".into(),params:vec![json!(event_id),json!(event.id),json!(id),json!(event.title),json!(event.started_at),json!(event.ended_at),json!(event.location.unwrap_or_default()),json!(event.meeting_link.unwrap_or_default()),json!(event.description.unwrap_or_default()),json!(event.recurring_event_id.unwrap_or_default()),json!(event.has_recurrence_rules as i64),json!(event.is_all_day as i64),json!(super::provider_id(provider)),json!(serde_json::to_string(&participants).map_err(failure)?),deleted,json!(attendance)]});
            }
            if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
            services.executor.execute_transaction(statements).await.map_err(failure)?;
            Ok(())
        })?.receive().await
    }
    pub async fn server_connections(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ServerConnection>> {
        if cancel.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        let token = self.auth.token(cancel.clone()).await?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token.0)
                .parse()
                .map_err(|_| failure("Invalid calendar authorization"))?,
        );
        let client = anlg_api_client::Client::new_with_client(
            &self.api_base,
            reqwest::Client::builder()
                .default_headers(headers)
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(failure)?,
        );
        let connections = tokio::select! {
            _ = cancel.cancelled() => return Err(desktop_runtime::ServiceError::Cancelled),
            result = client.list_connections() => result.map_err(|_|failure("Calendar connection discovery failed"))?.into_inner().connections,
        };
        let mut parsed = Vec::new();
        let mut identities = self
            .connection_identities
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for connection in connections {
            let provider = match connection.integration_id.as_str() {
                "google-calendar" => CalendarProviderType::Google,
                "outlook" => CalendarProviderType::Outlook,
                _ => continue,
            };
            let account_identity = normalize_identity(connection.account_identity.as_deref());
            if let Some(identity) = &account_identity {
                identities.insert(
                    Self::connection_key(provider, &connection.connection_id),
                    identity.clone(),
                );
            }
            parsed.push(ServerConnection {
                provider,
                connection_id: connection.connection_id,
                account_identity,
            });
        }
        Ok(parsed)
    }

    pub async fn connections(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<anlg_calendar::ProviderConnectionIds>> {
        let connections = self.server_connections(cancel).await?;
        Ok(
            [CalendarProviderType::Google, CalendarProviderType::Outlook]
                .into_iter()
                .map(|provider| anlg_calendar::ProviderConnectionIds {
                    provider,
                    connection_ids: connections
                        .iter()
                        .filter(|connection| connection.provider == provider)
                        .map(|connection| connection.connection_id.clone())
                        .collect(),
                })
                .collect(),
        )
    }

    pub fn create_event(
        &self,
        provider: CalendarProviderType,
        input: anlg_calendar::CreateEventInput,
    ) -> Result<String> {
        anlg_calendar::create_event(provider, input).map_err(failure)
    }

    pub fn meeting_link(&self, text: &str) -> Option<String> {
        anlg_calendar::parse_meeting_link(text)
    }

    async fn token(
        &self,
        provider: CalendarProviderType,
        cancel: CancellationToken,
    ) -> Result<AccessToken> {
        if provider == CalendarProviderType::Apple {
            Ok(AccessToken(String::new()))
        } else {
            self.auth.token(cancel).await
        }
    }

    pub async fn calendars(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<CalendarListItem>> {
        if cancel.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        let token = self.token(provider, cancel.clone()).await?;
        tokio::select! {
            _ = cancel.cancelled() => Err(desktop_runtime::ServiceError::Cancelled),
            result = anlg_calendar::list_calendars(&self.api_base, &token.0, provider, connection) => result.map_err(failure),
        }
    }

    pub async fn events(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        filter: EventFilter,
        cancel: CancellationToken,
    ) -> Result<Vec<CalendarEvent>> {
        if cancel.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        let token = self.token(provider, cancel.clone()).await?;
        tokio::select! {
            _ = cancel.cancelled() => Err(desktop_runtime::ServiceError::Cancelled),
            result = anlg_calendar::list_events(&self.api_base, &token.0, provider, connection, filter) => result.map_err(failure),
        }
    }
}

fn normalize_identity(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

fn calendar_owner_address(calendar: &CalendarListItem) -> Option<String> {
    if calendar.provider != CalendarProviderType::Outlook || calendar.raw.is_empty() {
        return None;
    }
    let raw: Value = serde_json::from_str(&calendar.raw).ok()?;
    normalize_identity(raw.pointer("/owner/address").and_then(Value::as_str))
}

fn unique_non_empty_source(sources: impl Iterator<Item = Option<String>>) -> Option<String> {
    let mut unique: Option<String> = None;
    for source in sources.flatten() {
        match &unique {
            Some(existing) if existing != &source => return None,
            None => unique = Some(source),
            _ => {}
        }
    }
    unique
}

fn same_mailbox(
    provider: CalendarProviderType,
    retired: &RetiredConnection,
    new_identity: Option<&str>,
    new_calendars: &[CalendarListItem],
) -> bool {
    if retired.provider != provider || retired.calendars.is_empty() || new_calendars.is_empty() {
        return false;
    }
    let new_identity = normalize_identity(new_identity);
    let retired_identity = normalize_identity(retired.account_identity.as_deref());
    if let (Some(old_id), Some(new_id)) = (&retired_identity, &new_identity)
        && old_id != new_id
    {
        return false;
    }

    let primaries: Vec<&CalendarListItem> = new_calendars
        .iter()
        .filter(|calendar| calendar.is_primary == Some(true))
        .collect();
    if !primaries.is_empty() {
        if primaries.len() != 1 {
            return false;
        }
        let primary = primaries[0];
        let Some(retired_primary) = retired
            .calendars
            .iter()
            .find(|calendar| calendar.tracking_id_calendar == primary.id)
        else {
            return false;
        };
        if provider == CalendarProviderType::Google {
            let expected = normalize_identity(primary.source.as_deref())
                .or_else(|| normalize_identity(Some(&primary.id)));
            let actual = normalize_identity(Some(&retired_primary.source));
            if actual.is_none() || actual != expected {
                return false;
            }
        }
        return true;
    }

    let has_overlap = new_calendars.iter().any(|new_calendar| {
        retired
            .calendars
            .iter()
            .any(|old_calendar| old_calendar.tracking_id_calendar == new_calendar.id)
    });
    if !has_overlap {
        return false;
    }
    if retired_identity.is_some() && new_identity.is_some() {
        return true;
    }

    let retired_owner = retired_identity.or_else(|| {
        unique_non_empty_source(
            retired
                .calendars
                .iter()
                .map(|calendar| normalize_identity(Some(&calendar.source))),
        )
    });
    let new_owner_candidates = [
        new_identity,
        unique_non_empty_source(new_calendars.iter().map(calendar_owner_address)),
        unique_non_empty_source(
            new_calendars
                .iter()
                .map(|calendar| normalize_identity(calendar.source.as_deref())),
        ),
    ];
    retired_owner.is_some_and(|old| {
        new_owner_candidates
            .iter()
            .any(|candidate| candidate.as_ref() == Some(&old))
    })
}

fn migrate_ignored(events: &[CalendarEvent], now: &str) -> Result<Option<DbStatement>> {
    let mut aliases = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for event in events {
        for old in &event.legacy_ids {
            if old == &event.id {
                continue;
            }
            if let Some(previous) = aliases.insert(old, &event.id)
                && previous != &event.id
            {
                ambiguous.insert(old);
            }
        }
    }
    aliases.retain(|id, _| !ambiguous.contains(id));
    if aliases.is_empty() {
        return Ok(None);
    }
    Ok(Some(DbStatement {
        expected_rows_affected:None,
        sql:r#"
WITH current AS (
 SELECT COALESCE(
  (SELECT value_json FROM app_settings WHERE id='ignored_events'),
  (SELECT CASE WHEN json_valid(value_json) THEN json_extract(value_json,'$.ignored_events') END FROM app_settings WHERE id='legacy_main_values_document'),
  (SELECT CASE WHEN json_valid(value_json) THEN json_extract(value_json,'$.ignored_events') END FROM app_settings WHERE id='legacy_settings_document'),
  '[]'
 ) AS value_json
), aliases AS (
 SELECT key AS old_id,value AS new_id FROM json_each(?)
), entries AS (
 SELECT item.key AS position,item.value,aliases.new_id FROM current,
 json_each(CASE WHEN json_valid(current.value_json) THEN current.value_json ELSE '[]' END) AS item
 LEFT JOIN aliases ON aliases.old_id=json_extract(item.value,'$.tracking_id')
), normalized AS (
 SELECT position,CASE WHEN new_id IS NULL THEN value ELSE json_set(value,'$.tracking_id',new_id) END AS value FROM entries
), ranked AS (
 SELECT value,position,ROW_NUMBER() OVER (
 PARTITION BY json_extract(value,'$.tracking_id'),CASE WHEN json_extract(value,'$.tracking_id') IS NULL THEN position END
 ORDER BY json_extract(value,'$.last_seen') DESC,position) AS rank FROM normalized
)
INSERT INTO app_settings (id,value_json,updated_at)
SELECT 'ignored_events',(SELECT json_group_array(json(value)) FROM (SELECT value FROM ranked WHERE rank=1 ORDER BY position)),?
WHERE EXISTS (SELECT 1 FROM entries WHERE new_id IS NOT NULL)
ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at
"#.into(),
        params:vec![json!(serde_json::to_string(&aliases).map_err(failure)?),json!(now)]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_event_aliases_preserve_ignore_state_and_unrecognized_fields() {
        let event: CalendarEvent = serde_json::from_value(json!({
            "provider":"apple","id":"current","legacy_ids":["legacy"],"calendar_id":"calendar",
            "external_id":"uid","title":"日本語","started_at":"2026-09-20T12:00:00Z",
            "ended_at":"2026-09-20T13:00:00Z","is_all_day":false,"status":"confirmed",
            "attendees":[],"has_recurrence_rules":false,"raw":"{}"
        }))
        .unwrap();
        let statement = migrate_ignored(std::slice::from_ref(&event), "2026-09-21T00:00:00Z")
            .unwrap()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("test.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let rows=runtime.submit(move |services|async move {
            services.executor.execute_transaction(vec![
                DbStatement{expected_rows_affected:None,sql:"INSERT INTO app_settings(id,value_json) VALUES ('legacy_main_values_document',?)".into(),params:vec![json!(json!({"ignored_events":[{"tracking_id":"legacy","last_seen":"2026-09-20","custom":"preserved"},{"tracking_id":"current","last_seen":"2026-09-19"}],"ignored_recurring_series":[{"id":"series","last_seen":"2026-09-20"}]}).to_string())]},
                statement
            ]).await.map_err(failure)?;
            services.executor.execute("SELECT value_json FROM app_settings WHERE id='ignored_events'".into(),vec![]).await.map_err(failure)
        }).unwrap().receive().await.unwrap();
        let ignored: Value = serde_json::from_str(rows[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            ignored,
            json!([{"tracking_id":"current","last_seen":"2026-09-20","custom":"preserved"}])
        );
        let mut other = event.clone();
        other.id = "ambiguous".into();
        assert!(migrate_ignored(&[event, other], "now").unwrap().is_none());
        runtime.shutdown().await.unwrap();
    }
}
