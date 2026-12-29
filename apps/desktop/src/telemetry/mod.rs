mod analytics;
mod device;
mod hang;
mod reason;
mod schema;
mod sentry;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anlg_desktop_identity::{Channel, store_json::StoreJson};
use serde_json::{Map, Value, json};

use crate::product::settings::{self, Snapshot};
use Consent::{Off, On, Revoked};

pub use reason::{
    coverage_properties, failure_code_properties, failure_properties, failure_properties_text,
    is_retryable, setup_reason,
};
#[cfg(test)]
pub(crate) use sentry::tests::{capture_sanitized, fingerprints};

static TELEMETRY: AtomicU8 = AtomicU8::new(Off as u8);
static CRASH: AtomicU8 = AtomicU8::new(Off as u8);
static CRASH_REPORTING_FOLLOWS_TELEMETRY: AtomicBool = AtomicBool::new(true);
static PROCESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

pub fn mark_process_start() {
    LazyLock::force(&PROCESS_START);
}

pub fn app_start_ms() -> u64 {
    PROCESS_START.elapsed().as_millis() as u64
}

#[derive(Clone, Copy, PartialEq)]
enum Consent {
    Off,
    On,
    Revoked,
}

fn transition(consent: &AtomicU8, to: Consent, saved: bool) {
    let _ = consent.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |from| {
        (to == Revoked || saved == (from == Revoked as u8)).then_some(to as u8)
    });
    if std::ptr::eq(consent, &TELEMETRY) {
        anlg_host::set_usage_data_shared(consent.load(Ordering::SeqCst) == On as u8);
    }
    sentry::refresh_session();
}

pub fn set_telemetry_enabled(enabled: bool) {
    transition(&TELEMETRY, if enabled { On } else { Off }, false);
    if enabled {
        analytics::sync_identity();
        analytics::sync_settings_properties_if_pending();
    }
}

pub fn set_crash_reporting_enabled(enabled: bool) {
    transition(&CRASH, if enabled { On } else { Off }, false);
}

pub fn consent_saving(key: &str, value: &Value) {
    match (key, value.as_bool()) {
        ("telemetry_consent", Some(true)) => transition(&TELEMETRY, Off, true),
        ("telemetry_consent", Some(false)) => {
            transition(&TELEMETRY, Revoked, true);
            if CRASH_REPORTING_FOLLOWS_TELEMETRY.load(Ordering::SeqCst) {
                set_crash_reporting_enabled(false);
            }
        }
        ("crash_reporting_consent", Some(true)) => transition(&CRASH, Off, true),
        ("crash_reporting_consent", Some(false)) => transition(&CRASH, Revoked, true),
        _ => {}
    }
}

pub fn apply_consent(snapshot: &Snapshot) {
    let telemetry_revoked = TELEMETRY.load(Ordering::SeqCst) == Revoked as u8;
    let crash_follows_telemetry = snapshot
        .get("crash_reporting_consent")
        .is_none_or(|setting| setting.source == "Default");
    CRASH_REPORTING_FOLLOWS_TELEMETRY.store(crash_follows_telemetry, Ordering::SeqCst);
    let (telemetry, crash) = consent_from_settings(snapshot);
    set_telemetry_enabled(telemetry && !telemetry_revoked);
    set_crash_reporting_enabled(crash && !(telemetry_revoked && crash_follows_telemetry));
}

#[cfg(test)]
pub(crate) fn consent_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    for consent in [&TELEMETRY, &CRASH] {
        let (from, to) = (Revoked as u8, Off as u8);
        let _ = consent.compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst);
    }
    CRASH_REPORTING_FOLLOWS_TELEMETRY.store(true, Ordering::SeqCst);
    guard
}

pub fn telemetry_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = THREAD_TELEMETRY.with(std::cell::Cell::get) {
        return enabled;
    }
    TELEMETRY.load(Ordering::SeqCst) == On as u8
}

pub fn crash_reporting_enabled() -> bool {
    CRASH.load(Ordering::SeqCst) == On as u8
}

pub fn consent_from_settings(snapshot: &Snapshot) -> (bool, bool) {
    let telemetry = snapshot
        .get("telemetry_consent")
        .and_then(|setting| setting.value.as_bool())
        .unwrap_or(true);
    let crash = snapshot
        .get("crash_reporting_consent")
        .filter(|setting| setting.source != "Default")
        .and_then(|setting| setting.value.as_bool())
        .unwrap_or(telemetry);
    (telemetry, crash)
}

pub fn load_startup_consent(database: &Path) -> (bool, bool) {
    let managed = match database
        .parent()
        .map(|dir| anlg_db_app::read_managed_settings(&dir.join("managed_settings.json")))
    {
        Some(Ok(settings)) => settings,
        Some(Err(error)) => {
            tracing::warn!(%error, "failing closed: unreadable or invalid managed_settings.json");
            return (false, false);
        }
        None => return (false, false),
    };

    let mut rows = if database.is_file() {
        let Some(rows) = read_stored_settings(
            database,
            &[
                "telemetry_consent",
                "crash_reporting_consent",
                "legacy_settings_document",
                "legacy_main_values_document",
            ],
            Duration::from_secs(5),
        ) else {
            return (false, false);
        };
        rows
    } else {
        Vec::new()
    };

    for key in ["telemetry_consent", "crash_reporting_consent"] {
        if let Some(value) = managed.get(key) {
            rows.retain(|row| row["id"] != key);
            rows.push(json!({
                "id": key,
                "value_json": value.to_string(),
                "oversized": 0,
                "source_rank": 0,
            }));
        }
    }

    if !consent_rows_valid(&rows) {
        return (false, false);
    }

    settings::decode(&rows)
        .map(|snapshot| consent_from_settings(&snapshot))
        .unwrap_or((false, false))
}

fn consent_rows_valid(rows: &[Value]) -> bool {
    for row in rows {
        let Some(id) = row["id"].as_str() else {
            return false;
        };
        let Some(value_json) = row["value_json"].as_str() else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(value_json) else {
            return false;
        };
        match id {
            "telemetry_consent" | "crash_reporting_consent" if !parsed.is_boolean() => {
                return false;
            }
            "legacy_settings_document" => {
                let Some(obj) = parsed.as_object() else {
                    return false;
                };
                if let Some(legacy_consent) =
                    obj.get("general").and_then(|g| g.get("telemetry_consent"))
                    && !legacy_consent.is_null()
                    && !legacy_consent.is_boolean()
                {
                    return false;
                }
            }
            "legacy_main_values_document" if !parsed.is_object() => return false,
            _ => {}
        }
    }
    true
}

pub(crate) fn read_stored_settings(
    database: &Path,
    ids: &[&str],
    lock_wait: Duration,
) -> Option<Vec<Value>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async move {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(database)
            .read_only(true)
            .busy_timeout(lock_wait);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .ok()?;
        let rows = stored_settings_rows(&pool, ids).await;
        pool.close().await;
        rows
    })
}

async fn stored_settings_rows(pool: &sqlx::SqlitePool, ids: &[&str]) -> Option<Vec<Value>> {
    let table_exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
    )
    .fetch_optional(pool)
    .await
    .ok()?;
    if table_exists.is_none() {
        return Some(Vec::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, value_json FROM app_settings WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(json!(ids).to_string())
    .fetch_all(pool)
    .await
    .ok()?;
    Some(
        rows.into_iter()
            .map(|(id, value_json)| {
                json!({
                    "id": id,
                    "value_json": value_json,
                    "oversized": 0,
                    "source_rank": 0,
                })
            })
            .collect(),
    )
}

pub fn init_sentry(channel: Option<Channel>) -> Option<::sentry::ClientInitGuard> {
    desktop_runtime::report_cloudsync_initialization_failures(|failure| {
        capture_operational_error_with_code(
            "cloud_sync_initialize",
            None,
            "",
            None,
            Some(failure.as_str()),
        )
    });
    sentry::init(channel)
}

pub fn init_analytics(channel: Option<Channel>, shipping_store: Option<Arc<StoreJson>>) {
    analytics::init(channel, shipping_store);
    report_distinct_id();
}

fn report_distinct_id() {
    static REPORTING: Mutex<()> = Mutex::new(());
    let _reporting = REPORTING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(id) = analytics::distinct_id() {
        sentry::set_distinct_id(id);
    }
}

pub fn sentry_tracing_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    sentry::tracing_layer()
}

pub fn redacting_stderr() -> sentry::RedactingStderr {
    sentry::redacting_stderr()
}

pub fn capture_operational_error(
    operation: &'static str,
    stage: Option<&'static str>,
    error: &str,
    provider: Option<&str>,
    status_code: Option<u16>,
) {
    sentry::capture_operational_error(operation, stage, error, provider, status_code, None);
}

pub fn start_hang_detection(cx: &mut gpui::App) {
    hang::start(cx);
}

pub fn close_sentry(timeout: Duration) {
    sentry::close(timeout);
}

pub fn report_failure(event: &str, failure_stage: &str, error_code: &str) -> Option<String> {
    sentry::report_failure(event, failure_stage, error_code)
}

pub fn capture_operational_error_with_code(
    operation: &'static str,
    stage: Option<&'static str>,
    error: &str,
    provider: Option<&str>,
    error_code: Option<&'static str>,
) {
    sentry::capture_operational_error(operation, stage, error, provider, None, error_code);
}

pub fn capture_operational_error_with_status_and_code(
    operation: &'static str,
    stage: Option<&'static str>,
    error: &str,
    provider: Option<&str>,
    status_code: Option<u16>,
    error_code: Option<&'static str>,
) {
    sentry::capture_operational_error(operation, stage, error, provider, status_code, error_code);
}

pub fn track(event: impl Into<String>, props: &[(&str, Value)]) {
    let event = event.into();
    #[cfg(test)]
    if telemetry_enabled() {
        TRACKED.with(|tracked| tracked.borrow_mut().push(event.clone()));
    }
    analytics::track(event, props);
}

#[cfg(test)]
thread_local! {
    static THREAD_TELEMETRY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static THREAD_PERSON: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static TRACKED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn set_thread_telemetry(enabled: bool) {
    THREAD_TELEMETRY.with(|telemetry| telemetry.set(Some(enabled)));
}

#[cfg(test)]
pub(crate) fn set_thread_person(person: Option<&str>) {
    THREAD_PERSON.with(|thread| *thread.borrow_mut() = person.map(str::to_owned));
}

#[cfg(test)]
pub(crate) fn take_tracked() -> Vec<String> {
    TRACKED.with(|tracked| std::mem::take(&mut *tracked.borrow_mut()))
}

pub(crate) fn person() -> Option<String> {
    #[cfg(test)]
    if let Some(person) = THREAD_PERSON.with(|person| person.borrow().clone()) {
        return Some(person);
    }
    analytics::distinct_id().flatten()
}

pub fn set_properties(set: Map<String, Value>, set_once: Map<String, Value>) {
    analytics::set_properties(set, set_once);
}

pub fn set_account(user_id: Option<&str>, email: Option<&str>) {
    analytics::set_account(user_id, email);
    report_distinct_id();
}

pub fn identify(
    user_id: &str,
    email: Option<&str>,
    plan: &str,
    trial_end: Option<i64>,
    created_at: Option<&str>,
) {
    analytics::identify(user_id, email, plan, trial_end, created_at);
    report_distinct_id();
}

pub fn sync_settings_properties(snapshot: &Snapshot) {
    analytics::sync_settings_properties(snapshot);
}

pub fn restore_identity_finished() {
    analytics::restore_identity_finished();
}

pub fn track_first_open_if_needed(shipping_store: Option<&Arc<StoreJson>>) {
    analytics::track_first_open_if_needed(shipping_store);
}

pub fn first_summary_viewed_pending() -> bool {
    analytics::first_summary_viewed_pending()
}

pub fn track_first_summary_viewed(onboarding_demo: bool) {
    analytics::track_first_summary_viewed(onboarding_demo);
}

pub fn clear_identity() {
    analytics::clear_identity();
    report_distinct_id();
}

pub fn flush(timeout: Duration) -> bool {
    analytics::flush(timeout)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(id: &str, value_json: &str) -> Value {
        json!({
            "id": id,
            "value_json": value_json,
            "oversized": 0,
            "source_rank": 0,
        })
    }

    #[test]
    fn consent_from_settings_honors_legacy_and_direct_overrides() {
        let defaults = crate::product::settings::decode(&[]).unwrap();
        assert_eq!(consent_from_settings(&defaults), (true, true));

        let legacy_opt_out = crate::product::settings::decode(&[row(
            "legacy_settings_document",
            r#"{"general":{"telemetry_consent":false}}"#,
        )])
        .unwrap();
        assert_eq!(consent_from_settings(&legacy_opt_out), (false, false));

        let legacy_split = crate::product::settings::decode(&[
            row(
                "legacy_settings_document",
                r#"{"general":{"telemetry_consent":false}}"#,
            ),
            row("crash_reporting_consent", "true"),
        ])
        .unwrap();
        assert_eq!(consent_from_settings(&legacy_split), (false, true));

        let direct_override = crate::product::settings::decode(&[
            row(
                "legacy_settings_document",
                r#"{"general":{"telemetry_consent":false}}"#,
            ),
            row("telemetry_consent", "true"),
            row("crash_reporting_consent", "false"),
        ])
        .unwrap();
        assert_eq!(consent_from_settings(&direct_override), (true, false));
    }

    #[test]
    fn a_fresh_install_shares_usage_data_until_it_opts_out() {
        let _consent = consent_test_guard();
        let fresh = crate::product::settings::decode(&[]).unwrap();
        let shared = || {
            (
                telemetry_enabled(),
                crash_reporting_enabled(),
                anlg_host::usage_data_header(),
            )
        };
        for opt_out in [
            row("telemetry_consent", "false"),
            row(
                "legacy_settings_document",
                r#"{"general":{"telemetry_consent":false}}"#,
            ),
        ] {
            apply_consent(&fresh);
            assert_eq!(shared(), (true, true, None));
            apply_consent(&crate::product::settings::decode(&[opt_out]).unwrap());
            assert_eq!(
                shared(),
                (false, false, Some(("x-anarlog-usage-data", "off")))
            );
        }
    }

    #[test]
    fn a_snapshot_read_before_an_opt_out_is_stored_does_not_undo_it() {
        let _consent = consent_test_guard();
        let earlier = crate::product::settings::decode(&[]).unwrap();
        let stored_off =
            crate::product::settings::decode(&[row("telemetry_consent", "false")]).unwrap();
        apply_consent(&earlier);
        assert!(telemetry_enabled() && crash_reporting_enabled());

        consent_saving("telemetry_consent", &json!(false));
        apply_consent(&earlier);
        assert!(!telemetry_enabled() && !crash_reporting_enabled());
        apply_consent(&stored_off);
        assert!(!telemetry_enabled() && !crash_reporting_enabled());

        consent_saving("telemetry_consent", &json!(true));
        apply_consent(&earlier);
        assert!(telemetry_enabled() && crash_reporting_enabled());

        consent_saving("crash_reporting_consent", &json!(false));
        apply_consent(&earlier);
        assert!(telemetry_enabled() && !crash_reporting_enabled());
        consent_saving("crash_reporting_consent", &json!(true));
        apply_consent(&earlier);
        assert!(crash_reporting_enabled());
    }

    #[test]
    fn turning_a_consent_back_on_waits_for_the_next_settings_snapshot() {
        let _consent = consent_test_guard();
        let allowed = crate::product::settings::decode(&[]).unwrap();
        let shared = || {
            let header_allows_usage_data = anlg_host::usage_data_header().is_none();
            assert_eq!(header_allows_usage_data, telemetry_enabled());
            (telemetry_enabled(), crash_reporting_enabled())
        };
        for (key, opted_out) in [
            ("telemetry_consent", (false, false)),
            ("crash_reporting_consent", (true, false)),
        ] {
            apply_consent(&allowed);
            consent_saving(key, &json!(true));
            assert_eq!(shared(), (true, true), "{key} saved while on");
            consent_saving(key, &json!(false));
            consent_saving(key, &json!(true));
            assert_eq!(shared(), opted_out, "{key} back on");
            apply_consent(&allowed);
            assert_eq!(shared(), (true, true), "{key} snapshot applied");
        }
    }

    #[test]
    fn a_failed_opt_out_holds_after_an_earlier_off_snapshot() {
        let _consent = consent_test_guard();
        let stored_on = crate::product::settings::decode(&[]).unwrap();
        let stored_off =
            crate::product::settings::decode(&[row("telemetry_consent", "false")]).unwrap();
        consent_saving("telemetry_consent", &json!(true));
        apply_consent(&stored_on);
        assert!(telemetry_enabled());

        consent_saving("telemetry_consent", &json!(false));
        apply_consent(&stored_off);
        apply_consent(&stored_on);
        assert!(!telemetry_enabled() && !crash_reporting_enabled());
    }

    #[test]
    fn turning_usage_data_off_keeps_error_reports_their_own_consent_allows() {
        let _consent = consent_test_guard();
        let crash_allowed =
            crate::product::settings::decode(&[row("crash_reporting_consent", "true")]).unwrap();
        apply_consent(&crash_allowed);
        consent_saving("telemetry_consent", &json!(false));
        assert!(!telemetry_enabled() && crash_reporting_enabled());
        apply_consent(&crash_allowed);
        assert!(!telemetry_enabled() && crash_reporting_enabled());
    }

    #[test]
    fn startup_consent_reads_database_and_fails_closed_on_managed_settings() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("app.db");
        assert_eq!(load_startup_consent(&db_path), (true, true));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pool = rt.block_on(async {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true);
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .unwrap();
            sqlx::query("CREATE TABLE app_settings (id TEXT PRIMARY KEY, value_json TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('telemetry_consent', 'false'), ('crash_reporting_consent', 'true')",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool
        });
        assert_eq!(load_startup_consent(&db_path), (false, true));

        std::fs::write(
            dir.path().join("managed_settings.json"),
            br#"{"schema_version":1,"settings":{"telemetry_consent":false,"crash_reporting_consent":false}}"#,
        )
        .unwrap();
        assert_eq!(load_startup_consent(&db_path), (false, false));

        rt.block_on(async {
            sqlx::query(
                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('telemetry_consent', 'true'), ('crash_reporting_consent', 'true')",
            )
            .execute(&pool)
            .await
            .unwrap();
        });
        assert_eq!(load_startup_consent(&db_path), (false, false));

        std::fs::write(dir.path().join("managed_settings.json"), b"not-json").unwrap();
        assert_eq!(load_startup_consent(&db_path), (false, false));

        std::fs::remove_file(dir.path().join("managed_settings.json")).unwrap();
        rt.block_on(async {
            sqlx::query(
                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('telemetry_consent', '\"invalid\"')",
            )
            .execute(&pool)
            .await
            .unwrap();
        });
        assert_eq!(load_startup_consent(&db_path), (false, false));
    }
}
