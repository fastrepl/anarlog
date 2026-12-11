//! The cloud calls the Teams and Sync settings pages make, as the signed-in account.
//! `CloudServices` sends them through the runtime worker; tests and the screens harness
//! answer them from memory.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use desktop_runtime::{Result, ServiceError};
use futures::future::BoxFuture;
use gpui::{App, Global};
use reqwest::Method;
use serde_json::Value;
use zeroize::Zeroizing;

use super::{CloudServices, Transport, transport::failure};

pub trait CloudCalls: Send + Sync {
    /// A Supabase RPC; `list_*` directories are paged until complete.
    fn rpc(&self, name: &'static str, body: Value) -> BoxFuture<'static, Result<Value>>;
    /// An Anarlog API request.
    fn api(
        &self,
        method: Method,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'static, Result<Value>>;
    /// A PostgREST table read (`/rest/v1/{table}`) under the account's row-level security.
    fn select(
        &self,
        table: &'static str,
        query: Vec<(&'static str, String)>,
    ) -> BoxFuture<'static, Result<Value>>;
    /// Opens an Anarlog web page in the browser.
    fn open_web(
        &self,
        path: &'static str,
        params: Vec<(&'static str, String)>,
        fragment: Option<&'static str>,
    ) -> BoxFuture<'static, Result<()>>;
    fn copy_text(&self, text: Zeroizing<String>) -> BoxFuture<'static, Result<()>>;
    /// The web link a workspace invitation email would carry.
    fn invitation_url(&self, invitation: &str, token: &str) -> Result<String>;
    /// `GET /sync/devices`, including the requests that wait for an explicit approval.
    fn devices(&self) -> BoxFuture<'static, Result<Value>>;
    fn sync_state(&self) -> BoxFuture<'static, Result<SyncState>>;
    /// Runs a Sync page command; creating a recovery key returns it.
    fn sync(&self, command: SyncCommand) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>>;
    /// Reloads the app-wide account after membership changes, like shipping's session refresh.
    fn refresh_account(&self, cx: &mut App);
}

/// The installed cloud calls; absent while the app has no cloud configuration.
#[derive(Clone)]
pub struct AccountCloud(pub Arc<dyn CloudCalls>);

impl Global for AccountCloud {}

pub fn installed(cx: &App) -> Option<Arc<dyn CloudCalls>> {
    cx.try_global::<AccountCloud>().map(|cloud| cloud.0.clone())
}

/// Shipping's `CloudsyncCredentialBlock` states the native sync can reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncBlock {
    SetupRequired,
    KeychainAccess,
    DeviceLimit,
    ApprovalPending,
    /// Another device denied this device's request to sync.
    ApprovalDenied,
    /// The approval changed partway, so this device needs a new request and code.
    ApprovalInterrupted,
    /// The user said the codes didn't match, or stopped waiting.
    ApprovalCancelled,
    UpdateRequired,
    ActivationFailed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStatus {
    pub configured: bool,
    pub running: bool,
    pub last_sync_at_ms: Option<u64>,
    pub has_unsent_changes: bool,
    pub consecutive_failures: u32,
    pub activity_paused: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncHealth {
    pub conflicted_notes: u32,
    pub pending_update: u32,
    pub too_large: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncState {
    /// Shipping's `cloud_sync_enabled` device setting.
    pub enabled: bool,
    /// `managed_settings.json` pins `enabled` on this device.
    pub managed: bool,
    pub block: Option<SyncBlock>,
    pub status: SyncStatus,
    pub health: SyncHealth,
    /// This device's sync fingerprint.
    pub fingerprint: Arc<str>,
    /// Recent CloudSync entries, newest first.
    pub log: Vec<String>,
    /// The verification code this device shows while another device approves it.
    pub approval: Option<ApprovalCode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalCode {
    pub code: Arc<str>,
    /// The user confirmed that the other device shows the same code.
    pub confirmed: bool,
}

/// Shown when a new device's revealed nonce doesn't open the commitment it registered.
pub const UNVERIFIED_DEVICE: &str = "Couldn't verify this device";
/// Shown when a reviewed request's key or commitment changed, or the request went away.
pub const REQUEST_CHANGED: &str = "This request changed. Start again on the new device.";
/// Shown when the request is locked to another approver key, for example after this app restarted.
pub const REVIEWED_ELSEWHERE: &str = "Another device is already reviewing this request.";

/// A new device asking to sync, as the approval prompt names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequest {
    pub request_id: Arc<str>,
    /// Changes when the new device restarts its request under the same ID.
    pub commitment: Arc<str>,
    pub name: Option<Arc<str>>,
    pub platform: Option<&'static str>,
    pub created_at: Option<DateTime<Utc>>,
}

impl DeviceRequest {
    /// One `pendingDevices` row.
    pub fn parse(row: &Value) -> Option<Self> {
        Some(Self {
            request_id: row["requestId"].as_str()?.into(),
            commitment: row["commitment"].as_str()?.into(),
            name: row["deviceName"]
                .as_str()
                .filter(|name| !name.is_empty())
                .map(Arc::from),
            platform: match row["platform"].as_str() {
                Some("macos") => Some("macOS"),
                Some("windows") => Some("Windows"),
                Some("linux") => Some("Linux"),
                Some("ios") => Some("iOS"),
                Some("android") => Some("Android"),
                _ => None,
            },
            created_at: row["createdAt"]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc)),
        })
    }
}

#[derive(Clone)]
pub enum SyncCommand {
    SetEnabled(bool),
    SyncNow,
    /// Generates (or reuses) this account's unsaved recovery key and returns it.
    CreateRecoveryKey,
    /// Claims `key` as the account's encryption identity and stores it on this device.
    UseRecoveryKey(Zeroizing<String>),
    DownloadRecoveryKey(Zeroizing<String>),
    RepairKeychain,
    RenameDevice {
        fingerprint: String,
        name: String,
    },
    RemoveDevice(String),
    ReplaceDevice(String),
    /// Asks another device for approval again, with a new key, nonce and code.
    RequestApproval,
    /// The user saw this code on the other device too; the recovery key it seals is accepted.
    ConfirmCode(String),
    /// Stops waiting for the current approval.
    CancelApproval,
    /// Starts reviewing another device's request by sending this device's nonce.
    ReviewDevice(String),
    /// The request's verification code, once the new device revealed its nonce.
    DeviceCode(String),
    /// Seals the recovery key for a request whose code the user confirmed.
    ApproveDevice(String),
    DenyDevice(String),
}

impl CloudServices {
    fn worker<T: Send + 'static>(
        &self,
        run: impl FnOnce(
            CloudServices,
            desktop_runtime::Services,
            Arc<super::AuthLease>,
        ) -> BoxFuture<'static, Result<T>>
        + Send
        + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |services| async move {
                    let account = this
                        .core
                        .auth
                        .identity()
                        .account_id
                        .ok_or_else(|| failure("Sign in to continue"))?;
                    let lease = Arc::new(this.core.auth.lease(&account, false).await?);
                    let result = run(this, services, lease.clone()).await?;
                    lease.check()?;
                    Ok(result)
                })?
                .receive()
                .await
        })
    }

    /// New devices this device should ask about, while it syncs with a recovery key.
    pub fn device_requests(&self) -> BoxFuture<'static, Result<Vec<DeviceRequest>>> {
        self.worker(|this, _, lease| {
            Box::pin(async move {
                if !this.core.sync.is_configured_for(super::account(&lease)?) {
                    return Ok(Vec::new());
                }
                this.core.sync.device_requests(&this.core, &lease).await
            })
        })
    }

    /// Checks this device's own request again while it waits for another device's approval.
    pub fn poll_enrollment(&self) -> BoxFuture<'static, Result<()>> {
        self.worker(|this, services, lease| {
            Box::pin(async move {
                let _guard = this
                    .core
                    .mutations
                    .try_lock()
                    .map_err(|_| ServiceError::Busy)?;
                this.core
                    .sync
                    .poll_enrollment(&this.core, &services, &lease)
                    .await
            })
        })
    }
}

impl CloudCalls for CloudServices {
    fn rpc(&self, name: &'static str, body: Value) -> BoxFuture<'static, Result<Value>> {
        self.worker(move |this, _, lease| {
            Box::pin(async move {
                this.core
                    .rpc_with(&lease, name, body, Transport::checked_reason)
                    .await
            })
        })
    }

    fn api(
        &self,
        method: Method,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'static, Result<Value>> {
        self.worker(move |this, _, lease| {
            Box::pin(async move { this.core.api(&lease, method, &path, body.as_ref()).await })
        })
    }

    fn select(
        &self,
        table: &'static str,
        query: Vec<(&'static str, String)>,
    ) -> BoxFuture<'static, Result<Value>> {
        self.worker(move |this, _, lease| {
            Box::pin(async move {
                let transport = &this.core.auth.transport;
                let mut url = transport
                    .config
                    .supabase
                    .join(&format!("/rest/v1/{table}"))
                    .map_err(|_| failure("Invalid table route"))?;
                url.query_pairs_mut().extend_pairs(query);
                let response = transport
                    .send(
                        Method::GET,
                        url,
                        Some(lease.access_token()?),
                        None,
                        &[("apikey", transport.config.anon_key.clone())],
                    )
                    .await?;
                Transport::checked_reason(response)
            })
        })
    }

    fn open_web(
        &self,
        path: &'static str,
        params: Vec<(&'static str, String)>,
        fragment: Option<&'static str>,
    ) -> BoxFuture<'static, Result<()>> {
        CloudServices::open_web(self, path, params, fragment)
    }

    fn copy_text(&self, text: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
        self.core.host.copy_text(text)
    }

    fn invitation_url(&self, invitation: &str, token: &str) -> Result<String> {
        self.core
            .capability_url(&format!("/team/invite/{invitation}/"), token)
    }

    fn devices(&self) -> BoxFuture<'static, Result<Value>> {
        self.worker(|this, _, lease| {
            Box::pin(async move { super::sync::devices(&this.core, &lease).await })
        })
    }

    fn sync_state(&self) -> BoxFuture<'static, Result<SyncState>> {
        self.worker(move |this, services, _| {
            Box::pin(async move { this.core.sync.state(&this.core, &services).await })
        })
    }

    fn sync(&self, command: SyncCommand) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>> {
        self.worker(move |this, services, lease| {
            Box::pin(async move {
                if let SyncCommand::DownloadRecoveryKey(code) = command {
                    this.core.host.export_recovery(code).await?;
                    return Ok(None);
                }
                // Approval steps change no synced data, so they don't wait for a refresh or
                // another command.
                let approval = matches!(
                    command,
                    SyncCommand::ReviewDevice(_)
                        | SyncCommand::DeviceCode(_)
                        | SyncCommand::ApproveDevice(_)
                        | SyncCommand::DenyDevice(_)
                        | SyncCommand::ConfirmCode(_)
                        | SyncCommand::CancelApproval
                );
                let _guard = if approval {
                    None
                } else {
                    Some(
                        this.core
                            .mutations
                            .try_lock()
                            .map_err(|_| ServiceError::Busy)?,
                    )
                };
                this.core
                    .sync
                    .command(&this.core, &services, &lease, command)
                    .await
            })
        })
    }

    fn refresh_account(&self, cx: &mut App) {
        let this = self.clone();
        cx.spawn(async move |cx| {
            let _ = this.refresh_session().await;
            cx.update(|cx| this.publish_account(cx));
        })
        .detach();
    }
}

impl CloudServices {
    /// Renews the access token so membership-derived entitlements reach the claims.
    fn refresh_session(&self) -> BoxFuture<'static, Result<()>> {
        self.worker(move |this, _, lease| {
            Box::pin(async move {
                let account = super::account(&lease)?.to_owned();
                this.core.auth.lease(&account, true).await?;
                this.core.notify_refresh_reset(true);
                Ok(())
            })
        })
    }
}
