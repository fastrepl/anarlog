use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anlg_analytics::{
    AnalyticsClient, AnalyticsClientBuilder, AnalyticsGroup, AnalyticsPayload, PropertiesPayload,
};
use anlg_desktop_identity::{Channel, store_json::StoreJson};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::product::settings::Snapshot;

const MAX_CONCURRENT_EVENTS: usize = 32;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_DURATION: Duration = Duration::from_secs(24 * 60 * 60);
const IDENTIFY_RETRY_DELAY: Duration = Duration::from_secs(60);
const ANALYTICS_STORE_SCOPE: &str = "analytics";
const LEGACY_ALIAS_STORE_KEY: &str = "LegacyDistinctIdAliased";
const FIRST_OPENED_STORE_KEY: &str = "AppFirstOpened";
const FIRST_SUMMARY_VIEWED_STORE_KEY: &str = "FirstSummaryViewed";
const DEVICE_ID_STORE_KEY: &str = "DeviceId";
const DEVICE_LINK_STORE_KEY: &str = "DeviceLink";
const INTERNAL_EMAIL_DOMAINS: &[&str] = &["fastrepl.com", "hyprnote.com", "anarlog.so"];

struct SessionTracker {
    id: uuid::Uuid,
    started_at: SystemTime,
    last_activity_at: SystemTime,
}

impl SessionTracker {
    fn new(now: SystemTime) -> Self {
        Self {
            id: uuid::Uuid::now_v7(),
            started_at: now,
            last_activity_at: now,
        }
    }

    fn session_id(&mut self, now: SystemTime) -> String {
        let idle_timed_out = now
            .duration_since(self.last_activity_at)
            .is_ok_and(|elapsed| elapsed >= IDLE_TIMEOUT);
        let max_duration_reached = now
            .duration_since(self.started_at)
            .is_ok_and(|elapsed| elapsed >= MAX_DURATION);
        if now < self.started_at
            || now < self.last_activity_at
            || idle_timed_out
            || max_duration_reached
        {
            *self = Self::new(now);
        } else {
            self.last_activity_at = now;
        }
        self.id.to_string()
    }
}

struct InFlightTracker {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl InFlightTracker {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn acquire(&self) -> InFlightGuard {
        let (lock, _) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        *count += 1;
        InFlightGuard {
            state: self.state.clone(),
        }
    }

    fn wait_idle(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let count = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        let (remaining, result) = cvar
            .wait_timeout_while(count, timeout, |c| *c > 0)
            .unwrap_or_else(|poison| poison.into_inner());
        *remaining == 0 && !result.timed_out()
    }
}

struct InFlightGuard {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

#[derive(Clone)]
struct Account {
    user_id: String,
    internal: bool,
    profile: Option<Profile>,
    alias: Option<String>,
}

#[derive(Clone)]
struct Profile {
    plan: String,
    trial_end: Option<i64>,
    created_at: Option<String>,
}

#[derive(Clone, PartialEq)]
enum DeviceLink {
    Unlinked,
    Account(String),
    Unknown,
}

struct Identity {
    device_id: String,
    link: DeviceLink,
    account: Option<Account>,
}

impl Identity {
    fn distinct_id(&self) -> String {
        self.account
            .as_ref()
            .map_or_else(|| self.device_id.clone(), |account| account.user_id.clone())
    }
}

type SentSettings = (String, Map<String, Value>);

struct AnalyticsCore {
    client: AnalyticsClient,
    permits: Arc<Semaphore>,
    in_flight: InFlightTracker,
    store: Option<Arc<StoreJson>>,
    identity: Mutex<Identity>,
    internal_build: bool,
    first_open_recorded: Arc<AtomicBool>,
    first_open_claimed: Arc<AtomicBool>,
    first_summary_viewed: AtomicBool,
    session: Mutex<SessionTracker>,
    last_identify: Arc<Mutex<Option<String>>>,
    last_identify_at: Mutex<Option<Instant>>,
    identify_retry_delay: Duration,
    last_settings: Arc<Mutex<Option<SentSettings>>>,
    pending_settings: Mutex<Option<Map<String, Value>>>,
    identity_restored: AtomicBool,
    held: Mutex<Vec<AnalyticsPayload>>,
    build_channel: Option<&'static str>,
    runtime: tokio::runtime::Handle,
    enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    install_id_replaced: fn(),
}

struct AnalyticsHolder {
    _runtime: tokio::runtime::Runtime,
    core: AnalyticsCore,
}

static ANALYTICS: OnceLock<AnalyticsHolder> = OnceLock::new();

pub(super) fn init(channel: Option<Channel>, shipping_store: Option<Arc<StoreJson>>) {
    if channel.is_none() || ANALYTICS.get().is_some() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .thread_name("analytics")
        .build()
    else {
        tracing::warn!("could not start analytics worker runtime");
        return;
    };
    let mut builder = AnalyticsClientBuilder::default();
    if let Some(key) = option_env!("POSTHOG_API_KEY").filter(|key| key.starts_with("phc_")) {
        builder = builder.with_posthog(key);
    }
    let mut core = AnalyticsCore::new(
        builder,
        runtime.handle().clone(),
        shipping_store,
        Box::new(super::telemetry_enabled),
    );
    core.internal_build = matches!(channel, Some(Channel::Dev | Channel::Staging))
        || std::env::var_os("CI").is_some()
        || std::env::var_os("GITHUB_ACTIONS").is_some();
    core.build_channel = channel.map(Channel::name);
    core.install_id_replaced = super::report_distinct_id;
    let _ = ANALYTICS.set(AnalyticsHolder {
        _runtime: runtime,
        core,
    });
}

fn is_unmarked_update(store: &StoreJson) -> bool {
    let read = |key| store.get(ANALYTICS_STORE_SCOPE, key);
    let is_set = |key| matches!(read(key), Ok(Some(Value::Bool(true))));
    !is_set(FIRST_OPENED_STORE_KEY)
        && (is_set(LEGACY_ALIAS_STORE_KEY)
            || store.path().exists() && matches!(read(DEVICE_ID_STORE_KEY), Ok(None)))
}

fn record_first_open(store: &StoreJson) {
    if let Err(error) = store.set(
        ANALYTICS_STORE_SCOPE,
        FIRST_OPENED_STORE_KEY,
        Value::Bool(true),
    ) {
        tracing::debug!(%error, "failed to persist app_first_opened marker");
    }
}

fn device_id(store: Option<&StoreJson>) -> String {
    if let Some(store) = store
        && let Ok(Some(Value::String(id))) = store.get(ANALYTICS_STORE_SCOPE, DEVICE_ID_STORE_KEY)
        && uuid::Uuid::parse_str(&id).is_ok()
    {
        return id;
    }
    new_device_id(store)
}

fn device_link(store: Option<&StoreJson>, device_id: &str) -> DeviceLink {
    let Some(store) = store else {
        return DeviceLink::Unlinked;
    };
    match store.get(ANALYTICS_STORE_SCOPE, DEVICE_LINK_STORE_KEY) {
        Ok(None) => DeviceLink::Unlinked,
        Ok(Some(link)) => match (link["device_id"].as_str(), link["user_id"].as_str()) {
            (Some(linked), _) if linked != device_id => DeviceLink::Unlinked,
            (Some(_), Some(user_id)) => DeviceLink::Account(user_id.to_owned()),
            _ => DeviceLink::Unknown,
        },
        Err(_) => DeviceLink::Unknown,
    }
}

fn new_device_id(store: Option<&StoreJson>) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(store) = store
        && let Err(error) = store.set(
            ANALYTICS_STORE_SCOPE,
            DEVICE_ID_STORE_KEY,
            Value::String(id.clone()),
        )
    {
        tracing::debug!(%error, "failed to persist the analytics device id");
    }
    id
}

pub(super) fn distinct_id() -> Option<Option<String>> {
    let identity = ANALYTICS
        .get()?
        .core
        .identity
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let settled = identity.account.is_some() || identity.link == DeviceLink::Unlinked;
    Some(settled.then(|| identity.distinct_id()))
}

impl AnalyticsCore {
    fn new(
        client: AnalyticsClientBuilder,
        runtime: tokio::runtime::Handle,
        shipping_store: Option<Arc<StoreJson>>,
        enabled: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let enabled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::from(enabled);
        let consent = enabled.clone();
        let is_unmarked_update = shipping_store.as_deref().is_some_and(is_unmarked_update);
        if is_unmarked_update && let Some(store) = &shipping_store {
            record_first_open(store);
        }
        let first_summary_viewed = shipping_store.as_ref().is_some_and(|store| {
            store
                .get(ANALYTICS_STORE_SCOPE, FIRST_SUMMARY_VIEWED_STORE_KEY)
                .ok()
                .flatten()
                == Some(Value::Bool(true))
        });
        Self {
            client: client.with_consent(move || consent()).build(),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_EVENTS)),
            in_flight: InFlightTracker::new(),
            identity: Mutex::new({
                let device_id = device_id(shipping_store.as_deref());
                Identity {
                    link: device_link(shipping_store.as_deref(), &device_id),
                    device_id,
                    account: None,
                }
            }),
            store: shipping_store,
            internal_build: false,
            first_open_recorded: Arc::new(AtomicBool::new(is_unmarked_update)),
            first_open_claimed: Arc::new(AtomicBool::new(false)),
            first_summary_viewed: AtomicBool::new(first_summary_viewed),
            session: Mutex::new(SessionTracker::new(SystemTime::now())),
            last_identify: Arc::default(),
            last_identify_at: Mutex::default(),
            identify_retry_delay: IDENTIFY_RETRY_DELAY,
            last_settings: Arc::default(),
            pending_settings: Mutex::new(None),
            identity_restored: AtomicBool::new(false),
            held: Mutex::default(),
            build_channel: None,
            runtime,
            enabled,
            install_id_replaced: || {},
        }
    }

    fn replace_device_id(&self, identity: &mut Identity) {
        identity.device_id = new_device_id(self.store.as_deref());
        identity.link = DeviceLink::Unlinked;
    }

    fn is_sign_in_unknown(&self) -> bool {
        let identity = self
            .identity
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        !self.identity_restored.load(Ordering::Acquire)
            && identity.account.is_none()
            && identity.link != DeviceLink::Unlinked
    }

    fn sender(&self) -> (String, Option<Account>) {
        let mut identity = self
            .identity
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let replaced = identity.account.is_none() && identity.link != DeviceLink::Unlinked;
        if replaced {
            self.replace_device_id(&mut identity);
        }
        let sender = (identity.distinct_id(), identity.account.clone());
        drop(identity);
        if replaced {
            (self.install_id_replaced)();
        }
        sender
    }

    fn distinct_id(&self) -> String {
        self.sender().0
    }

    fn enrich(&self, payload: &mut AnalyticsPayload) -> String {
        let app_version = crate::platform::package::VERSION;
        let app_id = crate::platform::package::AppIds::current().app_user_model_id;
        let session_id = self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .session_id(SystemTime::now());
        let (distinct_id, account) = self.sender();
        let now = crate::product::account::now();
        let plan = match &account {
            Some(account) => account
                .profile
                .as_ref()
                .filter(|profile| {
                    profile.plan != "trial" || profile.trial_end.is_none_or(|end| end > now)
                })
                .map(|profile| profile.plan.clone()),
            None => self
                .identity_restored
                .load(Ordering::Acquire)
                .then(|| "signed_out".to_owned()),
        };

        payload
            .props
            .insert("$session_id".into(), session_id.into());
        if let Some(account) = &account {
            payload
                .groups
                .get_or_insert_default()
                .entry("account".into())
                .or_insert_with(|| account.user_id.clone());
        }
        payload
            .props
            .entry("app_version".into())
            .or_insert(app_version.into());
        payload
            .props
            .entry("surface".into())
            .or_insert("desktop".into());
        payload
            .props
            .entry("app_shell".into())
            .or_insert("gpui".into());
        payload
            .props
            .entry("analytics_schema_version".into())
            .or_insert(super::schema::SCHEMA_VERSION.into());
        payload.props.entry("is_internal".into()).or_insert(
            (self.internal_build || account.is_some_and(|account| account.internal)).into(),
        );
        payload
            .props
            .entry("app_identifier".into())
            .or_insert(app_id.into());
        payload
            .props
            .entry("bundle_id".into())
            .or_insert(app_id.into());
        payload
            .props
            .entry("git_hash".into())
            .or_insert(env!("ANARLOG_GIT_SHA").into());
        payload
            .props
            .entry("os".into())
            .or_insert(std::env::consts::OS.into());
        payload
            .props
            .entry("arch".into())
            .or_insert(std::env::consts::ARCH.into());
        for (key, value) in super::device::properties() {
            payload
                .props
                .entry((*key).into())
                .or_insert_with(|| value.clone());
        }
        if let Some(channel) = self.build_channel {
            payload
                .props
                .entry("build_channel".into())
                .or_insert(channel.into());
        }
        if let Some(plan) = plan {
            payload.props.entry("plan".into()).or_insert(plan.into());
        }
        payload.props.entry("$set".into()).or_insert_with(|| {
            json!({
                "app_version": app_version,
                "app_shell": "gpui",
                "platform": std::env::consts::OS,
                "os_version": anlg_host::os_version(),
            })
        });
        distinct_id
    }

    fn track(&self, event: String, props: &[(&str, Value)]) -> bool {
        if !(self.enabled)() {
            return false;
        }
        let Some(allowed) = super::schema::allowed(&event) else {
            tracing::warn!(event, "dropped an analytics event missing from the schema");
            return false;
        };
        let mut builder = AnalyticsPayload::builder(event);
        for (key, value) in props {
            if allowed.contains(key) || super::schema::COMMON.contains(key) {
                builder = builder.with(*key, value.clone());
            } else {
                tracing::warn!(key, "dropped an analytics property missing from the schema");
            }
        }
        let payload = builder.build();
        {
            let mut held = self
                .held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if self.is_sign_in_unknown() {
                let has_room = held.len() < MAX_CONCURRENT_EVENTS;
                if has_room {
                    held.push(payload);
                }
                return has_room;
            }
        }
        self.send(payload)
    }

    fn send(&self, mut payload: AnalyticsPayload) -> bool {
        if !(self.enabled)() {
            return false;
        }
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return false;
        };
        let guard = self.in_flight.acquire();
        let identify_due = self
            .last_identify_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_none_or(|at| at.elapsed() >= self.identify_retry_delay);
        if identify_due {
            self.sync_identity();
        }
        let distinct_id = self.enrich(&mut payload);
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _permit = permit;
            let _guard = guard;
            if let Err(error) = client.event(distinct_id, payload).await {
                tracing::debug!(%error, "analytics event delivery failed");
            }
        });
        true
    }

    fn set_properties(&self, set: Map<String, Value>, set_once: Map<String, Value>) -> bool {
        self.send_properties(self.distinct_id(), set, set_once, || {})
    }

    fn send_properties(
        &self,
        distinct_id: String,
        set: Map<String, Value>,
        set_once: Map<String, Value>,
        failed: impl FnOnce() + Send + 'static,
    ) -> bool {
        if !(self.enabled)() {
            return false;
        }
        if set.is_empty() && set_once.is_empty() {
            return false;
        }
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return false;
        };
        let guard = self.in_flight.acquire();
        let mut builder = PropertiesPayload::builder();
        let person = |key: &String| super::schema::PERSON.contains(&key.as_str());
        for (key, value) in set.into_iter().filter(|(key, _)| person(key)) {
            builder = builder.set(key, value);
        }
        for (key, value) in set_once.into_iter().filter(|(key, _)| person(key)) {
            builder = builder.set_once(key, value);
        }
        let payload = builder.build();
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _permit = permit;
            let _guard = guard;
            if let Err(error) = client.set_properties(distinct_id, payload).await {
                failed();
                tracing::debug!(%error, "analytics properties delivery failed");
            }
        });
        true
    }

    fn set_account(&self, user_id: Option<&str>, internal: bool) -> bool {
        let user_id = user_id.filter(|id| !id.is_empty());
        {
            let mut identity = self
                .identity
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let current = identity
                .account
                .as_ref()
                .map(|account| account.user_id.as_str());
            if current == user_id {
                if let Some(account) = &mut identity.account {
                    account.internal = internal;
                }
                return false;
            }
            let linked_elsewhere = user_id.is_some_and(|user_id| match &identity.link {
                DeviceLink::Unlinked => false,
                DeviceLink::Account(owner) => owner != user_id,
                DeviceLink::Unknown => true,
            });
            let replaced = identity.account.is_some() || linked_elsewhere;
            if replaced {
                self.replace_device_id(&mut identity);
            }
            let alias = (!replaced).then(|| identity.device_id.clone());
            identity.account = user_id.map(|user_id| Account {
                user_id: user_id.to_owned(),
                internal,
                profile: None,
                alias,
            });
        }
        *self
            .last_identify
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        self.sync_settings_properties_if_pending();
        true
    }

    fn identify(
        &self,
        user_id: &str,
        internal: bool,
        plan: &str,
        trial_end: Option<i64>,
        created_at: Option<&str>,
    ) -> bool {
        if user_id.is_empty() {
            return false;
        }
        self.set_account(Some(user_id), internal);
        {
            let mut identity = self
                .identity
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(account) = identity
                .account
                .as_mut()
                .filter(|account| account.user_id == user_id)
            else {
                return false;
            };
            account.profile = Some(Profile {
                plan: plan.to_owned(),
                trial_end,
                created_at: created_at
                    .map(str::trim)
                    .filter(|ts| !ts.is_empty())
                    .map(str::to_owned),
            });
        }
        self.sync_identity()
    }

    fn sync_identity(&self) -> bool {
        if !(self.enabled)() {
            return false;
        }
        let Some(account) = self
            .identity
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .account
            .clone()
        else {
            return false;
        };
        let Some(Profile {
            plan,
            trial_end,
            created_at,
        }) = account.profile
        else {
            return false;
        };
        let user_id = account.user_id;
        let internal = self.internal_build || account.internal;
        let app_version = crate::platform::package::VERSION;
        let signature =
            format!("{user_id}:{internal}:{plan}:{trial_end:?}:{created_at:?}:{app_version}");
        let mut last = self
            .last_identify
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if last.as_deref() == Some(signature.as_str()) {
            return false;
        }
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return false;
        };
        let guard = self.in_flight.acquire();
        *last = Some(signature.clone());
        *self
            .last_identify_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(Instant::now());
        let alias = account.alias.filter(|alias| {
            let mut identity = self
                .identity
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if identity.device_id != *alias {
                return false;
            }
            match &identity.link {
                DeviceLink::Account(owner) => *owner == user_id,
                DeviceLink::Unlinked => {
                    let saved = self.store.as_ref().is_none_or(|store| {
                        store
                            .set(
                                ANALYTICS_STORE_SCOPE,
                                DEVICE_ID_STORE_KEY,
                                Value::String(alias.clone()),
                            )
                            .and_then(|()| {
                                store.set(
                                    ANALYTICS_STORE_SCOPE,
                                    DEVICE_LINK_STORE_KEY,
                                    json!({ "device_id": alias, "user_id": user_id }),
                                )
                            })
                            .inspect_err(|error| {
                                tracing::debug!(%error, "failed to persist the analytics device link");
                            })
                            .is_ok()
                    });
                    if saved {
                        identity.link = DeviceLink::Account(user_id.clone());
                    }
                    saved
                }
                DeviceLink::Unknown => false,
            }
        });

        let trial_end_date = trial_end
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        let mut set_props = PropertiesPayload::builder()
            .set("is_signed_up", true)
            .set("is_internal", internal)
            .set("app_version", app_version)
            .set("app_shell", "gpui")
            .set("platform", std::env::consts::OS)
            .set("os_version", anlg_host::os_version())
            .set("plan", plan.as_str());
        let mut group_props = HashMap::from([("plan".to_owned(), json!(plan))]);
        if let Some(date) = created_at {
            set_props = set_props.set("account_created_date", date.clone());
            group_props.insert("created_at".into(), json!(date));
        }
        if let Some(date) = trial_end_date {
            set_props = set_props.set("trial_end_date", date.clone());
            group_props.insert("trial_end_date".into(), json!(date));
        }
        let payload = identify_payload(
            set_props.build(),
            AnalyticsGroup {
                r#type: "account".into(),
                key: user_id.clone(),
                properties: group_props,
            },
        );
        let client = self.client.clone();
        let last_identify = self.last_identify.clone();
        self.runtime.spawn(async move {
            let _permit = permit;
            let _guard = guard;
            if let Err(error) = client.identify(user_id, alias, payload).await {
                let mut last = last_identify
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if last.as_deref() == Some(signature.as_str()) {
                    *last = None;
                }
                tracing::debug!(%error, "analytics identify delivery failed");
            }
        });
        true
    }

    fn sync_settings_properties(&self, snapshot: &Snapshot) -> bool {
        let map = settings_properties_map(snapshot);
        *self
            .pending_settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(map.clone());
        self.send_settings_properties(map)
    }

    fn sync_settings_properties_if_pending(&self) -> bool {
        let Some(map) = self
            .pending_settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
        else {
            return false;
        };
        self.send_settings_properties(map)
    }

    fn restore_identity_finished(&self) -> bool {
        let held = {
            let mut held = self
                .held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            self.identity_restored.store(true, Ordering::Release);
            std::mem::take(&mut *held)
        };
        for payload in held {
            self.send(payload);
        }
        self.sync_settings_properties_if_pending()
    }

    fn send_settings_properties(&self, map: Map<String, Value>) -> bool {
        if !(self.enabled)() || !self.identity_restored.load(Ordering::Acquire) {
            return false;
        }
        let sent = (self.distinct_id(), map);
        let mut last = self
            .last_settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if last.as_ref() == Some(&sent) {
            return false;
        }
        let last_settings = self.last_settings.clone();
        let failed_sent = sent.clone();
        let failed = move || {
            let mut last = last_settings
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if last.as_ref() == Some(&failed_sent) {
                *last = None;
            }
        };
        if !self.send_properties(sent.0.clone(), sent.1.clone(), Map::new(), failed) {
            return false;
        }
        *last = Some(sent);
        true
    }

    fn track_first_open_if_needed(&self, shipping_store: Option<&Arc<StoreJson>>) -> bool {
        if self.first_open_recorded.load(Ordering::Acquire) {
            return false;
        }
        let Some(store) = shipping_store else {
            return false;
        };
        let Ok(recorded) = store.get(ANALYTICS_STORE_SCOPE, FIRST_OPENED_STORE_KEY) else {
            return false;
        };
        if recorded == Some(Value::Bool(true)) {
            self.first_open_recorded.store(true, Ordering::Release);
            return false;
        }
        if !(self.enabled)() {
            self.first_open_recorded.store(true, Ordering::Release);
            record_first_open(store);
            return false;
        }
        if self
            .first_open_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            self.first_open_claimed.store(false, Ordering::Release);
            return false;
        };
        let guard = self.in_flight.acquire();
        let mut builder = AnalyticsPayload::builder("app_first_opened");
        builder = builder.with("first_open_marker", json!("local_install"));
        let mut payload = builder.build();
        let distinct_id = self.enrich(&mut payload);
        let client = self.client.clone();
        let store = store.clone();
        let recorded = self.first_open_recorded.clone();
        let claimed = self.first_open_claimed.clone();
        self.runtime.spawn(async move {
            let _permit = permit;
            let _guard = guard;
            match client.event(distinct_id, payload).await {
                Ok(()) => {
                    recorded.store(true, Ordering::Release);
                    let _ = tokio::task::spawn_blocking(move || record_first_open(&store)).await;
                }
                Err(error) => {
                    claimed.store(false, Ordering::Release);
                    tracing::debug!(%error, "app_first_opened event delivery failed");
                }
            }
        });
        true
    }

    fn first_summary_viewed_pending(&self) -> bool {
        self.store.is_some()
            && !self.first_summary_viewed.load(Ordering::Acquire)
            && (self.enabled)()
            && !self.is_sign_in_unknown()
    }

    fn track_first_summary_viewed(&self, onboarding_demo: bool) -> bool {
        if onboarding_demo || !self.first_summary_viewed_pending() {
            return false;
        }
        let Some(store) = self.store.clone() else {
            return false;
        };
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return false;
        };
        if self.first_summary_viewed.swap(true, Ordering::AcqRel) {
            return false;
        }
        let guard = self.in_flight.acquire();
        let mut payload = AnalyticsPayload::builder("first_summary_viewed").build();
        let distinct_id = self.enrich(&mut payload);
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _permit = permit;
            let _guard = guard;
            if let Err(error) = client.event(distinct_id, payload).await {
                tracing::debug!(%error, "first_summary_viewed event delivery failed");
                return;
            }
            let persisted = tokio::task::spawn_blocking(move || {
                store.set(
                    ANALYTICS_STORE_SCOPE,
                    FIRST_SUMMARY_VIEWED_STORE_KEY,
                    Value::Bool(true),
                )
            })
            .await;
            if let Ok(Err(error)) = persisted {
                tracing::debug!(%error, "failed to persist first_summary_viewed marker");
            }
        });
        true
    }

    fn clear_identity(&self) {
        self.set_account(None, false);
    }

    fn flush(&self, timeout: Duration) -> bool {
        self.in_flight.wait_idle(timeout)
    }
}

fn identify_payload(mut person: PropertiesPayload, group: AnalyticsGroup) -> PropertiesPayload {
    person
        .set
        .retain(|key, _| super::schema::PERSON.contains(&key.as_str()));
    person.group = Some(group);
    person
}

fn settings_properties_map(snapshot: &Snapshot) -> Map<String, Value> {
    let spoken_languages = match snapshot.get("spoken_languages").map(|s| &s.value) {
        Some(Value::String(text)) => serde_json::from_str::<Vec<String>>(text).unwrap_or_default(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    let nullable_text = |key: &str| -> Value {
        snapshot
            .get(key)
            .and_then(|s| s.value.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    };
    let mut map = Map::new();
    map.insert(
        "spoken_languages".into(),
        Value::Array(spoken_languages.into_iter().map(Value::String).collect()),
    );
    map.insert(
        "current_stt_provider".into(),
        nullable_text("current_stt_provider"),
    );
    map.insert(
        "current_stt_model".into(),
        nullable_text("current_stt_model"),
    );
    map.insert(
        "current_llm_provider".into(),
        nullable_text("current_llm_provider"),
    );
    map.insert(
        "current_llm_model".into(),
        nullable_text("current_llm_model"),
    );
    map
}

pub(super) fn track(event: impl Into<String>, props: &[(&str, Value)]) {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.track(event.into(), props);
    }
}

pub(super) fn set_properties(set: Map<String, Value>, set_once: Map<String, Value>) {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.set_properties(set, set_once);
    }
}

pub(super) fn set_account(user_id: Option<&str>, email: Option<&str>) {
    if let Some(holder) = ANALYTICS.get() {
        let internal = email.is_some_and(is_internal_email);
        let _ = holder.core.set_account(user_id, internal);
    }
}

pub(super) fn identify(
    user_id: &str,
    email: Option<&str>,
    plan: &str,
    trial_end: Option<i64>,
    created_at: Option<&str>,
) {
    if let Some(holder) = ANALYTICS.get() {
        let internal = email.is_some_and(is_internal_email);
        let _ = holder
            .core
            .identify(user_id, internal, plan, trial_end, created_at);
    }
}

fn is_internal_email(email: &str) -> bool {
    email.rsplit_once('@').is_some_and(|(_, domain)| {
        INTERNAL_EMAIL_DOMAINS
            .iter()
            .any(|internal| domain.eq_ignore_ascii_case(internal))
    })
}

pub(super) fn sync_identity() {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.sync_identity();
    }
}

pub(super) fn sync_settings_properties(snapshot: &Snapshot) {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.sync_settings_properties(snapshot);
    }
}

pub(super) fn sync_settings_properties_if_pending() {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.sync_settings_properties_if_pending();
    }
}

pub(super) fn restore_identity_finished() {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.restore_identity_finished();
    }
}

pub(super) fn track_first_open_if_needed(shipping_store: Option<&Arc<StoreJson>>) {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.track_first_open_if_needed(shipping_store);
    }
}

pub(super) fn first_summary_viewed_pending() -> bool {
    ANALYTICS
        .get()
        .is_some_and(|holder| holder.core.first_summary_viewed_pending())
}

pub(super) fn track_first_summary_viewed(onboarding_demo: bool) {
    if let Some(holder) = ANALYTICS.get() {
        let _ = holder.core.track_first_summary_viewed(onboarding_demo);
    }
}

pub(super) fn clear_identity() {
    if let Some(holder) = ANALYTICS.get() {
        holder.core.clear_identity();
    }
}

pub(super) fn flush(timeout: Duration) -> bool {
    ANALYTICS
        .get()
        .is_none_or(|holder| holder.core.flush(timeout))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn session_tracker_keeps_active_session_and_rotates_on_timeout() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let mut tracker = SessionTracker::new(now);
        let first = tracker.session_id(now);
        let active = now + IDLE_TIMEOUT - Duration::from_millis(1);
        assert_eq!(tracker.session_id(active), first);
        assert_ne!(tracker.session_id(active + IDLE_TIMEOUT), first);
    }

    #[test]
    fn disabled_analytics_does_not_dispatch() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let client =
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri());
        let enabled = Arc::new(AtomicBool::new(false));
        let toggle = enabled.clone();
        let core = AnalyticsCore::new(
            client,
            rt.handle().clone(),
            None,
            Box::new(move || toggle.load(Ordering::SeqCst)),
        );
        assert!(!core.track("app_opened".into(), &[]));
        assert!(!core.identify("user-1", false, "pro", None, Some("2026-01-01T00:00:00Z")));
        assert!(core.last_identify.lock().unwrap().is_none());
        assert_eq!(core.permits.available_permits(), MAX_CONCURRENT_EVENTS);
        assert_eq!(rt.block_on(server.received_requests()).unwrap().len(), 0);

        enabled.store(true, Ordering::SeqCst);
        assert!(core.sync_identity());
        assert!(core.flush(Duration::from_secs(5)));
        assert!(core.last_identify.lock().unwrap().is_some());
        assert!(!core.sync_identity());

        let requests = rt.block_on(server.received_requests()).unwrap();
        assert_eq!(requests.len(), 2);
        let identify_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(identify_body["event"], "$identify");
        for key in ["is_signed_up", "is_internal", "plan", "app_version"] {
            assert!(
                identify_body["properties"]["$set"].get(key).is_some(),
                "{key}"
            );
        }
        assert_eq!(
            identify_body["properties"]["$set"]["account_created_date"],
            "2026-01-01T00:00:00Z"
        );
        let group_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(group_body["event"], "$groupidentify");
        assert_eq!(group_body["properties"]["$group_key"], "user-1");
        assert_eq!(
            group_body["properties"]["$group_set"]["created_at"],
            "2026-01-01T00:00:00Z"
        );

        core.clear_identity();
        assert!(!core.sync_identity());
        assert_ne!(core.distinct_id(), "user-1");
        assert!(core.last_identify.lock().unwrap().is_none());
    }

    #[test]
    fn identify_drops_person_properties_missing_from_the_schema() {
        let payload = identify_payload(
            PropertiesPayload::builder()
                .set("plan", "pro")
                .set("favorite_color", "blue")
                .build(),
            AnalyticsGroup {
                r#type: "account".into(),
                key: "user-1".into(),
                properties: HashMap::new(),
            },
        );
        assert_eq!(payload.set.get("plan"), Some(&json!("pro")));
        assert!(!payload.set.contains_key("favorite_color"));
    }

    #[test]
    fn an_event_cannot_set_person_properties_of_its_own() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let client =
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri());
        let core = AnalyticsCore::new(client, rt.handle().clone(), None, Box::new(|| true));
        assert!(core.track(
            "app_opened".into(),
            &[(
                "$set",
                serde_json::json!({ "email": "someone@example.com" })
            )],
        ));
        assert!(core.flush(Duration::from_secs(5)));

        let event = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
            .find(|body| body["event"] == "app_opened")
            .unwrap();
        assert!(event["properties"]["$set"].get("email").is_none());
        assert_eq!(event["properties"]["$set"]["app_shell"], "gpui");
    }

    #[test]
    fn events_carry_build_channel_device_classes_and_account_plan() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let mut core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            None,
            Box::new(|| true),
        );
        core.build_channel = Some(Channel::Nightly.name());
        let open = || {
            assert!(core.track("app_opened".into(), &[]));
            assert!(core.flush(Duration::from_secs(5)));
        };

        open();
        core.restore_identity_finished();
        open();
        core.set_account(Some("user-1"), false);
        open();
        assert!(core.identify("user-1", false, "free", None, None));
        open();
        assert!(core.track("upgrade_clicked".into(), &[("target_plan", json!("pro"))]));
        assert!(core.flush(Duration::from_secs(5)));
        let now = crate::product::account::now();
        assert!(core.identify("user-1", false, "trial", Some(now + 86_400), None));
        open();
        assert!(core.identify("user-1", false, "trial", Some(now - 1), None));
        open();

        let events: Vec<Value> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
            .collect();
        let properties = |event: &str| -> Vec<Value> {
            events
                .iter()
                .filter(|body| body["event"] == event)
                .map(|body| body["properties"].clone())
                .collect()
        };
        let opened = properties("app_opened");
        assert_eq!(opened.len(), 6);
        let first = &opened[0];
        assert_eq!(first["build_channel"], "nightly");
        assert_eq!(first["os_version"], anlg_host::os_version());
        for key in ["cpu_class", "ram_gb_bucket", "locale"] {
            assert!(
                first[key].as_str().is_some_and(|value| !value.is_empty()),
                "{key}"
            );
        }
        assert!(
            first.get("plan").is_none(),
            "no plan before the saved sign-in is restored"
        );
        assert_eq!(opened[1]["plan"], "signed_out");
        assert!(
            opened[2].get("plan").is_none(),
            "no plan before the account loads"
        );
        assert_eq!(opened[3]["plan"], "free");
        assert_eq!(opened[4]["plan"], "trial");
        assert!(
            opened[5].get("plan").is_none(),
            "an ended trial isn't reported as a trial"
        );
        let upgrade = &properties("upgrade_clicked")[0];
        assert_eq!(upgrade["plan"], "free", "the current plan");
        assert_eq!(upgrade["target_plan"], "pro", "the plan being bought");
    }

    #[test]
    fn events_tracked_right_after_share_usage_data_is_turned_off_are_not_sent() {
        let _consent = super::super::consent_test_guard();
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let client =
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri());
        let core = AnalyticsCore::new(
            client,
            rt.handle().clone(),
            None,
            Box::new(super::super::telemetry_enabled),
        );
        let dir = tempfile::tempdir().unwrap();
        futures::executor::block_on(async {
            let (settings, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: dir.path().join("library.sqlite"),
                })
                .unwrap();
            ready.receive().await.unwrap();
            let watch = crate::product::settings::watch(&settings)
                .unwrap()
                .receive()
                .await
                .unwrap();
            let snapshot =
                crate::product::settings::decode(&watch.snapshots.borrow().rows).unwrap();
            super::super::apply_consent(&snapshot);
            assert!(core.track("app_opened".into(), &[]));
            assert!(core.flush(Duration::from_secs(5)));

            let saved = crate::product::settings::save(
                &settings,
                "telemetry_consent".into(),
                snapshot["telemetry_consent"].clone(),
                json!(false),
            )
            .unwrap();
            assert!(!core.track("show_main_window".into(), &[]));
            assert_eq!(saved.receive().await.unwrap().value, json!(false));
            assert!(!core.track("app_exit_requested".into(), &[]));
            watch.unsubscribe().await.unwrap();
            settings.shutdown().await.unwrap();
        });
        assert!(core.flush(Duration::from_secs(5)));
        let events: Vec<String> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["event"].as_str().unwrap_or_default().to_owned()
            })
            .collect();
        assert_eq!(events, ["app_opened"]);
    }

    #[test]
    fn track_and_set_properties_deliver_and_flush_cleanly_without_merging_ids() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let client =
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri());
        let core = AnalyticsCore::new(
            client,
            rt.handle().clone(),
            Some(store.clone()),
            Box::new(|| true),
        );
        core.restore_identity_finished();

        assert!(core.track_first_open_if_needed(Some(&store)));
        assert!(!core.track_first_open_if_needed(Some(&store)));
        assert!(core.flush(Duration::from_secs(5)));
        assert_eq!(
            store
                .get(ANALYTICS_STORE_SCOPE, FIRST_OPENED_STORE_KEY)
                .unwrap(),
            Some(Value::Bool(true))
        );

        let snapshot = crate::product::settings::decode(&[
            json!({
                "id": "current_stt_provider",
                "value_json": "\"anarlog\"",
                "oversized": 0,
                "source_rank": 0,
            }),
            json!({
                "id": "current_llm_model",
                "value_json": "\"~anthropic/claude-sonnet-latest\"",
                "oversized": 0,
                "source_rank": 0,
            }),
        ])
        .unwrap();
        assert!(core.sync_settings_properties(&snapshot));
        assert!(!core.sync_settings_properties(&snapshot));
        assert!(core.flush(Duration::from_secs(5)));

        let apple_snapshot = crate::product::settings::decode(&[
            json!({
                "id": "current_stt_provider",
                "value_json": "\"anarlog\"",
                "oversized": 0,
                "source_rank": 0,
            }),
            json!({
                "id": "current_llm_model",
                "value_json": format!("{:?}", crate::product::provider_catalog::APPLE_FOUNDATION_MODEL),
                "oversized": 0,
                "source_rank": 0,
            }),
        ])
        .unwrap();
        assert!(core.sync_settings_properties(&apple_snapshot));
        assert!(core.flush(Duration::from_secs(5)));

        let requests = rt.block_on(server.received_requests()).unwrap();
        let event_names: Vec<String> = requests
            .iter()
            .map(|req| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                body["event"].as_str().unwrap_or_default().to_owned()
            })
            .collect();
        assert_eq!(event_names, ["app_first_opened", "$set", "$set"]);

        let first_open_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            first_open_body["properties"]["first_open_marker"],
            "local_install"
        );
        assert_eq!(first_open_body["properties"]["app_shell"], "gpui");
        assert_eq!(
            first_open_body["properties"]["bundle_id"],
            crate::platform::package::AppIds::current().app_user_model_id
        );
        assert_eq!(
            first_open_body["properties"]["$set"]["os_version"],
            anlg_host::os_version()
        );
        assert!(first_open_body["properties"]["$session_id"].is_string());

        let set_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            set_body["properties"]["$set"]["current_stt_provider"],
            "anarlog"
        );
        assert_eq!(
            set_body["properties"]["$set"]["current_llm_model"],
            "~anthropic/claude-sonnet-latest"
        );

        let apple_set_body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        assert_eq!(
            apple_set_body["properties"]["$set"]["current_llm_model"],
            crate::product::provider_catalog::APPLE_FOUNDATION_MODEL
        );
    }

    #[test]
    fn signed_out_events_use_a_random_install_id_kept_in_app_data() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let core = |store: Option<Arc<StoreJson>>| {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default(),
                rt.handle().clone(),
                store,
                Box::new(|| true),
            )
        };

        let device = core(Some(store.clone())).distinct_id();
        assert!(uuid::Uuid::parse_str(&device).is_ok());
        assert_ne!(device, anlg_host::fingerprint());
        assert_eq!(core(Some(store)).distinct_id(), device);
        assert_ne!(core(None).distinct_id(), device);
    }

    #[test]
    fn signed_in_events_join_the_account_without_merging_the_device() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            Some(store.clone()),
            Box::new(|| true),
        );
        let device = core.distinct_id();

        assert!(core.track("app_started".into(), &[]));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(core.identify("user-1", true, "pro", None, None));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(core.track("note_created".into(), &[]));
        assert!(core.flush(Duration::from_secs(5)));
        core.clear_identity();
        assert!(core.track("user_signed_out".into(), &[]));
        assert!(core.flush(Duration::from_secs(5)));

        let signed_out = core.distinct_id();
        assert_ne!(signed_out, device);
        let restarted = AnalyticsCore::new(
            AnalyticsClientBuilder::default(),
            rt.handle().clone(),
            Some(store),
            Box::new(|| true),
        );
        assert_eq!(restarted.distinct_id(), signed_out);
        let sent: Vec<(String, String, Value, Value)> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                    body["properties"]["is_internal"].clone(),
                    body["properties"]["$anon_distinct_id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (
                    "app_started".to_owned(),
                    device.clone(),
                    json!(false),
                    Value::Null
                ),
                (
                    "$identify".to_owned(),
                    "user-1".to_owned(),
                    Value::Null,
                    json!(device)
                ),
                (
                    "$groupidentify".to_owned(),
                    "user-1".to_owned(),
                    Value::Null,
                    Value::Null
                ),
                (
                    "note_created".to_owned(),
                    "user-1".to_owned(),
                    json!(true),
                    Value::Null
                ),
                (
                    "user_signed_out".to_owned(),
                    signed_out,
                    json!(false),
                    Value::Null
                ),
            ]
        );
    }

    #[test]
    fn settings_reach_every_account_signed_in_during_a_session() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            Some(store),
            Box::new(|| true),
        );
        core.restore_identity_finished();
        let device = core.distinct_id();

        assert!(core.sync_settings_properties(&Snapshot::new()));
        assert!(!core.sync_settings_properties(&Snapshot::new()));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(core.identify("user-1", false, "free", None, None));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(core.identify("user-2", false, "free", None, None));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(!core.sync_settings_properties(&Snapshot::new()));
        core.clear_identity();
        assert!(core.flush(Duration::from_secs(5)));
        assert!(!core.sync_settings_properties(&Snapshot::new()));

        let signed_out = core.distinct_id();
        assert_ne!(signed_out, device);
        let settings_sent_to: Vec<String> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
            .filter(|body| body["event"] == "$set")
            .map(|body| body["$distinct_id"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            settings_sent_to,
            [device, "user-1".into(), "user-2".into(), signed_out]
        );
    }

    #[test]
    fn events_before_the_account_loads_are_sent_as_the_signed_in_account() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let signing_in = launch();
        let device = signing_in.distinct_id();
        assert!(signing_in.track("auth_started".into(), &[]));
        assert!(signing_in.flush(Duration::from_secs(5)));
        signing_in.set_account(Some("user-1"), true);
        assert!(signing_in.track("user_signed_in".into(), &[]));
        assert!(signing_in.flush(Duration::from_secs(5)));
        assert!(signing_in.identify("user-1", true, "pro", None, None));
        assert!(signing_in.flush(Duration::from_secs(5)));

        let restored = launch();
        restored.set_account(Some("user-1"), true);
        assert!(restored.track("app_started".into(), &[]));
        assert!(restored.flush(Duration::from_secs(5)));

        let bodies: Vec<Value> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        let events: Vec<(String, String, Value, Value)> = bodies
            .iter()
            .filter(|body| !body["event"].as_str().unwrap_or_default().starts_with('$'))
            .map(|body| {
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                    body["properties"]["$groups"]["account"].clone(),
                    body["properties"]["is_internal"].clone(),
                )
            })
            .collect();
        assert_eq!(
            events,
            [
                (
                    "auth_started".to_owned(),
                    device.clone(),
                    Value::Null,
                    json!(false)
                ),
                (
                    "user_signed_in".to_owned(),
                    "user-1".to_owned(),
                    json!("user-1"),
                    json!(true)
                ),
                (
                    "app_started".to_owned(),
                    "user-1".to_owned(),
                    json!("user-1"),
                    json!(true)
                ),
            ]
        );
        let identify = bodies
            .iter()
            .find(|body| body["event"] == "$identify")
            .unwrap();
        assert_eq!(identify["properties"]["$anon_distinct_id"], json!(device));
    }

    #[test]
    fn turning_usage_data_off_during_identify_stops_its_next_request() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(500)))
                .mount(&server)
                .await;
        });
        let enabled = Arc::new(AtomicBool::new(true));
        let toggle = enabled.clone();
        let core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            None,
            Box::new(move || toggle.load(Ordering::SeqCst)),
        );

        assert!(core.identify("user-1", false, "pro", None, None));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rt.block_on(server.received_requests()).unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        enabled.store(false, Ordering::SeqCst);
        assert!(core.flush(Duration::from_secs(5)));

        let events: Vec<String> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["event"].as_str().unwrap_or_default().to_owned()
            })
            .collect();
        assert_eq!(events, ["$identify"]);

        enabled.store(true, Ordering::SeqCst);
        assert!(core.sync_identity());
        assert!(core.flush(Duration::from_secs(5)));
        let events: Vec<String> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["event"].as_str().unwrap_or_default().to_owned()
            })
            .collect();
        assert_eq!(events, ["$identify", "$identify", "$groupidentify"]);
    }

    #[test]
    fn an_account_switch_while_sending_is_saturated_keeps_events_on_one_account() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            None,
            Box::new(|| true),
        );

        assert!(core.identify("user-1", false, "pro", None, None));
        assert!(core.flush(Duration::from_secs(5)));
        let saturated = rt
            .block_on(
                core.permits
                    .clone()
                    .acquire_many_owned(MAX_CONCURRENT_EVENTS as u32),
            )
            .unwrap();
        assert!(!core.identify("user-2", false, "pro", None, None));
        drop(saturated);
        assert!(core.track("note_created".into(), &[]));
        assert!(core.flush(Duration::from_secs(5)));

        let note = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
            .find(|body| body["event"] == "note_created")
            .unwrap();
        assert_eq!(note["$distinct_id"], "user-2");
        assert_eq!(note["properties"]["$groups"]["account"], "user-2");
    }

    #[test]
    fn a_sign_out_while_the_app_was_closed_retires_the_linked_install_id() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let signed_in = launch();
        let linked = signed_in.distinct_id();
        signed_in.restore_identity_finished();
        signed_in.set_account(Some("user-1"), false);
        assert!(signed_in.identify("user-1", false, "pro", None, None));
        assert!(signed_in.flush(Duration::from_secs(5)));

        static REPLACED: AtomicBool = AtomicBool::new(false);
        let mut signed_out = launch();
        signed_out.install_id_replaced = || REPLACED.store(true, Ordering::SeqCst);
        signed_out.restore_identity_finished();
        assert!(!REPLACED.load(Ordering::SeqCst));
        assert!(signed_out.sync_settings_properties(&Snapshot::new()));
        assert!(REPLACED.load(Ordering::SeqCst));
        assert!(signed_out.flush(Duration::from_secs(5)));
        assert!(signed_out.track("app_started".into(), &[]));
        assert!(signed_out.flush(Duration::from_secs(5)));
        let fresh = signed_out.distinct_id();
        assert_ne!(fresh, linked);
        assert_eq!(launch().distinct_id(), fresh);

        let sent: Vec<(String, String)> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("$identify".to_owned(), "user-1".to_owned()),
                ("$groupidentify".to_owned(), "user-1".to_owned()),
                ("$set".to_owned(), fresh.clone()),
                ("app_started".to_owned(), fresh),
            ]
        );
    }

    #[test]
    fn startup_settings_wait_for_the_restored_sign_in() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let as_a = launch();
        let device = as_a.distinct_id();
        as_a.restore_identity_finished();
        assert!(as_a.identify("user-a", false, "pro", None, None));
        assert!(as_a.flush(Duration::from_secs(5)));

        let as_b = launch();
        assert!(!as_b.sync_settings_properties(&Snapshot::new()));
        as_b.set_account(Some("user-b"), false);
        assert!(as_b.restore_identity_finished());
        assert!(as_b.flush(Duration::from_secs(5)));
        assert!(as_b.identify("user-b", false, "pro", None, None));
        assert!(as_b.flush(Duration::from_secs(5)));

        let sent: Vec<(String, String, Value)> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                    body["properties"]["$anon_distinct_id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("$identify".to_owned(), "user-a".to_owned(), json!(device)),
                (
                    "$groupidentify".to_owned(),
                    "user-a".to_owned(),
                    Value::Null
                ),
                ("$set".to_owned(), "user-b".to_owned(), Value::Null),
                ("$identify".to_owned(), "user-b".to_owned(), Value::Null),
                (
                    "$groupidentify".to_owned(),
                    "user-b".to_owned(),
                    Value::Null
                ),
            ]
        );
    }

    #[test]
    fn an_install_id_whose_link_is_not_saved_or_readable_is_never_an_alias() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.json");
        let store = Arc::new(StoreJson::at(store_path.clone()));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let unsaved = launch();
        let device = unsaved.distinct_id();
        unsaved.restore_identity_finished();
        let saved_store = std::fs::read(&store_path).unwrap();
        std::fs::remove_file(&store_path).unwrap();
        std::fs::create_dir(&store_path).unwrap();
        assert!(unsaved.identify("user-1", false, "pro", None, None));
        assert!(unsaved.flush(Duration::from_secs(5)));
        std::fs::remove_dir(&store_path).unwrap();
        std::fs::write(&store_path, saved_store).unwrap();

        let restarted = launch();
        restarted.restore_identity_finished();
        assert!(restarted.track("app_started".into(), &[]));
        assert!(restarted.flush(Duration::from_secs(5)));

        store
            .set(
                ANALYTICS_STORE_SCOPE,
                DEVICE_LINK_STORE_KEY,
                json!("unreadable"),
            )
            .unwrap();
        let signed_out = launch();
        signed_out.restore_identity_finished();
        assert!(signed_out.track("app_opened".into(), &[]));
        assert!(signed_out.flush(Duration::from_secs(5)));
        let fresh = signed_out.distinct_id();
        assert_ne!(fresh, device);
        let signed_in = launch();
        assert!(signed_in.identify("user-1", false, "pro", None, None));
        assert!(signed_in.flush(Duration::from_secs(5)));

        let sent: Vec<(String, String, Value)> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                    body["properties"]["$anon_distinct_id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("$identify".to_owned(), "user-1".to_owned(), Value::Null),
                (
                    "$groupidentify".to_owned(),
                    "user-1".to_owned(),
                    Value::Null
                ),
                ("app_started".to_owned(), device, Value::Null),
                ("app_opened".to_owned(), fresh, Value::Null),
                ("$identify".to_owned(), "user-1".to_owned(), Value::Null),
                (
                    "$groupidentify".to_owned(),
                    "user-1".to_owned(),
                    Value::Null
                ),
            ]
        );
    }

    #[test]
    fn a_link_saved_after_a_failed_install_id_write_never_revives_the_old_id() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.json");
        let store = Arc::new(StoreJson::at(store_path.clone()));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let session = launch();
        let linked_to_a = session.distinct_id();
        session.restore_identity_finished();
        assert!(session.identify("user-a", false, "pro", None, None));
        assert!(session.flush(Duration::from_secs(5)));
        let saved_store = std::fs::read(&store_path).unwrap();
        std::fs::remove_file(&store_path).unwrap();
        std::fs::create_dir(&store_path).unwrap();
        session.clear_identity();
        std::fs::remove_dir(&store_path).unwrap();
        std::fs::write(&store_path, saved_store).unwrap();
        assert!(session.identify("user-b", false, "pro", None, None));
        assert!(session.flush(Duration::from_secs(5)));

        let signed_out = launch();
        signed_out.restore_identity_finished();
        assert!(signed_out.track("app_started".into(), &[]));
        assert!(signed_out.flush(Duration::from_secs(5)));

        let sent: Vec<(String, String)> = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["event"].as_str().unwrap_or_default().to_owned(),
                    body["$distinct_id"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        assert!(sent.contains(&("$identify".to_owned(), "user-b".to_owned())));
        let app_started = sent
            .iter()
            .find(|(event, _)| event == "app_started")
            .unwrap();
        assert_ne!(app_started.1, linked_to_a);
    }

    struct Installed {
        rt: tokio::runtime::Runtime,
        server: MockServer,
        enabled: Arc<AtomicBool>,
        store: Arc<StoreJson>,
        _dir: tempfile::TempDir,
    }

    impl Installed {
        fn new(store_json: Option<&str>) -> Self {
            let rt = runtime();
            let server = rt.block_on(MockServer::start());
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
            if let Some(content) = store_json {
                std::fs::write(store.path(), content).unwrap();
            }
            let installed = Self {
                rt,
                server,
                enabled: Arc::new(AtomicBool::new(true)),
                store,
                _dir: dir,
            };
            installed.respond(200);
            installed
        }

        fn respond(&self, status: u16) {
            self.rt.block_on(async {
                self.server.reset().await;
                Mock::given(method("POST"))
                    .and(path("/i/v0/e/"))
                    .respond_with(ResponseTemplate::new(status))
                    .mount(&self.server)
                    .await;
            });
        }

        fn launch(&self) -> AnalyticsCore {
            let enabled = self.enabled.clone();
            AnalyticsCore::new(
                AnalyticsClientBuilder::default()
                    .with_posthog_endpoint("phc_test", self.server.uri()),
                self.rt.handle().clone(),
                Some(self.store.clone()),
                Box::new(move || enabled.load(Ordering::SeqCst)),
            )
        }

        fn start(&self, core: &AnalyticsCore, account: Option<&str>) {
            if let Some(account) = account {
                core.set_account(Some(account), false);
            }
            core.restore_identity_finished();
            assert!(core.flush(Duration::from_secs(5)));
            core.track("app_started".into(), &[]);
            assert!(core.flush(Duration::from_secs(5)));
            core.track_first_open_if_needed(Some(&self.store));
            if let Some(account) = account {
                core.identify(account, false, "free", None, None);
            }
            assert!(core.flush(Duration::from_secs(5)));
        }

        fn sent(&self) -> Vec<(String, String, Option<String>)> {
            self.rt
                .block_on(self.server.received_requests())
                .unwrap()
                .iter()
                .map(|request| {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    (
                        body["event"].as_str().unwrap().to_owned(),
                        body["$distinct_id"].as_str().unwrap().to_owned(),
                        body["properties"]["$anon_distinct_id"]
                            .as_str()
                            .map(str::to_owned),
                    )
                })
                .collect()
        }
    }

    fn event(name: &str, id: &str) -> (String, String, Option<String>) {
        (name.into(), id.into(), None)
    }

    fn identified(id: &str, install: &str) -> [(String, String, Option<String>); 2] {
        [
            ("$identify".into(), id.into(), Some(install.into())),
            event("$groupidentify", id),
        ]
    }

    #[test]
    fn updating_from_an_earlier_version_keeps_the_person_and_is_not_a_first_open() {
        for (version, store) in [
            (
                "1.4.27",
                r#"{"desktop":"{\"OnboardingNeeded2\":false}","analytics":"{\"Disabled\":false}"}"#,
            ),
            (
                "1.4.36",
                r#"{"analytics":"{\"Disabled\":false,\"LegacyDistinctIdAliased\":true}"}"#,
            ),
            (
                "2.0.2",
                r#"{"desktop":"{\"OnboardingNeeded2\":false}","updater2":"{\"LastSeenVersion\":\"2.0.2\"}"}"#,
            ),
            (
                "2.0.10",
                r#"{"analytics":"{\"AppFirstOpened\":true,\"LegacyDistinctIdAliased\":true}"}"#,
            ),
        ] {
            let updated = Installed::new(Some(store));
            let first = updated.launch();
            let install = first.identity.lock().unwrap().device_id.clone();
            assert_ne!(install, anlg_host::fingerprint(), "{version}");
            updated.start(&first, Some("user-1"));
            updated.start(&updated.launch(), Some("user-1"));
            let launch = [
                vec![event("app_started", "user-1")],
                identified("user-1", &install).to_vec(),
            ]
            .concat();
            assert_eq!(
                updated.sent(),
                [launch.clone(), launch].concat(),
                "{version}, signed in"
            );

            let updated = Installed::new(Some(store));
            let first = updated.launch();
            let install = first.distinct_id();
            updated.start(&first, None);
            updated.start(&updated.launch(), None);
            assert_eq!(
                updated.sent(),
                [
                    event("app_started", &install),
                    event("app_started", &install)
                ],
                "{version}, signed out"
            );
        }
    }

    #[test]
    fn an_event_before_the_saved_sign_in_is_restored_waits_for_it() {
        let installed = Installed::new(None);
        let first = installed.launch();
        let install = first.distinct_id();
        installed.start(&first, Some("user-1"));

        let early = |account| {
            installed.respond(200);
            let core = installed.launch();
            assert!(core.track("tab_opened".into(), &[("view", json!("home"))]));
            assert!(!core.first_summary_viewed_pending());
            assert!(core.flush(Duration::from_secs(5)));
            assert_eq!(installed.sent(), []);
            installed.start(&core, account);
            (core, installed.sent())
        };
        let (_, sent) = early(Some("user-1"));
        assert_eq!(
            sent[..2],
            [
                event("tab_opened", "user-1"),
                event("app_started", "user-1")
            ]
        );
        assert_eq!(sent[2..], identified("user-1", &install));

        let (signed_out, sent) = early(None);
        let fresh = signed_out.distinct_id();
        assert_ne!(fresh, install);
        assert_eq!(
            sent,
            [event("tab_opened", &fresh), event("app_started", &fresh)]
        );

        installed.start(&installed.launch(), Some("user-1"));
        installed.respond(200);
        let opted_out = installed.launch();
        assert!(opted_out.track("app_opened".into(), &[]));
        installed.enabled.store(false, Ordering::SeqCst);
        installed.start(&opted_out, Some("user-1"));
        assert_eq!(installed.sent(), []);
    }

    #[test]
    fn each_anonymous_stretch_joins_only_the_account_that_signs_in_after_it() {
        let installed = Installed::new(None);
        let core = installed.launch();
        core.restore_identity_finished();
        let mut expected = Vec::new();
        let mut installs = Vec::new();
        for account in ["user-a", "user-a", "user-b"] {
            let install = core.distinct_id();
            assert!(core.track("app_opened".into(), &[]));
            assert!(core.flush(Duration::from_secs(5)));
            assert!(core.identify(account, false, "free", None, None));
            assert!(!core.identify(account, false, "free", None, None));
            assert!(core.flush(Duration::from_secs(5)));
            assert!(core.track("note_created".into(), &[]));
            core.clear_identity();
            assert!(core.flush(Duration::from_secs(5)));
            expected.push(event("app_opened", &install));
            expected.extend(identified(account, &install));
            expected.push(event("note_created", account));
            assert!(!installs.contains(&install));
            installs.push(install);
        }
        assert_eq!(installed.sent(), expected);
    }

    #[test]
    fn an_identify_that_fails_is_sent_again_with_a_later_event() {
        let installed = Installed::new(None);
        installed.respond(500);
        let mut core = installed.launch();
        core.restore_identity_finished();
        let install = core.distinct_id();
        assert!(core.identify("user-1", false, "free", None, None));
        assert!(core.flush(Duration::from_secs(5)));

        installed.respond(200);
        assert!(core.track("app_opened".into(), &[]));
        assert!(core.flush(Duration::from_secs(5)));
        assert_eq!(installed.sent(), [event("app_opened", "user-1")]);

        installed.respond(200);
        core.identify_retry_delay = Duration::ZERO;
        for _ in 0..2 {
            assert!(core.track("app_opened".into(), &[]));
            assert!(core.flush(Duration::from_secs(5)));
        }
        let mut sent = installed.sent();
        sent.sort();
        let mut expected = identified("user-1", &install).to_vec();
        expected.extend([event("app_opened", "user-1"), event("app_opened", "user-1")]);
        expected.sort();
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_first_open_that_was_opted_out_or_cannot_be_recorded_is_never_sent() {
        let opted_out = Installed::new(None);
        opted_out.enabled.store(false, Ordering::SeqCst);
        opted_out.start(&opted_out.launch(), None);
        opted_out.enabled.store(true, Ordering::SeqCst);
        let opted_in = opted_out.launch();
        opted_out.start(&opted_in, None);
        assert_eq!(
            opted_out.sent(),
            [event("app_started", &opted_in.distinct_id())]
        );

        let unreadable = Installed::new(Some("{ torn"));
        let core = unreadable.launch();
        unreadable.start(&core, None);
        assert_eq!(
            unreadable.sent(),
            [event("app_started", &core.distinct_id())]
        );
    }

    #[test]
    fn failed_first_open_can_retry_until_persisted() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let client =
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri());
        let core = AnalyticsCore::new(
            client,
            rt.handle().clone(),
            Some(store.clone()),
            Box::new(|| true),
        );

        assert!(core.track_first_open_if_needed(Some(&store)));
        assert!(core.flush(Duration::from_secs(5)));
        assert_eq!(
            store
                .get(ANALYTICS_STORE_SCOPE, FIRST_OPENED_STORE_KEY)
                .unwrap(),
            None
        );

        assert!(core.track_first_open_if_needed(Some(&store)));
        assert!(core.flush(Duration::from_secs(5)));
        assert_eq!(
            store
                .get(ANALYTICS_STORE_SCOPE, FIRST_OPENED_STORE_KEY)
                .unwrap(),
            Some(Value::Bool(true))
        );
        assert!(!core.track_first_open_if_needed(Some(&store)));

        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy_store = Arc::new(StoreJson::at(legacy_dir.path().join("store.json")));
        legacy_store
            .set(
                ANALYTICS_STORE_SCOPE,
                LEGACY_ALIAS_STORE_KEY,
                Value::Bool(true),
            )
            .unwrap();
        let legacy_core = AnalyticsCore::new(
            AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
            rt.handle().clone(),
            Some(legacy_store.clone()),
            Box::new(|| true),
        );
        assert!(!legacy_core.track_first_open_if_needed(Some(&legacy_store)));
        assert_eq!(
            legacy_store
                .get(ANALYTICS_STORE_SCOPE, FIRST_OPENED_STORE_KEY)
                .unwrap(),
            Some(Value::Bool(true))
        );
    }

    #[test]
    fn first_summary_viewed_is_sent_once_per_install_and_not_for_the_demo_note() {
        let rt = runtime();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/i/v0/e/"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StoreJson::at(dir.path().join("store.json")));
        let launch = || {
            AnalyticsCore::new(
                AnalyticsClientBuilder::default().with_posthog_endpoint("phc_test", server.uri()),
                rt.handle().clone(),
                Some(store.clone()),
                Box::new(|| true),
            )
        };

        let core = launch();
        assert!(!core.track_first_summary_viewed(true));
        assert!(core.first_summary_viewed_pending());
        assert!(core.track_first_summary_viewed(false));
        assert!(!core.first_summary_viewed_pending());
        assert!(!core.track_first_summary_viewed(false));
        assert!(core.flush(Duration::from_secs(5)));
        assert!(!launch().first_summary_viewed_pending());
        assert!(!launch().track_first_summary_viewed(false));

        let sent = rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .filter(|request| {
                serde_json::from_slice::<Value>(&request.body).unwrap()["event"]
                    == "first_summary_viewed"
            })
            .count();
        assert_eq!(sent, 1);
    }
}
