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
    DeviceEnrollmentApprover, DeviceEnrollmentKey, DeviceEnrollmentNonce, DeviceEnrollmentPackage,
    RecoveryKey, WorkspaceKey, WorkspaceKeyGrant, WorkspaceKeyring,
};
use desktop_runtime::{CancellationToken, Result, ServiceError, Services};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::RwLock;

use super::{
    Core, account,
    auth::{Auth, AuthLease},
    calls::{
        ApprovalCode, DeviceRequest, REQUEST_CHANGED, REVIEWED_ELSEWHERE, SyncBlock, SyncCommand,
        SyncHealth, SyncState, SyncStatus, UNVERIFIED_DEVICE,
    },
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
const APPROVAL_DENIED: &str = "Another device denied this request";
const APPROVAL_INTERRUPTED: &str = "Approval was interrupted. Try again to get a new code";
const APPROVAL_CANCELLED: &str = "Approval cancelled";
/// Sent by clients that seal the recovery key only after the user confirmed a verification
/// code; the API lists pending device requests only to them.
const DEVICE_APPROVAL: (&str, &str) = ("x-anarlog-device-approval", "explicit-v1");
const LOG_LIMIT: usize = 200;
const ENABLED: &str = "cloud_sync_enabled";

/// Explicit key-retention policy when stopping or pausing replica synchronization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyRetention<'a> {
    /// Wipe both `E2eeSyncHook` and all cached attachment keys (sign-out, account switch,
    /// auth expiry, shutdown). Never preserves or re-caches keys.
    ClearAll,
    /// Stop replica tasks and clear `E2eeSyncHook`, preserving decrypted workspace keys ONLY if
    /// they belong to `account` for authenticated `DeleteOnly` attachment cleanup.
    PreserveForAccount(&'a str),
}

impl KeyRetention<'_> {
    fn retain(self, keys: DeleteOnlyKeys) -> Option<DeleteOnlyKeys> {
        match self {
            Self::ClearAll => None,
            Self::PreserveForAccount(account) if keys.account == account => Some(keys),
            Self::PreserveForAccount(_) => None,
        }
    }

    fn retain_opt(self, keys: Option<DeleteOnlyKeys>) -> Option<DeleteOnlyKeys> {
        keys.and_then(|keys| self.retain(keys))
    }
}

/// Decrypted workspace keyrings held strictly for authenticated `DeleteOnly` attachment cleanup
/// while CloudSync replication is paused, configuring, or blocked for the same signed-in account.
struct DeleteOnlyKeys {
    account: String,
    keys: HashMap<String, WorkspaceKeyring>,
}

impl DeleteOnlyKeys {
    fn new(account: impl Into<String>, keys: HashMap<String, WorkspaceKeyring>) -> Option<Self> {
        if keys.is_empty() {
            return None;
        }
        Some(Self {
            account: account.into(),
            keys,
        })
    }

    fn merge(&mut self, keys: HashMap<String, WorkspaceKeyring>) {
        self.keys.extend(keys);
    }

    fn key_for(&self, account: &str, remote_ws_id: &str) -> Option<WorkspaceKey> {
        (self.account == account)
            .then(|| {
                self.keys
                    .get(remote_ws_id)
                    .map(|ring| ring.active().clone())
            })
            .flatten()
    }
}

fn merge_delete_only_keys(
    slot: &mut Option<DeleteOnlyKeys>,
    owner: &str,
    keys: HashMap<String, WorkspaceKeyring>,
) {
    if keys.is_empty() {
        return;
    }
    match slot.as_mut() {
        Some(existing) if existing.account == owner => existing.merge(keys),
        _ => *slot = DeleteOnlyKeys::new(owner, keys),
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Owned background tasks for an active replica sync session.
struct ReplicaRuntime {
    task: ReplicaSyncTask,
    watch: WitnessWatchTask,
    telemetry_task: AbortOnDrop,
}

impl ReplicaRuntime {
    async fn stop(self) {
        drop(self.telemetry_task);
        self.task.stop().await;
        self.watch.stop().await;
    }
}

struct ActiveReplica {
    account: String,
    access_token: zeroize::Zeroizing<String>,
    refresh_at: u64,
    runtime: ReplicaRuntime,
    /// Mirror of active workspace keys owned by this account so pausing to `DeleteOnly`
    /// transitions cleanly without scraping unowned hook state.
    attachment_keys: DeleteOnlyKeys,
}

/// Account-scoped pause mode when CloudSync replication is stopped for the signed-in account
/// while allowing authenticated `DeleteOnly` attachment cleanup.
struct DeleteOnlyState {
    account: String,
    keys: Option<DeleteOnlyKeys>,
}

/// Account-scoped sync block (`UpdateRequired`, `DeviceLimit`, `ApprovalPending`,
/// `KeychainAccess`, `SetupRequired`, `ActivationFailed`). Cleared on sign-out, account switch,
/// auth expiry, and shutdown so one account cannot lock out another.
struct BlockedState {
    account: String,
    block: SyncBlock,
    delete_only: Option<DeleteOnlyKeys>,
}

struct ConfiguringState {
    account: String,
    generation: u64,
    cancel: CancellationToken,
    delete_only: Option<DeleteOnlyKeys>,
}

struct TeardownState {
    generation: u64,
}

#[derive(Default)]
enum SyncPhase {
    #[default]
    Stopped,
    Configuring(ConfiguringState),
    Running(Box<ActiveReplica>),
    Paused(DeleteOnlyState),
    Blocked(BlockedState),
    Teardown(TeardownState),
}

impl SyncPhase {
    fn take_resources(
        self,
        retention: KeyRetention<'_>,
    ) -> (
        Option<ReplicaRuntime>,
        Option<DeleteOnlyKeys>,
        Option<CancellationToken>,
    ) {
        match self {
            Self::Stopped | Self::Teardown(_) => (None, None, None),
            Self::Configuring(cfg) => (
                None,
                retention.retain_opt(cfg.delete_only),
                Some(cfg.cancel),
            ),
            Self::Running(active) => (
                Some(active.runtime),
                retention.retain(active.attachment_keys),
                None,
            ),
            Self::Paused(paused) => (None, retention.retain_opt(paused.keys), None),
            Self::Blocked(blocked) => (None, retention.retain_opt(blocked.delete_only), None),
        }
    }
}

#[derive(Default)]
struct SyncLifecycle {
    generation: u64,
    stop_epoch: u64,
    teardown_requests: u64,
    teardown_cancel: CancellationToken,
    phase: SyncPhase,
}

enum StopTarget<'a> {
    Stopped,
    Paused(&'a str),
    Blocked(&'a str, SyncBlock),
}

impl StopTarget<'_> {
    fn into_phase(self, keys: Option<DeleteOnlyKeys>) -> SyncPhase {
        match self {
            Self::Stopped => {
                drop(keys);
                SyncPhase::Stopped
            }
            Self::Paused(account) => SyncPhase::Paused(DeleteOnlyState {
                account: account.to_owned(),
                keys,
            }),
            Self::Blocked(account, block) => SyncPhase::Blocked(BlockedState {
                account: account.to_owned(),
                block,
                delete_only: keys,
            }),
        }
    }
}

struct ConfigureSession {
    generation: u64,
    stop_epoch: u64,
    cancel: CancellationToken,
}

/// Cleans up `SyncPhase::Configuring` synchronously if `Sync::start` is dropped mid-flight
/// (for example, when `CloudServices::refresh` is cancelled on shutdown).
struct ConfigureGuard<'a> {
    sync: &'a Sync,
    generation: u64,
    armed: bool,
}

impl<'a> ConfigureGuard<'a> {
    fn new(sync: &'a Sync, generation: u64) -> Self {
        Self {
            sync,
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConfigureGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut lifecycle = self.sync.lock_lifecycle();
        if matches!(&lifecycle.phase, SyncPhase::Configuring(cfg) if cfg.generation == self.generation)
        {
            self.sync.hook.clear();
            lifecycle.phase = SyncPhase::Stopped;
        }
    }
}

/// Epoch-bound cancellation ticket captured before acquiring `Core::mutations` so a refresh or
/// attachment-cleanup key unlock started before a teardown/sign-out cannot commit after it.
pub(super) struct SyncTicket {
    stop_epoch: u64,
    cancel: CancellationToken,
}

impl SyncTicket {
    pub(super) async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(super) fn check(&self, sync: &Sync) -> Result<()> {
        let lifecycle = sync.lock_lifecycle();
        if self.cancel.is_cancelled() || lifecycle.stop_epoch != self.stop_epoch {
            Err(ServiceError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// This device's request for another device's approval. The nonce behind the commitment it
/// registered lives only in memory, so each sync activation commits to a fresh one.
struct Enrollment {
    account: String,
    public_key: String,
    nonce: DeviceEnrollmentNonce,
    /// Identifies this attempt: a response to an earlier one never changes it.
    commitment: String,
    /// The first approver key seen for `nonce`: the nonce is revealed for no other, and only
    /// a recovery key it sealed is accepted.
    approver: Option<String>,
    code: Option<String>,
    /// The user confirmed that the other device shows `code`.
    confirmed: bool,
    /// The sealed package is being opened and saved; cancelling no longer stops it.
    finishing: bool,
    /// Set once the request was denied, interrupted or cancelled; only a new request continues.
    stopped: Option<&'static str>,
}

impl Enrollment {
    fn stop(&mut self, reason: &'static str) {
        self.stopped = Some(reason);
        self.code = None;
    }
}

/// A request this device reviews: the approver key whose public half it sent, and the key and
/// commitment listed when the review started. Approving seals to that key with that approver
/// key, and only after the code was shown.
struct Review {
    account: String,
    approver: DeviceEnrollmentApprover,
    public_key: String,
    commitment: String,
    verified: bool,
}

#[derive(Default)]
pub(super) struct Sync {
    hook: Arc<E2eeSyncHook>,
    synced_write_barrier: Arc<RwLock<()>>,
    lifecycle: std::sync::Mutex<SyncLifecycle>,
    log: std::sync::Mutex<VecDeque<String>>,
    enrollment: std::sync::Mutex<Option<Enrollment>>,
    reviews: std::sync::Mutex<HashMap<String, Review>>,
}

impl Drop for Sync {
    fn drop(&mut self) {
        self.hook.clear();
    }
}

impl Sync {
    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, SyncLifecycle> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn lock_enrollment(&self) -> std::sync::MutexGuard<'_, Option<Enrollment>> {
        self.enrollment
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn lock_reviews(&self) -> std::sync::MutexGuard<'_, HashMap<String, Review>> {
        self.reviews
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn hook(&self) -> Arc<E2eeSyncHook> {
        self.hook.clone()
    }

    pub fn replica_status(&self) -> anlg_db_sync::ReplicaSyncStatus {
        self.hook.replica_status()
    }

    pub fn is_configured_for(&self, owner: &str) -> bool {
        self.is_running_for(owner)
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.lock_lifecycle().phase, SyncPhase::Stopped)
    }

    fn is_running_for(&self, owner: &str) -> bool {
        let lifecycle = self.lock_lifecycle();
        matches!(&lifecycle.phase, SyncPhase::Running(active) if active.account == owner)
            && self.hook.replica_transport_configured()
    }

    pub(super) fn begin_ticket(&self) -> SyncTicket {
        let lifecycle = self.lock_lifecycle();
        SyncTicket {
            stop_epoch: lifecycle.stop_epoch,
            cancel: lifecycle.teardown_cancel.child_token(),
        }
    }

    /// Signals cancellation to any in-flight sync configuration, refresh, or attachment-key
    /// unlock and advances `stop_epoch` so pre-teardown work cannot commit after acquiring
    /// `Core::mutations`.
    pub(super) fn begin_teardown_request(&self) -> u64 {
        let (seq, previous_cancel, cfg_cancel) = {
            let mut lifecycle = self.lock_lifecycle();
            lifecycle.stop_epoch = lifecycle.stop_epoch.wrapping_add(1);
            lifecycle.generation = lifecycle.generation.wrapping_add(1);
            lifecycle.teardown_requests = lifecycle.teardown_requests.wrapping_add(1);
            let seq = lifecycle.teardown_requests;
            let previous =
                std::mem::replace(&mut lifecycle.teardown_cancel, CancellationToken::new());
            let cfg_cancel = match &lifecycle.phase {
                SyncPhase::Configuring(cfg) => Some(cfg.cancel.clone()),
                _ => None,
            };
            (seq, previous, cfg_cancel)
        };
        previous_cancel.cancel();
        if let Some(cancel) = cfg_cancel {
            cancel.cancel();
        }
        seq
    }

    pub(super) fn teardown_requests(&self) -> u64 {
        self.lock_lifecycle().teardown_requests
    }

    pub fn workspace_key(
        &self,
        account_id: Option<&str>,
        remote_ws_id: &str,
    ) -> Option<WorkspaceKey> {
        let account = account_id?;
        let lifecycle = self.lock_lifecycle();
        match &lifecycle.phase {
            SyncPhase::Running(active) if active.account == account => self
                .hook
                .workspace_key(remote_ws_id)
                .or_else(|| active.attachment_keys.key_for(account, remote_ws_id)),
            SyncPhase::Paused(paused) => paused
                .keys
                .as_ref()
                .and_then(|keys| keys.key_for(account, remote_ws_id)),
            SyncPhase::Configuring(cfg) => cfg
                .delete_only
                .as_ref()
                .and_then(|keys| keys.key_for(account, remote_ws_id)),
            SyncPhase::Blocked(blocked) => blocked
                .delete_only
                .as_ref()
                .and_then(|keys| keys.key_for(account, remote_ws_id)),
            SyncPhase::Stopped | SyncPhase::Teardown(_) | SyncPhase::Running(_) => None,
        }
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
        let snapshot = self.hook.snapshot();
        let mut lifecycle = self.lock_lifecycle();
        match &mut lifecycle.phase {
            SyncPhase::Running(active) if active.account == account_id => {
                active.attachment_keys.merge(snapshot);
            }
            SyncPhase::Paused(paused) if paused.account == account_id => {
                merge_delete_only_keys(&mut paused.keys, account_id, snapshot);
            }
            SyncPhase::Blocked(blocked) if blocked.account == account_id => {
                merge_delete_only_keys(&mut blocked.delete_only, account_id, snapshot);
            }
            SyncPhase::Configuring(cfg) if cfg.account == account_id => {
                merge_delete_only_keys(&mut cfg.delete_only, account_id, snapshot);
            }
            _ => {
                lifecycle.phase = SyncPhase::Paused(DeleteOnlyState {
                    account: account_id.to_owned(),
                    keys: DeleteOnlyKeys::new(account_id, snapshot),
                });
            }
        }
        Ok(())
    }

    pub fn synced_write_guard(&self) -> Arc<RwLock<()>> {
        self.synced_write_barrier.clone()
    }

    async fn transition_to(&self, retention: KeyRetention<'_>, target: StopTarget<'_>) {
        let mut target = Some(target);
        let (runtime, preserved_keys, teardown_generation, entry_stop_epoch, cancels) = {
            let mut lifecycle = self.lock_lifecycle();
            let mut cancels = Vec::new();
            if matches!(retention, KeyRetention::ClearAll) {
                lifecycle.stop_epoch = lifecycle.stop_epoch.wrapping_add(1);
                cancels.push(std::mem::replace(
                    &mut lifecycle.teardown_cancel,
                    CancellationToken::new(),
                ));
            }
            let entry_stop_epoch = lifecycle.stop_epoch;
            lifecycle.generation = lifecycle.generation.wrapping_add(1);
            let teardown_generation = lifecycle.generation;
            let old_phase = std::mem::replace(
                &mut lifecycle.phase,
                SyncPhase::Teardown(TeardownState {
                    generation: teardown_generation,
                }),
            );
            let (runtime, preserved_keys, cfg_cancel) = old_phase.take_resources(retention);
            if let Some(cancel) = cfg_cancel {
                cancels.push(cancel);
            }
            self.hook.clear();
            if runtime.is_none() {
                if let Some(target) = target.take() {
                    lifecycle.phase = target.into_phase(preserved_keys);
                }
                (None, None, teardown_generation, entry_stop_epoch, cancels)
            } else {
                (
                    runtime,
                    preserved_keys,
                    teardown_generation,
                    entry_stop_epoch,
                    cancels,
                )
            }
        };
        for cancel in cancels {
            cancel.cancel();
        }
        let Some(runtime) = runtime else {
            return;
        };
        runtime.stop().await;
        let mut lifecycle = self.lock_lifecycle();
        if matches!(&lifecycle.phase, SyncPhase::Teardown(state) if state.generation == teardown_generation)
        {
            if lifecycle.stop_epoch == entry_stop_epoch
                && let Some(target) = target.take()
            {
                lifecycle.phase = target.into_phase(preserved_keys);
            } else {
                lifecycle.phase = SyncPhase::Stopped;
            }
        }
    }

    async fn enter_configuring(
        &self,
        owner: &str,
        ticket: &SyncTicket,
    ) -> Result<ConfigureSession> {
        let retention = KeyRetention::PreserveForAccount(owner);
        let (runtime, preserved_keys, teardown_generation, entry_stop_epoch, cfg_cancel) = {
            let mut lifecycle = self.lock_lifecycle();
            if ticket.is_cancelled() || lifecycle.stop_epoch != ticket.stop_epoch {
                return Err(ServiceError::Cancelled);
            }
            let entry_stop_epoch = ticket.stop_epoch;
            lifecycle.generation = lifecycle.generation.wrapping_add(1);
            let teardown_generation = lifecycle.generation;
            let old_phase = std::mem::replace(
                &mut lifecycle.phase,
                SyncPhase::Teardown(TeardownState {
                    generation: teardown_generation,
                }),
            );
            let (runtime, preserved_keys, cfg_cancel) = old_phase.take_resources(retention);
            self.hook.clear();
            if runtime.is_none() {
                let cancel = ticket.cancel.child_token();
                lifecycle.phase = SyncPhase::Configuring(ConfiguringState {
                    account: owner.to_owned(),
                    generation: teardown_generation,
                    cancel: cancel.clone(),
                    delete_only: preserved_keys,
                });
                drop(lifecycle);
                if let Some(old) = cfg_cancel {
                    old.cancel();
                }
                return Ok(ConfigureSession {
                    generation: teardown_generation,
                    stop_epoch: entry_stop_epoch,
                    cancel,
                });
            }
            (
                runtime,
                preserved_keys,
                teardown_generation,
                entry_stop_epoch,
                cfg_cancel,
            )
        };
        if let Some(old) = cfg_cancel {
            old.cancel();
        }
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        let mut lifecycle = self.lock_lifecycle();
        let still_teardown = matches!(
            &lifecycle.phase,
            SyncPhase::Teardown(state) if state.generation == teardown_generation
        );
        if !still_teardown || ticket.is_cancelled() || lifecycle.stop_epoch != entry_stop_epoch {
            if still_teardown {
                lifecycle.phase = SyncPhase::Stopped;
            }
            return Err(ServiceError::Cancelled);
        }
        lifecycle.generation = lifecycle.generation.wrapping_add(1);
        let generation = lifecycle.generation;
        let cancel = ticket.cancel.child_token();
        lifecycle.phase = SyncPhase::Configuring(ConfiguringState {
            account: owner.to_owned(),
            generation,
            cancel: cancel.clone(),
            delete_only: preserved_keys,
        });
        Ok(ConfigureSession {
            generation,
            stop_epoch: entry_stop_epoch,
            cancel,
        })
    }

    fn finish_configure_blocked(&self, owner: &str, session: &ConfigureSession, block: SyncBlock) {
        let mut lifecycle = self.lock_lifecycle();
        if lifecycle.stop_epoch != session.stop_epoch || session.cancel.is_cancelled() {
            self.hook.clear();
            if matches!(&lifecycle.phase, SyncPhase::Configuring(cfg) if cfg.generation == session.generation)
            {
                lifecycle.phase = SyncPhase::Stopped;
            }
            return;
        }
        self.hook.clear();
        let old_phase = std::mem::replace(&mut lifecycle.phase, SyncPhase::Stopped);
        let delete_only = match old_phase {
            SyncPhase::Configuring(cfg) if cfg.generation == session.generation => {
                KeyRetention::PreserveForAccount(owner).retain_opt(cfg.delete_only)
            }
            _ => None,
        };
        lifecycle.phase = SyncPhase::Blocked(BlockedState {
            account: owner.to_owned(),
            block,
            delete_only,
        });
    }

    /// Stops active CloudSync replication while preserving unlocked workspace keys for
    /// authenticated `DeleteOnly` attachment cleanup for the same signed-in account.
    pub async fn pause(&self, owner: &str) {
        self.transition_to(
            KeyRetention::PreserveForAccount(owner),
            StopTarget::Paused(owner),
        )
        .await;
    }

    /// Stops active CloudSync replication and enters an account-scoped blocked state while
    /// preserving `DeleteOnly` cleanup keys belonging to the same signed-in account.
    async fn block(&self, owner: &str, block: SyncBlock) {
        self.transition_to(
            KeyRetention::PreserveForAccount(owner),
            StopTarget::Blocked(owner, block),
        )
        .await;
    }

    fn clear_block_for(&self, owner: &str) {
        let mut lifecycle = self.lock_lifecycle();
        if matches!(&lifecycle.phase, SyncPhase::Blocked(_)) {
            let old = std::mem::replace(&mut lifecycle.phase, SyncPhase::Stopped);
            if let SyncPhase::Blocked(blocked) = old
                && blocked.account == owner
                && let Some(keys) = blocked.delete_only
            {
                lifecycle.phase = SyncPhase::Paused(DeleteOnlyState {
                    account: owner.to_owned(),
                    keys: Some(keys),
                });
            }
        }
    }

    /// Full sync teardown for sign-out, account switch, auth expiry, and shutdown: stops
    /// replication, clears any account-scoped block, and wipes all cached workspace keys.
    pub async fn stop(&self) {
        *self.lock_enrollment() = None;
        self.lock_reviews().clear();
        self.transition_to(KeyRetention::ClearAll, StopTarget::Stopped)
            .await;
    }

    fn verify_cleanup_epoch(
        &self,
        core: &Core,
        lease: &AuthLease,
        owner: &str,
        ticket: &SyncTicket,
    ) -> Result<()> {
        lease.check()?;
        let identity = core.auth.identity();
        if identity.account_id.as_deref() != Some(owner)
            || identity.generation != lease.identity.generation
        {
            return Err(ServiceError::Cancelled);
        }
        ticket.check(self)
    }

    fn commit_cleanup_keys(
        &self,
        core: &Core,
        lease: &AuthLease,
        owner: &str,
        ticket: &SyncTicket,
        keys: HashMap<String, WorkspaceKeyring>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut lifecycle = self.lock_lifecycle();
        lease.check()?;
        let identity = core.auth.identity();
        if identity.account_id.as_deref() != Some(owner)
            || identity.generation != lease.identity.generation
        {
            return Err(ServiceError::Cancelled);
        }
        if ticket.is_cancelled() || lifecycle.stop_epoch != ticket.stop_epoch {
            return Err(ServiceError::Cancelled);
        }
        match &mut lifecycle.phase {
            SyncPhase::Running(active) if active.account == owner => {
                active.attachment_keys.merge(keys);
            }
            SyncPhase::Paused(paused) if paused.account == owner => {
                merge_delete_only_keys(&mut paused.keys, owner, keys);
            }
            SyncPhase::Blocked(blocked) if blocked.account == owner => {
                merge_delete_only_keys(&mut blocked.delete_only, owner, keys);
            }
            SyncPhase::Configuring(cfg) if cfg.account == owner => {
                merge_delete_only_keys(&mut cfg.delete_only, owner, keys);
            }
            SyncPhase::Stopped | SyncPhase::Paused(_) | SyncPhase::Blocked(_) => {
                lifecycle.phase = SyncPhase::Paused(DeleteOnlyState {
                    account: owner.to_owned(),
                    keys: DeleteOnlyKeys::new(owner, keys),
                });
            }
            SyncPhase::Running(_) | SyncPhase::Configuring(_) | SyncPhase::Teardown(_) => {
                return Err(ServiceError::Cancelled);
            }
        }
        Ok(())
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
        lease.check()?;
        let owner = account(lease)?;
        let ticket = self.begin_ticket();
        self.verify_cleanup_epoch(core, lease, owner, &ticket)?;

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

        let recovery = tokio::select! {
            biased;
            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
            _ = lease.cancelled.cancelled() => return Err(ServiceError::Cancelled),
            result = self.recovery(&core.auth, owner) => match result {
                Ok(recovery) => recovery,
                Err(error) if block_for(&error) == SyncBlock::SetupRequired => return Ok(false),
                Err(error) => return Err(error),
            },
        };
        self.verify_cleanup_epoch(core, lease, owner, &ticket)?;

        let personal_key = recovery
            .workspace_key(owner)
            .map_err(|_| failure("Invalid workspace key"))?;
        let mut unlocked = HashMap::from([(owner.to_owned(), WorkspaceKeyring::new(personal_key))]);

        let missing_shared: HashSet<&str> = targets
            .into_iter()
            .filter(|workspace| {
                *workspace != owner && self.workspace_key(Some(owner), workspace).is_none()
            })
            .collect();
        if !missing_shared.is_empty() {
            let rpc_result = tokio::select! {
                biased;
                _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                _ = lease.cancelled.cancelled() => return Err(ServiceError::Cancelled),
                result = core.rpc(lease, "list_all_my_workspace_e2ee_grants", json!({})) => result,
            };
            match rpc_result {
                Ok(rows) => {
                    match shared_keyrings_from_rpc(&rows, &recovery, owner, &missing_shared) {
                        Ok(shared) => unlocked.extend(shared),
                        Err(error) => {
                            tracing::warn!(%error, "could not open shared workspace key grants for attachment cleanup");
                        }
                    }
                }
                Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                Err(error) => {
                    tracing::warn!(%error, "could not fetch shared workspace key grants for attachment cleanup");
                }
            }
        }

        // Acquire `Core::mutations` only for the synchronous commit so network/keychain I/O
        // never blocks sync settings commands with `Busy`, while still serializing against
        // sign-out/account-switch teardown between `sync.stop()` and `auth.sign_out()`.
        let _guard = tokio::select! {
            biased;
            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
            _ = lease.cancelled.cancelled() => return Err(ServiceError::Cancelled),
            guard = core.mutations.lock() => guard,
        };
        self.commit_cleanup_keys(core, lease, owner, &ticket, unlocked)?;
        Ok(true)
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

    async fn managed(&self, services: &Services) -> Result<bool> {
        let rows = services
            .executor
            .execute(
                "SELECT 1 FROM managed_app_settings WHERE id = ?1".into(),
                vec![json!(ENABLED)],
            )
            .await
            .map_err(|_| failure("Could not read the sync preference"))?;
        Ok(!rows.is_empty())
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
        ticket: &SyncTicket,
    ) -> Result<()> {
        ticket.check(self)?;
        let owner = account(lease)?;
        if self.blocked_by(owner, &SyncBlock::UpdateRequired) {
            return Ok(());
        }
        run_cancellable(
            lease,
            services,
            &ticket.cancel,
            self.carry_legacy_switch(&core.auth, owner, services),
        )
        .await?;
        let enabled =
            run_cancellable(lease, services, &ticket.cancel, self.enabled(services)).await?;
        ticket.check(self)?;
        if !enabled {
            let approving = matches!(
                &self.lock_lifecycle().phase,
                SyncPhase::Blocked(state) if state.account == owner && is_approval(&state.block)
            );
            if !approving {
                self.pause(owner).await;
            }
            return Ok(());
        }
        if !force && self.session_fresh(lease)? {
            return Ok(());
        }
        match self.start_with_ticket(core, services, lease, ticket).await {
            Err(error) if block_for(&error) == SyncBlock::SetupRequired => Ok(()),
            result => result,
        }
    }

    fn session_fresh(&self, lease: &AuthLease) -> Result<bool> {
        if !self.hook.replica_transport_configured() {
            return Ok(false);
        }
        let owner = account(lease)?;
        let token = lease.access_token()?;
        let now = now_secs();
        let lifecycle = self.lock_lifecycle();
        Ok(matches!(
            &lifecycle.phase,
            SyncPhase::Running(active)
                if active.account == owner
                    && active.access_token.as_str() == token
                    && now < active.refresh_at
        ))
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
        let ticket = self.begin_ticket();
        self.start_with_ticket(core, services, lease, &ticket).await
    }

    async fn start_with_ticket(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
        ticket: &SyncTicket,
    ) -> Result<()> {
        let owner = match account(lease) {
            Ok(owner) => owner,
            Err(error) => {
                self.stop().await;
                return Err(error);
            }
        };
        let session = self.enter_configuring(owner, ticket).await?;
        let mut guard = ConfigureGuard::new(self, session.generation);
        let result = self.configure(core, services, lease, &session).await;
        guard.disarm();
        match &result {
            Ok(()) => {
                self.record("INFO", "encrypted sync started");
            }
            Err(ServiceError::Cancelled) => {
                // A transition that cancelled this configure, such as the block a cancelled
                // approval sets, already chose the phase; stopping would undo it.
                let replaced = !matches!(
                    &self.lock_lifecycle().phase,
                    SyncPhase::Configuring(cfg) if cfg.generation == session.generation
                );
                if !replaced {
                    self.stop().await;
                }
            }
            Err(error) => {
                let block = block_for(error);
                self.finish_configure_blocked(owner, &session, block);
                self.record("WARN", &format!("sync could not start: {error}"));
            }
        }
        result
    }

    async fn configure(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
        session: &ConfigureSession,
    ) -> Result<()> {
        let owner = account(lease)?;
        let recovery = match run_cancellable(
            lease,
            services,
            &session.cancel,
            self.recovery(&core.auth, owner),
        )
        .await
        {
            // A device that asked another device for approval finishes enrolling once it is sealed.
            Err(error) if error.to_string().contains(SETUP_REQUIRED) => {
                let enrollment_slot = core.auth.secrets().enrollment(owner)?;
                let has_enrollment = self.enrolling(owner)
                    || run_cancellable(
                        lease,
                        services,
                        &session.cancel,
                        core.auth.store.read(enrollment_slot),
                    )
                    .await?
                    .is_some();
                if !has_enrollment {
                    return Err(error);
                }
                run_cancellable(
                    lease,
                    services,
                    &session.cancel,
                    self.enroll(core, lease, None),
                )
                .await?;
                run_cancellable(
                    lease,
                    services,
                    &session.cancel,
                    self.recovery(&core.auth, owner),
                )
                .await?
            }
            result => result?,
        };
        let mut credentials = run_cancellable(
            lease,
            services,
            &session.cancel,
            self.credentials(core, lease, &recovery),
        )
        .await?;
        if run_cancellable(
            lease,
            services,
            &session.cancel,
            self.provision_keys(core, lease, &recovery, &credentials),
        )
        .await?
        {
            credentials = run_cancellable(
                lease,
                services,
                &session.cancel,
                self.credentials(core, lease, &recovery),
            )
            .await?;
        }
        let projection = projection(&credentials, owner)?;
        let shared = keyrings(&credentials, &recovery, &projection)?;
        {
            // Hold exclusive write guard while workspace bootstrap/reconciliation runs so
            // attachment delete-guard commits cannot interleave with projection writes.
            let _write_guard = tokio::select! {
                biased;
                _ = session.cancel.cancelled() => return Err(ServiceError::Cancelled),
                _ = lease.cancelled.cancelled() => return Err(ServiceError::Cancelled),
                _ = services.shutdown_requested.cancelled() => return Err(ServiceError::Cancelled),
                guard = self.synced_write_barrier.write() => guard,
            };
            let is_cancelled = || {
                session.cancel.is_cancelled()
                    || lease.cancelled.is_cancelled()
                    || services.shutdown_requested.is_cancelled()
            };
            if is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            anlg_db_app::claim_cloudsync_workspace_cancellable(
                services.db.pool(),
                owner,
                is_cancelled,
            )
            .await
            .map_err(|_| {
                if is_cancelled() {
                    ServiceError::Cancelled
                } else {
                    failure(
                        "Library belongs to another account. Connect this local library explicitly",
                    )
                }
            })?;
            lease.check()?;
            if is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            anlg_db_app::stage_cloudsync_workspace_reconciliation_cancellable(
                services.db.pool(),
                &projection,
                is_cancelled,
            )
            .await
            .map_err(|_| {
                if is_cancelled() {
                    ServiceError::Cancelled
                } else {
                    failure("Could not stage workspace changes; local data was retained")
                }
            })?;
            anlg_db_app::commit_cloudsync_workspace_projection_cancellable(
                services.db.pool(),
                &projection,
                false,
                is_cancelled,
            )
            .await
            .map_err(|_| {
                if is_cancelled() {
                    ServiceError::Cancelled
                } else {
                    failure("Could not persist workspace membership")
                }
            })?;
        }
        // Build witnesses and validate key material before mutating hook or spawning tasks so
        // the transition from `Configuring` to `Running` commits atomically with zero awaits.
        let _ = recovery
            .workspace_key(owner)
            .map_err(|_| failure("Invalid workspace key"))?;
        let mut expected_workspaces: HashSet<String> = shared.keys().cloned().collect();
        expected_workspaces.insert(owner.to_owned());
        let access_token = zeroize::Zeroizing::new(lease.access_token()?.to_owned());
        let mut witnesses = HashMap::with_capacity(expected_workspaces.len());
        for workspace in &expected_workspaces {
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
                    access_token: access_token.as_str().to_owned(),
                },
                workspace,
            )
            .map_err(|_| failure("Could not configure encrypted sync"))?;
            witnesses.insert(workspace.clone(), witness);
        }
        lease.check()?;
        if session.cancel.is_cancelled() || services.shutdown_requested.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let identity = core.auth.identity();
        if identity.account_id.as_deref() != Some(owner)
            || identity.generation != lease.identity.generation
        {
            return Err(ServiceError::Cancelled);
        }
        let effective_expiry = credential_expiry(&credentials)
            .unwrap_or(lease.expires_at())
            .min(lease.expires_at());
        let refresh_at = refresh_deadline(now_secs(), effective_expiry);

        {
            let mut lifecycle = self.lock_lifecycle();
            if lifecycle.stop_epoch != session.stop_epoch
                || session.cancel.is_cancelled()
                || services.shutdown_requested.is_cancelled()
                || lease.check().is_err()
            {
                return Err(ServiceError::Cancelled);
            }
            let matches_configuring = matches!(
                &lifecycle.phase,
                SyncPhase::Configuring(cfg)
                    if cfg.generation == session.generation
                        && cfg.account == owner
                        && !cfg.cancel.is_cancelled()
            );
            if !matches_configuring {
                return Err(ServiceError::Cancelled);
            }
            self.hook
                .set_workspaces(owner, &recovery, shared)
                .map_err(|_| failure("Invalid workspace key"))?;
            self.hook.set_replica_witnesses(witnesses);
            let mut events = self.hook.subscribe_replica_events();
            let telemetry_task = tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(ReplicaSyncEvent::Completed {
                            trigger,
                            duration_ms,
                        }) => {
                            crate::telemetry::track(
                                "cloud_sync_completed",
                                &[
                                    ("trigger", json!(trigger.as_str())),
                                    ("sync_duration_ms", json!(duration_ms)),
                                ],
                            );
                        }
                        Ok(ReplicaSyncEvent::Failed {
                            trigger,
                            message,
                            duration_ms,
                            ..
                        }) => {
                            let [failure_stage, error_code, retryable, attempt] =
                                crate::telemetry::failure_properties_text(&message, "sync");
                            crate::telemetry::track(
                                "cloud_sync_failed",
                                &[
                                    ("trigger", json!(trigger.as_str())),
                                    ("sync_duration_ms", json!(duration_ms)),
                                    failure_stage,
                                    error_code,
                                    retryable,
                                    attempt,
                                ],
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
            .abort_handle();
            let task = anlg_db_sync::spawn_replica_sync(services.db.clone(), self.hook.clone());
            let watch = anlg_db_sync::spawn_witness_watch(services.db.clone(), self.hook.clone());
            let snapshot = self.hook.snapshot();
            let old_phase = std::mem::replace(&mut lifecycle.phase, SyncPhase::Stopped);
            let attachment_keys = match old_phase {
                SyncPhase::Configuring(ConfiguringState {
                    delete_only: Some(mut existing),
                    ..
                }) if existing.account == owner => {
                    existing.merge(snapshot);
                    existing
                }
                _ => DeleteOnlyKeys {
                    account: owner.to_owned(),
                    keys: snapshot,
                },
            };
            lifecycle.phase = SyncPhase::Running(Box::new(ActiveReplica {
                account: owner.to_owned(),
                access_token,
                refresh_at,
                runtime: ReplicaRuntime {
                    task,
                    watch,
                    telemetry_task: AbortOnDrop(telemetry_task),
                },
                attachment_keys,
            }));
        }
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
                self.pause(owner).await;
                self.set_enabled(services, false).await?;
            }
            Action::ResumeSync => {
                self.start(core, services, lease).await?;
                self.set_enabled(services, true).await?;
            }
            Action::SyncNow => {
                if !self.is_running_for(owner) {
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
                        self.pause(owner).await;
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

    /// Pending requests this device should ask about: unexpired, not yet reviewed by any
    /// device, and from another device.
    pub async fn device_requests(
        &self,
        core: &Core,
        lease: &AuthLease,
    ) -> Result<Vec<DeviceRequest>> {
        let list = devices(core, lease).await?;
        let own = core.auth.transport.config.device_fingerprint.as_str();
        let now = chrono::Utc::now();
        Ok(list["pendingDevices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                row["status"] == "pending"
                    && row["approverPublicKey"].is_null()
                    && row["deviceFingerprint"] != own
                    && row["expiresAt"]
                        .as_str()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .is_some_and(|at| at > now)
            })
            .filter_map(DeviceRequest::parse)
            .collect())
    }

    /// One step of reviewing another device's request. Only `ApproveDevice` seals: with the
    /// approver key whose public half went into the code, to the key listed when the review
    /// started, after the new device's revealed nonce opened its commitment and the code was
    /// shown.
    async fn review(
        &self,
        core: &Core,
        lease: &AuthLease,
        command: SyncCommand,
    ) -> Result<Option<zeroize::Zeroizing<String>>> {
        let owner = account(lease)?;
        match command {
            SyncCommand::ReviewDevice(id) => {
                let id = uuid(&id)?;
                let list = devices(core, lease).await?;
                let row = pending_row(&list, id)
                    .filter(|row| row["status"] == "pending")
                    .ok_or_else(|| failure(REQUEST_CHANGED))?;
                let public_key = text(row, "publicKey")?.to_owned();
                let commitment = text(row, "commitment")?.to_owned();
                // Reopening a review this device started keeps its approver key; the API
                // accepts the same key again.
                let approver = {
                    let mut reviews = self.lock_reviews();
                    let current = reviews.get(id).is_some_and(|review| {
                        review.account == owner
                            && review.public_key == public_key
                            && review.commitment == commitment
                    });
                    if !current {
                        let approver = DeviceEnrollmentApprover::generate()
                            .map_err(|_| failure("Secure randomness unavailable"))?;
                        reviews.insert(
                            id.to_owned(),
                            Review {
                                account: owner.to_owned(),
                                approver,
                                public_key,
                                commitment,
                                verified: false,
                            },
                        );
                    }
                    reviews[id].approver.public_key()
                };
                match core
                    .api(
                        lease,
                        Method::POST,
                        &format!("/sync/e2ee/device-enrollments/{id}/approval"),
                        Some(&json!({"approverPublicKey": approver})),
                    )
                    .await
                {
                    Ok(_) => Ok(None),
                    Err(error) => {
                        self.lock_reviews().remove(id);
                        Err(match error {
                            ServiceError::Conflict => failure(REVIEWED_ELSEWHERE),
                            error => error,
                        })
                    }
                }
            }
            SyncCommand::DeviceCode(id) => {
                // The API keeps this device's approver key on the request, so no other device
                // takes the review over while a check fails: the next one retries with that key.
                let response = match devices_response(core, lease).await {
                    Ok(response)
                        if !response.status.is_server_error()
                            && response.status != reqwest::StatusCode::TOO_MANY_REQUESTS =>
                    {
                        response
                    }
                    Ok(_) | Err(ServiceError::Failed(_)) => return Ok(None),
                    Err(error) => return Err(error),
                };
                let list = Transport::checked(response)?;
                let mut reviews = self.lock_reviews();
                let review = reviews
                    .get_mut(id.as_str())
                    .filter(|review| review.account == owner)
                    .ok_or_else(|| failure(REQUEST_CHANGED))?;
                let approver = review.approver.public_key();
                let row = pending_row(&list, &id).filter(|row| {
                    row["status"] == "pending"
                        && row["publicKey"] == review.public_key.as_str()
                        && row["commitment"] == review.commitment.as_str()
                        && row["approverPublicKey"] == approver.as_str()
                });
                let Some(row) = row else {
                    reviews.remove(id.as_str());
                    return Err(failure(REQUEST_CHANGED));
                };
                let Some(revealed) = row["revealedNonce"].as_str() else {
                    return Ok(None);
                };
                match anlg_e2ee::device_enrollment_code(
                    owner,
                    &id,
                    &review.public_key,
                    &review.commitment,
                    &approver,
                    revealed,
                ) {
                    Ok(code) => {
                        review.verified = true;
                        Ok(Some(zeroize::Zeroizing::new(code)))
                    }
                    Err(_) => {
                        reviews.remove(id.as_str());
                        Err(failure(UNVERIFIED_DEVICE))
                    }
                }
            }
            SyncCommand::ApproveDevice(id) => {
                let id = uuid(&id)?;
                let verified = |review: &&Review| review.account == owner && review.verified;
                if !self
                    .lock_reviews()
                    .get(id)
                    .is_some_and(|review| verified(&review))
                {
                    return Err(failure("Check this device's code before approving it"));
                }
                let recovery = self.recovery(&core.auth, owner).await?;
                let package = {
                    let reviews = self.lock_reviews();
                    let review = reviews
                        .get(id)
                        .filter(verified)
                        .ok_or_else(|| failure(REQUEST_CHANGED))?;
                    review
                        .approver
                        .seal_recovery_key(&recovery, &review.public_key, owner, id)
                        .map_err(|_| failure("Could not seal device approval"))?
                };
                let package = serde_json::to_value(package)
                    .map_err(|_| failure("Invalid enrollment package"))?;
                let path = format!("/sync/e2ee/device-enrollments/{id}/seal");
                match review_step(core, lease, &path, Some(&package)).await {
                    Ok(()) => {}
                    Err(error) if error.to_string() == REQUEST_CHANGED => {
                        self.lock_reviews().remove(id);
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                }
                self.lock_reviews().remove(id);
                self.record("INFO", "new device approved");
                Ok(None)
            }
            SyncCommand::DenyDevice(id) => {
                let id = uuid(&id)?;
                self.lock_reviews().remove(id);
                review_step(
                    core,
                    lease,
                    &format!("/sync/e2ee/device-enrollments/{id}/deny"),
                    None,
                )
                .await?;
                self.record("INFO", "new device denied");
                Ok(None)
            }
            _ => Err(failure("Invalid sync action")),
        }
    }

    fn enrolling(&self, owner: &str) -> bool {
        self.lock_enrollment()
            .as_ref()
            .is_some_and(|enrollment| enrollment.account == owner)
    }

    fn enrollment_stopped(&self, owner: &str) -> Option<&'static str> {
        self.lock_enrollment()
            .as_ref()
            .filter(|enrollment| enrollment.account == owner)
            .and_then(|enrollment| enrollment.stopped)
    }

    /// Checks this device's request again while it waits for another device's approval, and
    /// starts syncing once the recovery key is accepted.
    pub async fn poll_enrollment(
        &self,
        core: &Core,
        services: &Services,
        lease: &AuthLease,
    ) -> Result<()> {
        let owner = account(lease)?;
        if !self.blocked_by(owner, &SyncBlock::ApprovalPending) {
            return Ok(());
        }
        match self.enroll(core, lease, None).await {
            Ok(()) => {
                // Like entering the recovery key, finishing the approval turns sync on.
                self.set_enabled(services, true).await?;
                self.start(core, services, lease).await
            }
            Err(error) => match block_for(&error) {
                SyncBlock::ApprovalPending => Ok(()),
                block if is_approval(&block) => {
                    self.block(owner, block).await;
                    Ok(())
                }
                _ => Err(error),
            },
        }
    }

    /// Registers (or checks) this device's request for another device's approval. The request
    /// commits to a nonce kept in memory. The first approver key that arrives is locked: the
    /// nonce is revealed for it only, and the recovery key is accepted only once the user
    /// confirmed the resulting code and only when that approver key sealed it.
    pub async fn enroll(
        &self,
        core: &Core,
        lease: &AuthLease,
        replace: Option<&str>,
    ) -> Result<()> {
        let owner = account(lease)?;
        if let Some(stopped) = self.enrollment_stopped(owner) {
            return Err(failure(stopped));
        }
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
        let public_key = key.public_key();
        let commitment = {
            let mut enrollment = self.lock_enrollment();
            match enrollment.as_ref().filter(|enrollment| {
                enrollment.account == owner && enrollment.public_key == public_key
            }) {
                Some(current) => current.commitment.clone(),
                None => {
                    let nonce = DeviceEnrollmentNonce::generate()
                        .map_err(|_| failure("Secure randomness unavailable"))?;
                    let commitment = key.commitment(&nonce);
                    *enrollment = Some(Enrollment {
                        account: owner.to_owned(),
                        public_key: public_key.clone(),
                        nonce,
                        commitment: commitment.clone(),
                        approver: None,
                        code: None,
                        confirmed: false,
                        finishing: false,
                        stopped: None,
                    });
                    commitment
                }
            }
        };
        let pickup_token = zeroize::Zeroizing::new(key.pickup_token());
        let result = core
            .api(
                lease,
                Method::POST,
                "/sync/e2ee/device-enrollments",
                Some(&json!({
                    "publicKey": public_key,
                    "commitment": commitment,
                    "pickupToken": pickup_token.as_str(),
                    "platform": std::env::consts::OS,
                    "replaceFingerprint": replace,
                })),
            )
            .await?;
        let id = uuid(text(&result, "requestId")?)?;
        if result["status"] == "denied" {
            if self
                .attempt(owner, &commitment, |enrollment| {
                    enrollment.stop(APPROVAL_DENIED)
                })
                .is_none()
            {
                return Err(self.superseded(owner));
            }
            core.auth.store.remove(slot).await?;
            return Err(failure(APPROVAL_DENIED));
        }
        let sealed = result["status"] == "sealed";
        let approver = result["approverPublicKey"].as_str();
        let (nonce, code, confirmed) = self
            .attempt(owner, &commitment, |enrollment| {
                match (enrollment.approver.as_deref(), approver) {
                    (None, None) if !sealed => return Err(failure(APPROVAL)),
                    (None, Some(approver)) if !sealed => {
                        enrollment.approver = Some(approver.to_owned());
                    }
                    (Some(locked), Some(approver)) if locked == approver => {}
                    _ => {
                        enrollment.stop(APPROVAL_INTERRUPTED);
                        return Err(failure(APPROVAL_INTERRUPTED));
                    }
                }
                Ok((
                    zeroize::Zeroizing::new(enrollment.nonce.encode()),
                    enrollment.code.is_some(),
                    enrollment.confirmed,
                ))
            })
            .ok_or_else(|| self.superseded(owner))??;
        let Some(approver) = approver else {
            return Err(failure(APPROVAL));
        };
        if !code {
            if !sealed {
                match core
                    .api(
                        lease,
                        Method::POST,
                        &format!("/sync/e2ee/device-enrollments/{id}/reveal"),
                        Some(&json!({
                            "pickupToken": pickup_token.as_str(),
                            "nonce": nonce.as_str(),
                        })),
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(ServiceError::Conflict) => {
                        self.attempt(owner, &commitment, |enrollment| {
                            enrollment.stop(APPROVAL_INTERRUPTED)
                        });
                        return Err(failure(APPROVAL_INTERRUPTED));
                    }
                    // Revealed again for the same approver key on the next check.
                    Err(_) => return Err(failure(APPROVAL)),
                }
            }
            let Ok(code) = anlg_e2ee::device_enrollment_code(
                owner,
                id,
                &public_key,
                &commitment,
                approver,
                &nonce,
            ) else {
                self.attempt(owner, &commitment, |enrollment| {
                    enrollment.stop(APPROVAL_INTERRUPTED)
                });
                return Err(failure(APPROVAL_INTERRUPTED));
            };
            self.attempt(owner, &commitment, |enrollment| {
                enrollment.code = Some(code)
            });
            return Err(failure(APPROVAL));
        }
        // A package that arrives before the user confirmed the code stays unopened; the API
        // returns it again on the next check.
        if !sealed || !confirmed {
            return Err(failure(APPROVAL));
        }
        // Claimed before opening: a cancel that lands first keeps the package unopened, and one
        // that lands later no longer stops this attempt halfway between saving and consuming.
        let package: DeviceEnrollmentPackage = serde_json::from_value(result["package"].clone())
            .map_err(|_| failure("Invalid sealed enrollment"))?;
        if self
            .attempt(owner, &commitment, |enrollment| enrollment.finishing = true)
            .is_none()
        {
            return Err(self.superseded(owner));
        }
        let Ok(recovery) = key.open_approved_recovery_key(owner, id, approver, &package) else {
            self.attempt(owner, &commitment, |enrollment| {
                enrollment.stop(APPROVAL_INTERRUPTED)
            });
            return Err(failure(APPROVAL_INTERRUPTED));
        };
        if let Err(error) = self.save_recovery(&core.auth, owner, &recovery).await {
            // Nothing was saved, so cancelling can still stop this attempt.
            self.attempt(owner, &commitment, |enrollment| {
                enrollment.finishing = false
            });
            return Err(error);
        }
        core.api(
            lease,
            Method::POST,
            &format!("/sync/e2ee/device-enrollments/{id}/consume"),
            Some(&json!({"publicKey": public_key})),
        )
        .await?;
        core.auth.store.remove(slot).await?;
        let mut enrollment = self.lock_enrollment();
        if enrollment
            .as_ref()
            .is_some_and(|enrollment| enrollment.commitment == commitment)
        {
            *enrollment = None;
        }
        Ok(())
    }

    /// Runs `update` on this device's request while it is still the attempt that committed to
    /// `commitment` and nothing stopped it; a cancelled or restarted attempt is left alone.
    fn attempt<T>(
        &self,
        owner: &str,
        commitment: &str,
        update: impl FnOnce(&mut Enrollment) -> T,
    ) -> Option<T> {
        self.lock_enrollment()
            .as_mut()
            .filter(|enrollment| {
                enrollment.account == owner
                    && enrollment.commitment == commitment
                    && enrollment.stopped.is_none()
            })
            .map(update)
    }

    /// Why an attempt that is no longer current ended: its stop reason, or a newer request.
    fn superseded(&self, owner: &str) -> ServiceError {
        failure(self.enrollment_stopped(owner).unwrap_or(APPROVAL))
    }

    /// The Sync page's view of this device: preference, block, status, health and log.
    pub async fn state(&self, core: &Core, services: &Services) -> Result<SyncState> {
        let enabled = self.enabled(services).await?;
        let managed = self.managed(services).await?;
        let health = health(services).await;
        let current_account = core.auth.identity().account_id;
        let (block, running, configured, replica, activity_paused) = {
            let lifecycle = self.lock_lifecycle();
            let block = match &lifecycle.phase {
                SyncPhase::Blocked(blocked)
                    if Some(blocked.account.as_str()) == current_account.as_deref() =>
                {
                    Some(blocked.block.clone())
                }
                _ => None,
            };
            let running = matches!(
                &lifecycle.phase,
                SyncPhase::Running(active)
                    if Some(active.account.as_str()) == current_account.as_deref()
            );
            let configured = running && self.hook.replica_transport_configured();
            let replica = self.hook.replica_status();
            let activity_paused = self.hook.activity_paused();
            (block, running, configured, replica, activity_paused)
        };
        let approval = self
            .lock_enrollment()
            .as_ref()
            .filter(|enrollment| {
                Some(enrollment.account.as_str()) == current_account.as_deref()
                    && enrollment.stopped.is_none()
            })
            .and_then(|enrollment| {
                Some(ApprovalCode {
                    code: enrollment.code.as_deref()?.into(),
                    confirmed: enrollment.confirmed,
                })
            });
        Ok(SyncState {
            enabled,
            managed,
            block,
            status: SyncStatus {
                configured,
                running,
                last_sync_at_ms: replica.last_sync_at_ms,
                has_unsent_changes: replica.pending_changes,
                consecutive_failures: replica.consecutive_failures,
                activity_paused,
            },
            health,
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
            approval,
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
                *self.lock_enrollment() = None;
                self.pause(owner).await;
                self.set_enabled(services, false).await?;
                self.record("INFO", "sync paused");
            }
            SyncCommand::SetEnabled(true) => {
                *self.lock_enrollment() = None;
                if let Err(error) = self.recovery(&core.auth, owner).await {
                    if matches!(error, ServiceError::Cancelled) {
                        self.stop().await;
                        return Err(error);
                    }
                    let block = block_for(&error);
                    self.block(owner, block.clone()).await;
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
                if !self.is_running_for(owner) {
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
                self.clear_block_for(owner);
                self.record("INFO", "recovery key saved on this device");
            }
            SyncCommand::DownloadRecoveryKey(code) => core.host.export_recovery(code).await?,
            SyncCommand::RepairKeychain => {
                self.recovery(&core.auth, owner).await?;
                self.clear_block_for(owner);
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
                    self.pause(owner).await;
                    self.set_enabled(services, false).await?;
                } else if self.blocked_by(owner, &SyncBlock::DeviceLimit) {
                    self.start(core, services, lease).await?;
                }
            }
            SyncCommand::ReplaceDevice(fingerprint) => {
                if let Err(error) = self.enroll(core, lease, Some(device(&fingerprint)?)).await {
                    let block = block_for(&error);
                    if is_approval(&block) {
                        self.block(owner, block).await;
                    }
                    return Err(error);
                }
                self.start(core, services, lease).await?;
            }
            SyncCommand::RequestApproval => {
                *self.lock_enrollment() = None;
                core.auth
                    .store
                    .remove(core.auth.secrets().enrollment(owner)?)
                    .await?;
                if let Err(error) = self.enroll(core, lease, None).await {
                    let block = block_for(&error);
                    if !is_approval(&block) {
                        return Err(error);
                    }
                    self.block(owner, block).await;
                    return Ok(None);
                }
                self.start(core, services, lease).await?;
            }
            SyncCommand::ConfirmCode(code) => {
                if let Some(enrollment) = self.lock_enrollment().as_mut().filter(|enrollment| {
                    enrollment.account == owner
                        && enrollment.stopped.is_none()
                        && enrollment.code.as_deref() == Some(code.as_str())
                }) {
                    enrollment.confirmed = true;
                }
            }
            SyncCommand::CancelApproval => {
                let finishing = self
                    .lock_enrollment()
                    .as_mut()
                    .filter(|enrollment| enrollment.account == owner)
                    .is_some_and(|enrollment| {
                        if enrollment.finishing && enrollment.stopped.is_none() {
                            return true;
                        }
                        enrollment.stop(APPROVAL_CANCELLED);
                        false
                    });
                if !finishing && self.blocked_by(owner, &SyncBlock::ApprovalPending) {
                    self.block(owner, SyncBlock::ApprovalCancelled).await;
                }
            }
            SyncCommand::ReviewDevice(_)
            | SyncCommand::DeviceCode(_)
            | SyncCommand::ApproveDevice(_)
            | SyncCommand::DenyDevice(_) => return self.review(core, lease, command).await,
        }
        Ok(None)
    }

    fn blocked_by(&self, owner: &str, block: &SyncBlock) -> bool {
        let lifecycle = self.lock_lifecycle();
        matches!(
            &lifecycle.phase,
            SyncPhase::Blocked(state) if state.account == owner && &state.block == block
        )
    }
}

async fn run_cancellable<T>(
    lease: &AuthLease,
    services: &Services,
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ServiceError::Cancelled),
        _ = lease.cancelled.cancelled() => Err(ServiceError::Cancelled),
        _ = services.shutdown_requested.cancelled() => Err(ServiceError::Cancelled),
        result = fut => result,
    }
}

fn is_approval(block: &SyncBlock) -> bool {
    matches!(
        block,
        SyncBlock::ApprovalPending
            | SyncBlock::ApprovalDenied
            | SyncBlock::ApprovalInterrupted
            | SyncBlock::ApprovalCancelled
    )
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
    } else if message.contains(APPROVAL_DENIED) {
        SyncBlock::ApprovalDenied
    } else if message.contains(APPROVAL_INTERRUPTED) {
        SyncBlock::ApprovalInterrupted
    } else if message.contains(APPROVAL_CANCELLED) {
        SyncBlock::ApprovalCancelled
    } else {
        SyncBlock::ActivationFailed(message)
    }
}

/// Seals or denies a reviewed request. The API answers 404 or 409 once the request is gone or
/// changed, for example after the new device restarted it.
async fn review_step(
    core: &Core,
    lease: &AuthLease,
    path: &str,
    body: Option<&Value>,
) -> Result<()> {
    let response = core.api_response(lease, Method::POST, path, body).await?;
    if matches!(
        response.status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::CONFLICT
    ) {
        return Err(failure(REQUEST_CHANGED));
    }
    Transport::checked(response).map(|_| ())
}

/// `GET /sync/devices` from a client that approves new devices only explicitly.
pub(super) async fn devices(core: &Core, lease: &AuthLease) -> Result<Value> {
    Transport::checked(devices_response(core, lease).await?)
}

async fn devices_response(core: &Core, lease: &AuthLease) -> Result<super::transport::Response> {
    let config = &core.auth.transport.config;
    let response = core
        .auth
        .transport
        .send(
            Method::GET,
            config
                .api
                .join("/sync/devices")
                .map_err(|_| failure("Invalid API route"))?,
            Some(lease.access_token()?),
            None,
            &[
                ("x-device-fingerprint", config.device_fingerprint.clone()),
                ("x-anarlog-device-name", config.device_name.clone()),
                (DEVICE_APPROVAL.0, DEVICE_APPROVAL.1.into()),
            ],
        )
        .await?;
    lease.check()?;
    Ok(response)
}

fn pending_row<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    list["pendingDevices"]
        .as_array()?
        .iter()
        .find(|row| row["requestId"] == id)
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
