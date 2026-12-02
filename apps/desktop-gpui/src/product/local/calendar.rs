use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use anlg_calendar::{CalendarEvent, CalendarListItem, CalendarProviderType, EventFilter};
use anlg_calendar_interface::{AttendeeRole, EventStatus};
use anlg_db_execute::{DbExecutor, TransactionStatement as DbStatement};
use chrono::{DateTime, Utc};
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::failure;
use crate::product::services::Scope;

const CONNECTION_OWNER_PREFIX: &str = "calendar_connection_owner:";
const RECONNECT_REPLACEMENT_PREFIX: &str = "calendar_reconnect_replacement:";
const RETIRED_CONNECTION_PREFIX: &str = "calendar_retired_connection:";

pub struct AccessToken {
    value: String,
    account_id: Option<String>,
}

impl AccessToken {
    pub fn new(value: String) -> Self {
        Self {
            value,
            account_id: None,
        }
    }

    pub fn with_account(value: String, account_id: impl Into<String>) -> Self {
        let account_id = account_id.into();
        Self {
            value,
            account_id: normalize_account_id(Some(&account_id)),
        }
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConnections {
    pub account_id: Option<String>,
    pub connections: Vec<ServerConnection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConnectionOwner {
    account_id: String,
    provider: String,
    connection_id: String,
    #[serde(default)]
    account_identity: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReconnectReplacement {
    account_id: String,
    provider: String,
    connection_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RetiredCalendar {
    #[serde(default)]
    id: String,
    tracking_id_calendar: String,
    source: String,
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RetiredConnection {
    account_id: String,
    provider: String,
    connection_id: String,
    #[serde(default)]
    account_identity: Option<String>,
    calendars: Vec<RetiredCalendar>,
}

#[derive(Clone)]
pub struct CalendarService {
    pub api_base: Arc<str>,
    pub auth: Arc<dyn CalendarAuth>,
    page: Arc<Mutex<(Scope, usize)>>,
    sync_issues: Arc<Mutex<BTreeMap<String, ConnectionSyncIssues>>>,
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
        self.set_sync_issue(provider, &connection, None);
        let name = super::provider_id(provider);
        let owner_key = connection_owner_key(provider, &connection);
        let reconnect_key = reconnect_replacement_key(provider, &connection);
        let retired_key = retired_connection_key(provider, &connection);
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
                        delete_app_setting_statement(owner_key),
                        delete_app_setting_statement(reconnect_key),
                        delete_app_setting_statement(retired_key),
                    ])
                    .await
                    .map_err(failure)?;
                Ok(())
            })?
            .receive()
            .await
    }

    /// Marks `connection_id` as removed by a stale reconnect fallback so the next retirement
    /// preserves its calendar selections and local IDs for a verified same-mailbox replacement.
    /// Explicit server-side or web-portal disconnects never write this marker and therefore drop
    /// recovery state when retired.
    pub async fn mark_reconnect_replacement(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        account_id: &str,
        connection_id: &str,
    ) -> Result<()> {
        mark_reconnect_replacement(runtime, provider, account_id, connection_id).await
    }

    /// Persists verified Anarlog account ownership and observed mailbox identity for active cloud
    /// connections without retiring missing connections.
    pub async fn record_connection_owners(
        &self,
        runtime: &RuntimeHandle,
        snapshot: &ServerConnections,
    ) -> Result<()> {
        let Some(account_id) = normalize_account_id(snapshot.account_id.as_deref()) else {
            return Ok(());
        };
        let connections = snapshot.connections.clone();
        if connections.is_empty() {
            return Ok(());
        }
        runtime
            .submit(move |services| async move {
                let mut statements = Vec::new();
                for provider in [CalendarProviderType::Google, CalendarProviderType::Outlook] {
                    let entries: Vec<&ServerConnection> = connections
                        .iter()
                        .filter(|entry| {
                            entry.provider == provider && !entry.connection_id.is_empty()
                        })
                        .collect();
                    if entries.is_empty() {
                        continue;
                    }
                    let existing_owners =
                        load_connection_owners(&services.executor, provider).await?;
                    let provider_name = super::provider_id(provider);
                    for entry in entries {
                        let merged_identity = normalize_identity(entry.account_identity.as_deref())
                            .or_else(|| {
                                existing_owners
                                    .get(&entry.connection_id)
                                    .filter(|owner| owner.account_id == account_id)
                                    .and_then(|owner| owner.account_identity.clone())
                            });
                        statements.push(upsert_app_setting_statement(
                            connection_owner_key(provider, &entry.connection_id),
                            &ConnectionOwner {
                                account_id: account_id.clone(),
                                provider: provider_name.to_owned(),
                                connection_id: entry.connection_id.clone(),
                                account_identity: merged_identity,
                            },
                        )?);
                    }
                }
                if !statements.is_empty() {
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)?;
                }
                Ok(())
            })?
            .receive()
            .await
    }

    /// Retires missing connections per cloud provider and returns only connections for providers
    /// whose retirement succeeded so discovery is deferred on transient DB errors (e.g. `Busy`)
    /// while unaffected providers keep syncing.
    pub async fn retire_missing_and_filter_connections(
        &self,
        runtime: &RuntimeHandle,
        snapshot: &ServerConnections,
    ) -> Result<(
        Vec<ServerConnection>,
        Vec<(CalendarProviderType, ServiceError)>,
    )> {
        let mut ready_providers = Vec::new();
        let mut deferred = Vec::new();
        for provider in [CalendarProviderType::Google, CalendarProviderType::Outlook] {
            match self
                .retire_missing_connections(runtime, provider, snapshot)
                .await
            {
                Ok(()) => ready_providers.push(provider),
                Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                Err(error) => deferred.push((provider, error)),
            }
        }
        let ready = snapshot
            .connections
            .iter()
            .filter(|entry| ready_providers.contains(&entry.provider))
            .cloned()
            .collect();
        Ok((ready, deferred))
    }

    /// Reconciles local calendars for `provider` against an authenticated account's server
    /// connection snapshot, retiring only missing connections verified as owned by that Anarlog
    /// account. Calendar selections and IDs are persisted for recovery only when the connection
    /// was explicitly marked for stale-reconnect replacement; web or server-side disconnects
    /// retire without preserving recovery state.
    pub async fn retire_missing_connections(
        &self,
        runtime: &RuntimeHandle,
        provider: CalendarProviderType,
        snapshot: &ServerConnections,
    ) -> Result<()> {
        if provider == CalendarProviderType::Apple {
            return Ok(());
        }
        let Some(account_id) = normalize_account_id(snapshot.account_id.as_deref()) else {
            return Ok(());
        };
        let mut active = BTreeMap::<String, Option<String>>::new();
        for entry in &snapshot.connections {
            if entry.provider == provider && !entry.connection_id.is_empty() {
                active.insert(
                    entry.connection_id.clone(),
                    normalize_identity(entry.account_identity.as_deref()),
                );
            }
        }
        let provider_name = super::provider_id(provider);
        let this = self.clone();
        runtime
            .submit(move |services| async move {
                let existing_owners = load_connection_owners(&services.executor, provider).await?;
                let pending_replacements =
                    load_reconnect_replacements(&services.executor, provider).await?;
                let rows = services
                    .executor
                    .execute(
                        "SELECT id, connection_id, tracking_id_calendar, source, enabled FROM calendars WHERE provider=? AND connection_id<>'' AND deleted_at IS NULL ORDER BY connection_id, id".into(),
                        vec![json!(provider_name)],
                    )
                    .await
                    .map_err(failure)?;
                let mut missing = BTreeMap::<String, Vec<RetiredCalendar>>::new();
                for row in rows {
                    let Some(conn_id) = row["connection_id"].as_str() else {
                        continue;
                    };
                    if active.contains_key(conn_id) {
                        continue;
                    }
                    let owned_by_account = existing_owners
                        .get(conn_id)
                        .is_some_and(|owner| owner.account_id == account_id)
                        || pending_replacements
                            .get(conn_id)
                            .is_some_and(|pending| pending.account_id == account_id);
                    if !owned_by_account {
                        continue;
                    }
                    missing
                        .entry(conn_id.to_owned())
                        .or_default()
                        .push(RetiredCalendar {
                            id: row["id"].as_str().unwrap_or_default().to_owned(),
                            tracking_id_calendar: row["tracking_id_calendar"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            source: row["source"].as_str().unwrap_or_default().to_owned(),
                            enabled: row["enabled"].as_i64() == Some(1),
                        });
                }

                let mut statements = Vec::new();
                for (conn_id, incoming_identity) in &active {
                    let merged_identity = incoming_identity.clone().or_else(|| {
                        existing_owners
                            .get(conn_id)
                            .filter(|owner| owner.account_id == account_id)
                            .and_then(|owner| owner.account_identity.clone())
                    });
                    statements.push(upsert_app_setting_statement(
                        connection_owner_key(provider, conn_id),
                        &ConnectionOwner {
                            account_id: account_id.clone(),
                            provider: provider_name.to_owned(),
                            connection_id: conn_id.clone(),
                            account_identity: merged_identity,
                        },
                    )?);
                }

                for (conn_id, calendars) in &missing {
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
                    let preserve_for_reconnect = pending_replacements
                        .get(conn_id)
                        .is_some_and(|pending| pending.account_id == account_id);
                    if preserve_for_reconnect {
                        let account_identity = existing_owners
                            .get(conn_id)
                            .and_then(|owner| owner.account_identity.clone());
                        statements.push(upsert_app_setting_statement(
                            retired_connection_key(provider, conn_id),
                            &RetiredConnection {
                                account_id: account_id.clone(),
                                provider: provider_name.to_owned(),
                                connection_id: conn_id.clone(),
                                account_identity,
                                calendars: calendars.clone(),
                            },
                        )?);
                        statements.push(delete_app_setting_statement(reconnect_replacement_key(
                            provider, conn_id,
                        )));
                    } else {
                        statements.push(delete_app_setting_statement(retired_connection_key(
                            provider, conn_id,
                        )));
                    }
                    statements.push(delete_app_setting_statement(connection_owner_key(
                        provider, conn_id,
                    )));
                }

                for (conn_id, owner) in &existing_owners {
                    if owner.account_id == account_id
                        && !active.contains_key(conn_id)
                        && !missing.contains_key(conn_id)
                    {
                        statements.push(delete_app_setting_statement(connection_owner_key(
                            provider, conn_id,
                        )));
                    }
                }

                for (conn_id, pending) in &pending_replacements {
                    if pending.account_id == account_id
                        && !active.contains_key(conn_id)
                        && !missing.contains_key(conn_id)
                    {
                        statements.push(delete_app_setting_statement(reconnect_replacement_key(
                            provider, conn_id,
                        )));
                    }
                }

                if !statements.is_empty() {
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)?;
                }
                for conn_id in missing.keys() {
                    this.set_sync_issue(provider, conn_id, None);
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
            let snapshot = self.server_connections(cancel.clone()).await?;
            self.retire_missing_connections(runtime, provider, &snapshot)
                .await?;
            let accounts: Vec<(CalendarProviderType, String, Option<String>)> = snapshot
                .connections
                .into_iter()
                .filter(|entry| entry.provider == provider)
                .map(|entry| (entry.provider, entry.connection_id, entry.account_identity))
                .collect();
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
        let (calendars, account_id) = self
            .calendars_with_account(provider, &connection, cancel.clone())
            .await?;
        let normalized_account_id = normalize_account_id(account_id.as_deref());
        let normalized_identity = normalize_identity(account_identity.as_deref());
        runtime
            .submit(move |services| async move {
                let provider_name = super::provider_id(provider);
                let existing_owner = if provider != CalendarProviderType::Apple
                    && normalized_account_id.is_some()
                {
                    load_connection_owner(&services.executor, provider, &connection).await?
                } else {
                    None
                };
                let effective_identity = normalized_identity.or_else(|| {
                    existing_owner
                        .as_ref()
                        .filter(|owner| {
                            Some(owner.account_id.as_str()) == normalized_account_id.as_deref()
                        })
                        .and_then(|owner| owner.account_identity.clone())
                });
                let existing_live = services
                    .executor
                    .execute(
                        "SELECT 1 FROM calendars WHERE provider=? AND connection_id=? AND deleted_at IS NULL LIMIT 1".into(),
                        vec![json!(provider_name), json!(connection)],
                    )
                    .await
                    .map_err(failure)?;
                let inherited =
                    if existing_live.is_empty() && provider != CalendarProviderType::Apple {
                        if let Some(account_id) = normalized_account_id.as_deref() {
                            let retired =
                                load_retired_connections(&services.executor, provider).await?;
                            find_verified_retired_match(
                                provider,
                                account_id,
                                &retired,
                                effective_identity.as_deref(),
                                &calendars,
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                let mut rows = Vec::new();
                let mut statements = Vec::new();
                let ids = serde_json::to_string(
                    &calendars
                        .iter()
                        .map(|calendar| &calendar.id)
                        .collect::<Vec<_>>(),
                )
                .map_err(failure)?;
                statements.push(DbStatement {
                    expected_rows_affected: None,
                    sql: "UPDATE calendars SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE provider=? AND connection_id=? AND deleted_at IS NULL AND tracking_id_calendar NOT IN (SELECT value FROM json_each(?))".into(),
                    params: vec![json!(provider_name), json!(connection), json!(ids)],
                });
                statements.push(DbStatement {
                    expected_rows_affected: None,
                    sql: "UPDATE events SET deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE calendar_id IN (SELECT id FROM calendars WHERE provider=? AND connection_id=? AND deleted_at IS NOT NULL) AND deleted_at IS NULL".into(),
                    params: vec![json!(provider_name), json!(connection)],
                });
                let mut reused_retired_ids = BTreeSet::new();
                for calendar in calendars {
                    if cancel.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    let existing = services
                        .executor
                        .execute(
                            "SELECT * FROM calendars WHERE provider=? AND connection_id=? AND tracking_id_calendar=?".into(),
                            vec![json!(provider_name), json!(connection), json!(calendar.id)],
                        )
                        .await
                        .map_err(failure)?;
                    if existing.len() > 1 {
                        return Err(ServiceError::Conflict);
                    }
                    let retired_calendar = inherited.as_ref().and_then(|(_, matched)| {
                        matched
                            .calendars
                            .iter()
                            .find(|entry| entry.tracking_id_calendar == calendar.id)
                    });
                    let id = if let Some(existing_id) =
                        existing.first().and_then(|row| row["id"].as_str())
                    {
                        existing_id.to_owned()
                    } else if let (Some((_, matched)), Some(retired_cal)) =
                        (inherited.as_ref(), retired_calendar)
                        && !retired_cal.id.is_empty()
                        && reused_retired_ids.insert(retired_cal.id.clone())
                    {
                        // Re-attach the soft-deleted local calendar row in place so refreshed
                        // events keep their local IDs and existing filed notes remain linked.
                        let reusable = services
                            .executor
                            .execute(
                                "SELECT id FROM calendars WHERE id=? AND provider=? AND connection_id=? AND tracking_id_calendar=? AND deleted_at IS NOT NULL".into(),
                                vec![
                                    json!(retired_cal.id),
                                    json!(provider_name),
                                    json!(matched.connection_id),
                                    json!(calendar.id),
                                ],
                            )
                            .await
                            .map_err(failure)?;
                        if reusable.len() == 1 {
                            retired_cal.id.clone()
                        } else {
                            Uuid::new_v4().to_string()
                        }
                    } else {
                        Uuid::new_v4().to_string()
                    };
                    let enabled = existing.first().is_some_and(|row| {
                        row["deleted_at"].is_null() && row["enabled"].as_i64() == Some(1)
                    }) || retired_calendar.is_some_and(|entry| entry.enabled);
                    statements.push(DbStatement {
                        expected_rows_affected: None,
                        sql: "INSERT INTO calendars (id,tracking_id_calendar,name,enabled,provider,source,color,connection_id) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,source=excluded.source,color=excluded.color,enabled=excluded.enabled,connection_id=excluded.connection_id,deleted_at=NULL,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')".into(),
                        params: vec![
                            json!(id),
                            json!(calendar.id),
                            json!(calendar.title),
                            json!(enabled as i64),
                            json!(provider_name),
                            json!(calendar.source.unwrap_or_default()),
                            json!(calendar.color.unwrap_or_else(|| "#888".into())),
                            json!(connection),
                        ],
                    });
                    rows.push(json!({
                        "id": id,
                        "name": calendar.title,
                        "enabled": enabled,
                        "provider": provider_name,
                        "connection": connection,
                    }));
                }
                if let Some((retired_setting_id, _)) = inherited {
                    statements.push(delete_app_setting_statement(retired_setting_id));
                }
                if provider != CalendarProviderType::Apple
                    && let Some(account_id) = normalized_account_id
                {
                    statements.push(upsert_app_setting_statement(
                        connection_owner_key(provider, &connection),
                        &ConnectionOwner {
                            account_id,
                            provider: provider_name.to_owned(),
                            connection_id: connection.clone(),
                            account_identity: effective_identity,
                        },
                    )?);
                }
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                services
                    .executor
                    .execute_transaction(statements)
                    .await
                    .map_err(failure)?;
                Ok(rows)
            })?
            .receive()
            .await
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
        let connection_id = row["connection_id"].as_str().unwrap_or("").to_owned();
        let (from, to) = range.unwrap_or_else(|| {
            let from = Utc::now() - chrono::Duration::days(7);
            (from, from + chrono::Duration::days(37))
        });
        let events = if enabled {
            self.events(
                provider,
                &connection_id,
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
            let mut statements=vec![DbStatement {expected_rows_affected:Some(1),sql:"UPDATE calendars SET enabled=?,updated_at=? WHERE id=? AND deleted_at IS NULL AND enabled=? AND connection_id=?".into(),params:vec![json!(enabled as i64),json!(now),json!(id),json!(previous as i64),json!(connection_id)]}];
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
            services.executor.execute_transaction(statements).await.map_err(|error| match error {
                anlg_db_execute::Error::UnexpectedRowsAffected { statement_index: 0, .. } => ServiceError::Conflict,
                other => failure(other),
            })?;
            Ok(())
        })?.receive().await
    }
    pub async fn server_connections(&self, cancel: CancellationToken) -> Result<ServerConnections> {
        if cancel.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        let token = self.auth.token(cancel.clone()).await?;
        let account_id = token.account_id().map(str::to_owned);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token.value)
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
        for connection in connections {
            let provider = match connection.integration_id.as_str() {
                "google-calendar" => CalendarProviderType::Google,
                "outlook" => CalendarProviderType::Outlook,
                _ => continue,
            };
            let account_identity = normalize_identity(connection.account_identity.as_deref());
            parsed.push(ServerConnection {
                provider,
                connection_id: connection.connection_id,
                account_identity,
            });
        }
        Ok(ServerConnections {
            account_id,
            connections: parsed,
        })
    }

    pub async fn connections(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<anlg_calendar::ProviderConnectionIds>> {
        let connections = self.server_connections(cancel).await?.connections;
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
            Ok(AccessToken::new(String::new()))
        } else {
            self.auth.token(cancel).await
        }
    }

    async fn calendars_with_account(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        cancel: CancellationToken,
    ) -> Result<(Vec<CalendarListItem>, Option<String>)> {
        if cancel.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        let token = self.token(provider, cancel.clone()).await?;
        let account_id = token.account_id().map(str::to_owned);
        let calendars = tokio::select! {
            _ = cancel.cancelled() => return Err(desktop_runtime::ServiceError::Cancelled),
            result = anlg_calendar::list_calendars(&self.api_base, &token.value, provider, connection) => result.map_err(failure)?,
        };
        Ok((calendars, account_id))
    }

    pub async fn calendars(
        &self,
        provider: CalendarProviderType,
        connection: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<CalendarListItem>> {
        self.calendars_with_account(provider, connection, cancel)
            .await
            .map(|(calendars, _)| calendars)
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
            result = anlg_calendar::list_events(&self.api_base, &token.value, provider, connection, filter) => result.map_err(failure),
        }
    }
}

pub async fn mark_reconnect_replacement(
    runtime: &RuntimeHandle,
    provider: CalendarProviderType,
    account_id: &str,
    connection_id: &str,
) -> Result<()> {
    if provider == CalendarProviderType::Apple {
        return Ok(());
    }
    let Some(account_id) = normalize_account_id(Some(account_id)) else {
        return Ok(());
    };
    let connection_id = connection_id.trim();
    if connection_id.is_empty() {
        return Ok(());
    }
    let provider_name = super::provider_id(provider);
    let key = reconnect_replacement_key(provider, connection_id);
    let record = ReconnectReplacement {
        account_id,
        provider: provider_name.to_owned(),
        connection_id: connection_id.to_owned(),
    };
    runtime
        .submit(move |services| async move {
            let statement = upsert_app_setting_statement(key, &record)?;
            services
                .executor
                .execute_transaction(vec![statement])
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

fn connection_owner_prefix(provider: CalendarProviderType) -> String {
    format!("{CONNECTION_OWNER_PREFIX}{}:", super::provider_id(provider))
}

fn connection_owner_key(provider: CalendarProviderType, connection_id: &str) -> String {
    format!("{}{connection_id}", connection_owner_prefix(provider))
}

fn reconnect_replacement_prefix(provider: CalendarProviderType) -> String {
    format!(
        "{RECONNECT_REPLACEMENT_PREFIX}{}:",
        super::provider_id(provider)
    )
}

fn reconnect_replacement_key(provider: CalendarProviderType, connection_id: &str) -> String {
    format!("{}{connection_id}", reconnect_replacement_prefix(provider))
}

fn retired_connection_prefix(provider: CalendarProviderType) -> String {
    format!(
        "{RETIRED_CONNECTION_PREFIX}{}:",
        super::provider_id(provider)
    )
}

fn retired_connection_key(provider: CalendarProviderType, connection_id: &str) -> String {
    format!("{}{connection_id}", retired_connection_prefix(provider))
}

fn upsert_app_setting_statement(id: String, value: &impl Serialize) -> Result<DbStatement> {
    Ok(DbStatement {
        expected_rows_affected: None,
        sql: "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
        params: vec![
            json!(id),
            json!(serde_json::to_string(value).map_err(failure)?),
        ],
    })
}

fn delete_app_setting_statement(id: String) -> DbStatement {
    DbStatement {
        expected_rows_affected: None,
        sql: "DELETE FROM app_settings WHERE id = ?".into(),
        params: vec![json!(id)],
    }
}

async fn load_connection_owners(
    executor: &DbExecutor,
    provider: CalendarProviderType,
) -> Result<BTreeMap<String, ConnectionOwner>> {
    let prefix = connection_owner_prefix(provider);
    let rows = executor
        .execute(
            "SELECT id, value_json FROM app_settings WHERE substr(id, 1, length(?1)) = ?1 ORDER BY id".into(),
            vec![json!(prefix)],
        )
        .await
        .map_err(failure)?;
    let expected_provider = super::provider_id(provider);
    let mut owners = BTreeMap::new();
    for row in rows {
        let Some(value_json) = row["value_json"].as_str() else {
            continue;
        };
        let Ok(mut owner) = serde_json::from_str::<ConnectionOwner>(value_json) else {
            continue;
        };
        if owner.provider != expected_provider || owner.connection_id.is_empty() {
            continue;
        }
        let Some(account_id) = normalize_account_id(Some(&owner.account_id)) else {
            continue;
        };
        owner.account_id = account_id;
        owner.account_identity = normalize_identity(owner.account_identity.as_deref());
        owners.insert(owner.connection_id.clone(), owner);
    }
    Ok(owners)
}

async fn load_connection_owner(
    executor: &DbExecutor,
    provider: CalendarProviderType,
    connection_id: &str,
) -> Result<Option<ConnectionOwner>> {
    let rows = executor
        .execute(
            "SELECT value_json FROM app_settings WHERE id = ?".into(),
            vec![json!(connection_owner_key(provider, connection_id))],
        )
        .await
        .map_err(failure)?;
    let Some(value_json) = rows.first().and_then(|row| row["value_json"].as_str()) else {
        return Ok(None);
    };
    let Ok(mut owner) = serde_json::from_str::<ConnectionOwner>(value_json) else {
        return Ok(None);
    };
    if owner.provider != super::provider_id(provider) || owner.connection_id != connection_id {
        return Ok(None);
    }
    let Some(account_id) = normalize_account_id(Some(&owner.account_id)) else {
        return Ok(None);
    };
    owner.account_id = account_id;
    owner.account_identity = normalize_identity(owner.account_identity.as_deref());
    Ok(Some(owner))
}

async fn load_reconnect_replacements(
    executor: &DbExecutor,
    provider: CalendarProviderType,
) -> Result<BTreeMap<String, ReconnectReplacement>> {
    let prefix = reconnect_replacement_prefix(provider);
    let rows = executor
        .execute(
            "SELECT id, value_json FROM app_settings WHERE substr(id, 1, length(?1)) = ?1 ORDER BY id".into(),
            vec![json!(prefix)],
        )
        .await
        .map_err(failure)?;
    let expected_provider = super::provider_id(provider);
    let mut replacements = BTreeMap::new();
    for row in rows {
        let Some(value_json) = row["value_json"].as_str() else {
            continue;
        };
        let Ok(mut entry) = serde_json::from_str::<ReconnectReplacement>(value_json) else {
            continue;
        };
        if entry.provider != expected_provider || entry.connection_id.is_empty() {
            continue;
        }
        let Some(account_id) = normalize_account_id(Some(&entry.account_id)) else {
            continue;
        };
        entry.account_id = account_id;
        replacements.insert(entry.connection_id.clone(), entry);
    }
    Ok(replacements)
}

async fn load_retired_connections(
    executor: &DbExecutor,
    provider: CalendarProviderType,
) -> Result<Vec<(String, RetiredConnection)>> {
    let prefix = retired_connection_prefix(provider);
    let rows = executor
        .execute(
            "SELECT id, value_json FROM app_settings WHERE substr(id, 1, length(?1)) = ?1 ORDER BY id".into(),
            vec![json!(prefix)],
        )
        .await
        .map_err(failure)?;
    let expected_provider = super::provider_id(provider);
    let mut retired = Vec::new();
    for row in rows {
        let (Some(setting_id), Some(value_json)) = (row["id"].as_str(), row["value_json"].as_str())
        else {
            continue;
        };
        let Ok(mut entry) = serde_json::from_str::<RetiredConnection>(value_json) else {
            continue;
        };
        if entry.provider != expected_provider || entry.connection_id.is_empty() {
            continue;
        }
        let Some(account_id) = normalize_account_id(Some(&entry.account_id)) else {
            continue;
        };
        entry.account_id = account_id;
        entry.account_identity = normalize_identity(entry.account_identity.as_deref());
        retired.push((setting_id.to_owned(), entry));
    }
    Ok(retired)
}

fn find_verified_retired_match(
    provider: CalendarProviderType,
    account_id: &str,
    retired: &[(String, RetiredConnection)],
    new_identity: Option<&str>,
    new_calendars: &[CalendarListItem],
) -> Option<(String, RetiredConnection)> {
    let mut matches = retired.iter().filter(|(_, entry)| {
        same_mailbox(provider, account_id, entry, new_identity, new_calendars)
    });
    let (setting_id, matched) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((setting_id.clone(), matched.clone()))
}

fn normalize_account_id(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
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
    account_id: &str,
    retired: &RetiredConnection,
    new_identity: Option<&str>,
    new_calendars: &[CalendarListItem],
) -> bool {
    if retired.account_id != account_id
        || retired.provider != super::provider_id(provider)
        || retired.calendars.is_empty()
        || new_calendars.is_empty()
    {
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
