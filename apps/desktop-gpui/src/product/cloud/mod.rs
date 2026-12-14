//! Native cloud services. Construct and call through the desktop runtime worker.

mod account;
pub mod attachments;
pub mod auth;
pub mod calls;
pub mod cloud_api;
pub mod device_approval_view;
pub mod enterprise_capture;
pub mod host;
mod integration;
pub use integration::accept_integration_callback;
#[cfg(test)]
pub(crate) use integration::begin_integration_flow;
mod management;
mod panels;
pub mod shared_attachments;
pub mod shared_view;
pub use account::{AutoTrialHold, Referrals, hold_auto_trial};
pub use management::ManagementCommand;
pub mod resources;
mod review;
mod secrets;
mod sharing;
mod sync;
pub mod sync_view;
pub mod teams;
pub mod teams_view;
mod transport;
pub mod view;
pub use review::{ConflictDecision, ConflictReview};
pub use secrets::{ChannelStore, SecretNames};
pub use sharing::{
    EMAIL_QUOTA_EXCEEDED, RECAP_INVITE_FAILED, RECAP_RECIPIENT_NOT_INVITED, ShareCommand,
};

use std::{path::PathBuf, sync::Arc};

use anlg_attachment_sync_core::DownloadControl;
use desktop_runtime::{Result, RuntimeHandle, ServiceError, Services, SessionId};
use futures::future::BoxFuture;
use reqwest::{Method, Url};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock, watch};
use zeroize::Zeroizing;

use super::services::{Action, Mutation, Outcome, Panel, ProductServices, Request, Scope, Surface};
use auth::{Auth, AuthLease, Identity, SecureAuthProvider, SecureStore, SessionStore};
pub use transport::CloudConfig;
#[cfg(test)]
pub(crate) use transport::SESSION_EXPIRED;
use transport::{Transport, failure};

pub trait CloudHost: Send + Sync {
    fn open_url(&self, url: Url) -> BoxFuture<'static, Result<()>>;
    /// Opens a sign-in, checkout or integration page with the browser hand-off card.
    fn hand_off(&self, url: Url, _: host::Handoff) -> BoxFuture<'static, Result<()>> {
        self.open_url(url)
    }
    fn copy_text(&self, text: Zeroizing<String>) -> BoxFuture<'static, Result<()>>;
    fn export_recovery(&self, code: Zeroizing<String>) -> BoxFuture<'static, Result<()>>;
    fn flush_editor(&self, session: SessionId) -> BoxFuture<'static, Result<()>>;
    /// Monotonic per-session publication-source edit epoch bumped synchronously whenever the
    /// note's title or summary editor records an edit (memo edits do not advance it). Reading it
    /// must never block on the host dispatcher.
    fn editor_edit_epoch(&self, _session: &SessionId) -> u64 {
        0
    }
}

const WITHDRAWN_SIGN_OUT_RECOVERY_MAX_RETRIES: usize = 5;
const WITHDRAWN_SIGN_OUT_RECOVERY_INITIAL_DELAY: std::time::Duration =
    std::time::Duration::from_millis(50);
const WITHDRAWN_SIGN_OUT_RECOVERY_MAX_DELAY: std::time::Duration =
    std::time::Duration::from_millis(400);

async fn stop_and_cleanup_for_shutdown(core: &Arc<Core>) -> Result<()> {
    let _guard = core.mutations.lock().await;
    core.sync.stop().await;
    let persist = sharing::persist_interrupted_auto_publishes(core, &core.db).await;
    let paths = attachments::default_transfer_paths(&core.vault);
    crate::log_err!(
        shared_attachments::clear_preview_attachment_scopes(&core.download_control, &paths).await
    );
    persist
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefreshSignal {
    pub sequence: u64,
    pub run_immediately: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshErrorKind {
    SignedOut,
    AuthExpired,
    Transient,
}

pub(crate) fn classify_refresh_error(error: &ServiceError) -> RefreshErrorKind {
    let ServiceError::Failed(message) = error else {
        return RefreshErrorKind::Transient;
    };
    match message.as_ref() {
        auth::SIGN_IN_TO_CONTINUE => RefreshErrorKind::SignedOut,
        transport::SESSION_EXPIRED
        | auth::SIGN_IN_TO_RENEW
        | auth::SESSION_EXPIRED_LOCAL
        | auth::STORED_SESSION_INVALID => RefreshErrorKind::AuthExpired,
        _ => RefreshErrorKind::Transient,
    }
}

struct Core {
    auth: Arc<Auth>,
    host: Arc<dyn CloudHost>,
    sync: sync::Sync,
    db: sqlx::SqlitePool,
    vault: Arc<PathBuf>,
    download_control: DownloadControl,
    share_reconciliation: sharing::ShareReconciliationCoordinator,
    mutations: Mutex<()>,
    notice: Mutex<Option<String>>,
    refresh_signal: watch::Sender<RefreshSignal>,
}

#[derive(Clone)]
pub struct CloudServices {
    runtime: RuntimeHandle,
    core: Arc<Core>,
}

impl CloudServices {
    pub async fn new(
        runtime: RuntimeHandle,
        config: CloudConfig,
        store: Arc<dyn SecureStore>,
        host: Arc<dyn CloudHost>,
    ) -> Result<Self> {
        Self::with_session(runtime, config, store, None, host).await
    }

    /// `session` keeps the sign-in elsewhere than in `store`, such as where the shipping app
    /// keeps it.
    pub async fn with_session(
        runtime: RuntimeHandle,
        config: CloudConfig,
        store: Arc<dyn SecureStore>,
        session: Option<Arc<dyn SessionStore>>,
        host: Arc<dyn CloudHost>,
    ) -> Result<Self> {
        let core = runtime
            .service(move |services| async move {
                let transport = Transport::new(config)?;
                let auth = match session {
                    Some(session) => Auth::with_session(transport, store, session).await?,
                    None => Auth::new(transport, store).await?,
                };
                let sync = sync::Sync::default();
                services.db.set_cloudsync_sync_hook(sync.hook());
                let (refresh_signal, _) = watch::channel(RefreshSignal::default());
                Ok(Arc::new(Core {
                    auth,
                    host,
                    sync,
                    db: services.db.pool().clone(),
                    vault: services.vault.clone(),
                    download_control: DownloadControl::default(),
                    share_reconciliation: sharing::ShareReconciliationCoordinator::default(),
                    mutations: Mutex::new(()),
                    notice: Mutex::new(None),
                    refresh_signal,
                }))
            })?
            .receive()
            .await?;
        let shutdown = core.clone();
        runtime
            .register_shutdown(
                desktop_runtime::ShutdownPhase::ApplicationState,
                Box::new(move || {
                    Box::pin(async move {
                        sharing::pause_pending_auto_publishes(&shutdown);
                        shutdown.sync.begin_teardown_request();
                        stop_and_cleanup_for_shutdown(&shutdown).await
                    })
                }),
            )?
            .receive()
            .await?;
        Ok(Self { runtime, core })
    }

    /// The replica's sync progress, for the initial-sync notification.
    pub fn sync_status(&self) -> anlg_db_sync::ReplicaSyncStatus {
        self.core.sync.replica_status()
    }

    pub fn workspace_key(&self, remote_ws_id: &str) -> Option<anlg_e2ee::WorkspaceKey> {
        let account_id = self.core.auth.identity().account_id;
        self.core
            .sync
            .workspace_key(account_id.as_deref(), remote_ws_id)
    }

    pub fn synced_write_guard(&self) -> Arc<RwLock<()>> {
        self.core.sync.synced_write_guard()
    }

    pub fn e2ee_unlocked(&self) -> bool {
        self.core.sync.is_unlocked()
    }

    pub fn cloud_sync_enabled(&self) -> BoxFuture<'static, Result<bool>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move { this.core.sync.enabled(&services).await })?
                .receive()
                .await
        })
    }

    pub fn api_url(&self) -> Url {
        self.core.auth.transport.config.api.clone()
    }

    pub fn supabase_url(&self) -> Url {
        self.core.auth.transport.config.supabase.clone()
    }

    pub fn runtime(&self) -> &RuntimeHandle {
        &self.runtime
    }

    pub fn download_control(&self) -> &DownloadControl {
        &self.core.download_control
    }

    pub fn shared_attachment_resolver(&self) -> shared_attachments::SharedAttachmentResolver {
        shared_attachments::SharedAttachmentResolver::new(self.clone(), &self.core.vault)
    }

    pub fn clear_preview_attachment_scopes(&self) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |_| async move {
                    let paths = attachments::default_transfer_paths(&this.core.vault);
                    shared_attachments::clear_preview_attachment_scopes(
                        &this.core.download_control,
                        &paths,
                    )
                    .await
                    .map_err(|error| failure(&error.to_string()))?;
                    Ok(())
                })?
                .receive()
                .await
        })
    }

    #[cfg(test)]
    pub(crate) fn set_test_workspace_key(
        &self,
        workspace_id: &str,
        recovery_key: &anlg_e2ee::RecoveryKey,
    ) -> std::result::Result<(), anlg_e2ee::Error> {
        let account_id = self.core.auth.identity().account_id;
        self.core.sync.set_test_workspace_key(
            account_id.as_deref().unwrap_or(workspace_id),
            workspace_id,
            recovery_key,
        )
    }

    pub fn auth_provider(&self) -> Arc<dyn SecureAuthProvider> {
        Arc::new(self.clone())
    }

    pub fn scope(&self) -> Scope {
        Scope {
            account_id: self.core.auth.identity().account_id,
            ..Scope::default()
        }
    }

    pub fn handle_deep_link(&self, url: Url) -> BoxFuture<'static, Result<Identity>> {
        let this = self.clone();
        let country = crate::product::processing::sign_in_country(&url);
        Box::pin(async move {
            let runtime = this.runtime.clone();
            let identity = this
                .runtime
                .service(move |services| async move {
                    let shutdown = services.shutdown_requested.clone();
                    if shutdown.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    this.core.sync.begin_teardown_request();
                    let _guard = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return Err(ServiceError::Cancelled),
                        guard = this.core.mutations.lock() => guard,
                    };
                    if services.shutdown_requested.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    this.core.sync.stop().await;
                    this.core.auth.deep_link(url).await
                })?
                .receive()
                .await?;
            if let Some(account) = identity.account_id.as_deref()
                && let Err(error) =
                    crate::product::processing::pin_sign_in(&runtime, account, country.as_deref())
                        .await
            {
                tracing::warn!(%error, "processing region was not pinned at sign-in");
            }
            Ok(identity)
        })
    }

    pub(crate) fn refresh_signals(&self) -> watch::Receiver<RefreshSignal> {
        self.core.refresh_signal.subscribe()
    }

    pub(crate) fn notify_manual_refresh(&self, run_immediately: bool) {
        self.core.notify_refresh_reset(run_immediately);
    }

    /// Call every 60 seconds and after browser checkout/focus; the worker renews credentials.
    /// `force` renews the session now, so a finished checkout's plan reaches the access token.
    pub fn refresh(&self, force: bool) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            let ticket = this.core.sync.begin_ticket();
            let runtime = this.runtime.clone();
            let notify = this.core.clone();
            let result = runtime
                .service(move |services| async move {
                    let shutdown = services.shutdown_requested.clone();
                    let work = async move {
                        let _guard = tokio::select! {
                            biased;
                            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                            guard = this.core.mutations.lock() => guard,
                        };
                        if services.shutdown_requested.is_cancelled() {
                            return Err(ServiceError::Cancelled);
                        }
                        ticket.check(&this.core.sync)?;
                        let Some(account) = this.core.auth.identity().account_id else {
                            if !this.core.sync.is_stopped() {
                                this.core.sync.stop().await;
                            }
                            return Ok(());
                        };
                        let lease = tokio::select! {
                            biased;
                            _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                            result = this.core.auth.lease(&account, force) => result,
                        };
                        match lease {
                            Ok(lease) => {
                                if services.shutdown_requested.is_cancelled() {
                                    return Err(ServiceError::Cancelled);
                                }
                                ticket.check(&this.core.sync)?;
                                let result = this
                                    .core
                                    .sync
                                    .resume(&this.core, &services, &lease, force, &ticket)
                                    .await;
                                let replay = if !services.shutdown_requested.is_cancelled()
                                    && ticket.check(&this.core.sync).is_ok()
                                    && this.core.auth.identity().account_id.as_deref()
                                        == Some(account.as_ref())
                                {
                                    sharing::load_persisted_auto_publishes(
                                        services.db.pool(),
                                        &account,
                                    )
                                    .await
                                } else {
                                    Vec::new()
                                };
                                drop(_guard);
                                if services.shutdown_requested.is_cancelled()
                                    || ticket.check(&this.core.sync).is_err()
                                    || this.core.auth.identity().account_id.as_deref()
                                        != Some(account.as_ref())
                                {
                                    return result;
                                }
                                for session_id in replay {
                                    if services.shutdown_requested.is_cancelled()
                                        || ticket.check(&this.core.sync).is_err()
                                        || this.core.auth.identity().account_id.as_deref()
                                            != Some(account.as_ref())
                                    {
                                        break;
                                    }
                                    this.schedule_replayed_managed_share_auto_publish(
                                        account.as_ref(),
                                        session_id,
                                        &ticket,
                                    );
                                }
                                result
                            }
                            Err(error) => {
                                this.core.sync.stop().await;
                                Err(error)
                            }
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                        result = work => result,
                    }
                })?
                .receive()
                .await;
            if force && result.is_ok() {
                notify.notify_refresh_reset(false);
            }
            result
        })
    }

    pub fn shutdown(&self) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            sharing::pause_pending_auto_publishes(&this.core);
            this.core.sync.begin_teardown_request();
            let core = this.core.clone();
            match this
                .runtime
                .service(move |_| async move { Ok(stop_and_cleanup_for_shutdown(&core).await) })
            {
                Ok(reply) => match reply.receive().await {
                    Ok(persist) => persist,
                    Err(error) => {
                        let persist = stop_and_cleanup_for_shutdown(&this.core).await;
                        persist.and(Err(error))
                    }
                },
                Err(_) => stop_and_cleanup_for_shutdown(&this.core).await,
            }
        })
    }
}

impl SecureAuthProvider for CloudServices {
    fn identity(&self) -> Identity {
        self.core.auth.identity()
    }
    fn identities(&self) -> tokio::sync::watch::Receiver<Identity> {
        self.core.auth.identities()
    }
    fn credential(&self, account: Arc<str>) -> BoxFuture<'static, Result<AuthLease>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let shutdown = services.shutdown_requested.clone();
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                        result = this.core.auth.lease(&account, false) => result,
                    }
                })?
                .receive()
                .await
        })
    }
}

impl CloudServices {
    pub fn load_page(
        &self,
        surface: Surface,
        request: Request,
        page: usize,
    ) -> BoxFuture<'static, Result<Panel>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .service(move |services| async move {
                    let shutdown = services.shutdown_requested.clone();
                    let operation = this.core.load(surface, &request, &services, page);
                    tokio::select! {
                        biased;
                        _ = request.cancel.cancelled() => Err(ServiceError::Cancelled),
                        _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                        result = operation => result,
                    }
                })?
                .receive()
                .await
        })
    }
    fn try_admit_withdrawn_sign_out_sync_recovery(
        &self,
        expected_account: Arc<str>,
        teardown_seq: u64,
    ) -> Result<desktop_runtime::Reply<()>> {
        let this = self.clone();
        self.runtime.service(move |services| async move {
            let shutdown = services.shutdown_requested.clone();
            let work = async move {
                let _guard = this.core.mutations.lock().await;
                let ticket = this.core.sync.begin_ticket();
                if services.shutdown_requested.is_cancelled()
                    || this.core.sync.teardown_requests() != teardown_seq
                    || this.core.auth.identity().account_id.as_deref()
                        != Some(expected_account.as_ref())
                    || !this.core.sync.is_stopped()
                {
                    return Ok(());
                }
                let lease = tokio::select! {
                    biased;
                    _ = ticket.cancelled() => return Err(ServiceError::Cancelled),
                    result = this.core.auth.lease(&expected_account, false) => result,
                };
                match lease {
                    Ok(lease) => {
                        if services.shutdown_requested.is_cancelled() {
                            return Err(ServiceError::Cancelled);
                        }
                        ticket.check(&this.core.sync)?;
                        this.core
                            .sync
                            .resume(&this.core, &services, &lease, false, &ticket)
                            .await
                    }
                    Err(error) => {
                        this.core.sync.stop().await;
                        Err(error)
                    }
                }
            };
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                result = work => result,
            }
        })
    }

    fn restart_sync_after_withdrawn_sign_out(
        &self,
        expected_account: Arc<str>,
        teardown_seq: u64,
        shutdown: desktop_runtime::CancellationToken,
    ) {
        match self
            .try_admit_withdrawn_sign_out_sync_recovery(expected_account.clone(), teardown_seq)
        {
            Ok(_) => {}
            Err(ServiceError::Busy) => {
                let this = self.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut delay = WITHDRAWN_SIGN_OUT_RECOVERY_INITIAL_DELAY;
                        for _ in 0..WITHDRAWN_SIGN_OUT_RECOVERY_MAX_RETRIES {
                            tokio::select! {
                                biased;
                                _ = shutdown.cancelled() => return,
                                _ = tokio::time::sleep(delay) => {}
                            }
                            if shutdown.is_cancelled()
                                || this.core.sync.teardown_requests() != teardown_seq
                                || this.core.auth.identity().account_id.as_deref()
                                    != Some(expected_account.as_ref())
                            {
                                return;
                            }
                            match this.try_admit_withdrawn_sign_out_sync_recovery(
                                expected_account.clone(),
                                teardown_seq,
                            ) {
                                Ok(_) => return,
                                Err(ServiceError::Busy) => {
                                    delay = (delay * 2).min(WITHDRAWN_SIGN_OUT_RECOVERY_MAX_DELAY);
                                }
                                Err(_) => return,
                            }
                        }
                    });
                }
            }
            Err(_) => {}
        }
    }
}

impl ProductServices for CloudServices {
    fn load(&self, surface: Surface, request: Request) -> BoxFuture<'static, Result<Panel>> {
        self.load_page(surface, request, 0)
    }
    fn perform(
        &self,
        surface: Surface,
        request: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        let this = self.clone();
        Box::pin(async move {
            let runtime = this.runtime.clone();
            runtime
                .service(move |services| async move {
                    let is_sign_out = matches!(
                        mutation.operation.action,
                        Action::SignOut | Action::LogoutLibrary
                    ) && panels::allowed(surface, &mutation.operation.action)
                        && request.scope.account_id == this.core.auth.identity().account_id;
                    let (mut flush, ticket, guard) = if is_sign_out {
                        if request.cancel.is_cancelled()
                            || services.shutdown_requested.is_cancelled()
                        {
                            return Err(ServiceError::Cancelled);
                        }
                        let teardown_seq = this.core.sync.begin_teardown_request();
                        let guard = tokio::select! {
                            biased;
                            _ = request.cancel.cancelled() => None,
                            _ = services.shutdown_requested.cancelled() => {
                                return Err(ServiceError::Cancelled);
                            }
                            guard = this.core.mutations.lock() => Some(guard),
                        };
                        match guard {
                            Some(guard)
                                if !request.cancel.is_cancelled()
                                    && !services.shutdown_requested.is_cancelled() =>
                            {
                                (sharing::EditorFlush::ok(), None, guard)
                            }
                            guard => {
                                drop(guard);
                                // Sign-out was withdrawn after cancelling in-flight sync
                                // configuration; restart sync immediately if the same account is
                                // still signed in and no newer teardown superseded us.
                                if !services.shutdown_requested.is_cancelled()
                                    && let Some(account_id) = request.scope.account_id.clone()
                                    && this.core.auth.identity().account_id.as_deref()
                                        == Some(account_id.as_ref())
                                {
                                    this.restart_sync_after_withdrawn_sign_out(
                                        account_id,
                                        teardown_seq,
                                        services.shutdown_requested.clone(),
                                    );
                                }
                                return Err(ServiceError::Cancelled);
                            }
                        }
                    } else {
                        if request.cancel.is_cancelled()
                            || services.shutdown_requested.is_cancelled()
                        {
                            return Err(ServiceError::Cancelled);
                        }
                        if this.core.mutations.try_lock().is_err() {
                            return Err(ServiceError::Busy);
                        }
                        let ticket = this.core.sync.begin_ticket();
                        let needs_flush = surface == Surface::Sharing
                            && matches!(
                                mutation.operation.action,
                                Action::CreateShare
                                    | Action::PublishShare
                                    | Action::InviteToShare
                                    | Action::ResendInvitation
                            );
                        let flush = if needs_flush && let Some(session) = &request.scope.session_id
                        {
                            tokio::select! {
                                biased;
                                _ = request.cancel.cancelled() => {
                                    return Err(ServiceError::Cancelled);
                                }
                                _ = services.shutdown_requested.cancelled() => {
                                    return Err(ServiceError::Cancelled);
                                }
                                _ = ticket.cancelled() => {
                                    return Err(ServiceError::Cancelled);
                                }
                                flush = sharing::EditorFlush::run(
                                    this.core.host.as_ref(),
                                    session,
                                ) => flush,
                            }
                        } else {
                            sharing::EditorFlush::ok()
                        };
                        let guard = this
                            .core
                            .mutations
                            .try_lock()
                            .map_err(|_| ServiceError::Busy)?;
                        if request.cancel.is_cancelled()
                            || services.shutdown_requested.is_cancelled()
                            || ticket.check(&this.core.sync).is_err()
                        {
                            return Err(ServiceError::Cancelled);
                        }
                        (flush, Some(ticket), guard)
                    };
                    let mut mutation_session = if is_sign_out {
                        sharing::MutationSession::locked(guard)
                    } else {
                        sharing::MutationSession::interactive(
                            guard,
                            Some(&request.cancel),
                            ticket.as_ref(),
                            request.scope.account_id.clone(),
                        )
                    };
                    let result = this
                        .core
                        .perform(
                            surface,
                            &request,
                            mutation,
                            &services,
                            &mut flush,
                            &mut mutation_session,
                        )
                        .await;
                    let follow_up = mutation_session.take_auto_publish_follow_up();
                    drop(mutation_session);
                    if let Some(follow_up) = follow_up {
                        this.schedule_auto_publish_follow_up(&services, follow_up, ticket.as_ref());
                    }
                    result
                })?
                .receive()
                .await
        })
    }
}

impl Core {
    pub(super) fn notify_refresh_reset(&self, run_immediately: bool) {
        self.refresh_signal.send_modify(|signal| {
            signal.sequence = signal.sequence.wrapping_add(1);
            signal.run_immediately = run_immediately;
        });
    }

    async fn lease(&self, scope: &Scope) -> Result<AuthLease> {
        let account = scope
            .account_id
            .as_deref()
            .ok_or_else(|| failure(auth::SIGN_IN_TO_CONTINUE))?;
        self.auth.lease(account, false).await
    }

    async fn rpc(&self, lease: &AuthLease, name: &str, body: Value) -> Result<Value> {
        self.rpc_with(lease, name, body, Transport::checked).await
    }

    /// `rpc`, checking each response with `check`.
    async fn rpc_with(
        &self,
        lease: &AuthLease,
        name: &str,
        body: Value,
        check: fn(transport::Response) -> Result<Value>,
    ) -> Result<Value> {
        if name.starts_with("list_") && name != "list_session_share_comments" {
            let mut rows = Vec::new();
            let mut bytes = 0usize;
            loop {
                let value = self
                    .rpc_page(lease, name, &body, Some(rows.len()), check)
                    .await?;
                let batch = value
                    .as_array()
                    .filter(|rows| rows.len() <= 128)
                    .ok_or_else(|| failure("Invalid cloud directory page"))?;
                transport::check_directory_size(rows.len(), batch, &mut bytes)?;
                rows.extend(batch.iter().cloned());
                if batch.len() < 128 {
                    return Ok(Value::Array(rows));
                }
            }
        }
        self.rpc_page(lease, name, &body, None, check).await
    }

    async fn rpc_page(
        &self,
        lease: &AuthLease,
        name: &str,
        body: &Value,
        offset: Option<usize>,
        check: fn(transport::Response) -> Result<Value>,
    ) -> Result<Value> {
        let mut url = self
            .auth
            .transport
            .config
            .supabase
            .join(&format!("/rest/v1/rpc/{name}"))
            .map_err(|_| failure("Invalid RPC route"))?;
        if let Some(offset) = offset {
            url.query_pairs_mut()
                .append_pair("limit", "128")
                .append_pair("offset", &offset.to_string());
        }
        let response = self
            .auth
            .transport
            .send(
                Method::POST,
                url,
                Some(lease.access_token()?),
                Some(body),
                &[("apikey", self.auth.transport.config.anon_key.clone())],
            )
            .await?;
        lease.check()?;
        check(response)
    }

    async fn api(
        &self,
        lease: &AuthLease,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let response = self.api_response(lease, method, path, body).await?;
        Transport::checked(response)
    }

    async fn api_response(
        &self,
        lease: &AuthLease,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<transport::Response> {
        let url = self
            .auth
            .transport
            .config
            .api
            .join(path)
            .map_err(|_| failure("Invalid API route"))?;
        let response = self
            .auth
            .transport
            .send(
                method,
                url,
                Some(lease.access_token()?),
                body,
                &[
                    (
                        "x-device-fingerprint",
                        self.auth.transport.config.device_fingerprint.clone(),
                    ),
                    (
                        "x-anarlog-device-name",
                        self.auth.transport.config.device_name.clone(),
                    ),
                ],
            )
            .await?;
        lease.check()?;
        Ok(response)
    }

    async fn perform<'a>(
        &'a self,
        surface: Surface,
        request: &Request,
        mutation: Mutation,
        services: &Services,
        flush: &mut sharing::EditorFlush,
        mutation_session: &mut sharing::MutationSession<'a>,
    ) -> Result<Outcome> {
        *self.notice.lock().await = None;
        if !panels::allowed(surface, &mutation.operation.action) {
            return Err(failure("Action does not belong to this page"));
        }
        if mutation.fields.len() > 16
            || mutation
                .fields
                .iter()
                .any(|(key, value)| key.len() > 128 || value.len() > 4096)
        {
            return Err(failure("Invalid form fields"));
        }
        let action = &mutation.operation.action;
        if request.scope.account_id != self.auth.identity().account_id {
            return Err(ServiceError::Cancelled);
        }
        if *action == Action::SignIn {
            let url = self.auth.begin_sign_in().await?;
            self.host.hand_off(url, host::Handoff::SignIn).await?;
            return Ok(Outcome::Refresh);
        }
        if matches!(action, Action::SignOut | Action::LogoutLibrary) {
            self.sync.stop().await;
            let paths = attachments::default_transfer_paths(&self.vault);
            crate::log_err!(
                shared_attachments::clear_preview_attachment_scopes(&self.download_control, &paths)
                    .await
            );
            if let Some(account) = self.auth.identity().account_id {
                let recovery = *action == Action::SignOut
                    && optional_field(&mutation, "remove_recovery_key") == Some("true");
                self.auth.remove_device_keys(&account, recovery).await?;
            }
            self.auth.sign_out().await?;
            return Ok(Outcome::IdentityChanged(Scope::default()));
        }
        let lease = self.lease(&request.scope).await?;
        match surface {
            Surface::Account => match action {
                Action::RefreshAccount => {
                    self.auth.lease(account(&lease)?, true).await?;
                    self.notify_refresh_reset(true);
                }
                _ => return Err(failure("Invalid account action")),
            },
            Surface::Billing => match action {
                Action::StartTrial => {
                    let interval = choice(&mutation, "interval", &["monthly", "yearly"])?;
                    let response = self
                        .api(
                            &lease,
                            Method::POST,
                            &format!("/subscription/start-trial?interval={interval}"),
                            None,
                        )
                        .await?;
                    if response.get("started").and_then(Value::as_bool) != Some(true) {
                        return Err(failure(
                            "Trial was not started. Refresh billing to check eligibility",
                        ));
                    }
                    self.auth.lease(account(&lease)?, true).await?;
                    self.notify_refresh_reset(true);
                }
                Action::Checkout | Action::BillingPortal => {
                    let path = if *action == Action::Checkout {
                        "/app/checkout"
                    } else {
                        "/app/portal"
                    };
                    let mut url = self.auth.transport.config.web_flow(path)?;
                    if *action == Action::Checkout {
                        url.query_pairs_mut()
                            .append_pair(
                                "period",
                                choice(&mutation, "interval", &["monthly", "yearly"])?,
                            )
                            .append_pair("plan", "pro")
                            .append_pair("source", "settings");
                    }
                    self.host.hand_off(url, host::Handoff::Billing).await?;
                }
                Action::RefreshAccount => {
                    self.auth.lease(account(&lease)?, true).await?;
                    self.notify_refresh_reset(true);
                }
                _ => return Err(failure("Invalid billing action")),
            },
            Surface::Teams => self.team_action(&lease, &request.scope, &mutation).await?,
            Surface::CloudSync => self.sync.action(self, services, &lease, &mutation).await?,
            Surface::Sharing => {
                self.share_action(
                    services,
                    &lease,
                    &request.scope,
                    &mutation,
                    flush,
                    mutation_session,
                )
                .await?
            }
            _ => return Err(failure("Route this surface to its product service")),
        }
        lease.check()?;
        Ok(Outcome::Refresh)
    }
}

fn account(lease: &AuthLease) -> Result<&str> {
    lease
        .identity
        .account_id
        .as_deref()
        .ok_or_else(|| failure(auth::SIGN_IN_TO_CONTINUE))
}

fn optional_field<'a>(mutation: &'a Mutation, key: &str) -> Option<&'a str> {
    mutation
        .fields
        .iter()
        .find(|(name, _)| name.as_ref() == key)
        .map(|(_, value)| value.trim())
}

fn field<'a>(mutation: &'a Mutation, key: &str) -> Result<&'a str> {
    optional_field(mutation, key)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failure(&format!("Enter {key}")))
}

fn choice<'a>(mutation: &'a Mutation, key: &str, choices: &[&str]) -> Result<&'a str> {
    let value = field(mutation, key)?;
    if choices.contains(&value) {
        Ok(value)
    } else {
        Err(failure(&format!("Invalid {key}")))
    }
}

fn target(mutation: &Mutation) -> Result<&str> {
    mutation
        .operation
        .target_id
        .as_deref()
        .or_else(|| optional_field(mutation, "target"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failure("Select a target"))
}

#[cfg(test)]
mod attachments_tests;
#[cfg(test)]
mod tests;
