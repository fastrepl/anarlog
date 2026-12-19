#![deny(unsafe_code)]

#[cfg(target_os = "android")]
mod android;
mod attachment;
mod db;
mod error;
mod listener;
mod live_transcription;
mod note_home;
mod transcript;
mod transcription;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use error::{
    BridgeError, cloudsync_error, cloudsync_runtime_error, execute_error, parse_params_json,
    reactive_error, serialization_error,
};
use listener::{ListenerDelivery, ListenerSink, QueryEventListener};

uniffi::setup_scaffolding!();

fn block_on<F: Future>(runtime: &tokio::runtime::Runtime, future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| runtime.handle().block_on(future))
        }
        _ => runtime.handle().block_on(future),
    }
}

struct BridgeState {
    db: Arc<anlg_db_core::Db>,
    executor: anlg_db_execute::DbExecutor,
    live_query_runtime: Arc<anlg_db_reactive::LiveQueryRuntime<ListenerSink>>,
    listener_delivery: ListenerDelivery,
    runtime: Arc<tokio::runtime::Runtime>,
    subscriptions: HashMap<String, ListenerSink>,
    e2ee_sync_hook: Arc<anlg_db_sync::E2eeSyncHook>,
    replica_sync: anlg_db_sync::ReplicaSyncTask,
    witness_watch: anlg_db_sync::WitnessWatchTask,
    attachment_storage: Option<attachment::AttachmentStorage>,
}

#[derive(uniffi::Object)]
pub struct MobileDbBridge {
    state: Mutex<Option<BridgeState>>,
}

#[uniffi::export]
impl MobileDbBridge {
    #[uniffi::constructor]
    pub fn open(db_path: String, cloudsync_open_mode: Option<String>) -> Result<Self, BridgeError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| BridgeError::OpenFailed {
                reason: error.to_string(),
            })?;
        let runtime = Arc::new(runtime);
        let path = std::path::PathBuf::from(db_path);
        let cloudsync_enabled = cloudsync_open_mode.as_deref() == Some("enabled");
        let db =
            block_on(&runtime, db::open_app_db(&path, cloudsync_enabled)).map_err(|error| {
                BridgeError::OpenFailed {
                    reason: error.to_string(),
                }
            })?;
        let db = std::sync::Arc::new(db);
        let listener_delivery =
            ListenerDelivery::spawn().map_err(|error| BridgeError::OpenFailed {
                reason: error.to_string(),
            })?;
        let e2ee_sync_hook = Arc::new(anlg_db_sync::E2eeSyncHook::default());
        db.set_cloudsync_sync_hook(e2ee_sync_hook.clone());
        let executor = anlg_db_execute::DbExecutor::new(std::sync::Arc::clone(&db));
        let (live_query_runtime, replica_sync, witness_watch) = {
            let _guard = runtime.enter();
            (
                Arc::new(anlg_db_reactive::LiveQueryRuntime::new(Arc::clone(&db))),
                anlg_db_sync::spawn_replica_sync(Arc::clone(&db), Arc::clone(&e2ee_sync_hook)),
                anlg_db_sync::spawn_witness_watch(Arc::clone(&db), Arc::clone(&e2ee_sync_hook)),
            )
        };

        Ok(Self {
            state: Mutex::new(Some(BridgeState {
                db,
                executor,
                live_query_runtime,
                listener_delivery,
                runtime,
                subscriptions: HashMap::new(),
                e2ee_sync_hook,
                replica_sync,
                witness_watch,
                attachment_storage: None,
            })),
        })
    }

    pub fn execute(&self, sql: String, params_json: String) -> Result<String, BridgeError> {
        let params = parse_params_json(&params_json)?;
        let (runtime, executor) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), state.executor.clone())))?;
        let rows = block_on(&runtime, executor.execute(sql, params)).map_err(execute_error)?;
        serde_json::to_string(&rows).map_err(serialization_error)
    }

    pub fn execute_proxy(
        &self,
        sql: String,
        params_json: String,
        method: String,
    ) -> Result<String, BridgeError> {
        let params = parse_params_json(&params_json)?;
        let method = method
            .parse::<anlg_db_execute::ProxyQueryMethod>()
            .map_err(execute_error)?;
        let (runtime, executor) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), state.executor.clone())))?;
        let rows = block_on(&runtime, executor.execute_proxy(sql, params, method))
            .map_err(execute_error)?;
        serde_json::to_string(&rows).map_err(serialization_error)
    }

    pub fn execute_transaction(&self, statements_json: String) -> Result<String, BridgeError> {
        let statements: Vec<anlg_db_execute::TransactionStatement> =
            serde_json::from_str(&statements_json).map_err(|error| {
                BridgeError::InvalidTransactionStatementsJson {
                    reason: error.to_string(),
                }
            })?;
        let (runtime, executor) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), state.executor.clone())))?;
        let rows_affected =
            block_on(&runtime, executor.execute_transaction(statements)).map_err(execute_error)?;
        serde_json::to_string(&rows_affected).map_err(serialization_error)
    }

    pub fn configure_attachment_storage(
        &self,
        documents_path: String,
        cache_path: String,
    ) -> Result<(), BridgeError> {
        let storage = attachment::AttachmentStorage::new(documents_path, cache_path)?;
        self.with_state(|state| {
            state.attachment_storage = Some(storage);
            Ok(())
        })
    }

    pub async fn restore_attachment(&self, request_json: String) -> Result<String, BridgeError> {
        let (runtime, db, e2ee_sync_hook, storage) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                Arc::clone(&state.e2ee_sync_hook),
                state.attachment_storage.clone().ok_or_else(|| {
                    error::attachment_error("attachment storage is not configured")
                })?,
            ))
        })?;
        let operation = attachment::TransferOperation::new();
        let handle = runtime.spawn(attachment::restore_attachment(
            db,
            e2ee_sync_hook,
            storage,
            request_json,
            operation.clone(),
        ));
        let result = CancellableRuntimeTask {
            handle: Box::pin(handle),
            operation,
        }
        .await;
        result.map_err(error::attachment_error)?
    }

    pub async fn describe_attachment_upload(
        &self,
        job_id: String,
        attempt_count: u32,
    ) -> Result<String, BridgeError> {
        let (runtime, db, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        let operation = attachment::TransferOperation::new();
        let handle = runtime.spawn(attachment::describe_upload(
            db,
            e2ee_sync_hook,
            job_id,
            attempt_count,
            operation.clone(),
        ));
        CancellableRuntimeTask {
            handle: Box::pin(handle),
            operation,
        }
        .await
        .map_err(error::attachment_error)?
    }

    pub async fn prepare_attachment_upload(
        &self,
        job_id: String,
        attempt_count: u32,
        object_id: String,
        object_key: String,
    ) -> Result<String, BridgeError> {
        let (runtime, db, e2ee_sync_hook, storage) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                Arc::clone(&state.e2ee_sync_hook),
                state.attachment_storage.clone().ok_or_else(|| {
                    error::attachment_error("attachment storage is not configured")
                })?,
            ))
        })?;
        let operation = attachment::TransferOperation::new();
        let handle = runtime.spawn(attachment::prepare_upload(
            db,
            e2ee_sync_hook,
            storage,
            attachment::PrepareUploadRequest {
                job_id,
                attempt_count,
                object_id,
                object_key,
            },
            operation.clone(),
        ));
        CancellableRuntimeTask {
            handle: Box::pin(handle),
            operation,
        }
        .await
        .map_err(error::attachment_error)?
    }

    pub async fn read_attachment_upload_range(
        &self,
        job_id: String,
        attempt_count: u32,
        cache_id: String,
        start: u32,
        end: u32,
    ) -> Result<Vec<u8>, BridgeError> {
        let (runtime, db, storage) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                state.attachment_storage.clone().ok_or_else(|| {
                    error::attachment_error("attachment storage is not configured")
                })?,
            ))
        })?;
        let operation = attachment::TransferOperation::new();
        let handle = runtime.spawn(attachment::read_upload_range(
            db,
            storage,
            attachment::UploadRangeRequest {
                job_id,
                attempt_count,
                cache_id,
                start,
                end,
            },
            operation.clone(),
        ));
        CancellableRuntimeTask {
            handle: Box::pin(handle),
            operation,
        }
        .await
        .map_err(error::attachment_error)?
    }

    pub async fn cleanup_attachment_upload_cache(
        &self,
        job_id: String,
        attempt_count: u32,
        cache_id: String,
    ) -> Result<bool, BridgeError> {
        let (runtime, db, storage) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                state.attachment_storage.clone().ok_or_else(|| {
                    error::attachment_error("attachment storage is not configured")
                })?,
            ))
        })?;
        let operation = attachment::TransferOperation::new();
        let handle = runtime.spawn(attachment::cleanup_upload_cache(
            db,
            storage,
            job_id,
            attempt_count,
            cache_id,
            operation.clone(),
        ));
        CancellableRuntimeTask {
            handle: Box::pin(handle),
            operation,
        }
        .await
        .map_err(error::attachment_error)?
    }

    pub fn subscribe(
        &self,
        sql: String,
        params_json: String,
        listener: Arc<dyn QueryEventListener>,
    ) -> Result<String, BridgeError> {
        let params = parse_params_json(&params_json)?;
        let sql_for_log = sql.clone();
        let (runtime, live_query_runtime, sink) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
                state.listener_delivery.sink(listener),
            ))
        })?;
        let registration = block_on(
            &runtime,
            live_query_runtime.subscribe(sql, params, sink.clone()),
        )
        .map_err(reactive_error)?;

        if let anlg_db_reactive::DependencyAnalysis::NonReactive { reason } = &registration.analysis
        {
            eprintln!(
                "[mobile-bridge] live query subscription is non-reactive for SQL {:?}: {}",
                sql_for_log, reason
            );
        }

        let subscription_id = registration.id.clone();
        if self
            .with_state(|state| {
                state
                    .subscriptions
                    .insert(subscription_id.clone(), sink.clone());
                Ok(())
            })
            .is_err()
        {
            sink.retire();
            let _ = block_on(&runtime, live_query_runtime.unsubscribe(&registration.id));
            return Err(BridgeError::Closed);
        }

        Ok(registration.id)
    }

    pub fn unsubscribe(&self, subscription_id: String) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            if let Some(sink) = state.subscriptions.remove(&subscription_id) {
                sink.retire();
            }
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(&runtime, live_query_runtime.unsubscribe(&subscription_id)).map_err(reactive_error)
    }

    pub fn cloudsync_version(&self) -> Result<String, BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(&runtime, live_query_runtime.db().cloudsync_version()).map_err(cloudsync_error)
    }

    pub fn cloudsync_init(
        &self,
        table_name: String,
        crdt_algo: Option<String>,
        init_flags: Option<i64>,
    ) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(
            &runtime,
            live_query_runtime
                .db()
                .cloudsync_init(&table_name, crdt_algo.as_deref(), init_flags),
        )
        .map_err(cloudsync_error)
    }

    pub fn cloudsync_network_init(&self, connection_string: String) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(
            &runtime,
            live_query_runtime
                .db()
                .cloudsync_network_init(&connection_string),
        )
        .map_err(cloudsync_error)
    }

    pub fn cloudsync_network_set_apikey(&self, api_key: String) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(
            &runtime,
            live_query_runtime
                .db()
                .cloudsync_network_set_apikey(&api_key),
        )
        .map_err(cloudsync_error)
    }

    pub fn cloudsync_network_set_token(&self, token: String) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(
            &runtime,
            live_query_runtime.db().cloudsync_network_set_token(&token),
        )
        .map_err(cloudsync_error)
    }

    pub fn cloudsync_network_sync(
        &self,
        wait_ms: Option<i64>,
        max_retries: Option<i64>,
    ) -> Result<String, BridgeError> {
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        let result = block_on(
            &runtime,
            live_query_runtime
                .db()
                .cloudsync_network_sync(wait_ms, max_retries),
        )
        .map_err(cloudsync_error)?;
        serde_json::to_string(&result).map_err(serialization_error)
    }

    pub fn configure_cloudsync(&self, config_json: String) -> Result<(), BridgeError> {
        let config: anlg_db_core::CloudsyncRuntimeConfig = serde_json::from_str(&config_json)
            .map_err(|error| BridgeError::InvalidCloudsyncConfigJson {
                reason: error.to_string(),
            })?;
        let (runtime, live_query_runtime) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
            ))
        })?;
        block_on(
            &runtime,
            live_query_runtime.db().cloudsync_configure(config),
        )
        .map_err(cloudsync_runtime_error)
    }

    pub fn generate_e2ee_recovery_key(&self) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let recovery_key = anlg_e2ee::RecoveryKey::generate().map_err(cloudsync_error)?;
        Ok(recovery_key.expose_code().to_string())
    }

    pub fn inspect_e2ee_recovery_key(
        &self,
        recovery_key_code: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let recovery_key =
            anlg_e2ee::RecoveryKey::parse(&recovery_key_code).map_err(cloudsync_error)?;
        let member_public_key = recovery_key
            .member_identity_key()
            .map_err(cloudsync_error)?
            .public_key();
        serde_json::to_string(&serde_json::json!({
            "keyId": recovery_key.key_id(),
            "memberPublicKey": member_public_key,
        }))
        .map_err(serialization_error)
    }

    pub fn generate_e2ee_device_enrollment_key(&self) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let key = anlg_e2ee::DeviceEnrollmentKey::generate().map_err(cloudsync_error)?;
        Ok(key.expose_code().to_string())
    }

    pub fn inspect_e2ee_device_enrollment_key(
        &self,
        key_code: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let key = anlg_e2ee::DeviceEnrollmentKey::parse(&key_code).map_err(cloudsync_error)?;
        Ok(key.public_key())
    }

    pub fn generate_e2ee_device_enrollment_approver(&self) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let approver = anlg_e2ee::DeviceEnrollmentApprover::generate().map_err(cloudsync_error)?;
        Ok(approver.expose_code().to_string())
    }

    pub fn inspect_e2ee_device_enrollment_approver(
        &self,
        approver_key_code: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let approver = anlg_e2ee::DeviceEnrollmentApprover::parse(&approver_key_code)
            .map_err(cloudsync_error)?;
        Ok(approver.public_key())
    }

    pub fn generate_e2ee_device_enrollment_nonce(&self) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let nonce = anlg_e2ee::DeviceEnrollmentNonce::generate().map_err(cloudsync_error)?;
        Ok(nonce.encode())
    }

    pub fn prepare_e2ee_device_enrollment(
        &self,
        key_code: String,
        nonce: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let key = anlg_e2ee::DeviceEnrollmentKey::parse(&key_code).map_err(cloudsync_error)?;
        let nonce = anlg_e2ee::DeviceEnrollmentNonce::parse(&nonce).map_err(cloudsync_error)?;
        serde_json::to_string(&serde_json::json!({
            "commitment": key.commitment(&nonce),
            "pickupToken": key.pickup_token(),
        }))
        .map_err(serialization_error)
    }

    pub fn derive_e2ee_device_enrollment_code(
        &self,
        account_user_id: String,
        request_id: String,
        public_key: String,
        commitment: String,
        approver_public_key: String,
        requester_nonce: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let account_user_id = uuid::Uuid::parse_str(account_user_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        let request_id = uuid::Uuid::parse_str(request_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        anlg_e2ee::device_enrollment_code(
            &account_user_id,
            &request_id,
            &public_key,
            &commitment,
            &approver_public_key,
            &requester_nonce,
        )
        .map_err(cloudsync_error)
    }

    pub fn seal_e2ee_device_enrollment(
        &self,
        account_user_id: String,
        request_id: String,
        approver_key_code: String,
        recovery_key_code: String,
        recipient_public_key: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let account_user_id = uuid::Uuid::parse_str(account_user_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        let request_id = uuid::Uuid::parse_str(request_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        let approver = anlg_e2ee::DeviceEnrollmentApprover::parse(&approver_key_code)
            .map_err(cloudsync_error)?;
        let recovery_key =
            anlg_e2ee::RecoveryKey::parse(&recovery_key_code).map_err(cloudsync_error)?;
        let package = approver
            .seal_recovery_key(
                &recovery_key,
                &recipient_public_key,
                &account_user_id,
                &request_id,
            )
            .map_err(cloudsync_error)?;
        serde_json::to_string(&package).map_err(serialization_error)
    }

    pub fn open_e2ee_device_enrollment(
        &self,
        account_user_id: String,
        request_id: String,
        key_code: String,
        approver_public_key: String,
        package_json: String,
    ) -> Result<String, BridgeError> {
        self.with_state(|_| Ok(()))?;
        let account_user_id = uuid::Uuid::parse_str(account_user_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        let request_id = uuid::Uuid::parse_str(request_id.trim())
            .map(|value| value.to_string())
            .map_err(cloudsync_error)?;
        let key = anlg_e2ee::DeviceEnrollmentKey::parse(&key_code).map_err(cloudsync_error)?;
        let package: anlg_e2ee::DeviceEnrollmentPackage =
            serde_json::from_str(&package_json).map_err(cloudsync_error)?;
        let recovery_key = key
            .open_approved_recovery_key(
                &account_user_id,
                &request_id,
                &approver_public_key,
                &package,
            )
            .map_err(cloudsync_error)?;
        Ok(recovery_key.expose_code().to_string())
    }

    pub fn configure_e2ee_replica(
        &self,
        workspace_id: String,
        witness_endpoint: String,
        witness_access_token: String,
        recovery_key_code: String,
    ) -> Result<String, BridgeError> {
        let recovery_key =
            anlg_e2ee::RecoveryKey::parse(&recovery_key_code).map_err(cloudsync_error)?;
        let (runtime, db, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        let result = block_on(&runtime, async {
            e2ee_sync_hook.clear();
            if db.cloudsync_enabled() {
                db.cloudsync_stop().await.map_err(cloudsync_runtime_error)?;
            }
            e2ee_sync_hook
                .set_personal_workspace(&workspace_id, &recovery_key)
                .map_err(cloudsync_error)?;
            let claimed = match anlg_db_app::cloudsync_workspace_is_claimed_by(
                db.pool(),
                &workspace_id,
            )
            .await
            {
                Ok(claimed) => claimed,
                Err(error) if anlg_db_sync::is_permanent_cloudsync_workspace_rejection(&error) => {
                    e2ee_sync_hook.clear();
                    return Ok("account_mismatch".to_string());
                }
                Err(error) => return Err(cloudsync_error(error)),
            };
            if !claimed {
                if anlg_db_app::local_library_holds_other_account_rows(db.pool(), &workspace_id)
                    .await
                    .map_err(cloudsync_error)?
                {
                    e2ee_sync_hook.clear();
                    return Ok("account_mismatch".to_string());
                }
                match anlg_db_app::claim_cloudsync_workspace(db.pool(), &workspace_id).await {
                    Ok(()) => {}
                    Err(error)
                        if anlg_db_sync::is_permanent_cloudsync_workspace_rejection(&error) =>
                    {
                        e2ee_sync_hook.clear();
                        return Ok("account_mismatch".to_string());
                    }
                    Err(error) => return Err(cloudsync_error(error)),
                }
            }
            let witness = anlg_db_sync::E2eeWitnessClient::new(
                anlg_db_sync::E2eeWitnessConfig {
                    endpoint: witness_endpoint,
                    access_token: witness_access_token,
                },
                &workspace_id,
            )
            .map_err(cloudsync_error)?;
            let cancellation = anlg_db_sync::E2eeWitnessCancellation::default();
            e2ee_sync_hook
                .prepare_local_snapshot(db.pool(), &cancellation)
                .await
                .map_err(cloudsync_error)?;
            e2ee_sync_hook.set_replica_witness(witness);
            Ok("configured".to_string())
        });
        if result.is_err() {
            e2ee_sync_hook.clear();
        }
        result
    }

    pub fn connect_local_library(
        &self,
        account_user_id: String,
        expected_library_workspace_id: String,
    ) -> Result<(), BridgeError> {
        let (runtime, db, hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.db),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        if hook.activity_paused() {
            return Err(cloudsync_error(
                "Finish the current recording before connecting this library",
            ));
        }
        if block_on(
            &runtime,
            anlg_db_app::local_library_holds_other_account_rows(db.pool(), &account_user_id),
        )
        .map_err(cloudsync_error)?
        {
            return Err(cloudsync_error(
                "This library holds notes from another account. They stay on this device and sync only with that account.",
            ));
        }
        self.stop_cloudsync()?;
        block_on(
            &runtime,
            anlg_db_app::connect_local_library(
                db.pool(),
                &account_user_id,
                &expected_library_workspace_id,
            ),
        )
        .map_err(cloudsync_error)
    }

    pub fn list_note_homes(&self) -> Result<String, BridgeError> {
        let (runtime, db) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), Arc::clone(&state.db))))?;
        block_on(&runtime, note_home::list_note_homes(db.pool()))
    }

    pub fn session_note_home(&self, session_id: String) -> Result<String, BridgeError> {
        let (runtime, db) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), Arc::clone(&state.db))))?;
        block_on(
            &runtime,
            note_home::session_note_home(db.pool(), &session_id),
        )
    }

    pub fn set_note_home_default(&self, workspace_id: String) -> Result<(), BridgeError> {
        let (runtime, db) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), Arc::clone(&state.db))))?;
        block_on(
            &runtime,
            note_home::set_note_home_default(db.pool(), &workspace_id),
        )
    }

    pub fn move_session_home(
        &self,
        session_id: String,
        workspace_id: String,
    ) -> Result<String, BridgeError> {
        let (runtime, db) =
            self.with_state(|state| Ok((Arc::clone(&state.runtime), Arc::clone(&state.db))))?;
        block_on(
            &runtime,
            note_home::move_session_home(db.pool(), &session_id, &workspace_id),
        )
    }

    pub fn start_cloudsync(&self) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        if e2ee_sync_hook.replica_transport_configured() {
            e2ee_sync_hook.request_reconciliation();
            e2ee_sync_hook.request_replica_sync();
            return Ok(());
        }
        block_on(&runtime, live_query_runtime.db().cloudsync_start())
            .map_err(cloudsync_runtime_error)
    }

    pub fn stop_cloudsync(&self) -> Result<(), BridgeError> {
        let (runtime, live_query_runtime, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        if e2ee_sync_hook.replica_transport_configured() {
            e2ee_sync_hook.clear();
            return Ok(());
        }
        block_on(&runtime, live_query_runtime.db().cloudsync_stop())
            .map_err(cloudsync_runtime_error)
    }

    pub fn cloudsync_status(&self) -> Result<String, BridgeError> {
        let (runtime, live_query_runtime, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        if e2ee_sync_hook.replica_transport_configured() {
            let keys = e2ee_sync_hook.snapshot();
            let local_work_pending = block_on(
                &runtime,
                anlg_db_app::has_pending_e2ee_dirty_rows_deferring_active_captures(
                    live_query_runtime.db().pool(),
                    &keys,
                ),
            )
            .map_err(cloudsync_error)?;
            let replica = e2ee_sync_hook.replica_status();
            return serde_json::to_string(&serde_json::json!({
                "cloudsync_enabled": true,
                "extension_loaded": live_query_runtime.db().cloudsync_enabled(),
                "configured": true,
                "running": true,
                "network_initialized": true,
                "activity_paused": e2ee_sync_hook.activity_paused(),
                "deferred_for_capture": false,
                "last_sync": null,
                "last_sync_at_ms": replica.last_sync_at_ms,
                "has_unsent_changes": local_work_pending || replica.syncing || replica.pending_changes,
                "last_error": replica.last_error,
                "last_error_kind": (replica.consecutive_failures > 0).then_some("transient"),
                "consecutive_failures": replica.consecutive_failures,
                "recovery_pending": false,
                "recovery_delayed": false,
                "recovery_phase": null,
            }))
            .map_err(serialization_error);
        }
        let status = block_on(&runtime, live_query_runtime.db().cloudsync_status())
            .map_err(cloudsync_runtime_error)?;
        serde_json::to_string(&status).map_err(serialization_error)
    }

    pub fn cloudsync_sync_now(&self) -> Result<String, BridgeError> {
        let (runtime, live_query_runtime, e2ee_sync_hook) = self.with_state(|state| {
            Ok((
                Arc::clone(&state.runtime),
                Arc::clone(&state.live_query_runtime),
                Arc::clone(&state.e2ee_sync_hook),
            ))
        })?;
        if e2ee_sync_hook.replica_transport_configured() {
            e2ee_sync_hook.request_replica_sync();
            return Ok("{}".to_string());
        }
        let result = block_on(&runtime, live_query_runtime.db().cloudsync_trigger_sync())
            .map_err(cloudsync_runtime_error)?;
        serde_json::to_string(&result).map_err(serialization_error)
    }

    pub fn close(&self) -> Result<(), BridgeError> {
        let mut guard = self.state.lock().unwrap();
        let Some(mut state) = guard.take() else {
            return Ok(());
        };
        drop(guard);

        let subscription_ids: Vec<String> = state
            .subscriptions
            .drain()
            .map(|(subscription_id, sink)| {
                sink.retire();
                subscription_id
            })
            .collect();
        let pool = state.live_query_runtime.db().pool().clone();
        block_on(&state.runtime, async {
            for subscription_id in subscription_ids {
                let _ = state.live_query_runtime.unsubscribe(&subscription_id).await;
            }
            let _ = state.live_query_runtime.db().cloudsync_stop().await;
        });
        state.e2ee_sync_hook.clear();
        drop(state.witness_watch);
        drop(state.replica_sync);
        drop(state.live_query_runtime);
        drop(state.executor);
        drop(state.db);
        block_on(&state.runtime, pool.close());

        Ok(())
    }
}

struct CancellableRuntimeTask<T> {
    handle: std::pin::Pin<Box<tokio::task::JoinHandle<T>>>,
    operation: attachment::TransferOperation,
}

impl<T> Future for CancellableRuntimeTask<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.handle.as_mut().poll(context)
    }
}

impl<T> Drop for CancellableRuntimeTask<T> {
    fn drop(&mut self) {
        if self.operation.cancel() {
            self.handle.abort();
        }
    }
}

impl MobileDbBridge {
    fn with_state<T>(
        &self,
        f: impl FnOnce(&mut BridgeState) -> Result<T, BridgeError>,
    ) -> Result<T, BridgeError> {
        let mut guard = self.state.lock().unwrap();
        let state = guard.as_mut().ok_or(BridgeError::Closed)?;
        f(state)
    }
}

impl Drop for MobileDbBridge {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(any(
    all(test, target_os = "macos", target_arch = "aarch64"),
    all(test, target_os = "macos", target_arch = "x86_64"),
    all(test, target_os = "linux", target_env = "gnu", target_arch = "aarch64"),
    all(test, target_os = "linux", target_env = "gnu", target_arch = "x86_64"),
    all(
        test,
        target_os = "linux",
        target_env = "musl",
        target_arch = "aarch64"
    ),
    all(test, target_os = "linux", target_env = "musl", target_arch = "x86_64"),
    all(test, target_os = "windows", target_arch = "x86_64"),
))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq)]
    enum TestEvent {
        Result(Vec<serde_json::Value>),
        Error(String),
    }

    #[derive(Clone)]
    struct TestListener {
        events: Arc<Mutex<Vec<TestEvent>>>,
    }

    impl QueryEventListener for TestListener {
        fn on_result(&self, rows_json: String) {
            let rows: Vec<serde_json::Value> =
                serde_json::from_str(&rows_json).expect("rows json should parse");
            self.events.lock().unwrap().push(TestEvent::Result(rows));
        }

        fn on_error(&self, message: String) {
            self.events.lock().unwrap().push(TestEvent::Error(message));
        }
    }

    impl TestListener {
        fn capture() -> (Arc<Self>, Arc<Mutex<Vec<TestEvent>>>) {
            let events = Arc::new(Mutex::new(Vec::new()));
            (
                Arc::new(Self {
                    events: Arc::clone(&events),
                }),
                events,
            )
        }
    }

    fn next_event(events: &Arc<Mutex<Vec<TestEvent>>>, index: usize) -> TestEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(event) = events.lock().unwrap().get(index).cloned() {
                return event;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for event {index}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_stable_event_count(
        events: &Arc<Mutex<Vec<TestEvent>>>,
        stable_for: Duration,
    ) -> usize {
        let mut last_len = events.lock().unwrap().len();
        loop {
            std::thread::sleep(stable_for);
            let len = events.lock().unwrap().len();
            if len == last_len {
                return len;
            }
            last_len = len;
        }
    }

    fn new_bridge(open_mode: Option<&str>) -> (tempfile::TempDir, MobileDbBridge) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("app.db");
        let bridge = MobileDbBridge::open(
            db_path.to_string_lossy().into_owned(),
            open_mode.map(str::to_string),
        )
        .unwrap();
        (dir, bridge)
    }

    const REENTRANT_SUBSCRIBE_CHILD_ENV: &str = "MOBILE_BRIDGE_REENTRANT_SUBSCRIBE_CHILD";

    fn cloudsync_config_json() -> String {
        r#"{
            "connection_string":"db_demo_app",
            "auth":{"type":"none"},
            "tables":[{"table_name":"templates","crdt_algo":null,"init_flags":null,"enabled":false}],
            "sync_interval_ms":30000,
            "wait_ms":1000,
            "max_retries":1
        }"#
        .to_string()
    }

    #[test]
    fn execute_roundtrips_rows() {
        let (_dir, bridge) = new_bridge(None);

        bridge
            .execute(
                "INSERT INTO templates (id, title) VALUES (?, ?)".to_string(),
                r#"["template-1","Weekly"]"#.to_string(),
            )
            .unwrap();

        let rows_json = bridge
            .execute(
                "SELECT id, title FROM templates WHERE id = ?".to_string(),
                r#"["template-1"]"#.to_string(),
            )
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&rows_json).unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "template-1");
        assert_eq!(rows[0]["title"], "Weekly");
    }

    #[test]
    fn execute_proxy_roundtrips_positional_rows() {
        let (_dir, bridge) = new_bridge(None);

        bridge
            .execute(
                "INSERT INTO templates (id, title) VALUES (?, ?)".to_string(),
                r#"["template-1","Weekly"]"#.to_string(),
            )
            .unwrap();

        let result_json = bridge
            .execute_proxy(
                "SELECT id, title FROM templates WHERE id = ?".to_string(),
                r#"["template-1"]"#.to_string(),
                "all".to_string(),
            )
            .unwrap();
        let result: anlg_db_execute::ProxyQueryResult = serde_json::from_str(&result_json).unwrap();

        assert_eq!(
            result.rows,
            vec![serde_json::json!(["template-1", "Weekly"])]
        );
    }

    #[test]
    fn execute_transaction_roundtrips_affected_rows_and_rolls_back() {
        let (_dir, bridge) = new_bridge(None);

        let affected_json = bridge
            .execute_transaction(
                r#"[
                    {"sql":"INSERT INTO templates (id, title) VALUES (?, ?)","params":["template-1","Weekly"],"expectedRowsAffected":1},
                    {"sql":"UPDATE templates SET title = ? WHERE id = ?","params":["Retro","template-1"],"expectedRowsAffected":1}
                ]"#
                    .to_string(),
            )
            .unwrap();
        assert_eq!(affected_json, "[1,1]");

        let error = bridge
            .execute_transaction(
                r#"[
                    {"sql":"INSERT INTO templates (id, title) VALUES (?, ?)","params":["rolled-back","Draft"]},
                    {"sql":"UPDATE templates SET title = ? WHERE id = ?","params":["Missing","missing"],"expectedRowsAffected":1}
                ]"#
                    .to_string(),
            )
            .unwrap_err();
        assert!(matches!(error, BridgeError::QueryFailed { .. }));

        let rows = bridge
            .execute(
                "SELECT id FROM templates WHERE id = ?".to_string(),
                r#"["rolled-back"]"#.to_string(),
            )
            .unwrap();
        assert_eq!(rows, "[]");
    }

    #[test]
    fn subscribe_reruns_after_write() {
        let (_dir, bridge) = new_bridge(None);
        let (listener, events) = TestListener::capture();

        let subscription_id = bridge
            .subscribe(
                "SELECT id, title FROM templates WHERE id = ?".to_string(),
                r#"["template-live"]"#.to_string(),
                listener,
            )
            .unwrap();

        let initial = next_event(&events, 0);
        assert_eq!(initial, TestEvent::Result(Vec::new()));

        bridge
            .execute(
                "INSERT INTO templates (id, title) VALUES (?, ?)".to_string(),
                r#"["template-live","Retro"]"#.to_string(),
            )
            .unwrap();

        let refresh = next_event(&events, 1);
        let TestEvent::Result(rows) = refresh else {
            panic!("expected result event");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "template-live");

        bridge.unsubscribe(subscription_id).unwrap();
    }

    #[test]
    fn subscribe_listener_can_reenter_bridge_without_deadlock() {
        if std::env::var_os(REENTRANT_SUBSCRIBE_CHILD_ENV).is_some() {
            #[derive(Clone)]
            struct ReentrantListener {
                bridge: std::sync::Weak<MobileDbBridge>,
                callback_completed: Arc<AtomicBool>,
            }

            impl QueryEventListener for ReentrantListener {
                fn on_result(&self, _rows_json: String) {
                    let bridge = self
                        .bridge
                        .upgrade()
                        .expect("bridge should be alive during callback");
                    bridge.configure_cloudsync(cloudsync_config_json()).unwrap();
                    self.callback_completed.store(true, Ordering::SeqCst);
                }

                fn on_error(&self, message: String) {
                    panic!("unexpected error callback: {message}");
                }
            }

            let (_dir, bridge) = new_bridge(None);
            let bridge = Arc::new(bridge);
            let callback_completed = Arc::new(AtomicBool::new(false));
            let listener = Arc::new(ReentrantListener {
                bridge: Arc::downgrade(&bridge),
                callback_completed: Arc::clone(&callback_completed),
            });

            let subscription_id = bridge
                .subscribe(
                    "SELECT id, title FROM templates ORDER BY id".to_string(),
                    "[]".to_string(),
                    listener,
                )
                .unwrap();
            assert!(callback_completed.load(Ordering::SeqCst));
            bridge.unsubscribe(subscription_id).unwrap();
            return;
        }

        let current_exe = std::env::current_exe().unwrap();
        let mut child = Command::new(current_exe)
            .arg("--exact")
            .arg("tests::subscribe_listener_can_reenter_bridge_without_deadlock")
            .arg("--nocapture")
            .env(REENTRANT_SUBSCRIBE_CHILD_ENV, "1")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);

        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "child test failed with status {status}");
                break;
            }

            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child test timed out; subscribe listener re-entry likely deadlocked");
            }

            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn unsubscribe_does_not_wait_for_blocked_foreign_delivery() {
        type OwnerJob = Box<dyn FnOnce() + Send>;

        struct OwnerThreadListener {
            owner: std::thread::ThreadId,
            jobs: std::sync::mpsc::Sender<OwnerJob>,
            off_owner_delivery: std::sync::mpsc::Sender<()>,
        }

        impl OwnerThreadListener {
            fn run_on_owner(&self) {
                if std::thread::current().id() == self.owner {
                    return;
                }
                let _ = self.off_owner_delivery.send(());
                let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
                if self
                    .jobs
                    .send(Box::new(move || {
                        let _ = done_tx.send(());
                    }))
                    .is_ok()
                {
                    let _ = done_rx.recv();
                }
            }
        }

        impl QueryEventListener for OwnerThreadListener {
            fn on_result(&self, _rows_json: String) {
                self.run_on_owner();
            }

            fn on_error(&self, _message: String) {
                self.run_on_owner();
            }
        }

        let (finished_tx, finished_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (_dir, bridge) = new_bridge(None);
            let (jobs_tx, jobs_rx) = std::sync::mpsc::channel::<OwnerJob>();
            let (delivery_tx, delivery_rx) = std::sync::mpsc::channel::<()>();
            let listener = Arc::new(OwnerThreadListener {
                owner: std::thread::current().id(),
                jobs: jobs_tx,
                off_owner_delivery: delivery_tx,
            });

            let subscription_id = bridge
                .subscribe(
                    "SELECT id, title FROM templates ORDER BY id".to_string(),
                    "[]".to_string(),
                    listener,
                )
                .unwrap();
            bridge
                .execute(
                    "INSERT INTO templates (id, title) VALUES (?, ?)".to_string(),
                    r#"["template-blocked","Retro"]"#.to_string(),
                )
                .unwrap();
            delivery_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("refresh should reach the listener");

            bridge.unsubscribe(subscription_id).unwrap();
            let _ = finished_tx.send(());

            while let Ok(job) = jobs_rx.recv_timeout(Duration::from_millis(100)) {
                job();
            }
        });

        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unsubscribe deadlocked behind a blocked listener delivery");
    }

    #[test]
    fn unsubscribe_stops_future_events() {
        let (_dir, bridge) = new_bridge(None);
        let (listener, events) = TestListener::capture();

        let subscription_id = bridge
            .subscribe(
                "SELECT id, title FROM templates ORDER BY id".to_string(),
                "[]".to_string(),
                listener,
            )
            .unwrap();

        next_event(&events, 0);
        bridge.unsubscribe(subscription_id).unwrap();

        bridge
            .execute(
                "INSERT INTO templates (id, title) VALUES (?, ?)".to_string(),
                r#"["template-after-unsub","Standup"]"#.to_string(),
            )
            .unwrap();

        let count = wait_for_stable_event_count(&events, Duration::from_millis(100));
        assert_eq!(count, 1);
    }

    #[test]
    fn close_rejects_future_calls() {
        let (_dir, bridge) = new_bridge(None);

        bridge.close().unwrap();

        assert!(matches!(
            bridge.execute("SELECT 1".to_string(), "[]".to_string()),
            Err(BridgeError::Closed)
        ));
    }

    #[test]
    fn cloudsync_manager_roundtrips_when_disabled() {
        let (_dir, bridge) = new_bridge(None);

        bridge.configure_cloudsync(cloudsync_config_json()).unwrap();
        bridge.start_cloudsync().unwrap();

        let status: serde_json::Value =
            serde_json::from_str(&bridge.cloudsync_status().unwrap()).unwrap();
        assert_eq!(status["cloudsync_enabled"], false);
        assert_eq!(status["configured"], true);
        assert_eq!(status["running"], false);
        assert_eq!(status["network_initialized"], false);

        assert_eq!(bridge.cloudsync_sync_now().unwrap(), "{}");
        bridge.stop_cloudsync().unwrap();
    }

    #[test]
    fn recovery_key_identity_roundtrips() {
        let (_dir, bridge) = new_bridge(None);

        let recovery_key = bridge.generate_e2ee_recovery_key().unwrap();
        let identity: serde_json::Value = serde_json::from_str(
            &bridge
                .inspect_e2ee_recovery_key(recovery_key.clone())
                .unwrap(),
        )
        .unwrap();
        let parsed = anlg_e2ee::RecoveryKey::parse(&recovery_key).unwrap();

        assert_eq!(identity["keyId"], parsed.key_id());
        assert_eq!(
            identity["memberPublicKey"],
            parsed.member_identity_key().unwrap().public_key()
        );
    }

    #[test]
    fn inspect_e2ee_recovery_key_rejects_invalid_input() {
        let (_dir, bridge) = new_bridge(None);

        let error = bridge
            .inspect_e2ee_recovery_key("invalid-recovery-key".to_string())
            .unwrap_err();

        assert!(matches!(error, BridgeError::CloudsyncFailed { .. }));
    }

    #[test]
    fn device_enrollment_opens_only_the_approvers_package() {
        let (_dir, bridge) = new_bridge(None);
        let account_user_id = "2f5c055c-15d1-4704-8cb9-4caa7aa491f8";
        let request_id = "72e4b975-e6cb-4c00-a8a0-e61c55272377";
        let key_code = bridge.generate_e2ee_device_enrollment_key().unwrap();
        let public_key = bridge
            .inspect_e2ee_device_enrollment_key(key_code.clone())
            .unwrap();
        let approver = bridge.generate_e2ee_device_enrollment_approver().unwrap();
        let approver_public_key = bridge
            .inspect_e2ee_device_enrollment_approver(approver.clone())
            .unwrap();
        let other_approver_public_key = bridge
            .inspect_e2ee_device_enrollment_approver(
                bridge.generate_e2ee_device_enrollment_approver().unwrap(),
            )
            .unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
        let package = bridge
            .seal_e2ee_device_enrollment(
                account_user_id.to_string(),
                request_id.to_string(),
                approver,
                recovery_key.expose_code().to_string(),
                public_key,
            )
            .unwrap();
        let open = |account_user_id: String, approver_public_key: &str| {
            bridge.open_e2ee_device_enrollment(
                account_user_id,
                request_id.to_string(),
                key_code.clone(),
                approver_public_key.to_string(),
                package.clone(),
            )
        };

        assert!(open(uuid::Uuid::new_v4().to_string(), &approver_public_key).is_err());
        assert!(open(account_user_id.to_string(), &other_approver_public_key).is_err());
        assert_eq!(
            open(account_user_id.to_string(), &approver_public_key).unwrap(),
            recovery_key.expose_code().as_str()
        );
    }

    #[test]
    fn device_enrollment_code_requires_the_committed_nonce() {
        let (_dir, bridge) = new_bridge(None);
        let account_user_id = "2f5c055c-15d1-4704-8cb9-4caa7aa491f8";
        let request_id = "72e4b975-e6cb-4c00-a8a0-e61c55272377";
        let key_code = bridge.generate_e2ee_device_enrollment_key().unwrap();
        let public_key = bridge
            .inspect_e2ee_device_enrollment_key(key_code.clone())
            .unwrap();
        let requester_nonce = bridge.generate_e2ee_device_enrollment_nonce().unwrap();
        let approver_public_key = bridge
            .inspect_e2ee_device_enrollment_approver(
                bridge.generate_e2ee_device_enrollment_approver().unwrap(),
            )
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(
            &bridge
                .prepare_e2ee_device_enrollment(key_code.clone(), requester_nonce.clone())
                .unwrap(),
        )
        .unwrap();
        let commitment = request["commitment"].as_str().unwrap().to_string();
        assert_eq!(
            request["pickupToken"],
            anlg_e2ee::DeviceEnrollmentKey::parse(&key_code)
                .unwrap()
                .pickup_token()
        );
        let code = |nonce: &str| {
            bridge.derive_e2ee_device_enrollment_code(
                account_user_id.to_string(),
                request_id.to_string(),
                public_key.clone(),
                commitment.clone(),
                approver_public_key.clone(),
                nonce.to_string(),
            )
        };

        assert_eq!(
            code(&requester_nonce).unwrap(),
            anlg_e2ee::device_enrollment_code(
                account_user_id,
                request_id,
                &public_key,
                &commitment,
                &approver_public_key,
                &requester_nonce,
            )
            .unwrap()
        );
        assert!(code(&bridge.generate_e2ee_device_enrollment_nonce().unwrap()).is_err());
    }

    #[test]
    fn configuring_a_replica_does_not_wait_for_the_network() {
        let (_dir, bridge) = new_bridge(None);
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();

        let result = bridge
            .configure_e2ee_replica(
                "user-a".to_string(),
                "http://127.0.0.1:9/sync/e2ee/witness/user-a".to_string(),
                "access-token".to_string(),
                recovery_key.expose_code().to_string(),
            )
            .unwrap();

        assert_eq!(result, "configured");
        let status: serde_json::Value =
            serde_json::from_str(&bridge.cloudsync_status().unwrap()).unwrap();
        assert_eq!(status["configured"], true);
        assert_eq!(status["last_sync_at_ms"], serde_json::Value::Null);
    }

    #[test]
    fn configure_e2ee_replica_rejects_invalid_recovery_key() {
        let (_dir, bridge) = new_bridge(None);

        let error = bridge
            .configure_e2ee_replica(
                "user-a".to_string(),
                "https://api.example.com/sync/e2ee/witness/user-a".to_string(),
                "access-token".to_string(),
                "invalid-recovery-key".to_string(),
            )
            .unwrap_err();

        assert!(matches!(error, BridgeError::CloudsyncFailed { .. }));
    }

    #[test]
    fn rejected_library_connection_during_recording_preserves_sync_configuration() {
        let (_dir, bridge) = new_bridge(None);
        let hook = bridge
            .with_state(|state| Ok(Arc::clone(&state.e2ee_sync_hook)))
            .unwrap();
        hook.begin_activity("recording".to_string(), "session".to_string());
        let key = anlg_e2ee::RecoveryKey::generate().unwrap();
        hook.set_personal_workspace("user-a", &key).unwrap();
        assert!(
            bridge
                .connect_local_library("user-b".to_string(), "user-a".to_string())
                .is_err()
        );
        assert!(hook.has_workspace("user-a"));
        assert!(hook.activity_paused());
    }

    #[test]
    fn another_accounts_notes_never_move_into_the_signed_in_account() {
        let (_dir, bridge) = new_bridge(None);
        let library: serde_json::Value = serde_json::from_str(
            &bridge
                .execute(
                    "SELECT json_extract(value_json, '$.workspace_id') AS workspace_id FROM app_settings WHERE id = 'cloudsync_workspace_binding'".to_string(),
                    "[]".to_string(),
                )
                .unwrap(),
        )
        .unwrap();
        let library = library[0]["workspace_id"].as_str().unwrap().to_string();
        bridge
            .execute(
                "INSERT INTO sessions (id, workspace_id, owner_user_id, title) VALUES ('note-a', ?, 'user-a', 'A')".to_string(),
                serde_json::json!([library]).to_string(),
            )
            .unwrap();
        let key = anlg_e2ee::RecoveryKey::generate().unwrap();

        let result = bridge
            .configure_e2ee_replica(
                "user-b".to_string(),
                "http://127.0.0.1:9/sync/e2ee/witness/user-b".to_string(),
                "access-token".to_string(),
                key.expose_code().to_string(),
            )
            .unwrap();
        let connected = bridge.connect_local_library("user-b".to_string(), library.clone());

        assert_eq!(result, "account_mismatch");
        assert!(connected.is_err());
        let state: serde_json::Value = serde_json::from_str(
            &bridge
                .execute(
                    "SELECT (SELECT workspace_id FROM sessions WHERE id = 'note-a') AS workspace_id,
                       (SELECT COUNT(*) FROM local_library_connections) AS connections,
                       (SELECT COUNT(*) FROM e2ee_dirty_rows WHERE workspace_id = 'user-b') AS uploads".to_string(),
                    "[]".to_string(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(state[0]["workspace_id"], library.as_str());
        assert_eq!(state[0]["connections"], 0);
        assert_eq!(state[0]["uploads"], 0);
    }

    #[test]
    fn replica_status_stays_pending_while_waiting_for_remote_chunks() {
        let (_dir, bridge) = new_bridge(None);
        let hook = bridge
            .with_state(|state| Ok(Arc::clone(&state.e2ee_sync_hook)))
            .unwrap();
        hook.begin_activity("status-test".to_string(), "manual-status".to_string());
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
        hook.set_personal_workspace("user-a", &recovery_key)
            .unwrap();
        hook.set_replica_witness(
            anlg_db_sync::E2eeWitnessClient::new(
                anlg_db_sync::E2eeWitnessConfig {
                    endpoint: "http://127.0.0.1:9/sync/e2ee/witness/user-a".to_string(),
                    access_token: "access-token".to_string(),
                },
                "user-a",
            )
            .unwrap(),
        );
        hook.replica_sync_pending();
        let status: serde_json::Value =
            serde_json::from_str(&bridge.cloudsync_status().unwrap()).unwrap();
        assert_eq!(status["has_unsent_changes"], true);
        assert_eq!(status["last_sync_at_ms"], serde_json::Value::Null);

        hook.replica_sync_succeeded();
        let status: serde_json::Value =
            serde_json::from_str(&bridge.cloudsync_status().unwrap()).unwrap();
        assert_eq!(status["has_unsent_changes"], false);
    }

    #[test]
    fn configure_e2ee_replica_refuses_another_bound_account() {
        let (_dir, bridge) = new_bridge(None);
        bridge
            .execute(
                "UPDATE app_settings SET value_json = ? WHERE id = 'cloudsync_workspace_binding'"
                    .to_string(),
                r#"["{\"workspace_id\":\"user-a\",\"account_user_id\":\"user-a\"}"]"#.to_string(),
            )
            .unwrap();
        bridge
            .execute(
                "INSERT INTO sessions (id, workspace_id, owner_user_id, title)
                 VALUES ('session', 'user-a', 'user-a', 'Note')"
                    .to_string(),
                "[]".to_string(),
            )
            .unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();

        let result = bridge
            .configure_e2ee_replica(
                "user-b".to_string(),
                "https://api.example.com/sync/e2ee/witness/user-b".to_string(),
                "access-token".to_string(),
                recovery_key.expose_code().to_string(),
            )
            .unwrap();

        assert_eq!(result, "account_mismatch");
    }

    #[test]
    fn configure_e2ee_replica_releases_a_binding_whose_account_owns_no_rows() {
        let (_dir, bridge) = new_bridge(None);
        bridge
            .execute(
                "UPDATE app_settings SET value_json = ? WHERE id = 'cloudsync_workspace_binding'"
                    .to_string(),
                r#"["{\"workspace_id\":\"user-a\",\"account_user_id\":\"user-a\"}"]"#.to_string(),
            )
            .unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();

        let result = bridge
            .configure_e2ee_replica(
                "user-b".to_string(),
                "http://127.0.0.1:9/sync/e2ee/witness/user-b".to_string(),
                "access-token".to_string(),
                recovery_key.expose_code().to_string(),
            )
            .unwrap();

        assert_eq!(result, "configured");
        let binding = bridge
            .execute(
                "SELECT json_extract(value_json, '$.workspace_id') AS workspace_id,
                        json_extract(value_json, '$.account_user_id') AS account_user_id
                 FROM app_settings WHERE id = 'cloudsync_workspace_binding'"
                    .to_string(),
                "[]".to_string(),
            )
            .unwrap();
        let binding: serde_json::Value = serde_json::from_str(&binding).unwrap();
        assert_eq!(binding[0]["workspace_id"], "user-b");
        assert_eq!(binding[0]["account_user_id"], "user-b");
    }

    #[test]
    fn configure_e2ee_replica_reports_an_invalid_binding_as_account_mismatch() {
        let (_dir, bridge) = new_bridge(None);
        bridge
            .execute(
                "UPDATE app_settings SET value_json = ? WHERE id = 'cloudsync_workspace_binding'"
                    .to_string(),
                r#"["not-json"]"#.to_string(),
            )
            .unwrap();
        let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();

        let result = bridge
            .configure_e2ee_replica(
                "user-a".to_string(),
                "https://api.example.com/sync/e2ee/witness/user-a".to_string(),
                "access-token".to_string(),
                recovery_key.expose_code().to_string(),
            )
            .unwrap();

        assert_eq!(result, "account_mismatch");
    }

    #[test]
    fn cloudsync_methods_delegate() {
        let (_dir, bridge) = new_bridge(Some("enabled"));

        let version = bridge.cloudsync_version().unwrap();
        assert!(!version.is_empty());

        bridge
            .execute(
                "CREATE TABLE IF NOT EXISTS mobile_sync_test (
                    id TEXT PRIMARY KEY NOT NULL,
                    value TEXT NOT NULL DEFAULT ''
                )"
                .to_string(),
                "[]".to_string(),
            )
            .unwrap();

        let error = bridge
            .cloudsync_init("missing_mobile_sync_test".to_string(), None, None)
            .unwrap_err();
        assert!(matches!(error, BridgeError::CloudsyncFailed { .. }));
    }

    #[test]
    fn invalid_params_shape_is_rejected() {
        let (_dir, bridge) = new_bridge(None);

        let error = bridge
            .execute("SELECT 1".to_string(), "{}".to_string())
            .unwrap_err();

        assert!(matches!(error, BridgeError::ParamsMustBeArray));
    }

    #[test]
    fn note_homes_route_new_notes_and_move_notes_through_db_app() {
        let (_dir, bridge) = new_bridge(None);
        let homes: serde_json::Value =
            serde_json::from_str(&bridge.list_note_homes().unwrap()).unwrap();
        let home = |kind: &str| {
            homes
                .as_array()
                .unwrap()
                .iter()
                .find(|home| home["kind"] == kind)
                .unwrap()["workspaceId"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (personal, device) = (home("personal"), home("device"));
        assert_eq!(
            homes,
            serde_json::json!([
                {"workspaceId": personal, "kind": "personal", "isDefault": true},
                {"workspaceId": device, "kind": "device", "isDefault": false},
            ])
        );

        bridge.set_note_home_default(device.clone()).unwrap();
        let new_note_home: serde_json::Value = serde_json::from_str(
            &bridge
                .execute(
                    "SELECT workspace_id FROM new_note_homes WHERE event_id = ''".to_string(),
                    "[]".to_string(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(new_note_home[0]["workspace_id"], device.as_str());
        bridge.set_note_home_default(personal.clone()).unwrap();
        assert!(
            bridge
                .set_note_home_default("elsewhere".to_string())
                .is_err()
        );

        bridge
            .execute(
                "INSERT INTO sessions (id, workspace_id, owner_user_id, title)
                 VALUES ('plain', ?1, 'me', 'Plain'), ('recorded', ?1, 'me', 'Recorded'),
                   ('flagged', ?1, 'me', 'Flagged'), ('shared', ?1, 'me', 'Shared'),
                   ('synced', ?1, 'me', 'Synced');
                 INSERT INTO session_attachments (
                   id, workspace_id, session_id, cloud_sync_enabled, cloud_object_key
                 ) VALUES ('audio', ?1, 'recorded', 1, 'objects/audio'),
                   ('memo', ?1, 'flagged', 1, ''), ('remote', ?1, 'synced', 1, '');
                 INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
                   VALUES ('memo', 'flagged', 'memo.m4a');
                 INSERT INTO shared_session_cache (
                   share_id, viewer_user_id, workspace_id, session_id, content_revision,
                   manage_access, access_version, published_at
                 ) VALUES ('share', 'me', ?1, 'shared', 1, 1, 1, '2026-12-19T00:00:00Z')"
                    .to_string(),
                serde_json::json!([personal]).to_string(),
            )
            .unwrap();
        let note_home = |session_id: &str| -> serde_json::Value {
            serde_json::from_str(&bridge.session_note_home(session_id.to_string()).unwrap())
                .unwrap()
        };
        assert_eq!(note_home("plain")["kind"], "personal");
        assert_eq!(note_home("missing"), serde_json::Value::Null);

        assert_eq!(
            bridge
                .move_session_home("plain".to_string(), device.clone())
                .unwrap(),
            "moved"
        );
        assert_eq!(note_home("plain")["workspaceId"], device.as_str());
        assert_eq!(
            bridge
                .move_session_home("recorded".to_string(), device.clone())
                .unwrap(),
            "attachment_backups"
        );
        assert_eq!(note_home("recorded")["kind"], "personal");
        let backup = |attachment_id: &str| -> serde_json::Value {
            serde_json::from_str::<serde_json::Value>(
                &bridge
                    .execute(
                        "SELECT cloud_sync_enabled,
                           (SELECT count(*) FROM attachment_transfer_jobs) AS jobs
                         FROM session_attachments WHERE id = ?"
                            .to_string(),
                        serde_json::json!([attachment_id]).to_string(),
                    )
                    .unwrap(),
            )
            .unwrap()[0]
                .clone()
        };
        assert_eq!(
            backup("audio"),
            serde_json::json!({"cloud_sync_enabled": 1, "jobs": 0})
        );
        assert_eq!(
            bridge
                .move_session_home("shared".to_string(), device.clone())
                .unwrap(),
            "shared"
        );

        assert_eq!(
            bridge
                .move_session_home("synced".to_string(), device.clone())
                .unwrap(),
            "not_on_this_device"
        );
        assert_eq!(note_home("synced")["kind"], "personal");
        assert_eq!(backup("remote")["cloud_sync_enabled"], 1);

        assert_eq!(
            bridge
                .move_session_home("flagged".to_string(), device.clone())
                .unwrap(),
            "moved"
        );
        assert_eq!(backup("memo")["cloud_sync_enabled"], 0);
        assert_eq!(
            bridge
                .move_session_home("flagged".to_string(), personal.clone())
                .unwrap(),
            "moved"
        );
        assert_eq!(note_home("flagged")["kind"], "personal");
        assert_eq!(backup("memo")["cloud_sync_enabled"], 1);
        assert!(
            bridge
                .move_session_home("plain".to_string(), "elsewhere".to_string())
                .is_err()
        );
    }
}
