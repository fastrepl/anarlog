use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use anlg_db_app::{CloudsyncWorkspaceProjection, CloudsyncWorkspaceProjectionEntry};
use anlg_db_sync::{
    E2eeSyncHook, E2eeWitnessClient, E2eeWitnessConfig, ReplicaSyncEvent, ReplicaSyncTask,
    WitnessWatchTask,
};
use anlg_e2ee::{
    DeviceEnrollmentKey, DeviceEnrollmentPackage, RecoveryKey, WorkspaceKey, WorkspaceKeyGrant,
    WorkspaceKeyring,
};
use desktop_runtime::{Result, Services};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};

use super::{
    Core, account,
    auth::{Auth, AuthLease},
    calls::{SyncBlock, SyncCommand, SyncHealth, SyncState, SyncStatus},
    field, target,
    transport::{Transport, failure, text, uuid},
};
use crate::product::services::{Action, Mutation};

const SETUP_REQUIRED: &str = "Set up encryption, import your recovery key, or approve this device";
const KEYCHAIN: &str = "macOS could not access your recovery key";
const DEVICE_LIMIT: &str =
    "Your plan's sync device limit is reached. Replace or remove another device to sync here.";
const UPDATE_REQUIRED: &str = "This version can no longer sync";
/// Shipping's `CLOUDSYNC_ACCEPTED_TRANSPORTS`. `accepted_replica` promises that unsent edits
/// survive hydration (the accepted-state outbox in `anlg_db_sync`, which this app runs too) and
/// that sync stops on an update-required response; the API requires it since SQLite Cloud
/// retired.
const TRANSPORTS: &str = "replica, accepted_replica";
const APPROVAL: &str = "Approval requested. Approve this device on an enrolled device, then retry";
const LOG_LIMIT: usize = 200;
const ENABLED: &str = "cloud_sync_enabled";

struct ActiveSession {
    account: String,
    access_token: zeroize::Zeroizing<String>,
    refresh_at: u64,
}

struct UnlockedAttachmentKeys {
    account: String,
    keys: HashMap<String, WorkspaceKeyring>,
}

#[derive(Default)]
pub(super) struct Sync {
    pub hook: Arc<E2eeSyncHook>,
    /// Workspace keys retained or unlocked on demand for authenticated `DeleteOnly` attachment
    /// cleanup while CloudSync replication is paused or downgraded. Cleared on sign-out/shutdown.
    attachment_keys: std::sync::RwLock<Option<UnlockedAttachmentKeys>>,
    synced_write_barrier: Arc<RwLock<()>>,
    task: Mutex<Option<ReplicaSyncTask>>,
    watch: Mutex<Option<WitnessWatchTask>>,
    telemetry_task: Mutex<Option<tokio::task::AbortHandle>>,
    active: Mutex<Option<ActiveSession>>,
    /// Why sync last failed to start on this device, for the Sync page.
    block: std::sync::Mutex<Option<SyncBlock>>,
    log: std::sync::Mutex<VecDeque<String>>,
}

impl Drop for Sync {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.telemetry_task.try_lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
    }
}

impl Sync {
    pub fn workspace_key(
        &self,
        account_id: Option<&str>,
        remote_ws_id: &str,
    ) -> Option<WorkspaceKey> {
        if let Some(key) = self.hook.workspace_key(remote_ws_id) {
            return Some(key);
        }
        let account = account_id?;
        let guard = self
            .attachment_keys
            .read()
            .unwrap_or_else(|error| error.into_inner());
        guard
            .as_ref()
            .filter(|cached| cached.account == account)
            .and_then(|cached| cached.keys.get(remote_ws_id))
            .map(|keyring| keyring.active().clone())
    }

    pub fn is_unlocked(&self) -> bool {
        !self.hook.snapshot().is_empty()
    }

    #[cfg(test)]
    pub(super) fn set_test_workspace_key(
        &self,
        account_id: &str,
        workspace_id: &str,
        recovery_key: &RecoveryKey,
    ) -> std::result::Result<(), anlg_e2ee::Error> {
        self.hook
            .set_personal_workspace(workspace_id, recovery_key)?;
        self.cache_attachment_keys(account_id, self.hook.snapshot());
        Ok(())
    }

    fn cache_attachment_keys(&self, owner: &str, keys: HashMap<String, WorkspaceKeyring>) {
        if keys.is_empty() {
            return;
        }
        let mut guard = self
            .attachment_keys
            .write()
            .unwrap_or_else(|error| error.into_inner());
        match guard.as_mut() {
            Some(existing) if existing.account == owner => {
                existing.keys.extend(keys);
            }
            _ => {
                *guard = Some(UnlockedAttachmentKeys {
                    account: owner.to_owned(),
                    keys,
                });
            }
        }
    }

    fn clear_attachment_keys(&self) {
        *self
            .attachment_keys
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub fn synced_write_guard(&self) -> Arc<RwLock<()>> {
        self.synced_write_barrier.clone()
    }

    async fn stop_replica(&self, preserve_for_account: Option<&str>) {
        let snapshot = self.hook.snapshot();
        let active_account = self
            .active
            .lock()
            .await
            .take()
            .map(|session| session.account);
        if !snapshot.is_empty()
            && let Some(owner) = preserve_for_account.or(active_account.as_deref())
        {
            self.cache_attachment_keys(owner, snapshot);
        }
        self.hook.clear();
        if let Some(handle) = self.telemetry_task.lock().await.take() {
            handle.abort();
        }
        if let Some(task) = self.task.lock().await.take() {
            task.stop().await;
        }
        if let Some(watch) = self.watch.lock().await.take() {
            watch.stop().await;
        }
    }

    /// Stops active CloudSync replication while preserving unlocked workspace keys for
    /// authenticated `DeleteOnly` attachment cleanup for the same signed-in account.
    pub async fn pause(&self, owner: Option<&str>) {
        self.stop_replica(owner).await;
    }

    /// Full sync teardown for sign-out, account switch, auth expiry, and shutdown: stops
    /// replication and wipes all cached workspace keys.
    pub async fn stop(&self) {
        self.clear_attachment_keys();
        self.stop_replica(None).await;
    }

    /// Ensures unlocked E2EE workspace keys for `required_remote_workspaces` are available for
    /// authenticated `DeleteOnly` attachment cleanup without starting replica sync or claiming
    /// a sync device. Returns `Ok(false)` when no recovery key is configured on this device.
    pub async fn ensure_attachment_cleanup_keys(
        &self,
        core: &Core,
        lease: &AuthLease,
        required_remote_workspaces: &[String],
    ) -> Result<bool> {
        let owner = account(lease)?;
        let targets: Vec<&str> = if required_remote_workspaces.is_empty() {
            vec![owner]
        } else {
            required_remote_workspaces
                .iter()
                .map(String::as_str)
                .collect()
        };
        if targets
            .iter()
            .all(|workspace| self.workspace_key(Some(owner), workspace).is_some())
        {
            return Ok(true);
        }

        let recovery = match self.recovery(&core.auth, owner).await {
            Ok(recovery) => recovery,
            Err(error) if block_for(&error) == SyncBlock::SetupRequired => return Ok(false),
            Err(error) => return Err(error),
        };
        let personal_key = recovery
            .workspace_key(owner)
            .map_err(|_| failure("Invalid workspace key"))?;
        self.cache_attachment_keys(
            owner,
            HashMap::from([(owner.to_owned(), WorkspaceKeyring::new(personal_key))]),
        );

        let missing_shared: HashSet<&str> = targets
            .into_iter()
            .filter(|workspace| {
                *workspace != owner && self.workspace_key(Some(owner), workspace).is_none()
            })
            .collect();
        if missing_shared.is_empty() {
            return Ok(true);
        }

        match core
            .rpc(lease, "list_all_my_workspace_e2ee_grants", json!({}))
            .await
        {
            Ok(rows) => match shared_keyrings_from_rpc(&rows, &recovery, owner, &missing_shared) {
                Ok(shared) => self.cache_attachment_keys(owner, shared),
                Err(error) => {
                    tracing::warn!(%error, "could not open shared workspace key grants for attachment cleanup");
                }
            },
            Err(error) => {
                tracing::warn!(%error, "could not fetch shared workspace key grants for attachment cleanup");
            }
        }
        Ok(true)
    }

    fn set_block(&self, block: Option<SyncBlock>) {
        *self.block.lock().unwrap_or_else(|error| error.into_inner()) = block;
    }

    fn record(&self, level: &str, message: &str) {
        let mut log = self.log.lock().unwrap_or_else(|error| error.into_inner());
        log.push_front(format!(
            "{} {level} cloudsync: {message}",
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        ));
        log.truncate(LOG_LIMIT);
    }

    /// Shipping's `cloud_sync_enabled` device setting, on unless turned off.
    pub async fn enabled(&self, services: &Services) -> Result<bool> {
        Ok(self.setting(services).await?.unwrap_or(true))
    }

    async fn setting(&self, services: &Services) -> Result<Option<bool>> {
        let rows = services
            .executor
            .execute(
                "SELECT id, value_json, 0 AS oversized, 0 AS source_rank FROM app_settings \
                 WHERE id IN (?1, 'legacy_settings_document', 'legacy_main_values_document') \
                 UNION ALL SELECT id, value_json, 0, 1 FROM synced_preferences WHERE id = ?1"
                    .into(),
                vec![json!(ENABLED)],
            )
            .await
            .map_err(|_| failure("Could not read the sync preference"))?;
        // Every key decodes, with its default when nothing stored one.
        Ok(crate::product::settings::decode(&rows)?
            .get(ENABLED)
            .filter(|setting| setting.source != "Default")
            .and_then(|setting| setting.value.as_bool()))
    }

    /// A sandbox kept its switch in its keychain, off until turned on. Until the device has a
    /// sync setting, a switch it saved becomes that setting, so a pause outlasts the new default.
    async fn carry_legacy_switch(
        &self,
        auth: &Auth,
        account: &str,
        services: &Services,
    ) -> Result<()> {
        let Some(slot) = auth.secrets().legacy_sync_switch(account) else {
            return Ok(());
        };
        if self.setting(services).await?.is_some() {
            return Ok(());
        }
        // An unreadable keychain also stops sync from starting; the next refresh carries it.
        if let Some(saved) = auth.store.read(slot).await? {
            self.set_enabled(services, saved.as_str() == "true").await?;
        }
        Ok(())
    }

    async fn set_enabled(&self, services: &Services, enabled: bool) -> Result<()> {
        services
            .executor
            .execute(
                "INSERT INTO app_settings (id, value_json, updated_at) \
                 VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) \
                 DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at"
                    .into(),
                vec![json!(ENABLED), json!(enabled.to_string())],
            )
            .await
            .map_err(|_| failure("Could not save the sync preference"))?;
        Ok(())
    }

    /// The periodic refresh, like shipping's credential exchange: sync starts when the device
    /// setting allows it, skips redundant restarts while the active token and credentials stay
    /// fresh, and marks a missing recovery key as setup needed.
    pub async fn resume(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
        force: bool,
    ) -> Result<()> {
        if self.update_required() {
            return Ok(());
        }
        self.carry_legacy_switch(&core.auth, account(lease)?, services)
            .await?;
        if !self.enabled(services).await? {
            self.pause(Some(account(lease)?)).await;
            return Ok(());
        }
        if !force && self.session_fresh(lease).await? {
            return Ok(());
        }
        match self.start(core, services, lease).await {
            Err(error) if block_for(&error) == SyncBlock::SetupRequired => Ok(()),
            result => result,
        }
    }

    async fn session_fresh(&self, lease: &AuthLease) -> Result<bool> {
        if !self.hook.replica_transport_configured()
            || self.task.lock().await.is_none()
            || self
                .block
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_some()
        {
            return Ok(false);
        }
        let owner = account(lease)?;
        let token = lease.access_token()?;
        let now = now_secs();
        let active = self.active.lock().await;
        Ok(active.as_ref().is_some_and(|session| {
            session.account == owner
                && session.access_token.as_str() == token
                && now < session.refresh_at
        }))
    }

    pub async fn recovery(&self, auth: &Auth, account: &str) -> Result<RecoveryKey> {
        let slot = auth.secrets().recovery(account)?;
        let code = auth
            .store
            .read(slot)
            .await
            .map_err(|_| failure(KEYCHAIN))?
            .ok_or_else(|| failure(SETUP_REQUIRED))?;
        RecoveryKey::parse(&code).map_err(|_| failure("Stored recovery key is invalid"))
    }

    async fn save_recovery(&self, auth: &Auth, account: &str, key: &RecoveryKey) -> Result<()> {
        let slot = auth.secrets().recovery(account)?;
        if let Some(existing) = auth.store.read(slot.clone()).await? {
            let existing = RecoveryKey::parse(&existing).map_err(|_| {
                failure("Existing recovery key is damaged; export a backup before replacing")
            })?;
            if existing.key_id() != key.key_id() {
                return Err(failure(
                    "A different recovery key already exists. It was not replaced",
                ));
            }
        }
        auth.store.write(slot, key.expose_code()).await
    }

    async fn credentials(
        &self,
        core: &Core,
        lease: &AuthLease,
        recovery: &RecoveryKey,
    ) -> Result<Value> {
        let config = &core.auth.transport.config;
        let identity = recovery
            .member_identity_key()
            .map_err(|_| failure("Invalid encryption identity"))?;
        let response = core
            .auth
            .transport
            .send(
                Method::POST,
                config
                    .api
                    .join("/sync/replica/credentials")
                    .map_err(|_| failure("Invalid sync endpoint"))?,
                Some(lease.access_token()?),
                None,
                &[
                    ("x-anarlog-e2ee-key-id", recovery.key_id()),
                    ("x-anarlog-e2ee-member-public-key", identity.public_key()),
                    ("x-anarlog-cloudsync-transports", TRANSPORTS.into()),
                    ("x-device-fingerprint", config.device_fingerprint.clone()),
                    ("x-anarlog-device-name", config.device_name.clone()),
                ],
            )
            .await?;
        lease.check()?;
        if response.status == reqwest::StatusCode::FORBIDDEN
            && response.body["error"]["code"] == "sync_device_limit_reached"
        {
            return Err(failure(DEVICE_LIMIT));
        }
        if response.status == reqwest::StatusCode::UPGRADE_REQUIRED {
            return Err(failure(UPDATE_REQUIRED));
        }
        let value = Transport::checked(response)?;
        if text(&value, "transport")? != "replica"
            || text(&value, "accountUserId")? != account(lease)?
            || text(&value, "workspaceId")? != account(lease)?
            || text(&value, "encryptionKeyId")? != recovery.key_id()
            || value["encryptionVersion"].as_u64() != Some(2)
        {
            return Err(failure(
                "Sync credentials do not match this account and encryption key",
            ));
        }
        Ok(value)
    }

    pub async fn start(&self, core: &Core, services: &Services, lease: &AuthLease) -> Result<()> {
        let owner = account(lease).ok();
        self.pause(owner).await;
        let result = self.configure(core, services, lease).await;
        match &result {
            Ok(()) => {
                self.set_block(None);
                self.record("INFO", "encrypted sync started");
            }
            Err(desktop_runtime::ServiceError::Cancelled) => self.pause(owner).await,
            Err(error) => {
                self.pause(owner).await;
                self.set_block(Some(block_for(error)));
                self.record("WARN", &format!("sync could not start: {error}"));
            }
        }
        result
    }

    async fn configure(&self, core: &Core, services: &Services, lease: &AuthLease) -> Result<()> {
        let owner = account(lease)?;
        let recovery = match self.recovery(&core.auth, owner).await {
            // A device that asked another device for approval finishes enrolling once it is sealed.
            Err(error)
                if error.to_string().contains(SETUP_REQUIRED)
                    && core
                        .auth
                        .store
                        .read(core.auth.secrets().enrollment(owner)?)
                        .await?
                        .is_some() =>
            {
                self.enroll(core, lease, None).await?;
                self.recovery(&core.auth, owner).await?
            }
            result => result?,
        };
        let mut credentials = self.credentials(core, lease, &recovery).await?;
        if self
            .provision_keys(core, lease, &recovery, &credentials)
            .await?
        {
            credentials = self.credentials(core, lease, &recovery).await?;
        }
        let projection = projection(&credentials, owner)?;
        let shared = keyrings(&credentials, &recovery, &projection)?;
        {
            // Hold exclusive write guard while workspace bootstrap/reconciliation runs so
            // attachment delete-guard commits cannot interleave with projection writes.
            let _write_guard = self.synced_write_barrier.write().await;
            anlg_db_app::claim_cloudsync_workspace_cancellable(services.db.pool(), owner, || {
                lease.cancelled.is_cancelled() || services.shutdown_requested.is_cancelled()
            })
            .await
            .map_err(|_| {
                failure("Library belongs to another account. Connect this local library explicitly")
            })?;
            lease.check()?;
            if services.shutdown_requested.is_cancelled() {
                return Err(desktop_runtime::ServiceError::Cancelled);
            }
            anlg_db_app::stage_cloudsync_workspace_reconciliation_cancellable(
                services.db.pool(),
                &projection,
                || lease.cancelled.is_cancelled() || services.shutdown_requested.is_cancelled(),
            )
            .await
            .map_err(|_| failure("Could not stage workspace changes; local data was retained"))?;
            anlg_db_app::commit_cloudsync_workspace_projection_cancellable(
                services.db.pool(),
                &projection,
                false,
                || lease.cancelled.is_cancelled() || services.shutdown_requested.is_cancelled(),
            )
            .await
            .map_err(|_| failure("Could not persist workspace membership"))?;
        }
        if services.shutdown_requested.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        self.hook
            .set_workspaces(owner, &recovery, shared)
            .map_err(|_| failure("Invalid workspace key"))?;
        let keys = self.hook.snapshot();
        self.cache_attachment_keys(owner, keys.clone());
        let mut witnesses = HashMap::new();
        for workspace in keys.keys() {
            let endpoint = core
                .auth
                .transport
                .config
                .api
                .join(&format!("/sync/e2ee/witness/{workspace}"))
                .map_err(|_| failure("Invalid witness endpoint"))?;
            let witness = E2eeWitnessClient::new(
                E2eeWitnessConfig {
                    endpoint: endpoint.to_string(),
                    access_token: lease.access_token()?.to_owned(),
                },
                workspace,
            )
            .map_err(|_| failure("Could not configure encrypted sync"))?;
            witnesses.insert(workspace.clone(), witness);
        }
        lease.check()?;
        if services.shutdown_requested.is_cancelled() {
            return Err(desktop_runtime::ServiceError::Cancelled);
        }
        self.hook.set_replica_witnesses(witnesses);
        let mut events = self.hook.subscribe_replica_events();
        let telemetry_handle = tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(ReplicaSyncEvent::Completed { trigger }) => {
                        crate::telemetry::track(
                            "cloud_sync_completed",
                            &[("trigger", json!(trigger.as_str()))],
                        );
                    }
                    Ok(ReplicaSyncEvent::Failed { trigger }) => {
                        crate::telemetry::track(
                            "cloud_sync_failed",
                            &[
                                ("trigger", json!(trigger.as_str())),
                                ("failure_stage", json!("sync")),
                            ],
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .abort_handle();
        if let Some(previous) = self.telemetry_task.lock().await.replace(telemetry_handle) {
            previous.abort();
        }
        *self.task.lock().await = Some(anlg_db_sync::spawn_replica_sync(
            services.db.clone(),
            self.hook.clone(),
        ));
        *self.watch.lock().await = Some(anlg_db_sync::spawn_witness_watch(
            services.db.clone(),
            self.hook.clone(),
        ));
        let effective_expiry = credential_expiry(&credentials)
            .unwrap_or(lease.expires_at())
            .min(lease.expires_at());
        *self.active.lock().await = Some(ActiveSession {
            account: owner.to_owned(),
            access_token: zeroize::Zeroizing::new(lease.access_token()?.to_owned()),
            refresh_at: refresh_deadline(now_secs(), effective_expiry),
        });
        self.hook.request_replica_sync();
        Ok(())
    }

    pub(super) async fn provision_keys(
        &self,
        core: &Core,
        lease: &AuthLease,
        recovery: &RecoveryKey,
        credentials: &Value,
    ) -> Result<bool> {
        let owner = account(lease)?;
        let identity = recovery
            .member_identity_key()
            .map_err(|_| failure("Invalid member identity"))?;
        let mut published = false;
        for workspace in credentials["workspaces"].as_array().into_iter().flatten() {
            if workspace["kind"] != "shared"
                || !matches!(workspace["role"].as_str(), Some("owner" | "admin"))
            {
                continue;
            }
            let id = uuid(text(workspace, "id")?)?;
            let recipients = core
                .api(
                    lease,
                    Method::GET,
                    &format!("/sync/e2ee/workspaces/{id}/recipients"),
                    None,
                )
                .await?;
            let recipients = recipients
                .as_array()
                .filter(|rows| !rows.is_empty())
                .ok_or_else(|| failure("Invalid key recipients"))?;
            if !recipients.iter().any(|row| row["userId"] == owner) {
                return Err(failure("Issuer missing from workspace"));
            }
            let active = credentials["workspaceKeyGrants"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|grant| grant["workspaceId"] == id && grant["isActive"] == true);
            // Members without an encryption identity are skipped; a later pass wraps the active
            // key for them once they publish one, so they never stall everyone else's sync.
            if let Some(active) = active
                && recipients
                    .iter()
                    .filter(|row| !row["publicKey"].is_null())
                    .all(|row| {
                        row["grantedKeyIds"]
                            .as_array()
                            .is_some_and(|ids| ids.contains(&active["keyId"]))
                    })
            {
                continue;
            }
            let key = match active {
                Some(grant) => identity
                    .open_workspace_key(id, owner, &parse_grant(grant)?)
                    .map_err(|_| failure("Cannot open existing workspace key"))?,
                None => WorkspaceKey::generate()
                    .map_err(|_| failure("Cannot generate workspace key"))?,
            };
            let mut grants = Vec::new();
            for recipient in recipients {
                if recipient["publicKey"].is_null() {
                    continue;
                }
                let user = uuid(text(recipient, "userId")?)?;
                let grant = anlg_e2ee::seal_workspace_key_for_member(
                    &key,
                    text(recipient, "publicKey")?,
                    id,
                    user,
                )
                .map_err(|_| failure("Cannot encrypt workspace key for member"))?;
                grants.push(
                    json!({"userId": user, "ephemeralPublicKey": grant.ephemeral_public_key,
                    "nonce": grant.nonce, "ciphertext": grant.ciphertext}),
                );
            }
            let response = core
                .api(
                    lease,
                    Method::PUT,
                    &format!("/sync/e2ee/workspaces/{id}/key"),
                    Some(&json!({"keyId": key.key_id(), "grants": grants})),
                )
                .await?;
            if text(&response, "keyId")? != key.key_id() {
                return Err(failure("Workspace key publication mismatch"));
            }
            published = true;
        }
        Ok(published)
    }

    pub async fn action(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
        mutation: &Mutation,
    ) -> Result<()> {
        let owner = account(lease)?;
        match mutation.operation.action {
            Action::PauseSync => {
                self.pause(Some(owner)).await;
                self.set_enabled(services, false).await?;
            }
            Action::ResumeSync => {
                self.start(core, services, lease).await?;
                self.set_enabled(services, true).await?;
            }
            Action::SyncNow => {
                if !self.hook.replica_transport_configured() {
                    self.start(core, services, lease).await?;
                }
                self.hook.request_manual_replica_sync();
            }
            Action::SetupEncryption => {
                if core
                    .auth
                    .store
                    .read(core.auth.secrets().recovery(owner)?)
                    .await?
                    .is_some()
                {
                    return Err(failure("Encryption is already configured"));
                }
                let slot = core.auth.secrets().pending_recovery(owner)?;
                let key = match core.auth.store.read(slot.clone()).await? {
                    Some(code) => RecoveryKey::parse(&code)
                        .map_err(|_| failure("Invalid pending recovery key"))?,
                    None => {
                        let key = RecoveryKey::generate()
                            .map_err(|_| failure("Secure randomness unavailable"))?;
                        core.auth
                            .store
                            .write(slot.clone(), key.expose_code())
                            .await?;
                        key
                    }
                };
                let identity = core
                    .api(
                        lease,
                        Method::PUT,
                        "/sync/e2ee/identity",
                        Some(&json!({"keyId": key.key_id()})),
                    )
                    .await?;
                if identity["keyId"] != key.key_id() {
                    return Err(failure(
                        "Account already has encryption. Import its recovery key or enroll this device",
                    ));
                }
                self.save_recovery(&core.auth, owner, &key).await?;
                core.auth.store.remove(slot).await?;
            }
            Action::ImportRecoveryKey => {
                let key = RecoveryKey::parse(field(mutation, "recovery_key")?)
                    .map_err(|_| failure("Invalid recovery key"))?;
                let identity = core
                    .api(
                        lease,
                        Method::PUT,
                        "/sync/e2ee/identity",
                        Some(&json!({"keyId": key.key_id()})),
                    )
                    .await?;
                if identity["keyId"] != key.key_id() {
                    return Err(failure("Recovery key does not match this account"));
                }
                self.save_recovery(&core.auth, owner, &key).await?;
            }
            Action::CopyRecoveryKey | Action::ExportRecoveryKey => {
                let key = self.recovery(&core.auth, owner).await?;
                if mutation.operation.action == Action::CopyRecoveryKey {
                    core.host.copy_text(key.expose_code()).await?;
                } else {
                    core.host.export_recovery(key.expose_code()).await?;
                }
            }
            Action::RepairKeychain => {
                self.recovery(&core.auth, owner).await?;
            }
            Action::ConnectLocalLibrary => {
                let _write_guard = self.synced_write_barrier.write().await;
                let binding = anlg_db_app::ensure_cloudsync_workspace_binding(services.db.pool())
                    .await
                    .map_err(|_| failure("Could not read library identity"))?;
                anlg_db_app::connect_local_library(services.db.pool(), owner, &binding)
                    .await
                    .map_err(|_| {
                        failure("Could not connect local library; existing notes retained")
                    })?;
            }
            Action::ReplaceDevice => {
                self.enroll(core, lease, mutation.operation.target_id.as_deref())
                    .await?
            }
            Action::ApproveDevice => {
                let id = uuid(target(mutation)?)?;
                let list = core.api(lease, Method::GET, "/sync/devices", None).await?;
                let device = list["pendingDevices"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["requestId"] == id))
                    .ok_or_else(|| failure("Pending device no longer exists"))?;
                let key = self.recovery(&core.auth, owner).await?;
                seal(core, lease, &key, device).await?;
            }
            Action::RenameDevice | Action::RemoveDevice => {
                let fingerprint = target(mutation)?;
                if !(8..=128).contains(&fingerprint.len())
                    || !fingerprint
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Err(failure("Invalid device fingerprint"));
                }
                if mutation.operation.action == Action::RemoveDevice {
                    core.api(
                        lease,
                        Method::DELETE,
                        &format!("/sync/devices/{fingerprint}"),
                        None,
                    )
                    .await?;
                    if fingerprint == core.auth.transport.config.device_fingerprint {
                        self.pause(Some(owner)).await;
                        self.set_enabled(services, false).await?;
                    }
                } else {
                    core.api(
                        lease,
                        Method::PATCH,
                        &format!("/sync/devices/{fingerprint}"),
                        Some(&json!({"deviceName": field(mutation, "device_name")?})),
                    )
                    .await?;
                }
            }
            _ => return Err(failure("Invalid sync action")),
        }
        Ok(())
    }

    /// `startAutomaticDeviceEnrollment`: once this device syncs, it approves the account's other
    /// devices that are waiting for approval.
    pub async fn approve_pending(&self, core: &Core, lease: &AuthLease) -> Result<()> {
        if self.task.lock().await.is_none() {
            return Ok(());
        }
        self.seal_open_requests(core, lease).await
    }

    /// Seals each open enrollment request, reading the recovery key only when one exists.
    pub(super) async fn seal_open_requests(&self, core: &Core, lease: &AuthLease) -> Result<()> {
        let list = core.api(lease, Method::GET, "/sync/devices", None).await?;
        let now = chrono::Utc::now();
        let open = list["pendingDevices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|device| {
                device["status"] == "pending"
                    && device["expiresAt"]
                        .as_str()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .is_some_and(|at| at > now)
            })
            .collect::<Vec<_>>();
        if open.is_empty() {
            return Ok(());
        }
        let key = self.recovery(&core.auth, account(lease)?).await?;
        for device in open {
            seal(core, lease, &key, device).await?;
        }
        Ok(())
    }

    pub async fn enroll(
        &self,
        core: &Core,
        lease: &AuthLease,
        replace: Option<&str>,
    ) -> Result<()> {
        let owner = account(lease)?;
        let slot = core.auth.secrets().enrollment(owner)?;
        let key = match core.auth.store.read(slot.clone()).await? {
            Some(code) => {
                DeviceEnrollmentKey::parse(&code).map_err(|_| failure("Invalid enrollment key"))?
            }
            None => {
                let key = DeviceEnrollmentKey::generate()
                    .map_err(|_| failure("Secure randomness unavailable"))?;
                core.auth
                    .store
                    .write(slot.clone(), key.expose_code())
                    .await?;
                key
            }
        };
        let result = core
            .api(
                lease,
                Method::POST,
                "/sync/e2ee/device-enrollments",
                Some(&json!({"publicKey": key.public_key(), "replaceFingerprint": replace})),
            )
            .await?;
        let id = uuid(text(&result, "requestId")?)?;
        if result["status"] == "sealed" {
            let package: DeviceEnrollmentPackage =
                serde_json::from_value(result["package"].clone())
                    .map_err(|_| failure("Invalid sealed enrollment"))?;
            let recovery = key
                .open_recovery_key(owner, id, &package)
                .map_err(|_| failure("Device approval failed authentication"))?;
            self.save_recovery(&core.auth, owner, &recovery).await?;
            core.api(
                lease,
                Method::POST,
                &format!("/sync/e2ee/device-enrollments/{id}/consume"),
                Some(&json!({"publicKey": key.public_key()})),
            )
            .await?;
            core.auth.store.remove(slot).await?;
            Ok(())
        } else {
            Err(failure(APPROVAL))
        }
    }

    /// The Sync page's view of this device: preference, block, status, health and log.
    pub async fn state(&self, core: &Core, services: &Services) -> Result<SyncState> {
        let block = self
            .block
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let enabled = self.enabled(services).await?;
        let replica = self.hook.replica_status();
        Ok(SyncState {
            enabled,
            block,
            status: SyncStatus {
                configured: self.hook.replica_transport_configured(),
                running: self.task.lock().await.is_some(),
                last_sync_at_ms: replica.last_sync_at_ms,
                has_unsent_changes: replica.pending_changes,
                consecutive_failures: replica.consecutive_failures,
                activity_paused: self.hook.activity_paused(),
            },
            health: health(services).await,
            fingerprint: core
                .auth
                .transport
                .config
                .device_fingerprint
                .as_str()
                .into(),
            log: self
                .log
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .cloned()
                .collect(),
        })
    }

    /// The Sync page's commands, with shipping's ordering: enabling checks the recovery key
    /// first, and a device change retries a blocked start.
    pub async fn command(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
        command: SyncCommand,
    ) -> Result<Option<zeroize::Zeroizing<String>>> {
        let owner = account(lease)?;
        match command {
            SyncCommand::SetEnabled(false) => {
                self.pause(Some(owner)).await;
                self.set_enabled(services, false).await?;
                self.set_block(None);
                self.record("INFO", "sync paused");
            }
            SyncCommand::SetEnabled(true) => {
                if let Err(error) = self.recovery(&core.auth, owner).await {
                    let block = block_for(&error);
                    self.set_block(Some(block.clone()));
                    // A missing key opens the setup dialog rather than failing the switch.
                    if block == SyncBlock::SetupRequired {
                        return Ok(None);
                    }
                    return Err(error);
                }
                self.start(core, services, lease).await?;
                self.set_enabled(services, true).await?;
            }
            SyncCommand::SyncNow => {
                if !self.hook.replica_transport_configured() {
                    self.start(core, services, lease).await?;
                }
                self.hook.request_manual_replica_sync();
                self.record("INFO", "manual sync requested");
            }
            SyncCommand::CreateRecoveryKey => {
                let slot = core.auth.secrets().pending_recovery(owner)?;
                let key = match core.auth.store.read(slot.clone()).await? {
                    Some(code) => RecoveryKey::parse(&code)
                        .map_err(|_| failure("Invalid pending recovery key"))?,
                    None => {
                        let key = RecoveryKey::generate()
                            .map_err(|_| failure("Secure randomness unavailable"))?;
                        core.auth.store.write(slot, key.expose_code()).await?;
                        key
                    }
                };
                return Ok(Some(key.expose_code()));
            }
            SyncCommand::UseRecoveryKey(code) => {
                let key =
                    RecoveryKey::parse(code.trim()).map_err(|_| failure("Invalid recovery key"))?;
                let claimed = core
                    .api(
                        lease,
                        Method::PUT,
                        "/sync/e2ee/identity",
                        Some(&json!({"keyId": key.key_id()})),
                    )
                    .await;
                let conflict = || {
                    failure(
                        "This account already uses another recovery key. Use the key from your first device.",
                    )
                };
                match claimed {
                    Ok(identity) if identity["keyId"] == key.key_id() => {}
                    Ok(_) | Err(desktop_runtime::ServiceError::Conflict) => return Err(conflict()),
                    Err(_) => return Err(failure("Could not protect this account. Try again.")),
                }
                self.save_recovery(&core.auth, owner, &key).await?;
                core.auth
                    .store
                    .remove(core.auth.secrets().pending_recovery(owner)?)
                    .await?;
                self.set_block(None);
                self.record("INFO", "recovery key saved on this device");
            }
            SyncCommand::DownloadRecoveryKey(code) => core.host.export_recovery(code).await?,
            SyncCommand::RepairKeychain => {
                self.recovery(&core.auth, owner).await?;
                self.set_block(None);
                if self.enabled(services).await? {
                    self.start(core, services, lease).await?;
                }
            }
            SyncCommand::RenameDevice { fingerprint, name } => {
                let name = name.trim();
                if name.is_empty() || name.len() > 128 {
                    return Err(failure("Enter a device name up to 128 bytes"));
                }
                core.api(
                    lease,
                    Method::PATCH,
                    &format!("/sync/devices/{}", device(&fingerprint)?),
                    Some(&json!({"deviceName": name})),
                )
                .await?;
            }
            SyncCommand::RemoveDevice(fingerprint) => {
                core.api(
                    lease,
                    Method::DELETE,
                    &format!("/sync/devices/{}", device(&fingerprint)?),
                    None,
                )
                .await?;
                self.record("INFO", "device disconnected");
                if fingerprint == core.auth.transport.config.device_fingerprint {
                    self.pause(Some(owner)).await;
                    self.set_enabled(services, false).await?;
                } else if self.blocked_by(&SyncBlock::DeviceLimit) {
                    self.start(core, services, lease).await?;
                }
            }
            SyncCommand::ReplaceDevice(fingerprint) => {
                match self.enroll(core, lease, Some(device(&fingerprint)?)).await {
                    Ok(()) => {}
                    Err(error) => {
                        if error.to_string().contains(APPROVAL) {
                            self.set_block(Some(SyncBlock::ApprovalPending));
                        }
                        return Err(error);
                    }
                }
                self.start(core, services, lease).await?;
            }
        }
        Ok(None)
    }

    /// Like shipping, an update-required response stops automatic retries until the next
    /// launch: retrying can't succeed until the app updates.
    pub fn update_required(&self) -> bool {
        self.blocked_by(&SyncBlock::UpdateRequired)
    }

    fn blocked_by(&self, block: &SyncBlock) -> bool {
        self.block
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            == Some(block)
    }
}

fn block_for(error: &desktop_runtime::ServiceError) -> SyncBlock {
    let message = error.to_string();
    if message.contains(SETUP_REQUIRED) {
        SyncBlock::SetupRequired
    } else if message.contains(KEYCHAIN) {
        SyncBlock::KeychainAccess
    } else if message.contains(DEVICE_LIMIT) {
        SyncBlock::DeviceLimit
    } else if message.contains(UPDATE_REQUIRED) {
        SyncBlock::UpdateRequired
    } else if message.contains(APPROVAL) {
        SyncBlock::ApprovalPending
    } else {
        SyncBlock::ActivationFailed(message)
    }
}

/// Seals this account's recovery key for a pending device's enrollment request.
async fn seal(core: &Core, lease: &AuthLease, key: &RecoveryKey, device: &Value) -> Result<()> {
    let id = uuid(text(device, "requestId")?)?;
    let package = anlg_e2ee::seal_recovery_key_for_device(
        key,
        text(device, "publicKey")?,
        account(lease)?,
        id,
    )
    .map_err(|_| failure("Could not seal device approval"))?;
    core.api(
        lease,
        Method::POST,
        &format!("/sync/e2ee/device-enrollments/{id}/seal"),
        Some(&serde_json::to_value(package).map_err(|_| failure("Invalid enrollment package"))?),
    )
    .await?;
    Ok(())
}

fn now_secs() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

fn credential_expiry(value: &Value) -> Option<u64> {
    let raw = value["expiresAt"].as_str()?;
    let parsed = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
    u64::try_from(parsed.timestamp()).ok().filter(|ts| *ts > 0)
}

fn refresh_deadline(now: u64, expires_at: u64) -> u64 {
    let remaining = expires_at.saturating_sub(now);
    let lead = (remaining / 5).clamp(1, 120);
    expires_at.saturating_sub(lead)
}

fn device(fingerprint: &str) -> Result<&str> {
    if !(8..=128).contains(&fingerprint.len())
        || !fingerprint
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(failure("Invalid device fingerprint"));
    }
    Ok(fingerprint)
}

/// `SyncHealthSection`'s counts: notes with an unresolved version from another device, and
/// encrypted records this build parked.
async fn health(services: &Services) -> SyncHealth {
    let pool = services.db.pool();
    let conflicted_notes = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(DISTINCT row_id) FROM e2ee_field_conflicts WHERE resolved_at IS NULL \
         AND ((table_name = 'session_documents' AND field_name = 'body') \
         OR (table_name = 'sessions' AND field_name = 'title'))",
    )
    .fetch_one(pool)
    .await
    .unwrap_or_default();
    let parked = sqlx::query_as::<_, (String, i64)>(
        "SELECT reason, COUNT(*) FROM e2ee_parked_records GROUP BY reason",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let count = |reasons: &[&str]| {
        parked
            .iter()
            .filter(|(reason, _)| reasons.contains(&reason.as_str()))
            .map(|(_, count)| *count)
            .sum::<i64>() as u32
    };
    SyncHealth {
        conflicted_notes: conflicted_notes as u32,
        pending_update: count(&["unknown_table", "unknown_field"]),
        too_large: count(&["too_large"]),
    }
}

fn projection(value: &Value, account: &str) -> Result<CloudsyncWorkspaceProjection> {
    if value["personalWorkspaceId"]
        .as_str()
        .is_some_and(|id| id != account)
    {
        return Err(failure("Invalid personal workspace"));
    }
    let mut workspaces = Vec::new();
    for row in value["workspaces"].as_array().into_iter().flatten() {
        workspaces.push(CloudsyncWorkspaceProjectionEntry {
            id: uuid(text(row, "id")?)?.into(),
            owner_user_id: uuid(text(row, "ownerUserId")?)?.into(),
            kind: text(row, "kind")?.into(),
            name: row["name"].as_str().unwrap_or_default().into(),
            membership_id: uuid(text(row, "membershipId")?)?.into(),
            role: text(row, "role")?.into(),
            membership_created_at: text(row, "membershipCreatedAt")?.into(),
            membership_updated_at: text(row, "membershipUpdatedAt")?.into(),
            created_at: text(row, "createdAt")?.into(),
            updated_at: text(row, "updatedAt")?.into(),
        });
    }
    let projection = CloudsyncWorkspaceProjection {
        account_user_id: account.into(),
        personal_workspace_id: account.into(),
        workspaces,
    };
    anlg_db_app::validate_cloudsync_workspace_projection(&projection)
        .map_err(|_| failure("Invalid workspace projection"))?;
    Ok(projection)
}

fn parse_grant(value: &Value) -> Result<WorkspaceKeyGrant> {
    Ok(WorkspaceKeyGrant {
        key_id: text(value, "keyId")?.into(),
        ephemeral_public_key: text(value, "ephemeralPublicKey")?.into(),
        nonce: text(value, "nonce")?.into(),
        ciphertext: text(value, "ciphertext")?.into(),
    })
}

fn keyrings(
    value: &Value,
    recovery: &RecoveryKey,
    projection: &CloudsyncWorkspaceProjection,
) -> Result<HashMap<String, WorkspaceKeyring>> {
    let identity = recovery
        .member_identity_key()
        .map_err(|_| failure("Invalid member identity"))?;
    let shared: HashSet<_> = projection
        .workspaces
        .iter()
        .filter(|workspace| workspace.kind == "shared")
        .map(|workspace| workspace.id.as_str())
        .collect();
    let mut generations: HashMap<String, Vec<(bool, WorkspaceKey)>> = HashMap::new();
    for grant in value["workspaceKeyGrants"].as_array().into_iter().flatten() {
        let workspace = text(grant, "workspaceId")?;
        if !shared.contains(workspace) {
            return Err(failure("Key grant targets unavailable workspace"));
        }
        let key = identity
            .open_workspace_key(workspace, &projection.account_user_id, &parse_grant(grant)?)
            .map_err(|_| failure("Workspace key grant failed authentication"))?;
        generations
            .entry(workspace.into())
            .or_default()
            .push((grant["isActive"] == true, key));
    }
    let mut result = HashMap::new();
    for workspace in shared {
        let mut keys = generations
            .remove(workspace)
            .ok_or_else(|| failure("Waiting for workspace encryption approval"))?;
        if keys.iter().filter(|(active, _)| *active).count() != 1 {
            return Err(failure("Invalid workspace key generations"));
        }
        let index = keys
            .iter()
            .position(|(active, _)| *active)
            .ok_or_else(|| failure("Missing active workspace key"))?;
        let mut ring = WorkspaceKeyring::new(keys.remove(index).1);
        for (_, key) in keys {
            ring.insert_retired(key);
        }
        result.insert(workspace.into(), ring);
    }
    Ok(result)
}

fn shared_keyrings_from_rpc(
    rows: &Value,
    recovery: &RecoveryKey,
    account_user_id: &str,
    required_workspaces: &HashSet<&str>,
) -> Result<HashMap<String, WorkspaceKeyring>> {
    let identity = recovery
        .member_identity_key()
        .map_err(|_| failure("Invalid member identity"))?;
    let mut generations: HashMap<String, Vec<(bool, WorkspaceKey)>> = HashMap::new();
    for grant in rows.as_array().into_iter().flatten() {
        let workspace = text(grant, "workspace_id")?;
        if !required_workspaces.contains(workspace) {
            continue;
        }
        let parsed = WorkspaceKeyGrant {
            key_id: text(grant, "key_id")?.into(),
            ephemeral_public_key: text(grant, "ephemeral_public_key")?.into(),
            nonce: text(grant, "nonce")?.into(),
            ciphertext: text(grant, "ciphertext")?.into(),
        };
        let key = identity
            .open_workspace_key(workspace, account_user_id, &parsed)
            .map_err(|_| failure("Workspace key grant failed authentication"))?;
        generations
            .entry(workspace.into())
            .or_default()
            .push((grant["is_active"] == true, key));
    }
    let mut result = HashMap::new();
    for (workspace, mut keys) in generations {
        if keys.iter().filter(|(active, _)| *active).count() != 1 {
            continue;
        }
        if let Some(index) = keys.iter().position(|(active, _)| *active) {
            let mut ring = WorkspaceKeyring::new(keys.remove(index).1);
            for (_, key) in keys {
                ring.insert_retired(key);
            }
            result.insert(workspace, ring);
        }
    }
    Ok(result)
}
