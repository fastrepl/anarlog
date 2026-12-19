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
    fn rpc(&self, name: &'static str, body: Value) -> BoxFuture<'static, Result<Value>>;
    fn api(
        &self,
        method: Method,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'static, Result<Value>>;
    fn select(
        &self,
        table: &'static str,
        query: Vec<(&'static str, String)>,
    ) -> BoxFuture<'static, Result<Value>>;
    fn open_web(
        &self,
        path: &'static str,
        params: Vec<(&'static str, String)>,
        fragment: Option<&'static str>,
    ) -> BoxFuture<'static, Result<()>>;
    fn copy_text(&self, text: Zeroizing<String>) -> BoxFuture<'static, Result<()>>;
    fn invitation_url(&self, invitation: &str, token: &str) -> Result<String>;
    fn devices(&self) -> BoxFuture<'static, Result<Value>>;
    fn sync_state(&self) -> BoxFuture<'static, Result<SyncState>>;
    fn sync(&self, command: SyncCommand) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>>;
    fn refresh_account(&self, cx: &mut App);
    fn runtime(&self) -> Option<desktop_runtime::RuntimeHandle> {
        None
    }
}

#[derive(Clone)]
pub struct AccountCloud(pub Arc<dyn CloudCalls>);

impl Global for AccountCloud {}

pub fn installed(cx: &App) -> Option<Arc<dyn CloudCalls>> {
    cx.try_global::<AccountCloud>().map(|cloud| cloud.0.clone())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncBlock {
    SetupRequired,
    KeychainAccess,
    DeviceLimit,
    ApprovalPending,
    ApprovalDenied,
    ApprovalInterrupted,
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
    pub pending_update: u32,
    pub too_large: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncState {
    pub enabled: bool,
    pub managed: bool,
    pub block: Option<SyncBlock>,
    pub status: SyncStatus,
    pub health: SyncHealth,
    pub fingerprint: Arc<str>,
    pub log: Vec<String>,
    pub approval: Option<ApprovalCode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalCode {
    pub code: Arc<str>,
    pub confirmed: bool,
}

pub const UNVERIFIED_DEVICE: &str = "Couldn't verify this device";
pub const REQUEST_CHANGED: &str = "This request changed. Start again on the new device.";
pub const REVIEWED_ELSEWHERE: &str = "Another device is already reviewing this request.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequest {
    pub request_id: Arc<str>,
    pub commitment: Arc<str>,
    pub name: Option<Arc<str>>,
    pub platform: Option<&'static str>,
    pub created_at: Option<DateTime<Utc>>,
}

impl DeviceRequest {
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
    CreateRecoveryKey,
    UseRecoveryKey(Zeroizing<String>),
    DownloadRecoveryKey(Zeroizing<String>),
    RepairKeychain,
    RemoveDevice(String),
    RequestApproval,
    ConfirmCode(String),
    CancelApproval,
    ReviewDevice(String),
    DeviceCode(String),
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
    fn runtime(&self) -> Option<desktop_runtime::RuntimeHandle> {
        Some(self.runtime.clone())
    }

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
