use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{CancellationToken, Reply, Result, RuntimeHandle, ServiceError};
use futures::{
    FutureExt,
    future::{Either, select},
};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Context, Entity, EventEmitter, Focusable, Hsla,
    KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, Render, SharedString, Subscription,
    Transformation, Window, div, img, percentage, prelude::*, px, radians, rgb, svg,
};
use serde_json::{Value, json};

use super::{
    calendar::parse_color,
    calendar_accounts::{
        Accounts, AppleAccess, CalendarAccounts, CalendarSync, Connection, Flow, SyncStatus,
    },
    mutations::{statement, transaction},
    resource_list::{
        MenuItem, dialog_button, drawn_context_menu, glass_dialog, modal, native_context_menu,
    },
};
use crate::product::local::calendar::CalendarSyncIssue;
use crate::ui::a11y::Accessible;
use crate::ui::input::{InputEvent, TextInput};
use crate::ui::theme::{Theme, radius, theme};

pub enum CalendarSidebarEvent {
    Back,
    Connect,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Provider {
    Apple,
    Google,
    Outlook,
}

impl Provider {
    fn id(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Google => "google",
            Self::Outlook => "outlook",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Apple => "Apple Calendar",
            Self::Google => "Google",
            Self::Outlook => "Outlook",
        }
    }

    fn cloud(self) -> bool {
        self != Self::Apple
    }

    pub fn visible() -> &'static [Self] {
        if cfg!(target_os = "macos") {
            &[Self::Apple, Self::Google, Self::Outlook]
        } else {
            &[Self::Google, Self::Outlook]
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalendarRow {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub enabled: bool,
    pub provider: Arc<str>,
    pub source: Arc<str>,
    pub color: Arc<str>,
    pub connection: Arc<str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalendarGroup {
    pub source: Arc<str>,
    pub connection: Arc<str>,
    pub calendars: Vec<CalendarRow>,
    pub issue: Option<CalendarSyncIssue>,
}

const SUBSCRIBED: &str = "Subscribed Calendars";

pub fn groups(provider: Provider, rows: &[CalendarRow]) -> Vec<CalendarGroup> {
    groups_with_issues(provider, rows, &[], &BTreeMap::new())
}

pub fn groups_with_issues(
    provider: Provider,
    rows: &[CalendarRow],
    connections: &[Connection],
    issues: &BTreeMap<String, CalendarSyncIssue>,
) -> Vec<CalendarGroup> {
    let rows = rows
        .iter()
        .filter(|row| &*row.provider == provider.id())
        .collect::<Vec<_>>();
    let mut source_by_connection = HashMap::<Arc<str>, Arc<str>>::new();
    let mut owner_by_source = HashMap::<Arc<str>, Option<Arc<str>>>::new();
    let mut named_sources = HashSet::<Arc<str>>::new();
    for row in &rows {
        if row.source.is_empty() {
            continue;
        }
        named_sources.insert(row.source.clone());
        if row.connection.is_empty() {
            continue;
        }
        source_by_connection.insert(row.connection.clone(), row.source.clone());
        match owner_by_source.entry(row.source.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Some(row.connection.clone()));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().as_ref() != Some(&row.connection) {
                    entry.insert(None);
                }
            }
        }
    }
    let single = (named_sources.len() == 1)
        .then(|| named_sources.iter().next().cloned())
        .flatten();
    let mut groups = Vec::<CalendarGroup>::new();
    for row in rows {
        let source = if !row.source.is_empty() {
            row.source.clone()
        } else if !provider.cloud() {
            "Apple Calendar".into()
        } else {
            source_by_connection
                .get(&row.connection)
                .cloned()
                .or_else(|| single.clone())
                .unwrap_or_else(|| provider.name().into())
        };
        let connection = if !provider.cloud() || !row.connection.is_empty() {
            row.connection.clone()
        } else {
            owner_by_source
                .get(&source)
                .and_then(|owner| owner.clone())
                .unwrap_or_else(|| "".into())
        };
        let index = match groups
            .iter()
            .position(|group| group.connection == connection && group.source == source)
        {
            Some(index) => index,
            None => {
                groups.push(CalendarGroup {
                    source,
                    connection,
                    calendars: vec![],
                    issue: None,
                });
                groups.len() - 1
            }
        };
        groups[index].calendars.push(row.clone());
    }
    if !provider.cloud() {
        groups.sort_by_key(|group| &*group.source == SUBSCRIBED);
        if let Some(&issue) = issues.get("apple:apple") {
            if let Some(group) = groups.first_mut() {
                group.issue = Some(issue);
            } else {
                groups.push(CalendarGroup {
                    source: "Apple Calendar".into(),
                    connection: "apple".into(),
                    calendars: vec![],
                    issue: Some(issue),
                });
            }
        }
    } else {
        for connection in connections {
            if connection.provider != provider {
                continue;
            }
            let key = format!("{}:{}", provider.id(), connection.id);
            let Some(&issue) = issues.get(&key) else {
                continue;
            };
            let account = connection.account_identity.as_deref();
            let matching: Vec<usize> = groups
                .iter()
                .enumerate()
                .filter(|(_, item)| item.connection == connection.id)
                .map(|(index, _)| index)
                .collect();
            let target = matching
                .iter()
                .copied()
                .find(|&index| account == Some(&*groups[index].source))
                .or_else(|| (matching.len() == 1).then(|| matching[0]));
            if let Some(index) = target {
                groups[index].issue = Some(issue);
            } else {
                groups.push(CalendarGroup {
                    source: connection
                        .account_identity
                        .clone()
                        .unwrap_or_else(|| provider.name().into()),
                    connection: connection.id.clone(),
                    calendars: vec![],
                    issue: Some(issue),
                });
            }
        }
    }
    groups
}

pub const CALENDAR_QUERY: &str = "SELECT id, name, enabled, provider, source, color, connection_id
    FROM calendars WHERE deleted_at IS NULL ORDER BY name, id LIMIT 500";

fn field(row: &Value, key: &str) -> Arc<str> {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}

pub fn rows(values: &[Value]) -> Vec<CalendarRow> {
    values
        .iter()
        .map(|row| CalendarRow {
            id: field(row, "id"),
            name: field(row, "name"),
            enabled: row["enabled"] == 1 || row["enabled"] == true,
            provider: field(row, "provider"),
            source: field(row, "source"),
            color: field(row, "color"),
            connection: field(row, "connection_id"),
        })
        .collect()
}

pub fn set_enabled(runtime: &RuntimeHandle, id: Arc<str>, enabled: bool) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        transaction(
            &services.executor,
            vec![
                statement(
                    "UPDATE calendars SET enabled = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL"
                        .into(),
                    vec![json!(enabled), json!(now), json!(id)],
                    Some(1),
                ),
                statement(
                    "UPDATE events SET deleted_at = ?, updated_at = ? WHERE calendar_id = ? AND deleted_at IS NULL AND ? = 0"
                        .into(),
                    vec![json!(now), json!(now), json!(id), json!(enabled)],
                    None,
                ),
            ],
        )
        .await
    })
}

const LABEL_PREFIX: &str = "calendar_account_label";
const MAX_LABEL_CHARS: usize = 64;

fn label_prefix(viewer: &str) -> String {
    format!("{LABEL_PREFIX}:{viewer}:")
}

fn clean_label(text: &str) -> Option<String> {
    let label = text
        .trim()
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned();
    (!label.is_empty()).then_some(label)
}

fn read_labels(
    runtime: &RuntimeHandle,
    viewer: &str,
) -> Result<Reply<HashMap<Arc<str>, SharedString>>> {
    let prefix = label_prefix(viewer);
    runtime.submit(move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT id, value_json FROM app_settings WHERE instr(id, ?1) = 1".into(),
                vec![json!(prefix)],
            )
            .await
            .map_err(super::mutations::failure)?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let key = row["id"].as_str()?.strip_prefix(prefix.as_str())?;
                let label = serde_json::from_str::<String>(row["value_json"].as_str()?).ok()?;
                Some((Arc::from(key), SharedString::from(label)))
            })
            .collect())
    })
}

fn store_label(
    runtime: &RuntimeHandle,
    viewer: &str,
    key: &str,
    label: Option<String>,
) -> Result<Reply<()>> {
    let id = format!("{}{key}", label_prefix(viewer));
    runtime.submit(move |services| async move {
        let (sql, params) = match label {
            Some(label) => (
                "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                vec![json!(id), json!(json!(label).to_string())],
            ),
            None => ("DELETE FROM app_settings WHERE id = ?1", vec![json!(id)]),
        };
        services
            .executor
            .execute(sql.into(), params)
            .await
            .map(|_| ())
            .map_err(super::mutations::failure)
    })
}

#[derive(Clone, Debug, PartialEq)]
struct LabelTarget {
    key: Arc<str>,
    identity: SharedString,
}

fn label_target(
    provider: Provider,
    connection: &Connection,
    group: &CalendarGroup,
    sole: bool,
) -> Option<LabelTarget> {
    let identity = connection
        .account_identity
        .as_deref()
        .map(str::trim)
        .filter(|identity| !identity.is_empty());
    if !sole && !identity.is_some_and(|identity| identity.eq_ignore_ascii_case(&group.source)) {
        return None;
    }
    let key = match identity {
        Some(identity) => format!("{}:{}", provider.id(), identity.to_lowercase()),
        None => format!("{}:connection:{}", provider.id(), connection.id),
    };
    Some(LabelTarget {
        key: key.into(),
        identity: identity.unwrap_or(&group.source).to_owned().into(),
    })
}

struct LabelDialog {
    provider: Provider,
    target: LabelTarget,
    input: Entity<TextInput>,
    editing: bool,
    busy: bool,
    failed: bool,
    _subscription: Subscription,
}

#[derive(Clone, Debug, PartialEq)]
enum Menu {
    Provider(Provider),
    Account(Provider, Arc<str>, Option<LabelTarget>),
}

pub struct CalendarSidebar {
    runtime: RuntimeHandle,
    calendars: Arc<[CalendarRow]>,
    open: HashSet<Provider>,
    open_key: Option<Vec<bool>>,
    pending: HashMap<Arc<str>, bool>,
    apple_access: AppleAccess,
    apple_pending: bool,
    opening: Option<(Provider, Flow)>,
    menu: Option<(Point<Pixels>, Menu)>,
    permission_dialog: bool,
    label_dialog: Option<LabelDialog>,
    labels: HashMap<Arc<str>, SharedString>,
    labels_stale: bool,
    labels_pending: bool,
    viewer: Option<Arc<str>>,
    signed_in: bool,
    sync: Entity<CalendarSync>,
    watch_cancel: CancellationToken,
    watch_pending: bool,
    message: String,
    _sync: Subscription,
}

impl EventEmitter<CalendarSidebarEvent> for CalendarSidebar {}

impl CalendarSidebar {
    pub fn new(runtime: RuntimeHandle, sync: Entity<CalendarSync>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&sync, |this, _, cx| {
            this.reset_open(cx);
            cx.notify();
        });
        Self {
            runtime,
            calendars: Arc::from([]),
            open: HashSet::new(),
            open_key: None,
            pending: HashMap::new(),
            apple_access: AppleAccess::NotDetermined,
            apple_pending: false,
            opening: None,
            menu: None,
            permission_dialog: false,
            label_dialog: None,
            labels: HashMap::new(),
            labels_stale: false,
            labels_pending: false,
            viewer: None,
            signed_in: false,
            sync,
            watch_cancel: CancellationToken::new(),
            watch_pending: false,
            message: String::new(),
            _sync: subscription,
        }
    }

    pub fn set_viewer(&mut self, viewer: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.viewer != viewer {
            self.viewer = viewer;
            self.labels.clear();
            self.label_dialog = None;
            self.load_labels(cx);
        }
        let signed_in = self.viewer.is_some();
        if self.signed_in != signed_in {
            self.signed_in = signed_in;
            self.refresh_accounts(cx);
            self.reset_open(cx);
            cx.notify();
        }
    }

    pub fn suspend(&mut self) {
        self.watch_cancel.cancel();
        self.labels_stale = false;
        self.menu = None;
        self.label_dialog = None;
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.refresh_apple(cx);
        self.refresh_accounts(cx);
        self.load_labels(cx);
        self.watch_cancel.cancel();
        self.watch_cancel = CancellationToken::new();
        if std::mem::replace(&mut self.watch_pending, true) {
            return;
        }
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let mut retry = true;
            let mut watch = loop {
                let Ok(Some(attempt)) = this.update(cx, |this, _| {
                    this.watch_pending = retry && !this.watch_cancel.is_cancelled();
                    this.watch_pending.then(|| this.watch_cancel.clone())
                }) else {
                    return;
                };
                let reply = runtime.watch_query(CALENDAR_QUERY.into(), vec![]);
                let queue_full = matches!(reply, Err(ServiceError::Busy));
                match async { reply?.receive().await }.await {
                    Ok(watch) => break watch,
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| {
                            this.message = format!("Could not load calendars: {error}");
                            cx.notify();
                        });
                    }
                }
                retry = queue_full && runtime.queue_space().await.is_ok() || attempt.is_cancelled();
            };
            let Ok(cancel) = this.update(cx, |this, _| {
                this.watch_pending = false;
                this.watch_cancel.clone()
            }) else {
                return;
            };
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let snapshot = watch.snapshots.borrow_and_update().rows.clone();
                let error = watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok());
                if this
                    .update(cx, |this, cx| {
                        match error {
                            Some(error) => {
                                this.message = format!("Could not load calendars: {error}")
                            }
                            None => this.replace(rows(&snapshot), cx),
                        }
                        cx.notify();
                    })
                    .is_err()
                    || watch.terminal_error().is_some()
                {
                    break;
                }
                match select(
                    watch.snapshots.changed().boxed(),
                    cancel.cancelled().boxed(),
                )
                .await
                {
                    Either::Left((Ok(()), _)) => {}
                    _ => break,
                }
            }
            let _ = watch.unsubscribe().await;
        })
        .detach();
    }

    fn load_labels(&mut self, cx: &mut Context<Self>) {
        if self.viewer.is_none() {
            return;
        }
        self.labels_stale = true;
        if std::mem::replace(&mut self.labels_pending, true) {
            return;
        }
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(Some(viewer)) = this.update(cx, |this, _| {
                let stale = std::mem::take(&mut this.labels_stale);
                let viewer = this.viewer.clone().filter(|_| stale);
                this.labels_pending = viewer.is_some();
                viewer
            }) {
                let reply = read_labels(&runtime, &viewer);
                let queue_full = matches!(reply, Err(ServiceError::Busy));
                let result = async { reply?.receive().await }.await;
                let space = queue_full && runtime.queue_space().await.is_ok();
                let _ = this.update(cx, |this, cx| {
                    if space {
                        this.labels_stale |= !this.watch_cancel.is_cancelled();
                    } else if this.viewer.as_ref() == Some(&viewer)
                        && let Some(labels) = crate::log_err!(result)
                    {
                        this.labels = labels;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn open_label_dialog(
        &mut self,
        provider: Provider,
        target: LabelTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.labels.get(&target.key).cloned();
        let input = cx.new(|cx| {
            let mut input = TextInput::new(crate::i18n::t("e.g. Work or Personal", cx), cx)
                .inline()
                .label(crate::i18n::t("Label", cx));
            if let Some(current) = &current {
                input.set_text(current.to_string(), cx);
                input.select_all(cx);
            }
            input
        });
        let subscription = cx.subscribe(&input, |this, _, event, cx| match event {
            InputEvent::Submitted => this.save_label(cx),
            InputEvent::Changed => {
                if let Some(dialog) = &mut this.label_dialog {
                    dialog.failed = false;
                }
                cx.notify();
            }
            InputEvent::Rejected => {}
        });
        input.focus_handle(cx).focus(window, cx);
        self.label_dialog = Some(LabelDialog {
            provider,
            target,
            input,
            editing: current.is_some(),
            busy: false,
            failed: false,
            _subscription: subscription,
        });
    }

    pub(super) fn covers_page(&self) -> bool {
        self.menu.is_some() || self.label_dialog.is_some() || self.permission_dialog
    }

    fn close_label_dialog(&mut self, cx: &mut Context<Self>) {
        self.label_dialog = None;
        cx.notify();
    }

    fn save_label(&mut self, cx: &mut Context<Self>) {
        let (Some(viewer), Some(dialog)) = (self.viewer.clone(), &mut self.label_dialog) else {
            return;
        };
        if dialog.busy {
            return;
        }
        dialog.busy = true;
        let label = clean_label(&dialog.input.read(cx).buffer.text);
        let key = dialog.target.key.clone();
        let submitted = dialog.input.entity_id();
        let reply = store_label(&self.runtime, &viewer, &key, label.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                if this.viewer.as_deref() == Some(&*viewer) {
                    let saved = crate::log_err!(result).is_some();
                    this.finish_label_save(submitted, key, label, saved, cx);
                }
            });
        })
        .detach();
    }

    fn finish_label_save(
        &mut self,
        submitted: gpui::EntityId,
        key: Arc<str>,
        label: Option<String>,
        saved: bool,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .label_dialog
            .as_mut()
            .filter(|dialog| dialog.input.entity_id() == submitted);
        if saved {
            match label {
                Some(label) => self.labels.insert(key, label.into()),
                None => self.labels.remove(&key),
            };
            if current.is_some() {
                self.label_dialog = None;
            }
        } else if let Some(dialog) = current {
            dialog.busy = false;
            dialog.failed = true;
        }
        cx.notify();
    }

    fn refresh_accounts(&mut self, cx: &mut Context<Self>) {
        if self.signed_in && crate::product::account::is_paid(cx) {
            self.sync.update(cx, |sync, cx| sync.refresh_accounts(cx));
        }
    }

    fn services(&self, cx: &App) -> Option<Arc<dyn CalendarAccounts>> {
        self.sync.read(cx).services()
    }

    fn refresh_apple(&mut self, cx: &App) {
        self.apple_access = match self.services(cx) {
            Some(services) => services.apple_access(),
            None if apple_authorized() => AppleAccess::Authorized,
            None => AppleAccess::NotDetermined,
        };
    }

    fn replace(&mut self, calendars: Vec<CalendarRow>, cx: &App) {
        self.message.clear();
        self.pending.retain(|id, enabled| {
            calendars
                .iter()
                .any(|row| &row.id == id && row.enabled != *enabled)
        });
        self.calendars = calendars.into();
        self.reset_open(cx);
    }

    fn connections(&self, provider: Provider, cx: &App) -> Option<Vec<Connection>> {
        match &self.sync.read(cx).accounts {
            Accounts::Ready(connections) => Some(
                connections
                    .iter()
                    .filter(|connection| connection.provider == provider)
                    .cloned()
                    .collect(),
            ),
            _ => None,
        }
    }

    fn connected(&self, provider: Provider, cx: &App) -> bool {
        self.signed_in
            && self
                .connections(provider, cx)
                .is_some_and(|connections| !connections.is_empty())
    }

    fn reset_open(&mut self, cx: &App) {
        let key = Provider::visible()
            .iter()
            .map(|provider| self.connected(*provider, cx))
            .collect::<Vec<_>>();
        if self.open_key.as_ref() != Some(&key) {
            self.open = Provider::visible()
                .iter()
                .copied()
                .filter(|provider| !provider.cloud() || self.connected(*provider, cx))
                .collect();
            self.open_key = Some(key);
        }
    }

    fn can_add_account(&self, provider: Provider, cx: &App) -> bool {
        provider.cloud()
            && self.signed_in
            && crate::product::account::is_paid(cx)
            && self.connections(provider, cx).is_some()
    }

    fn toggle_calendar(&mut self, row: &CalendarRow, cx: &mut Context<Self>) {
        let enabled = !self.pending.get(&row.id).copied().unwrap_or(row.enabled);
        self.pending.insert(row.id.clone(), enabled);
        cx.notify();
        let reply = set_enabled(&self.runtime, row.id.clone(), enabled);
        let id = row.id.clone();
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.sync.update(cx, |sync, cx| sync.schedule_debounced(cx)),
                    Err(error) => {
                        if this.pending.get(&id) == Some(&enabled) {
                            this.pending.remove(&id);
                        }
                        this.message = format!("Could not update the calendar: {error}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_calendars(&mut self, cx: &mut Context<Self>) {
        self.refresh_accounts(cx);
        self.sync.update(cx, |sync, cx| {
            sync.cancel_debounced(cx);
            sync.schedule(cx);
        });
    }

    fn start_flow(
        &mut self,
        provider: Provider,
        flow: Flow,
        connection: Option<Arc<str>>,
        cx: &mut Context<Self>,
    ) {
        let Some(services) = self.services(cx) else {
            cx.emit(CalendarSidebarEvent::Connect);
            return;
        };
        if self.opening.is_some() {
            return;
        }
        self.opening = Some((provider, flow));
        self.message.clear();
        if flow != Flow::Disconnect {
            self.sync
                .update(cx, |sync, cx| sync.watch_for_new_connection(cx));
        }
        cx.notify();
        let job = services.open(provider, flow, connection);
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.opening = None;
                if let Err(error) = result
                    && !matches!(error, desktop_runtime::ServiceError::Cancelled)
                {
                    if crate::product::integrations::is_pro_required(&error) {
                        crate::product::account::notify_plan_required(cx);
                    }
                    this.message = crate::product::integrations::setup_error_message(&error, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn connect_apple(&mut self, cx: &mut Context<Self>) {
        if self.apple_pending {
            return;
        }
        let Some(services) = self.services(cx) else {
            cx.emit(CalendarSidebarEvent::Connect);
            return;
        };
        self.refresh_apple(cx);
        if self.apple_access == AppleAccess::Denied {
            self.permission_dialog = true;
            cx.notify();
            return;
        }
        self.apple_pending = true;
        cx.notify();
        let job = services.request_apple();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.apple_pending = false;
                this.refresh_apple(cx);
                if result.is_ok() {
                    this.sync.update(cx, |sync, cx| sync.schedule(cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn disconnect_apple(&mut self, cx: &mut Context<Self>) {
        let Some(services) = self.services(cx) else {
            return;
        };
        let job = services.disconnect_apple();
        self.refresh_apple(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.message = format!("Could not disconnect Apple Calendar: {error}");
                }
                this.sync.update(cx, |sync, cx| sync.schedule(cx));
                cx.notify();
            });
        })
        .detach();
    }

    fn provider_menu(&self, provider: Provider, cx: &App) -> Vec<MenuItem> {
        if self.can_add_account(provider, cx) {
            vec![MenuItem::new(crate::i18n::tf(
                "Add {0} account",
                &[("0", provider.name())],
                cx,
            ))]
        } else if provider == Provider::Apple && self.apple_access == AppleAccess::Authorized {
            vec![
                reconnect_item(cx).disabled(self.apple_pending),
                disconnect_item(cx).disabled(self.apple_pending),
            ]
        } else {
            vec![]
        }
    }

    fn choose(&mut self, menu: Menu, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        match menu {
            Menu::Provider(provider) if provider.cloud() => {
                self.start_flow(provider, Flow::Connect, None, cx)
            }
            Menu::Provider(_) if index == 0 => self.connect_apple(cx),
            Menu::Provider(_) => self.disconnect_apple(cx),
            Menu::Account(provider, _, Some(target)) if index == 0 => {
                self.open_label_dialog(provider, target, window, cx)
            }
            Menu::Account(provider, connection, target) => self.start_flow(
                provider,
                if index == usize::from(target.is_some()) {
                    Flow::Reconnect
                } else {
                    Flow::Disconnect
                },
                Some(connection),
                cx,
            ),
        }
        cx.notify();
    }

    fn click_provider(&mut self, provider: Provider, cx: &mut Context<Self>) {
        if provider == Provider::Apple && self.apple_access != AppleAccess::Authorized {
            self.connect_apple(cx);
            return;
        }
        if self.can_add_account(provider, cx)
            && self
                .connections(provider, cx)
                .is_some_and(|connections| connections.is_empty())
        {
            self.start_flow(provider, Flow::Connect, None, cx);
            return;
        }
        if !self.open.remove(&provider) {
            self.open.insert(provider);
        }
        cx.notify();
    }

    fn provider_icon(provider: Provider) -> gpui::Div {
        let image = match provider {
            Provider::Apple => img("workspace/AppleCalendar.png").size(px(20.)),
            Provider::Google => img("workspace/GoogleCalendar.svg").w(px(15.)).h(px(16.)),
            Provider::Outlook => img("workspace/OutlookIcon.svg").w(px(16.)).h(px(15.)),
        };
        div()
            .size(px(20.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(image)
    }

    fn round_button(id: SharedString, colors: Theme) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .p_1()
            .rounded(radius::FULL)
            .flex_shrink_0()
            .cursor_pointer()
            .hover(move |style| style.bg(colors.accent))
    }

    fn open_menu(
        &mut self,
        position: Point<Pixels>,
        menu: Menu,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let items = self.menu_items(&menu, cx);
        let chosen = menu.clone();
        if !native_context_menu(
            position,
            &items,
            window,
            cx,
            move |this, index, window, cx| this.choose(chosen, index, window, cx),
        ) {
            self.menu = Some((position, menu));
        }
        cx.notify();
    }

    fn menu_items(&self, menu: &Menu, cx: &App) -> Vec<MenuItem> {
        match menu {
            Menu::Provider(provider) => self.provider_menu(*provider, cx),
            Menu::Account(_, _, target) => target
                .iter()
                .map(|target| {
                    let label = if self.labels.contains_key(&target.key) {
                        "Edit label"
                    } else {
                        "Add label"
                    };
                    MenuItem::new(crate::i18n::t(label, cx)).icon("workspace/Tag01Icon.svg")
                })
                .chain([reconnect_item(cx), disconnect_item(cx)])
                .collect(),
        }
    }

    fn provider(&self, provider: Provider, colors: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let needs_permission =
            provider == Provider::Apple && self.apple_access != AppleAccess::Authorized;
        let open = !needs_permission && self.open.contains(&provider);
        let can_add = self.can_add_account(provider, cx);
        let add_button = can_add && crate::product::account::is_pro(cx);
        let menu_button = provider == Provider::Apple && !needs_permission;
        let has_menu = !self.provider_menu(provider, cx).is_empty();
        let group = SharedString::from(format!("calendar-provider-row:{}", provider.id()));
        let plus = |busy: bool| {
            if busy {
                spinner(16., colors.muted_foreground).into_any_element()
            } else {
                svg()
                    .path("workspace/PlusIcon.svg")
                    .size(px(16.))
                    .text_color(colors.muted_foreground)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "calendar-provider:{}",
                        provider.id()
                    )))
                    .a11y_button(provider.name())
                    .when(!needs_permission, |row| row.aria_expanded(open))
                    .group(group.clone())
                    .mx(px(-12.))
                    .px_3()
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.click_provider(provider, cx)))
                    .when(has_menu, |row| {
                        row.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.open_menu(event.position, Menu::Provider(provider), window, cx)
                            }),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .py_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Self::provider_icon(provider))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(provider.name()),
                            ),
                    )
                    .map(|row| {
                        if needs_permission {
                            let connect = crate::i18n::tf_resolved(
                                "Connect {0}",
                                &[("0", provider.name())],
                                cx,
                            );
                            row.child(
                                Self::round_button(
                                    SharedString::from(format!(
                                        "calendar-connect:{}",
                                        provider.id()
                                    )),
                                    colors,
                                )
                                .a11y_button(connect.0)
                                .a11y_language(connect.1)
                                .when(self.apple_pending, |button| button.opacity(0.5))
                                .child(plus(self.apple_pending))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.connect_apple(cx);
                                    },
                                )),
                            )
                        } else if add_button {
                            let busy = self.opening == Some((provider, Flow::Connect));
                            let (add_text, add_locale) = crate::i18n::tf_resolved(
                                "Add {0} account",
                                &[("0", provider.name())],
                                cx,
                            );
                            row.child(
                                Self::round_button(
                                    SharedString::from(format!(
                                        "calendar-connect:{}",
                                        provider.id()
                                    )),
                                    colors,
                                )
                                .a11y_button(add_text)
                                .a11y_language(add_locale)
                                .when(self.opening.is_some(), |button| button.opacity(0.5))
                                .child(plus(busy))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.start_flow(provider, Flow::Connect, None, cx);
                                    },
                                )),
                            )
                        } else if menu_button {
                            let actions =
                                crate::i18n::t_resolved("Open calendar account actions", cx);
                            row.child(
                                Self::round_button(
                                    SharedString::from(format!("calendar-more:{}", provider.id())),
                                    colors,
                                )
                                .a11y_button(actions.text)
                                .a11y_language(actions.locale)
                                .invisible()
                                .group_hover(group.clone(), |style| style.visible())
                                .child(
                                    svg()
                                        .path("workspace/MoreHorizontalIcon.svg")
                                        .size(px(16.))
                                        .text_color(colors.muted_foreground),
                                )
                                .on_click(cx.listener(
                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                        this.open_menu(
                                            event.position(),
                                            Menu::Provider(provider),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                        } else {
                            row
                        }
                    })
                    .when(!needs_permission, |row| {
                        row.child(
                            svg()
                                .path("workspace/ArrowRight01Icon.svg")
                                .size(px(16.))
                                .flex_shrink_0()
                                .text_color(colors.muted_foreground)
                                .when(open, |caret| {
                                    caret.with_transformation(Transformation::rotate(radians(
                                        std::f32::consts::FRAC_PI_2,
                                    )))
                                }),
                        )
                    }),
            )
            .when(open, |view| {
                view.child(self.provider_content(provider, colors, cx))
            })
    }

    fn link(
        id: SharedString,
        label: impl Into<SharedString>,
        color: Hsla,
        hover: Hsla,
        busy: bool,
        disabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let label = label.into();
        div()
            .id(id)
            .a11y_button(label.clone())
            .a11y_disabled(disabled)
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .line_height(px(20.))
            .underline()
            .text_color(color)
            .cursor_pointer()
            .hover(move |style| style.text_color(hover))
            .when(disabled, |link| link.opacity(0.5))
            .when(busy, |link| link.child(spinner(12., color)))
            .child(label)
    }

    fn provider_content(
        &self,
        provider: Provider,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let content = div().pb_3().text_sm();
        let issues = self.sync.read(cx).sync_issues();
        if !provider.cloud() {
            let groups = groups_with_issues(provider, &self.calendars, &[], &issues);
            return content.child(self.selection(provider, groups, &[], colors, cx));
        }
        let (label_text, label_locale) =
            crate::i18n::tf_resolved("Connect {0} Calendar", &[("0", provider.name())], cx);
        if !self.signed_in {
            return content.child(
                div().pt_1().pb_2().flex().child(
                    div()
                        .text_xs()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .opacity(0.5)
                        .child(label_text),
                ),
            );
        }
        if !crate::product::account::is_pro(cx) {
            return content.child(
                div().pt_1().pb_2().flex().child(
                    div()
                        .relative()
                        .opacity(0.6)
                        .text_xs()
                        .line_height(px(20.))
                        .underline()
                        .text_color(colors.muted_foreground)
                        .child(label_text)
                        .child(div().absolute().inset_0().occlude()),
                ),
            );
        }
        let connections = self.connections(provider, cx);
        if let Some(connections) = connections.clone().filter(|list| !list.is_empty()) {
            let groups = groups_with_issues(provider, &self.calendars, &connections, &issues);
            return content.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .pb_2()
                    .children(
                        connections
                            .iter()
                            .filter(|connection| connection.reconnect_required)
                            .map(|connection| self.reconnect_required(connection, colors, cx)),
                    )
                    .child(self.selection(provider, groups, &connections, colors, cx)),
            );
        }
        if self.sync.read(cx).accounts == Accounts::Failed {
            return content.child(
                div()
                    .pt_1()
                    .pb_2()
                    .text_xs()
                    .line_height(px(20.))
                    .text_color(colors.alert_foreground)
                    .child(crate::i18n::t("Failed to load integration status", cx)),
            );
        }
        let busy = self.opening == Some((provider, Flow::Connect));
        content.child(
            div().pt_1().pb_2().flex().child(crate::i18n::locale_scope(
                SharedString::from(format!("calendar-connect-link-locale:{}", provider.id())),
                label_locale,
                Self::link(
                    SharedString::from(format!("calendar-connect-link:{}", provider.id())),
                    label_text,
                    colors.muted_foreground,
                    colors.foreground,
                    busy,
                    self.opening.is_some(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.start_flow(provider, Flow::Connect, None, cx)
                })),
            )),
        )
    }

    fn reconnect_required(
        &self,
        connection: &Connection,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let provider = connection.provider;
        let (reconnect, disconnect) = (connection.id.clone(), connection.id.clone());
        let opening = self.opening.is_some();
        let reconnect_label = crate::i18n::t_resolved("Reconnect", cx);
        let disconnect_label = crate::i18n::t_resolved("Disconnect", cx);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pb_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(rgb(AMBER_700))
                    .child(div().size(px(10.)).rounded(radius::FULL).bg(rgb(AMBER_500)))
                    .child(crate::i18n::tf(
                        "Reconnect required for {0} Calendar",
                        &[("0", provider.name())],
                        cx,
                    )),
            )
            .when_some(connection.error.clone(), |view, error| {
                view.child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(SharedString::from(error)),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(crate::i18n::locale_scope(
                        SharedString::from(format!("calendar-reconnect-locale:{}", connection.id)),
                        reconnect_label.locale,
                        Self::link(
                            SharedString::from(format!("calendar-reconnect:{}", connection.id)),
                            reconnect_label.text,
                            colors.muted_foreground,
                            colors.foreground,
                            self.opening == Some((provider, Flow::Reconnect)),
                            opening,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_flow(provider, Flow::Reconnect, Some(reconnect.clone()), cx)
                        })),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child("or"),
                    )
                    .child(crate::i18n::locale_scope(
                        SharedString::from(format!("calendar-disconnect-locale:{}", connection.id)),
                        disconnect_label.locale,
                        Self::link(
                            SharedString::from(format!("calendar-disconnect:{}", connection.id)),
                            disconnect_label.text,
                            colors.alert_foreground,
                            colors.alert_foreground,
                            self.opening == Some((provider, Flow::Disconnect)),
                            opening,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_flow(
                                provider,
                                Flow::Disconnect,
                                Some(disconnect.clone()),
                                cx,
                            )
                        })),
                    )),
            )
    }

    fn selection(
        &self,
        provider: Provider,
        groups: Vec<CalendarGroup>,
        connections: &[Connection],
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if groups.is_empty() {
            let loading = provider.cloud() && self.sync.read(cx).status() == SyncStatus::Syncing;
            return div()
                .px_4()
                .py_6()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .child(if loading {
                    div()
                        .mb_2()
                        .child(spinner(24., colors.muted_foreground.opacity(0.7)))
                        .into_any_element()
                } else {
                    svg()
                        .path("workspace/CalendarOffIcon.svg")
                        .size(px(24.))
                        .mb_2()
                        .text_color(colors.muted_foreground.opacity(0.7))
                        .into_any_element()
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(if loading {
                            crate::i18n::t("Loading calendars...", cx)
                        } else {
                            crate::i18n::t("No calendars found", cx)
                        })
                        .when(!loading, |row| {
                            let refresh = crate::i18n::t_resolved("Refresh calendars", cx);
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "calendar-refresh:{}",
                                        provider.id()
                                    )))
                                    .a11y_button(refresh.text)
                                    .a11y_language(refresh.locale)
                                    .p_1()
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(colors.accent))
                                    .child(
                                        svg()
                                            .path("workspace/RefreshIcon.svg")
                                            .size(px(12.))
                                            .text_color(colors.muted_foreground),
                                    )
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.refresh_calendars(cx)),
                                    ),
                            )
                        }),
                );
        }
        let loading = self.sync.read(cx).status() == SyncStatus::Syncing;
        let multiple = groups.len() > 1;
        let targets = groups
            .iter()
            .map(|group| {
                let connection = connections
                    .iter()
                    .find(|connection| connection.id == group.connection)?;
                let sole = groups
                    .iter()
                    .filter(|other| other.connection == group.connection)
                    .count()
                    == 1;
                label_target(provider, connection, group, sole)
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .children(groups.into_iter().enumerate().map(|(index, group)| {
                let account = connections
                    .iter()
                    .find(|connection| connection.id == group.connection)
                    .map(|connection| connection.id.clone());
                let target = targets[index].clone();
                let issue = group.issue;
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(issue.is_some() || multiple || account.is_some(), |view| {
                        view.child(
                            self.group_header(provider, index, &group, account, target, colors, cx),
                        )
                    })
                    .when_some(issue, |view, issue| {
                        let refresh = crate::i18n::t_resolved("Refresh calendars", cx);
                        view.child(
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(rgb(AMBER_700))
                                        .child(issue.message()),
                                )
                                .child(crate::i18n::locale_scope(
                                    SharedString::from(format!(
                                        "calendar-issue-refresh-locale:{}:{index}",
                                        provider.id()
                                    )),
                                    refresh.locale,
                                    div()
                                        .id(SharedString::from(format!(
                                            "calendar-issue-refresh:{}:{index}",
                                            provider.id()
                                        )))
                                        .a11y_button(refresh.text)
                                        .a11y_disabled(loading)
                                        .p_1()
                                        .rounded(radius::FULL)
                                        .flex_shrink_0()
                                        .when(loading, |button| button.opacity(0.5))
                                        .when(!loading, |button| {
                                            button
                                                .cursor_pointer()
                                                .hover(move |style| style.bg(colors.accent))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.refresh_calendars(cx)
                                                }))
                                        })
                                        .child(
                                            svg()
                                                .path("workspace/RefreshIcon.svg")
                                                .size(px(12.))
                                                .text_color(colors.muted_foreground),
                                        ),
                                )),
                        )
                    })
                    .children(
                        group
                            .calendars
                            .iter()
                            .map(|row| self.calendar_row(row, colors, cx)),
                    )
            }))
    }

    fn group_header(
        &self,
        provider: Provider,
        index: usize,
        group: &CalendarGroup,
        account: Option<Arc<str>>,
        target: Option<LabelTarget>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let name = SharedString::from(format!("calendar-group:{}:{index}", provider.id()));
        let labeled = target.as_ref().and_then(|target| {
            self.labels
                .get(&target.key)
                .map(|label| (label.clone(), target.identity.clone()))
        });
        div()
            .id(name.clone())
            .group(name.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .py_1()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "calendar-group-title:{}:{index}",
                        provider.id()
                    )))
                    .truncate()
                    .text_xs()
                    .line_height(px(16.))
                    .font(crate::ui::theme::heading_font())
                    .text_color(colors.muted_foreground)
                    .map(|title| match labeled {
                        Some((label, identity)) => title
                            .a11y_text(SharedString::from(format!("{label}, {identity}")))
                            .tooltip(crate::ui::components::tooltip(identity))
                            .child(label),
                        None => title.child(SharedString::from(group.source.clone())),
                    }),
            )
            .when_some(account, |header, account| {
                let right_click = account.clone();
                let right_target = target.clone();
                header
                    .mx(px(-12.))
                    .px_3()
                    .rounded(radius::FULL)
                    .hover(move |style| style.bg(colors.accent))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_menu(
                                event.position,
                                Menu::Account(provider, right_click.clone(), right_target.clone()),
                                window,
                                cx,
                            )
                        }),
                    )
                    .child({
                        let actions = crate::i18n::t_resolved("Open calendar account actions", cx);
                        Self::round_button(name.clone(), colors)
                            .a11y_button(actions.text)
                            .a11y_language(actions.locale)
                            .invisible()
                            .group_hover(name, |style| style.visible())
                            .child(
                                svg()
                                    .path("workspace/MoreHorizontalIcon.svg")
                                    .size(px(16.))
                                    .text_color(colors.muted_foreground),
                            )
                            .on_click(cx.listener(
                                move |this, event: &gpui::ClickEvent, window, cx| {
                                    this.open_menu(
                                        event.position(),
                                        Menu::Account(provider, account.clone(), target.clone()),
                                        window,
                                        cx,
                                    )
                                },
                            ))
                    })
            })
    }

    fn calendar_row(
        &self,
        row: &CalendarRow,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let enabled = self.pending.get(&row.id).copied().unwrap_or(row.enabled);
        let color = parse_color(&row.color).unwrap_or_else(|| rgb(0x888888).into());
        let target = row.clone();
        let row_name = if row.name.is_empty() {
            crate::i18n::t_shared("Untitled", cx)
        } else {
            SharedString::from(row.name.clone())
        };
        div()
            .id(SharedString::from(format!("calendar-toggle:{}", row.id)))
            .a11y_checkbox(row_name.clone(), enabled)
            .w_full()
            .py_1()
            .pr_2()
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_calendar(&target, cx)))
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius::SM)
                    .border_1()
                    .border_color(color)
                    .when(enabled, |check| {
                        check.bg(color).child(
                            svg()
                                .path("workspace/CheckIcon.svg")
                                .size(px(12.))
                                .text_color(Theme::light().primary_foreground),
                        )
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(colors.foreground)
                    .child(row_name),
            )
    }

    fn render_label_dialog(
        &self,
        dialog: &LabelDialog,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let title = crate::i18n::t_resolved(
            if dialog.editing {
                "Edit label"
            } else {
                "Add label"
            },
            cx,
        );
        let hint = if dialog.failed {
            crate::i18n::t("Could not save the label.", cx)
        } else {
            crate::i18n::t("Leave blank to show the original name.", cx)
        };
        modal(
            window,
            crate::i18n::locale_scope(
                "calendar-label-dialog-locale",
                title.locale,
                glass_dialog(colors)
                    .a11y_dialog(title.text)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.close_label_dialog(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_label_dialog(cx)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .text_center()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .font(crate::ui::theme::heading_font())
                                    .child(title.text),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .child(SharedString::from(format!(
                                        "{} · {}",
                                        dialog.provider.name(),
                                        dialog.target.identity
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .h(px(36.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(
                                        if dialog.input.focus_handle(cx).is_focused(window) {
                                            colors.ring
                                        } else {
                                            colors.input
                                        },
                                    )
                                    .shadow_xs()
                                    .text_sm()
                                    .child(dialog.input.clone()),
                            )
                            .child(
                                div()
                                    .text_center()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(if dialog.failed {
                                        colors.alert_foreground
                                    } else {
                                        colors.muted_foreground
                                    })
                                    .child(hint),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                dialog_button(
                                    "dialog-cancel",
                                    crate::i18n::t("Cancel", cx),
                                    false,
                                    colors,
                                )
                                .flex_1()
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.close_label_dialog(cx)),
                                ),
                            )
                            .child(
                                dialog_button(
                                    "dialog-save-label",
                                    crate::i18n::t("Save", cx),
                                    false,
                                    colors,
                                )
                                .flex_1()
                                .when(dialog.busy, |button| button.opacity(0.5))
                                .on_click(cx.listener(|this, _, _, cx| this.save_label(cx))),
                            ),
                    ),
            )
            .into_any_element(),
        )
    }

    fn permission_dialog(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let colors = theme(window);
        let title = crate::i18n::t_resolved("Apple Calendar access is off", cx);
        let body = crate::i18n::t(
            "Turn on Anarlog in System Settings → Privacy & Security → Calendars, then return here.",
            cx,
        );
        let cancel = crate::i18n::t_resolved("Cancel", cx);
        let open_settings = crate::i18n::t_resolved("Open Settings", cx);
        let text = |content: SharedString| {
            div()
                .w_full()
                .text_center()
                .text_size(px(13.))
                .text_color(colors.foreground)
                .child(content)
        };
        modal(
            window,
            crate::i18n::locale_scope(
                "calendar-permission-dialog-locale",
                title.locale,
                glass_dialog(colors)
                    .a11y_dialog(title.text)
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.permission_dialog = false;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                text(SharedString::new_static(title.text))
                                    .font(crate::ui::theme::heading_font())
                                    .line_height(px(20.)),
                            )
                            .child(
                                text(SharedString::new_static(body)).line_height(px(13. * 1.36)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                dialog_button(
                                    "dialog-cancel",
                                    crate::i18n::t("Cancel", cx),
                                    false,
                                    colors,
                                )
                                .a11y_language(cancel.locale)
                                .flex_1()
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.permission_dialog = false;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                dialog_button(
                                    "dialog-open-settings",
                                    crate::i18n::t("Open Settings", cx),
                                    false,
                                    colors,
                                )
                                .a11y_language(open_settings.locale)
                                .flex_1()
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.permission_dialog = false;
                                        if let Some(services) = this.services(cx)
                                            && let Err(error) = services.open_apple_settings()
                                        {
                                            this.message = error.to_string();
                                        }
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .into_any_element(),
        )
    }
}

fn apple_authorized() -> bool {
    #[cfg(target_os = "macos")]
    {
        anlg_apple_calendar::Handle::authorization_status()
            == anlg_apple_calendar::CalendarAuthStatus::Authorized
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn reconnect_item(cx: &App) -> MenuItem {
    MenuItem::new(crate::i18n::t("Reconnect", cx)).icon("workspace/RefreshIcon.svg")
}

fn disconnect_item(cx: &App) -> MenuItem {
    MenuItem::new(crate::i18n::t("Disconnect", cx))
        .icon("workspace/Unlink02Icon.svg")
        .destructive()
}

fn spinner(size: f32, color: Hsla) -> impl IntoElement {
    svg()
        .path("chat/LoaderCircleIcon.svg")
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
        .with_animation(
            "calendar-sidebar-spinner",
            Animation::new(Duration::from_secs(1)).repeat(),
            |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
        )
}

const AMBER_500: u32 = 0xfe9a00;
const AMBER_700: u32 = 0xbb4d00;

impl Drop for CalendarSidebar {
    fn drop(&mut self) {
        self.watch_cancel.cancel();
    }
}

impl Render for CalendarSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let menu = self.menu.clone().map(|(position, menu)| {
            let items = self.menu_items(&menu, cx);
            drawn_context_menu(
                "calendar-sidebar-menu",
                position,
                items,
                colors,
                cx.listener(move |this, index: &usize, window, cx| {
                    this.choose(menu.clone(), *index, window, cx)
                }),
                cx.listener(|this, _: &(), _, cx| {
                    this.menu = None;
                    cx.notify();
                }),
            )
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .pb_2()
            .child(
                div()
                    .h(px(48.))
                    .flex_shrink_0()
                    .flex()
                    .items_start()
                    .pr_1()
                    .pl(crate::zoom::window_controls_gutter(cx))
                    .pt(crate::zoom::window_controls_top(cx))
                    .child({
                        let go_home = crate::i18n::t_resolved("Go home", cx);
                        div()
                            .id("calendar-back")
                            .a11y_button(go_home.text)
                            .a11y_language(go_home.locale)
                            .group("calendar-back")
                            .size(px(28.))
                            .rounded(radius::FULL)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(colors.accent))
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(CalendarSidebarEvent::Back)),
                            )
                            .child(
                                svg()
                                    .path("workspace/ArrowLeft02Icon.svg")
                                    .size(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .group_hover("calendar-back", move |style| {
                                        style.text_color(colors.foreground)
                                    }),
                            )
                    })
                    .child(crate::platform::windows::title_area()),
            )
            .child(
                div()
                    .id("calendar-providers")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_3()
                    .children(
                        Provider::visible()
                            .iter()
                            .map(|provider| self.provider(*provider, colors, cx)),
                    )
                    .when(
                        !self.message.is_empty()
                            && super::library_not_opened(&self.runtime, cx).is_none(),
                        |view| {
                            view.child(
                                div()
                                    .pt_2()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(self.message.clone()),
                            )
                        },
                    ),
            )
            .children(menu)
            .when(self.permission_dialog, |view| {
                view.child(self.permission_dialog(window, cx))
            })
            .children(
                self.label_dialog
                    .as_ref()
                    .map(|dialog| self.render_label_dialog(dialog, window, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_labels_stay_scoped_to_their_user_and_account_across_restarts() {
        use desktop_runtime::Profile;
        use futures::executor::block_on;

        fn start(directory: &std::path::Path) -> RuntimeHandle {
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.join("library.sqlite"),
            })
            .unwrap();
            block_on(ready.receive()).unwrap();
            runtime
        }
        let store = |runtime: &RuntimeHandle, viewer: &str, key: &str, text: &str| {
            block_on(
                store_label(runtime, viewer, key, clean_label(text))
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let read = |runtime: &RuntimeHandle, viewer: &str| {
            let mut labels = block_on(read_labels(runtime, viewer).unwrap().receive())
                .unwrap()
                .into_iter()
                .map(|(key, label)| (key.to_string(), label.to_string()))
                .collect::<Vec<_>>();
            labels.sort();
            labels
        };

        let directory = tempfile::tempdir().unwrap();
        let runtime = start(directory.path());
        store(&runtime, "user-a", "google:work@example.com", "  Work  ");
        store(&runtime, "user-a", "google:me@example.com", "개인 일정 📅");
        store(&runtime, "user-a", "google:old@example.com", "Old");
        store(&runtime, "user-a", "google:old@example.com", "   ");
        store(
            &runtime,
            "user-b",
            "google:work@example.com",
            &"x".repeat(80),
        );
        block_on(runtime.shutdown()).unwrap();

        let runtime = start(directory.path());
        assert_eq!(
            read(&runtime, "user-a"),
            [
                ("google:me@example.com".into(), "개인 일정 📅".into()),
                ("google:work@example.com".into(), "Work".into()),
            ]
        );
        assert_eq!(
            read(&runtime, "user-b"),
            [(
                "google:work@example.com".into(),
                "x".repeat(MAX_LABEL_CHARS)
            )]
        );
        assert!(read(&runtime, "user").is_empty());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_busy_library_holds_one_visit_and_refused_calendars_recover_unless_the_page_closed(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::{block_queue, run_queued, wait_until};

        let (_directory, runtime) = super::super::calendar::tests::library(cx);
        let label = store_label(&runtime, "user", "google:work", clean_label("Work"));
        futures::executor::block_on(label.unwrap().receive()).unwrap();
        let block = |name: &str, full: bool| {
            let sql = format!(
                "INSERT OR REPLACE INTO calendars(id,name,provider) VALUES ('c','{name}','google')"
            );
            block_queue(&runtime, sql, full)
        };
        let sync = cx.new(|_| CalendarSync::new());
        let sidebar = cx.new(|cx| CalendarSidebar::new(runtime.clone(), sync, cx));
        let shows = |cx: &gpui::TestAppContext, name: &str| {
            sidebar.read_with(cx, |sidebar, _| {
                sidebar.message.is_empty()
                    && sidebar.labels.len() == 1
                    && sidebar.calendars.iter().any(|row| &*row.name == name)
            })
        };

        let release = block("Visited", false);
        sidebar.update(cx, |sidebar, _| sidebar.viewer = Some("user".into()));
        for _ in 0..desktop_runtime::QUEUE_CAPACITY {
            sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
            cx.run_until_parked();
            sidebar.update(cx, |sidebar, _| sidebar.suspend());
        }
        sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
        cx.run_until_parked();
        assert_eq!(runtime.metrics().queued, 2);
        release();
        wait_until(cx.executor(), "the last visit", || shows(cx, "Visited"));

        sidebar.update(cx, |sidebar, _| {
            sidebar.suspend();
            sidebar.labels.clear();
        });
        run_queued(cx.executor(), &runtime);
        let release = block("Recovered", true);
        sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
        cx.run_until_parked();
        assert!(sidebar.read_with(cx, |sidebar, _| sidebar.message.contains("queue is full")));
        release();
        wait_until(cx.executor(), "the refused calendars", || {
            shows(cx, "Recovered")
        });

        let release = block("Freed at once", true);
        sidebar.update(cx, |sidebar, cx| {
            sidebar.labels.clear();
            sidebar.activate(cx);
        });
        release();
        wait_until(cx.executor(), "the refused labels", || {
            shows(cx, "Freed at once")
        });

        let release = block("Closed", true);
        sidebar.update(cx, |sidebar, cx| {
            sidebar.labels.clear();
            sidebar.activate(cx);
        });
        cx.run_until_parked();
        sidebar.update(cx, |sidebar, _| sidebar.suspend());
        release();
        assert_eq!(run_queued(cx.executor(), &runtime), 0);
        sidebar.read_with(cx, |sidebar, _| {
            assert_eq!(&*sidebar.calendars[0].name, "Freed at once");
            assert!(sidebar.labels.is_empty());
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_request_made_before_an_older_result_is_seen_reads_again(cx: &mut gpui::TestAppContext) {
        use crate::test_support::{block_queue, run_queued};

        let (_directory, runtime) = super::super::calendar::tests::library(cx);
        let label = store_label(&runtime, "user", "google:work", clean_label("Work"));
        futures::executor::block_on(label.unwrap().receive()).unwrap();
        let run = |sql: &str| block_queue(&runtime, sql.into(), false)();
        run("INSERT INTO calendars(id,name,provider) VALUES ('c','Work','google')");
        let mut watches = std::iter::from_fn(|| {
            let reply = runtime.watch_query("SELECT 1".into(), vec![]).unwrap();
            futures::executor::block_on(reply.receive()).ok()
        })
        .collect::<Vec<_>>();
        let sync = cx.new(|_| CalendarSync::new());
        let sidebar = cx.new(|cx| CalendarSidebar::new(runtime.clone(), sync, cx));
        sidebar.update(cx, |sidebar, _| sidebar.viewer = Some("user".into()));
        run("ALTER TABLE app_settings RENAME TO held");
        sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
        cx.run_until_parked();
        run("ALTER TABLE held RENAME TO app_settings");
        futures::executor::block_on(watches.pop().unwrap().unsubscribe()).unwrap();
        sidebar.update(cx, |sidebar, cx| {
            sidebar.suspend();
            sidebar.activate(cx);
        });
        assert_eq!(run_queued(cx.executor(), &runtime), 2);
        sidebar.read_with(cx, |sidebar, _| {
            assert_eq!(sidebar.message, "");
            assert_eq!(&*sidebar.calendars[0].name, "Work");
            assert_eq!(sidebar.labels.len(), 1);
        });
        for (text, reopen) in [("Home", true), ("Team", false)] {
            sidebar.update(cx, |sidebar, cx| sidebar.load_labels(cx));
            cx.run_until_parked();
            let label = store_label(&runtime, "user", "google:work", clean_label(text));
            futures::executor::block_on(label.unwrap().receive()).unwrap();
            sidebar.update(cx, |sidebar, cx| {
                if reopen {
                    sidebar.suspend();
                    sidebar.activate(cx);
                } else {
                    sidebar.set_viewer(None, cx);
                    sidebar.set_viewer(Some("user".into()), cx);
                }
            });
            run_queued(cx.executor(), &runtime);
            sidebar.read_with(cx, |sidebar, _| {
                assert_eq!(sidebar.labels.values().next().unwrap(), text);
            });
        }
        drop(watches);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn changing_accounts_behind_a_full_queue_sends_one_label_read_for_the_last(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::{block_queue, run_queued};

        let (_directory, runtime) = super::super::calendar::tests::library(cx);
        for viewer in ["a", "b"] {
            let label = store_label(&runtime, viewer, "google:work", clean_label(viewer));
            futures::executor::block_on(label.unwrap().receive()).unwrap();
        }
        let sync = cx.new(|_| CalendarSync::new());
        let sidebar = cx.new(|cx| CalendarSidebar::new(runtime.clone(), sync, cx));
        let change = |cx: &mut gpui::TestAppContext, viewer: Option<&str>| {
            sidebar.update(cx, |sidebar, cx| {
                sidebar.set_viewer(viewer.map(Arc::from), cx)
            });
            cx.run_until_parked();
        };
        let label = |cx: &gpui::TestAppContext| {
            sidebar.read_with(cx, |sidebar, _| {
                sidebar.labels.values().next().map(ToString::to_string)
            })
        };
        sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
        for (viewers, reads) in [
            (&[Some("a"), None][..], 0),
            (&[Some("a"), Some("b")], 1),
            (&[Some("a"), Some("b"), Some("a")], 1),
            (&[Some("a"), None, Some("a")], 1),
        ] {
            change(cx, None);
            run_queued(cx.executor(), &runtime);
            let release = block_queue(&runtime, "SELECT 1".into(), true);
            for viewer in viewers {
                change(cx, *viewer);
            }
            release();
            assert_eq!(run_queued(cx.executor(), &runtime), reads, "{viewers:?}");
            assert_eq!(label(cx).as_deref(), *viewers.last().unwrap());
        }

        for (reopen, reads) in [(true, 2), (false, 0)] {
            change(cx, None);
            run_queued(cx.executor(), &runtime);
            let release = block_queue(&runtime, "SELECT 1".into(), true);
            change(cx, Some("a"));
            change(cx, Some("b"));
            sidebar.update(cx, |sidebar, _| sidebar.suspend());
            cx.run_until_parked();
            if reopen {
                sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
                cx.run_until_parked();
            }
            release();
            assert_eq!(run_queued(cx.executor(), &runtime), reads, "{reopen}");
            assert_eq!(label(cx).as_deref(), reopen.then_some("b"));
        }
        sidebar.update(cx, |sidebar, cx| sidebar.activate(cx));
        run_queued(cx.executor(), &runtime);
        assert_eq!(label(cx).as_deref(), Some("b"));

        change(cx, None);
        let release = block_queue(&runtime, "SELECT 1".into(), false);
        for viewer in ["a", "b", "a", "b"] {
            change(cx, Some(viewer));
        }
        assert_eq!(runtime.metrics().queued, 1);
        release();
        assert_eq!(run_queued(cx.executor(), &runtime), 1);
        assert_eq!(label(cx).as_deref(), Some("b"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_late_label_save_leaves_a_reopened_dialog_alone(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, _ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let sync = cx.new(|_| CalendarSync::new());
        let (sidebar, cx) =
            cx.add_window_view(|_, cx| CalendarSidebar::new(runtime.clone(), sync, cx));
        let target = LabelTarget {
            key: "google:me@example.com".into(),
            identity: "me@example.com".into(),
        };
        sidebar.update_in(cx, |this, window, cx| {
            this.viewer = Some("user".into());
            this.open_label_dialog(Provider::Google, target.clone(), window, cx);
            let first = this.label_dialog.as_ref().unwrap().input.entity_id();
            this.close_label_dialog(cx);
            this.open_label_dialog(Provider::Google, target.clone(), window, cx);

            this.finish_label_save(first, target.key.clone(), None, false, cx);
            assert!(!this.label_dialog.as_ref().unwrap().failed);

            this.finish_label_save(first, target.key.clone(), Some("Work".into()), true, cx);
            assert!(this.label_dialog.is_some());
            assert_eq!(
                this.labels.get(&target.key).map(|label| &**label),
                Some("Work")
            );
        });
    }

    #[test]
    fn label_targets_distinguish_accounts_and_skip_shared_calendar_owners() {
        let connection = |id: &str, identity: Option<&str>| Connection {
            provider: Provider::Google,
            id: id.into(),
            account_identity: identity.map(Into::into),
            reconnect_required: false,
            error: None,
        };
        let group = |source: &str, connection: &str| CalendarGroup {
            source: source.into(),
            connection: connection.into(),
            calendars: vec![],
            issue: None,
        };
        let key = |target: Option<LabelTarget>| target.map(|target| target.key.to_string());

        let work = connection("c1", Some(" Work@Example.com "));
        let personal = connection("c2", Some("me@example.com"));
        assert_eq!(
            key(label_target(
                Provider::Google,
                &work,
                &group("work@example.com", "c1"),
                true
            )),
            Some("google:work@example.com".into())
        );
        assert_eq!(
            key(label_target(
                Provider::Google,
                &personal,
                &group("me@example.com", "c2"),
                true
            )),
            Some("google:me@example.com".into())
        );
        assert_eq!(
            key(label_target(
                Provider::Google,
                &work,
                &group("Jordan Lee", "c1"),
                false
            )),
            None
        );
        assert_eq!(
            key(label_target(
                Provider::Google,
                &connection("c3", None),
                &group("Google", "c3"),
                true
            )),
            Some("google:connection:c3".into())
        );
    }

    fn row(id: &str, provider: &str, source: &str, connection: &str) -> CalendarRow {
        CalendarRow {
            id: id.into(),
            name: id.into(),
            enabled: true,
            provider: provider.into(),
            source: source.into(),
            color: "#888".into(),
            connection: connection.into(),
        }
    }

    #[test]
    fn apple_groups_by_source_with_subscriptions_last() {
        let rows = [
            row("holidays", "apple", SUBSCRIBED, ""),
            row("work", "apple", "iCloud", ""),
            row("local", "apple", "", ""),
            row("other", "google", "me@example.com", "c1"),
        ];
        let sources = groups(Provider::Apple, &rows)
            .into_iter()
            .map(|group| group.source)
            .collect::<Vec<_>>();
        assert_eq!(
            sources.iter().map(|source| &**source).collect::<Vec<_>>(),
            ["iCloud", "Apple Calendar", SUBSCRIBED]
        );
    }

    #[test]
    fn cloud_calendars_without_a_source_join_their_account() {
        let rows = [
            row("primary", "google", "me@example.com", "c1"),
            row("team", "google", "", "c1"),
            row("orphan", "google", "", ""),
        ];
        let groups = groups(Provider::Google, &rows);
        assert_eq!(groups.len(), 1);
        assert_eq!(&*groups[0].source, "me@example.com");
        assert_eq!(groups[0].calendars.len(), 3);
        assert_eq!(&*groups[0].connection, "c1");
    }

    #[test]
    fn sync_issues_attach_to_unambiguous_groups_and_split_ambiguous_ones() {
        let connection = |id: &str, identity: Option<&str>| Connection {
            provider: Provider::Outlook,
            id: id.into(),
            account_identity: identity.map(Into::into),
            reconnect_required: false,
            error: None,
        };
        let issues = BTreeMap::from([(
            "outlook:conn-1".into(),
            CalendarSyncIssue::OutlookMailboxUnavailable,
        )]);

        let before_discovery = groups_with_issues(
            Provider::Outlook,
            &[],
            &[connection("conn-1", Some("Work account"))],
            &issues,
        );
        assert_eq!(before_discovery.len(), 1);
        assert_eq!(&*before_discovery[0].source, "Work account");
        assert_eq!(
            before_discovery[0].issue,
            Some(CalendarSyncIssue::OutlookMailboxUnavailable)
        );

        let single = groups_with_issues(
            Provider::Outlook,
            &[row("cal-1", "outlook", "Alex Rivera", "conn-1")],
            &[connection("conn-1", Some("alex@example.com"))],
            &issues,
        );
        assert_eq!(single.len(), 1);
        assert_eq!(&*single[0].source, "Alex Rivera");
        assert_eq!(
            single[0].issue,
            Some(CalendarSyncIssue::OutlookMailboxUnavailable)
        );

        let ambiguous = groups_with_issues(
            Provider::Outlook,
            &[
                row("cal-shared", "outlook", "Jordan Lee", "conn-1"),
                row("cal-own", "outlook", "Alex Rivera", "conn-1"),
            ],
            &[connection("conn-1", Some("alex@example.com"))],
            &issues,
        );
        assert_eq!(
            ambiguous
                .iter()
                .map(|group| (&*group.connection, &*group.source, group.issue))
                .collect::<Vec<_>>(),
            [
                ("conn-1", "Jordan Lee", None),
                ("conn-1", "Alex Rivera", None),
                (
                    "conn-1",
                    "alex@example.com",
                    Some(CalendarSyncIssue::OutlookMailboxUnavailable)
                ),
            ]
        );

        let shared_source = groups_with_issues(
            Provider::Outlook,
            &[
                row("a", "outlook", "Team", "conn-1"),
                row("b", "outlook", "Team", "conn-2"),
                row("orphan", "outlook", "Team", ""),
            ],
            &[
                connection("conn-1", Some("a@example.com")),
                connection("conn-2", Some("b@example.com")),
            ],
            &issues,
        );
        assert_eq!(
            shared_source
                .iter()
                .map(|group| (&*group.connection, &*group.source, group.issue))
                .collect::<Vec<_>>(),
            [
                (
                    "conn-1",
                    "Team",
                    Some(CalendarSyncIssue::OutlookMailboxUnavailable)
                ),
                ("conn-2", "Team", None),
                ("", "Team", None),
            ]
        );
    }
}
