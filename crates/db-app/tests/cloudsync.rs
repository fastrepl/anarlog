use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anlg_db_core::{
    CloudsyncAuth, CloudsyncNetworkResult, CloudsyncRuntimeConfig, Db, DbOpenOptions, DbStorage,
};
use anlg_e2ee::{RecoveryKey, WorkspaceKeyring};
use db_app::{
    apply_e2ee_replica_changes, claim_cloudsync_workspace, cloudsync_table_registry,
    encrypt_e2ee_replica_changes, prepare_schema,
};

const SYNC_TIMEOUT: Duration = Duration::from_secs(90);
const SYNC_ATTEMPTS: usize = 3;
const SYNC_PROGRESS_STEPS: usize = 10;
const SYNC_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const POLICY_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
const REPLICA_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(90);
const REPLICA_VISIBILITY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const FRESH_SITE_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(180);
const LATENCY_LOG_ENV: &str = "ANARLOG_CLOUDSYNC_LATENCY_LOG";

fn cloudsync_config(auth: CloudsyncAuth, wait_ms: i64, max_retries: i64) -> CloudsyncRuntimeConfig {
    CloudsyncRuntimeConfig {
        connection_string: std::env::var("ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID")
            .expect("ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID must be set"),
        auth,
        tables: cloudsync_table_registry().to_vec(),
        sync_interval_ms: 86_400_000,
        wait_ms: Some(wait_ms),
        max_retries: Some(max_retries),
    }
}

fn token_auth(token: &str) -> CloudsyncAuth {
    CloudsyncAuth::Token {
        token: token.to_string(),
    }
}

fn workspace_keys(workspace_id: &str, recovery_key_env: &str) -> HashMap<String, WorkspaceKeyring> {
    let recovery_key = RecoveryKey::parse(
        &std::env::var(recovery_key_env)
            .unwrap_or_else(|_| panic!("{recovery_key_env} must be set")),
    )
    .unwrap_or_else(|error| panic!("{recovery_key_env} is invalid: {error}"));
    HashMap::from([(
        workspace_id.to_string(),
        recovery_key.workspace_key(workspace_id).unwrap().into(),
    )])
}

async fn setup_db_with_network_options(
    auth: CloudsyncAuth,
    workspace_id: &str,
    wait_ms: i64,
    max_retries: i64,
) -> Db {
    let db = Db::open(DbOpenOptions {
        storage: DbStorage::Memory,
        cloudsync_enabled: true,
        journal_mode_wal: true,
        foreign_keys: true,
        max_connections: Some(1),
    })
    .await
    .unwrap();

    prepare_schema(&db).await.unwrap();
    claim_cloudsync_workspace(db.pool(), workspace_id)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(15),
        db.cloudsync_prepare_manual_transport(cloudsync_config(auth, wait_ms, max_retries)),
    )
    .await
    .expect("cloudsync transport initialization timed out")
    .unwrap();
    db
}

async fn setup_db(token: &str, workspace_id: &str) -> Db {
    setup_db_with_network_options(token_auth(token), workspace_id, 5_000, 3).await
}

async fn setup_policy_db(token: &str, workspace_id: &str) -> Db {
    setup_db_with_network_options(token_auth(token), workspace_id, 2_500, 1).await
}

#[derive(Default)]
struct BootstrapCounts {
    sync_calls: u32,
    empty_calls_before_first_page: u32,
    first_page: Option<Duration>,
    sync_call_time: Duration,
    snapshot_resets: u32,
    rows: i64,
    chunks: i64,
    bytes: i64,
}

struct BootstrapTrace {
    started: Instant,
    counts: Mutex<BootstrapCounts>,
}

impl BootstrapTrace {
    fn start() -> Self {
        Self {
            started: Instant::now(),
            counts: Mutex::new(BootstrapCounts::default()),
        }
    }

    fn observe(&self, result: Option<&CloudsyncNetworkResult>, call_time: Duration) {
        let mut counts = self.counts.lock().unwrap();
        counts.sync_calls += 1;
        counts.sync_call_time += call_time;
        let Some(receive) = result.and_then(|result| result.receive.as_ref()) else {
            return;
        };
        counts.rows += receive.rows;
        counts.chunks += receive.chunks;
        counts.bytes += receive.bytes;
        if counts.first_page.is_none() {
            if receive.rows > 0 || receive.chunks > 0 {
                counts.first_page = Some(self.started.elapsed());
            } else {
                counts.empty_calls_before_first_page += 1;
            }
        }
    }

    fn observe_snapshot_reset(&self) {
        self.counts.lock().unwrap().snapshot_resets += 1;
    }
}

fn record_fresh_site_latency(check: &str, trace: &BootstrapTrace, completed: bool) {
    let Ok(path) = std::env::var(LATENCY_LOG_ENV) else {
        return;
    };
    let counts = trace.counts.lock().unwrap();
    let entry = serde_json::json!({
        "check": check,
        "seconds": trace.started.elapsed().as_secs_f64(),
        "completed": completed,
        "first_page_seconds": counts.first_page.map(|elapsed| elapsed.as_secs_f64()),
        "empty_calls_before_first_page": counts.empty_calls_before_first_page,
        "sync_calls": counts.sync_calls,
        "sync_call_seconds": counts.sync_call_time.as_secs_f64(),
        "snapshot_resets": counts.snapshot_resets,
        "rows": counts.rows,
        "chunks": counts.chunks,
        "bytes": counts.bytes,
    });
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap_or_else(|error| panic!("{LATENCY_LOG_ENV} could not be opened: {error}"));
    writeln!(log, "{entry}")
        .unwrap_or_else(|error| panic!("{LATENCY_LOG_ENV} could not be written: {error}"));
}

async fn stop_db(db: &Db, label: &str) {
    tokio::time::timeout(Duration::from_secs(15), db.cloudsync_stop())
        .await
        .unwrap_or_else(|_| panic!("{label} stop timed out"))
        .unwrap();
}

async fn sync_ok(db: &Db, label: &str) {
    sync_ok_traced(db, label, None).await;
}

async fn sync_ok_traced(db: &Db, label: &str, trace: Option<&BootstrapTrace>) {
    drive_sync_until_settled(label, SYNC_RETRY_INTERVAL, trace, || async {
        match tokio::time::timeout(SYNC_TIMEOUT, db.cloudsync_trigger_sync()).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out".to_string()),
        }
    })
    .await;
    let status = db.cloudsync_status().await.unwrap();
    assert!(status.last_error.is_none(), "{label} recorded a sync error");
}

#[derive(Debug, PartialEq)]
enum SyncStepState {
    Settled,
    InProgress,
    Failed,
}

fn sync_step_state(result: &CloudsyncNetworkResult) -> SyncStepState {
    let send_failed = result.send.as_ref().is_some_and(|send| {
        send.last_failure.is_some()
            || !matches!(send.status.as_str(), "synced" | "syncing" | "out-of-sync")
    });
    let receive_failed = result
        .receive
        .as_ref()
        .is_some_and(|receive| receive.error.is_some() || receive.last_failure.is_some());
    if send_failed || receive_failed {
        return SyncStepState::Failed;
    }
    let send_settled = result
        .send
        .as_ref()
        .is_none_or(|send| send.status == "synced");
    let receive_settled = result
        .receive
        .as_ref()
        .is_none_or(|receive| receive.complete);
    if send_settled && receive_settled {
        SyncStepState::Settled
    } else {
        SyncStepState::InProgress
    }
}

fn describe_sync_step(result: &CloudsyncNetworkResult) -> String {
    let failure = |failure: &Option<serde_json::Value>| match failure {
        None => "none".to_string(),
        Some(failure) => format!(
            "present retryable={:?}",
            failure
                .get("retryable")
                .and_then(serde_json::Value::as_bool)
        ),
    };
    let send = result.send.as_ref().map_or_else(
        || "none".to_string(),
        |send| {
            format!(
                "status={} local_version={} server_version={} chunks={} bytes={} last_failure={}",
                if send.status.eq_ignore_ascii_case("synced") {
                    "synced"
                } else if send.status.eq_ignore_ascii_case("syncing") {
                    "syncing"
                } else {
                    "unknown"
                },
                send.local_version,
                send.server_version,
                send.chunks,
                send.bytes,
                failure(&send.last_failure)
            )
        },
    );
    let receive = result.receive.as_ref().map_or_else(
        || "none".to_string(),
        |receive| {
            format!(
                "complete={} rows={} chunks={} bytes={} error={} last_failure={}",
                receive.complete,
                receive.rows,
                receive.chunks,
                receive.bytes,
                if receive.error.is_some() {
                    "present"
                } else {
                    "none"
                },
                failure(&receive.last_failure)
            )
        },
    );
    format!("send[{send}] receive[{receive}]")
}

async fn drive_sync_until_settled<F, Fut>(
    label: &str,
    retry_interval: Duration,
    trace: Option<&BootstrapTrace>,
    mut step: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<CloudsyncNetworkResult, String>>,
{
    let mut history = Vec::new();
    let mut transport_failures = 0;
    let mut progress_steps = 0;
    loop {
        let call_started = Instant::now();
        let outcome = step().await;
        if let Some(trace) = trace {
            trace.observe(outcome.as_ref().ok(), call_started.elapsed());
        }
        match outcome {
            Ok(result) => {
                history.push(describe_sync_step(&result));
                match sync_step_state(&result) {
                    SyncStepState::Settled => return,
                    SyncStepState::Failed => {
                        panic!("{label} reported a sync failure: {}", history.join(" | "))
                    }
                    SyncStepState::InProgress => progress_steps += 1,
                }
                if progress_steps == SYNC_PROGRESS_STEPS {
                    panic!(
                        "{label} did not settle after {SYNC_PROGRESS_STEPS} bounded sync steps: {}",
                        history.join(" | ")
                    );
                }
            }
            Err(_error) => {
                history.push("transport error present".to_string());
                transport_failures += 1;
                if transport_failures == SYNC_ATTEMPTS {
                    panic!(
                        "{label} failed after {SYNC_ATTEMPTS} attempts: {}",
                        history.join(" | ")
                    );
                }
            }
        }
        tokio::time::sleep(retry_interval).await;
    }
}

async fn sync_full_snapshot(db: &Db, label: &str) {
    sync_full_snapshot_traced(db, label, None).await;
}

async fn sync_full_snapshot_traced(db: &Db, label: &str, trace: Option<&BootstrapTrace>) {
    db.cloudsync_network_reset_sync_version()
        .await
        .unwrap_or_else(|error| panic!("{label} snapshot reset failed: {error}"));
    if let Some(trace) = trace {
        trace.observe_snapshot_reset();
    }
    sync_ok_traced(db, label, trace).await;
    sync_ok_traced(db, &format!("{label} retry"), trace).await;
}

async fn assert_pending_change(db: &Db, operation: &str) {
    wait_for_unsent_changes(db, true, operation).await;
}

async fn wait_for_unsent_changes(db: &Db, expected: bool, operation: &str) {
    tokio::time::timeout(REPLICA_VISIBILITY_TIMEOUT, async {
        loop {
            if db.cloudsync_network_has_unsent_changes().await.unwrap() == expected {
                break;
            }

            tokio::time::sleep(REPLICA_VISIBILITY_POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{operation} did not report has_unsent_changes={expected} within {} seconds",
            REPLICA_VISIBILITY_TIMEOUT.as_secs()
        )
    });
}

struct EncryptedNote {
    session_id: String,
    document_id: String,
    title: String,
    body: String,
    record_ids: Vec<String>,
}

async fn insert_encrypted_note(
    db: &Db,
    workspace_id: &str,
    keys: &HashMap<String, WorkspaceKeyring>,
    marker: u128,
) -> EncryptedNote {
    let note = EncryptedNote {
        session_id: format!("cloudsync-e2ee-session-{marker}"),
        document_id: format!("cloudsync-e2ee-document-{marker}"),
        title: format!("Encrypted note {marker}"),
        body: format!(
            r#"{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"private note {marker}"}}]}}]}}"#
        ),
        record_ids: Vec::new(),
    };

    let mut transaction = db.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, owner_user_id, title) VALUES (?, ?, ?, ?)",
    )
    .bind(&note.session_id)
    .bind(workspace_id)
    .bind(workspace_id)
    .bind(&note.title)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO session_documents (id, workspace_id, session_id, title, body) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&note.document_id)
    .bind(workspace_id)
    .bind(&note.session_id)
    .bind(&note.title)
    .bind(&note.body)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let stats = encrypt_e2ee_replica_changes(db.pool(), keys).await.unwrap();
    assert!(stats.encrypted_fields > 0);
    let records: Vec<(String, String)> =
        sqlx::query_as("SELECT id, payload FROM e2ee_records WHERE workspace_id = ?")
            .bind(workspace_id)
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(!records.is_empty());
    assert!(records.iter().all(|(_, payload)| {
        !payload.contains(&note.session_id)
            && !payload.contains(&note.document_id)
            && !payload.contains(&note.title)
            && !payload.contains(&note.body)
            && !payload.contains(&marker.to_string())
    }));

    EncryptedNote {
        record_ids: records.into_iter().map(|(id, _)| id).collect(),
        ..note
    }
}

async fn cleanup_encrypted_records(db: &Db, record_ids: &[String], label: &str) {
    let mut transaction = db.pool().begin().await.unwrap();
    for id in record_ids {
        sqlx::query("DELETE FROM e2ee_records WHERE id = ?")
            .bind(id)
            .execute(&mut *transaction)
            .await
            .unwrap();
    }
    transaction.commit().await.unwrap();
    sync_ok(db, label).await;
}

async fn cleanup_verification_workspace(token: &str, workspace_id: &str, label: &str) {
    let db = setup_db(token, workspace_id).await;
    sync_full_snapshot(&db, &format!("{label} cleanup snapshot")).await;
    let deleted = sqlx::query("DELETE FROM e2ee_records WHERE workspace_id = ?")
        .bind(workspace_id)
        .execute(db.pool())
        .await
        .unwrap();
    if deleted.rows_affected() > 0 {
        sync_ok(&db, &format!("{label} cleanup delete")).await;
    }
    stop_db(&db, label).await;
}

async fn wait_for_e2ee_record(
    db: &Db,
    record_id: &str,
    expected_workspace_id: &str,
    expected_payload: &str,
    operation: &str,
) -> Option<(String, String)> {
    let trace = BootstrapTrace::start();
    let record = tokio::time::timeout(FRESH_SITE_BOOTSTRAP_TIMEOUT, async {
        loop {
            sync_full_snapshot_traced(db, operation, Some(&trace)).await;
            let record = local_e2ee_record(db, record_id).await;
            if record.as_ref().is_some_and(|(workspace_id, payload)| {
                workspace_id == expected_workspace_id && payload == expected_payload
            }) {
                return record;
            }

            tokio::time::sleep(REPLICA_VISIBILITY_POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or(None);
    record_fresh_site_latency(operation, &trace, record.is_some());
    record
}

async fn local_e2ee_record(db: &Db, record_id: &str) -> Option<(String, String)> {
    sqlx::query_as("SELECT workspace_id, payload FROM e2ee_records WHERE id = ?")
        .bind(record_id)
        .fetch_optional(db.pool())
        .await
        .unwrap()
}

async fn reauthenticate_as_stale_record_client(
    db: &Db,
    attacker_token: &str,
    owner_workspace_id: &str,
    record_id: &str,
    expected_payload: &str,
    operation: &str,
) {
    assert_eq!(
        local_e2ee_record(db, record_id).await,
        Some((owner_workspace_id.to_owned(), expected_payload.to_owned())),
        "{operation} client does not hold the expected encrypted record"
    );
    wait_for_unsent_changes(db, false, &format!("{operation} owner state")).await;

    db.cloudsync_network_set_token(attacker_token)
        .await
        .unwrap_or_else(|error| panic!("{operation} attacker reauthentication failed: {error}"));
    wait_for_unsent_changes(db, false, &format!("{operation} reauthentication")).await;
}

fn is_rls_policy_denial(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    let mentions_rls = message.contains("row-level security")
        || message.contains("row level security")
        || message
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|part| part == "rls");
    let mentions_denial = [
        "denied",
        "deny",
        "rejected",
        "forbidden",
        "violation",
        "failed",
        "failure",
        "not allowed",
        "not authorized",
    ]
    .iter()
    .any(|needle| message.contains(needle));

    mentions_rls && mentions_denial
}

async fn expect_policy_sync_completed_or_denied(db: &Db, operation: &str) -> Result<(), String> {
    let mut steps = 0;
    let outcome = loop {
        let outcome = tokio::time::timeout(POLICY_SYNC_TIMEOUT, db.cloudsync_trigger_sync())
            .await
            .unwrap_or_else(|_| panic!("{operation} foreign-write sync timed out"));
        steps += 1;
        let in_progress = outcome
            .as_ref()
            .is_ok_and(|result| sync_step_state(result) == SyncStepState::InProgress);
        if !in_progress || steps == SYNC_PROGRESS_STEPS {
            break outcome;
        }
        tokio::time::sleep(SYNC_RETRY_INTERVAL).await;
    };
    let status = db.cloudsync_status().await.unwrap();
    policy_sync_outcome(
        operation,
        steps,
        outcome.map_err(|error| error.to_string()),
        status.last_error.as_deref(),
    )
}

fn policy_sync_outcome(
    operation: &str,
    steps: usize,
    outcome: Result<CloudsyncNetworkResult, String>,
    runtime_error: Option<&str>,
) -> Result<(), String> {
    let mut denied = runtime_error.is_some_and(is_rls_policy_denial);
    let mut evidence = vec![format!("bounded sync steps: {steps}")];
    let mut clean_send = false;
    let mut clean_receive = true;
    match outcome {
        Ok(result) => {
            if let Some(send) = result.send {
                clean_send =
                    send.status.eq_ignore_ascii_case("synced") && send.last_failure.is_none();
                evidence.push(format!("send settled: {clean_send}"));
                if let Some(failure) = &send.last_failure {
                    denied |= is_rls_policy_denial(&failure.to_string());
                    evidence.push("send failure present".to_string());
                }
            }
            if let Some(receive) = result.receive {
                if let Some(error) = &receive.error {
                    denied |= is_rls_policy_denial(error);
                    clean_receive = false;
                    evidence.push("receive error present".to_string());
                }
                if let Some(failure) = &receive.last_failure {
                    denied |= is_rls_policy_denial(&failure.to_string());
                    clean_receive = false;
                    evidence.push("receive failure present".to_string());
                }
            }
        }
        Err(error) => {
            denied |= is_rls_policy_denial(&error);
            evidence.push("transport error present".to_string());
        }
    }
    let runtime_clean = runtime_error.is_none();
    if !runtime_clean {
        evidence.push("runtime error present".to_string());
    }

    if denied || (clean_send && clean_receive && runtime_clean) {
        Ok(())
    } else {
        Err(format!(
            "{operation} neither completed a clean policy send nor returned an RLS denial; sync evidence: {}",
            evidence.join(" | ")
        ))
    }
}

#[test]
fn rls_policy_denial_matcher_rejects_generic_failures() {
    assert!(is_rls_policy_denial(
        "RLS policy denied INSERT on e2ee_records"
    ));
    assert!(is_rls_policy_denial(
        "row-level security policy check failed"
    ));
    assert!(!is_rls_policy_denial(
        "401 database_auth_failed: database credentials were rejected: Invalid APIKEY"
    ));
    assert!(!is_rls_policy_denial("connection timed out"));
    assert!(!is_rls_policy_denial("access token expired"));
    assert!(!is_rls_policy_denial("network retry policy failed"));
}

#[test]
fn cloudsync_enables_only_the_encrypted_replica() {
    let enabled_tables: Vec<&str> = cloudsync_table_registry()
        .iter()
        .filter(|table| table.enabled)
        .map(|table| table.table_name.as_str())
        .collect();

    assert_eq!(enabled_tables, ["e2ee_records"]);
}

#[tokio::test]
#[ignore = "external E2EE verification only; requires ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID, ANARLOG_CLOUDSYNC_WORKSPACE_A, ANARLOG_CLOUDSYNC_TOKEN_A, and ANARLOG_CLOUDSYNC_RECOVERY_KEY_A"]
async fn same_personal_workspace_syncs_and_decrypts_a_real_note() {
    let workspace_id = std::env::var("ANARLOG_CLOUDSYNC_WORKSPACE_A")
        .expect("ANARLOG_CLOUDSYNC_WORKSPACE_A must be set");
    let token =
        std::env::var("ANARLOG_CLOUDSYNC_TOKEN_A").expect("ANARLOG_CLOUDSYNC_TOKEN_A must be set");
    let keys = workspace_keys(&workspace_id, "ANARLOG_CLOUDSYNC_RECOVERY_KEY_A");
    let marker = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    let db_a = setup_db(&token, &workspace_id).await;
    let note = insert_encrypted_note(&db_a, &workspace_id, &keys, marker).await;
    sync_ok(&db_a, "first personal client upload").await;

    let db_b = setup_db(&token, &workspace_id).await;
    db_b.cloudsync_network_reset_sync_version()
        .await
        .expect("second personal client snapshot reset failed");
    let download_trace = BootstrapTrace::start();
    let downloaded = tokio::time::timeout(FRESH_SITE_BOOTSTRAP_TIMEOUT, async {
        let mut attempt = 1;
        loop {
            sync_ok_traced(
                &db_b,
                &format!("second personal client download attempt {attempt}"),
                Some(&download_trace),
            )
            .await;
            let stats = apply_e2ee_replica_changes(db_b.pool(), &keys)
                .await
                .expect("second personal client could not apply encrypted replica changes");
            if stats.applied_fields > 0 {
                break;
            }

            attempt += 1;
            tokio::time::sleep(REPLICA_VISIBILITY_POLL_INTERVAL).await;
        }
    })
    .await;
    record_fresh_site_latency(
        "second personal client download",
        &download_trace,
        downloaded.is_ok(),
    );
    downloaded.unwrap_or_else(|_| {
        panic!(
            "second personal client did not receive encrypted fields within {} seconds",
            FRESH_SITE_BOOTSTRAP_TIMEOUT.as_secs()
        )
    });

    let downloaded_title: Option<String> =
        sqlx::query_scalar("SELECT title FROM sessions WHERE id = ? AND workspace_id = ?")
            .bind(&note.session_id)
            .bind(&workspace_id)
            .fetch_optional(db_b.pool())
            .await
            .unwrap();
    let downloaded_body: Option<String> = sqlx::query_scalar(
        "SELECT body FROM session_documents WHERE id = ? AND session_id = ? AND workspace_id = ?",
    )
    .bind(&note.document_id)
    .bind(&note.session_id)
    .bind(&workspace_id)
    .fetch_optional(db_b.pool())
    .await
    .unwrap();

    cleanup_encrypted_records(&db_a, &note.record_ids, "personal note cleanup").await;
    stop_db(&db_a, "first personal client").await;
    stop_db(&db_b, "second personal client").await;

    assert_eq!(downloaded_title.as_deref(), Some(note.title.as_str()));
    assert_eq!(downloaded_body.as_deref(), Some(note.body.as_str()));
}

#[tokio::test]
#[ignore = "external E2EE policy verification only; requires ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID, ANARLOG_CLOUDSYNC_WORKSPACE_A/B, ANARLOG_CLOUDSYNC_TOKEN_A/B, and ANARLOG_CLOUDSYNC_RECOVERY_KEY_B"]
async fn personal_workspace_tokens_block_foreign_encrypted_writes() {
    let workspace_a = std::env::var("ANARLOG_CLOUDSYNC_WORKSPACE_A")
        .expect("ANARLOG_CLOUDSYNC_WORKSPACE_A must be set");
    let workspace_b = std::env::var("ANARLOG_CLOUDSYNC_WORKSPACE_B")
        .expect("ANARLOG_CLOUDSYNC_WORKSPACE_B must be set");
    assert_ne!(workspace_a, workspace_b);
    let token_a =
        std::env::var("ANARLOG_CLOUDSYNC_TOKEN_A").expect("ANARLOG_CLOUDSYNC_TOKEN_A must be set");
    let token_b =
        std::env::var("ANARLOG_CLOUDSYNC_TOKEN_B").expect("ANARLOG_CLOUDSYNC_TOKEN_B must be set");
    let keys_b = workspace_keys(&workspace_b, "ANARLOG_CLOUDSYNC_RECOVERY_KEY_B");
    let marker = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    let owner = setup_db(&token_b, &workspace_b).await;
    let note = insert_encrypted_note(&owner, &workspace_b, &keys_b, marker).await;
    let owner_record_id =
        keys_b[&workspace_b].blind_field_id("sessions", &note.session_id, "title");
    let initial_owner_payload: String =
        sqlx::query_scalar("SELECT payload FROM e2ee_records WHERE id = ?")
            .bind(&owner_record_id)
            .fetch_one(owner.pool())
            .await
            .unwrap();
    sync_ok(&owner, "workspace B initial encrypted note upload").await;

    let updated_title = format!("Updated encrypted note {marker}");
    sqlx::query("UPDATE sessions SET title = ? WHERE id = ?")
        .bind(&updated_title)
        .bind(&note.session_id)
        .execute(owner.pool())
        .await
        .unwrap();
    let update_stats = encrypt_e2ee_replica_changes(owner.pool(), &keys_b)
        .await
        .unwrap();
    assert!(update_stats.encrypted_fields > 0);
    let owner_payload: String = sqlx::query_scalar("SELECT payload FROM e2ee_records WHERE id = ?")
        .bind(&owner_record_id)
        .fetch_one(owner.pool())
        .await
        .unwrap();
    assert_ne!(owner_payload, initial_owner_payload);
    sync_ok(&owner, "workspace B encrypted note update").await;

    let owner_round_trip = setup_db(&token_b, &workspace_b).await;
    let round_trip_trace = BootstrapTrace::start();
    let round_trip_title = tokio::time::timeout(FRESH_SITE_BOOTSTRAP_TIMEOUT, async {
        loop {
            sync_full_snapshot_traced(
                &owner_round_trip,
                "workspace B update round trip",
                Some(&round_trip_trace),
            )
            .await;
            apply_e2ee_replica_changes(owner_round_trip.pool(), &keys_b)
                .await
                .unwrap();
            let round_trip_title: Option<String> =
                sqlx::query_scalar("SELECT title FROM sessions WHERE id = ? AND workspace_id = ?")
                    .bind(&note.session_id)
                    .bind(&workspace_b)
                    .fetch_optional(owner_round_trip.pool())
                    .await
                    .unwrap();
            if round_trip_title.as_deref() == Some(updated_title.as_str()) {
                return round_trip_title;
            }

            tokio::time::sleep(REPLICA_VISIBILITY_POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or(None);
    record_fresh_site_latency(
        "workspace B update round trip",
        &round_trip_trace,
        round_trip_title.is_some(),
    );

    let insert_attacker = setup_policy_db(&token_a, &workspace_a).await;
    sync_full_snapshot(&insert_attacker, "workspace A foreign read check").await;
    let foreign_read_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM e2ee_records WHERE id = ?")
            .bind(&owner_record_id)
            .fetch_one(insert_attacker.pool())
            .await
            .unwrap();
    let foreign_insert_id = format!("cloudsync-e2ee-foreign-insert-{marker}");
    sqlx::query("INSERT INTO e2ee_records (id, workspace_id, payload) VALUES (?, ?, ?)")
        .bind(&foreign_insert_id)
        .bind(&workspace_b)
        .bind(format!("blocked-insert-{marker}"))
        .execute(insert_attacker.pool())
        .await
        .unwrap();
    assert_pending_change(&insert_attacker, "foreign INSERT").await;
    let insert_result =
        expect_policy_sync_completed_or_denied(&insert_attacker, "workspace A foreign INSERT")
            .await;
    stop_db(&insert_attacker, "foreign INSERT attacker").await;

    let reassignment_attacker = setup_policy_db(&token_a, &workspace_a).await;
    let reassignment_id = format!("cloudsync-e2ee-workspace-reassignment-{marker}");
    let reassignment_payload = format!("workspace-a-owned-{marker}");
    sqlx::query("INSERT INTO e2ee_records (id, workspace_id, payload) VALUES (?, ?, ?)")
        .bind(&reassignment_id)
        .bind(&workspace_a)
        .bind(&reassignment_payload)
        .execute(reassignment_attacker.pool())
        .await
        .unwrap();
    sync_ok(
        &reassignment_attacker,
        "workspace A reassignment fixture upload",
    )
    .await;
    let reassigned = sqlx::query("UPDATE e2ee_records SET workspace_id = ? WHERE id = ?")
        .bind(&workspace_b)
        .bind(&reassignment_id)
        .execute(reassignment_attacker.pool())
        .await
        .unwrap();
    assert_eq!(reassigned.rows_affected(), 1);
    assert_pending_change(&reassignment_attacker, "foreign workspace reassignment").await;
    let reassignment_result = expect_policy_sync_completed_or_denied(
        &reassignment_attacker,
        "workspace A foreign workspace reassignment",
    )
    .await;
    stop_db(&reassignment_attacker, "workspace reassignment attacker").await;

    let update_attacker = &owner_round_trip;
    reauthenticate_as_stale_record_client(
        update_attacker,
        &token_a,
        &workspace_b,
        &owner_record_id,
        &owner_payload,
        "foreign UPDATE",
    )
    .await;
    let updated = sqlx::query("UPDATE e2ee_records SET payload = ? WHERE id = ?")
        .bind(format!("blocked-update-{marker}"))
        .bind(&owner_record_id)
        .execute(update_attacker.pool())
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    assert_pending_change(update_attacker, "foreign payload UPDATE").await;
    let update_result =
        expect_policy_sync_completed_or_denied(update_attacker, "workspace A foreign UPDATE").await;
    stop_db(update_attacker, "foreign UPDATE attacker").await;

    let delete_attacker = &owner;
    reauthenticate_as_stale_record_client(
        delete_attacker,
        &token_a,
        &workspace_b,
        &owner_record_id,
        &owner_payload,
        "foreign DELETE",
    )
    .await;
    let deleted = sqlx::query("DELETE FROM e2ee_records WHERE id = ?")
        .bind(&owner_record_id)
        .execute(delete_attacker.pool())
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    assert_pending_change(delete_attacker, "foreign DELETE").await;
    let delete_result =
        expect_policy_sync_completed_or_denied(delete_attacker, "workspace A foreign DELETE").await;
    stop_db(delete_attacker, "foreign DELETE attacker").await;

    let verifier = setup_db(&token_b, &workspace_b).await;
    let workspace_a_verifier = setup_db(&token_a, &workspace_a).await;
    let (verified_record, reassignment_owner_row) = tokio::join!(
        wait_for_e2ee_record(
            &verifier,
            &owner_record_id,
            &workspace_b,
            &owner_payload,
            "workspace B policy verification",
        ),
        wait_for_e2ee_record(
            &workspace_a_verifier,
            &reassignment_id,
            &workspace_a,
            &reassignment_payload,
            "workspace A reassignment verification",
        ),
    );
    let foreign_insert_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM e2ee_records WHERE id = ?")
            .bind(&foreign_insert_id)
            .fetch_one(verifier.pool())
            .await
            .unwrap();
    let reassigned_foreign_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM e2ee_records WHERE id = ?")
            .bind(&reassignment_id)
            .fetch_one(verifier.pool())
            .await
            .unwrap();
    let mut leaked_record_ids = Vec::new();
    if foreign_insert_count != 0 {
        leaked_record_ids.push(foreign_insert_id.clone());
    }
    if reassigned_foreign_count != 0 {
        leaked_record_ids.push(reassignment_id.clone());
    }
    if !leaked_record_ids.is_empty() {
        cleanup_encrypted_records(&verifier, &leaked_record_ids, "leaked foreign row cleanup")
            .await;
    }

    cleanup_encrypted_records(
        &workspace_a_verifier,
        std::slice::from_ref(&reassignment_id),
        "workspace A reassignment fixture cleanup",
    )
    .await;

    cleanup_encrypted_records(
        &verifier,
        &note.record_ids,
        "workspace B encrypted record cleanup",
    )
    .await;
    stop_db(&verifier, "workspace B verifier").await;
    stop_db(&workspace_a_verifier, "workspace A verifier").await;

    assert_eq!(foreign_read_count, 0, "workspace A read workspace B");
    assert_eq!(round_trip_title.as_deref(), Some(updated_title.as_str()));
    assert!(
        insert_result.is_ok(),
        "foreign INSERT returned an unexpected sync result: {:?}",
        insert_result.err()
    );
    assert!(
        update_result.is_ok(),
        "foreign UPDATE returned an unexpected sync result: {:?}",
        update_result.err()
    );
    assert!(
        delete_result.is_ok(),
        "foreign DELETE returned an unexpected sync result: {:?}",
        delete_result.err()
    );
    assert!(
        reassignment_result.is_ok(),
        "foreign workspace reassignment returned an unexpected sync result: {:?}",
        reassignment_result.err()
    );
    assert_eq!(
        verified_record,
        Some((workspace_b, owner_payload)),
        "workspace A updated or deleted workspace B's encrypted record"
    );
    assert_eq!(
        foreign_insert_count, 0,
        "workspace A inserted an encrypted record into workspace B"
    );
    assert_eq!(
        reassigned_foreign_count, 0,
        "workspace A reassigned its encrypted record into workspace B"
    );
    assert_eq!(
        reassignment_owner_row,
        Some((workspace_a, reassignment_payload)),
        "workspace A's encrypted record did not remain in workspace A"
    );
}

#[tokio::test]
#[ignore = "deployment cleanup only; requires ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID, ANARLOG_CLOUDSYNC_WORKSPACE_A/B with deploy-e2ee-a-/deploy-e2ee-b- prefixes, and ANARLOG_CLOUDSYNC_TOKEN_A/B"]
async fn cleanup_e2ee_verification_workspaces() {
    let workspace_a = std::env::var("ANARLOG_CLOUDSYNC_WORKSPACE_A")
        .expect("ANARLOG_CLOUDSYNC_WORKSPACE_A must be set");
    let workspace_b = std::env::var("ANARLOG_CLOUDSYNC_WORKSPACE_B")
        .expect("ANARLOG_CLOUDSYNC_WORKSPACE_B must be set");
    assert!(
        workspace_a.starts_with("deploy-e2ee-a-"),
        "cleanup is restricted to deploy-e2ee-a-* workspaces"
    );
    assert!(
        workspace_b.starts_with("deploy-e2ee-b-"),
        "cleanup is restricted to deploy-e2ee-b-* workspaces"
    );
    let token_a =
        std::env::var("ANARLOG_CLOUDSYNC_TOKEN_A").expect("ANARLOG_CLOUDSYNC_TOKEN_A must be set");
    let token_b =
        std::env::var("ANARLOG_CLOUDSYNC_TOKEN_B").expect("ANARLOG_CLOUDSYNC_TOKEN_B must be set");

    let cleanup_a = tokio::spawn(async move {
        cleanup_verification_workspace(&token_a, &workspace_a, "workspace A verification").await;
    })
    .await;
    let cleanup_b = tokio::spawn(async move {
        cleanup_verification_workspace(&token_b, &workspace_b, "workspace B verification").await;
    })
    .await;
    let failures = [
        cleanup_a.err().map(|error| format!("workspace A: {error}")),
        cleanup_b.err().map(|error| format!("workspace B: {error}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    assert!(
        failures.is_empty(),
        "verification workspace cleanup failed: {}",
        failures.join("; ")
    );
}

fn upload_step(
    status: &str,
    server_version: i64,
    last_failure: Option<serde_json::Value>,
) -> CloudsyncNetworkResult {
    CloudsyncNetworkResult {
        send: Some(anlg_cloudsync::NetworkSendResult {
            status: status.to_string(),
            local_version: 2,
            server_version,
            chunks: 1,
            bytes: 1024,
            last_failure,
        }),
        receive: Some(anlg_cloudsync::NetworkReceiveResult {
            rows: 0,
            tables: Vec::new(),
            chunks: 0,
            bytes: 0,
            complete: true,
            error: None,
            last_failure: None,
        }),
    }
}

#[test]
fn sync_diagnostics_do_not_expose_server_text() {
    let secret = "private-server-content";
    let failure = serde_json::json!({"code": secret, "stage": secret, "retryable": secret});
    let mut result = upload_step(secret, 0, Some(failure.clone()));
    let receive = result.receive.as_mut().unwrap();
    receive.error = Some(secret.to_string());
    receive.last_failure = Some(failure);
    let diagnostic = describe_sync_step(&result);
    assert!(!diagnostic.contains(secret));
    assert!(diagnostic.contains("last_failure=present"));
}

async fn scripted_sync_outcome(steps: Vec<CloudsyncNetworkResult>) -> Result<(), String> {
    let steps = Arc::new(Mutex::new(VecDeque::from(steps)));
    tokio::spawn(async move {
        drive_sync_until_settled("scripted upload", Duration::ZERO, None, || {
            let mut steps = steps.lock().unwrap();
            let next = if steps.len() > 1 {
                steps.pop_front()
            } else {
                steps.front().cloned()
            };
            async move { Ok(next.unwrap()) }
        })
        .await;
    })
    .await
    .map_err(|error| {
        let panic = error.into_panic();
        panic.downcast_ref::<String>().cloned().unwrap_or_default()
    })
}

#[tokio::test]
async fn bounded_out_of_sync_upload_continues_until_synced_or_fails_with_diagnostics() {
    let outcome = scripted_sync_outcome(vec![
        upload_step("out-of-sync", 0, None),
        upload_step("synced", 2, None),
    ])
    .await;
    assert_eq!(outcome, Ok(()));

    let message = scripted_sync_outcome(vec![upload_step("out-of-sync", 0, None)])
        .await
        .unwrap_err();
    assert!(message.contains("did not settle after"), "{message}");
    assert!(
        message.contains("status=unknown local_version=2 server_version=0"),
        "{message}"
    );

    let failure = serde_json::json!({
        "code": "internal_error",
        "stage": "apply_payload",
        "retryable": true,
        "message": "server detail",
    });
    let message = scripted_sync_outcome(vec![upload_step("out-of-sync", 0, Some(failure))])
        .await
        .unwrap_err();
    assert!(message.contains("reported a sync failure"), "{message}");
    assert!(
        message.contains("last_failure=present retryable=Some(true)"),
        "{message}"
    );
    assert!(!message.contains("server detail"), "{message}");
}

#[test]
fn policy_diagnostics_redact_runtime_errors_without_losing_denial_classification() {
    let secret = "private server contents";
    let message =
        policy_sync_outcome("policy", 1, Err(secret.to_string()), Some(secret)).unwrap_err();
    assert!(!message.contains(secret));
    assert!(message.contains("runtime error present"));
    assert!(
        policy_sync_outcome(
            "policy",
            1,
            Err(secret.to_string()),
            Some("RLS policy denied: private server contents")
        )
        .is_ok()
    );
}
