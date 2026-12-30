use std::{
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anlg_calendar::CalendarProviderType;
use desktop_runtime::{CancellationToken, Result, ServiceError, deeplink::IntegrationCallback};
use futures::future::BoxFuture;
use reqwest::{Method, Url};
use serde_json::json;

use super::{
    CloudServices,
    auth::{AuthLease, SecureAuthProvider},
    transport::failure,
};
use crate::{
    meeting::config::CloudAccess,
    product::{
        integrations::SignedIn,
        local::calendar::{AccessToken, CalendarAuth},
    },
    workspace::automation_runner::AutomationClient,
};

static PENDING_FLOWS: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
const FLOW_MAX_AGE: Duration = Duration::from_secs(15 * 60);
const MAX_PHOTO_BYTES: usize = 2 * 1024 * 1024;
const GOOGLE_CONTACTS: &str = "google-contacts";

fn pending_flows() -> MutexGuard<'static, Vec<(String, Instant)>> {
    let mut flows = PENDING_FLOWS.lock().unwrap_or_else(PoisonError::into_inner);
    flows.retain(|(_, started)| started.elapsed() < FLOW_MAX_AGE);
    flows
}

pub(crate) fn begin_integration_flow() -> String {
    let state = crate::meeting::subscription::random_url_token(32);
    pending_flows().push((state.clone(), Instant::now()));
    state
}

pub fn accept_integration_callback(callback: &IntegrationCallback) -> bool {
    let Some(state) = callback.state.as_deref() else {
        return false;
    };
    let mut flows = pending_flows();
    let Some(index) = flows.iter().position(|(pending, _)| pending == state) else {
        return false;
    };
    flows.swap_remove(index);
    true
}

fn bind_integration_page(url: &mut Url, account: &str) {
    url.query_pairs_mut()
        .append_pair("account_id", account)
        .append_pair("state", &begin_integration_flow());
}

fn google_photo_url(url: &str) -> Option<Url> {
    Url::parse(url).ok().filter(|url| {
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(".googleusercontent.com"))
    })
}

async fn fetch_google_photo(url: &str) -> Option<Vec<u8>> {
    static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .ok()
    });
    let mut response = CLIENT
        .as_ref()?
        .get(google_photo_url(url)?)
        .send()
        .await
        .ok()
        .filter(|response| response.status().is_success())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_PHOTO_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

fn report_open_failure(stage: &'static str, error: &ServiceError) {
    if !matches!(error, ServiceError::Cancelled | ServiceError::Conflict) {
        crate::telemetry::capture_operational_error(
            "integration_open",
            Some(stage),
            &error.to_string(),
            None,
            None,
        );
    }
}

impl CloudServices {
    pub fn provider_access(&self) -> BoxFuture<'static, Result<CloudAccess>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .abandonable_service(move |_| async move {
                    let account = this
                        .identity()
                        .account_id
                        .ok_or_else(|| failure(crate::meeting::config::SIGN_IN_FOR_AI))?;
                    let lease = this.core.auth.lease(&account, false).await?;
                    let claims = this.core.auth.claims(&account).await?;
                    Ok(CloudAccess {
                        access_token: lease.access_token()?.to_owned(),
                        user_id: account.to_string(),
                        is_paid: claims.is_paid() || claims.has_active_trial(),
                    })
                })?
                .receive()
                .await
        })
    }

    pub fn automation_client_for_identity(
        &self,
        identity: &super::auth::Identity,
    ) -> Result<AutomationClient> {
        let account = identity
            .account_id
            .clone()
            .ok_or_else(|| failure("Sign in to run automations"))?;
        let cloud = self.clone();
        let bound_account = account.clone();
        let token_provider: Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<str>>> + Send + Sync> =
            Arc::new(move || {
                let cloud = cloud.clone();
                let bound_account = bound_account.clone();
                Box::pin(async move {
                    let lease = if tokio::runtime::Handle::try_current().is_ok() {
                        cloud.core.auth.lease(&bound_account, false).await?
                    } else {
                        cloud.credential(bound_account).await?
                    };
                    Ok(lease.access_token()?.into())
                })
            });
        AutomationClient::with_token_provider(
            self.core.auth.transport.config.api.as_str(),
            token_provider,
            identity.email.clone().unwrap_or(account),
        )
    }

    pub fn automation_client(&self) -> BoxFuture<'static, Result<AutomationClient>> {
        let result = self.automation_client_for_identity(&self.identity());
        Box::pin(async move { result })
    }

    pub fn integration_connections(&self) -> BoxFuture<'static, Result<Vec<serde_json::Value>>> {
        let connections = self.integration_connections_with_account();
        Box::pin(async move { Ok(connections.await?.1) })
    }

    pub fn integration_connections_with_account(
        &self,
    ) -> BoxFuture<'static, Result<(Arc<str>, Vec<serde_json::Value>)>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |_| async move {
                    let account = this
                        .identity()
                        .account_id
                        .ok_or_else(|| failure("Sign in to continue"))?;
                    let lease = this.core.auth.lease(&account, false).await?;
                    let response = this
                        .core
                        .api(&lease, Method::GET, "/nango/connections", None)
                        .await?;
                    Ok((
                        account,
                        response["connections"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default(),
                    ))
                })?
                .receive()
                .await
        })
    }

    async fn create_integration_session(
        &self,
        account: &str,
        integration: &str,
        action: &'static str,
        connection: Option<&str>,
    ) -> Result<&'static str> {
        let payload = json!({
            "integration_id": integration,
            "mode": action,
            "connection_id": connection,
        });
        let mut lease = self.core.auth.lease(account, false).await?;
        let mut renewed = false;
        loop {
            let response = self
                .core
                .api_response(&lease, Method::POST, "/nango/session", Some(&payload))
                .await?;
            if !renewed
                && (response.status == reqwest::StatusCode::UNAUTHORIZED
                    || (response.status == reqwest::StatusCode::FORBIDDEN
                        && super::transport::is_subscription_required(&response.body)))
            {
                renewed = true;
                if let Ok(fresh) = self.core.auth.lease(account, true).await {
                    lease = fresh;
                    continue;
                }
            }
            let value = super::transport::Transport::checked_reason(response)?;
            return Ok(match value["mode"].as_str() {
                Some("connect") => "connect",
                Some("reconnect") => "reconnect",
                _ => action,
            });
        }
    }

    pub fn open_integration(
        &self,
        integration: String,
        action: &'static str,
        connection: Option<String>,
        return_to: Option<&'static str>,
    ) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            let host = this.core.host.clone();
            let handoff = super::host::Handoff::Integration(integration.clone());
            let url = match this
                .runtime
                .clone()
                .service(move |_| async move {
                    let account = this
                        .identity()
                        .account_id
                        .ok_or_else(|| failure("Sign in to continue"))?;
                    let (effective_action, effective_connection) = if action != "disconnect" {
                        let effective_action = this
                            .create_integration_session(
                                &account,
                                &integration,
                                action,
                                connection.as_deref(),
                            )
                            .await?;
                        if action == "reconnect"
                            && effective_action == "connect"
                            && let Some(stale_connection) = connection.as_deref()
                            && let Some(provider) = match integration.as_str() {
                                "google-calendar" => Some(CalendarProviderType::Google),
                                "outlook" => Some(CalendarProviderType::Outlook),
                                _ => None,
                            }
                        {
                            match crate::product::local::calendar::mark_reconnect_replacement(
                                &this.runtime,
                                provider,
                                &account,
                                stale_connection,
                            )
                            .await
                            {
                                Ok(()) => {}
                                Err(ServiceError::Cancelled) => {
                                    return Err(ServiceError::Cancelled);
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        %error,
                                        ?provider,
                                        "could not persist calendar reconnect replacement marker"
                                    );
                                }
                            }
                        }
                        let effective_connection = if effective_action == "connect" {
                            None
                        } else {
                            connection
                        };
                        (effective_action, effective_connection)
                    } else {
                        (action, connection)
                    };
                    let mut url = this
                        .core
                        .auth
                        .transport
                        .config
                        .web_flow("/app/integration")?;
                    url.query_pairs_mut()
                        .append_pair("action", effective_action)
                        .append_pair("integration_id", &integration);
                    if let Some(return_to) = return_to {
                        url.query_pairs_mut().append_pair("return_to", return_to);
                    }
                    if let Some(connection) = &effective_connection {
                        url.query_pairs_mut()
                            .append_pair("connection_id", connection);
                    }
                    bind_integration_page(&mut url, &account);
                    Ok(url)
                })?
                .receive()
                .await
            {
                Ok(url) => url,
                Err(error) => {
                    if !matches!(error, desktop_runtime::ServiceError::Cancelled) {
                        crate::telemetry::capture_operational_error(
                            "integration_open",
                            Some("session"),
                            &error.to_string(),
                            None,
                            None,
                        );
                    }
                    return Err(error);
                }
            };
            let result = host.hand_off(url, handoff).await;
            if let Err(error) = &result
                && !matches!(error, desktop_runtime::ServiceError::Cancelled)
            {
                crate::telemetry::capture_operational_error(
                    "integration_open",
                    Some("handoff"),
                    &error.to_string(),
                    None,
                    None,
                );
            }
            result
        })
    }

    fn calendar_flow(
        &self,
        provider: CalendarProviderType,
        connection: Option<String>,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            let integration = match provider {
                CalendarProviderType::Google => "google-calendar",
                CalendarProviderType::Outlook => "outlook",
                CalendarProviderType::Apple => {
                    return Err(failure("Use the native Calendar permission"));
                }
            };
            let account = this
                .identity()
                .account_id
                .ok_or_else(|| failure("Sign in to connect a calendar"))?;
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            if let Some(connection) = connection {
                let lease = this.core.auth.lease(&account, false).await?;
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let response = this
                    .core
                    .api(
                        &lease,
                        Method::DELETE,
                        "/nango/connections",
                        Some(&json!({"integration_id":integration,"connection_id":connection})),
                    )
                    .await?;
                if response["status"] != "ok" {
                    return Err(failure("Calendar disconnect was not confirmed"));
                }
                return Ok(());
            }
            this.create_integration_session(&account, integration, "connect", None)
                .await?;
            let mut url = this
                .core
                .auth
                .transport
                .config
                .web_flow("/app/integration")?;
            url.query_pairs_mut()
                .append_pair("integration_id", integration)
                .append_pair("action", "connect");
            bind_integration_page(&mut url, &account);
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            this.core.host.open_url(url).await
        })
    }

    async fn contacts_lease(&self, signed_in: &SignedIn, renew: bool) -> Result<AuthLease> {
        let account = signed_in.1.as_deref().ok_or(ServiceError::Cancelled)?;
        let lease = self.core.auth.lease(account, renew).await?;
        if lease.identity.generation == signed_in.0 {
            Ok(lease)
        } else {
            Err(ServiceError::Conflict)
        }
    }

    async fn contacts_page(
        &self,
        signed_in: &SignedIn,
        action: &'static str,
        connection: Option<String>,
    ) -> Result<Url> {
        let session = json!({
            "integration_id": GOOGLE_CONTACTS,
            "mode": action,
            "connection_id": connection,
        });
        let mut lease = self.contacts_lease(signed_in, false).await?;
        let mut response = self
            .core
            .api_response(&lease, Method::POST, "/nango/session", Some(&session))
            .await?;
        if (response.status == reqwest::StatusCode::UNAUTHORIZED
            || super::transport::is_subscription_required(&response.body))
            && let Ok(renewed) = self.contacts_lease(signed_in, true).await
        {
            lease = renewed;
            response = self
                .core
                .api_response(&lease, Method::POST, "/nango/session", Some(&session))
                .await?;
        }
        let session = super::transport::Transport::checked_reason(response)?;
        let action = match session["mode"].as_str() {
            Some("connect") => "connect",
            Some("reconnect") => "reconnect",
            _ => action,
        };
        let mut url = self
            .core
            .auth
            .transport
            .config
            .web_flow("/app/integration")?;
        url.query_pairs_mut()
            .append_pair("action", action)
            .append_pair("integration_id", GOOGLE_CONTACTS)
            .append_pair("return_to", "contacts");
        if action == "reconnect"
            && let Some(connection) = &connection
        {
            url.query_pairs_mut()
                .append_pair("connection_id", connection);
        }
        lease.check()?;
        bind_integration_page(&mut url, signed_in.1.as_deref().unwrap_or_default());
        Ok(url)
    }
}

impl CalendarAuth for CloudServices {
    fn token(&self, cancel: CancellationToken) -> BoxFuture<'static, Result<AccessToken>> {
        let this = self.clone();
        Box::pin(async move {
            let account: Arc<str> = this
                .identity()
                .account_id
                .ok_or_else(|| failure("Sign in to connect a calendar"))?;
            let lease = this.core.auth.lease(&account, false).await?;
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            Ok(AccessToken::with_account(
                lease.access_token()?.to_owned(),
                account.as_ref(),
            ))
        })
    }

    fn connect(
        &self,
        provider: CalendarProviderType,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<()>> {
        self.calendar_flow(provider, None, cancel)
    }

    fn disconnect(
        &self,
        provider: CalendarProviderType,
        connection: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<()>> {
        self.calendar_flow(provider, Some(connection), cancel)
    }
}

impl crate::product::integrations::Integrations for CloudServices {
    fn connections(
        &self,
    ) -> BoxFuture<'static, Result<Vec<crate::product::integrations::Connection>>> {
        let connections = self.integration_connections();
        Box::pin(async move {
            Ok(connections
                .await?
                .iter()
                .filter_map(crate::product::integrations::Connection::from_value)
                .collect())
        })
    }

    fn open(
        &self,
        integration: &'static str,
        action: &'static str,
        connection: Option<String>,
        return_to: &'static str,
    ) -> BoxFuture<'static, Result<()>> {
        self.open_integration(integration.into(), action, connection, Some(return_to))
    }

    fn post(
        &self,
        path: String,
        body: serde_json::Value,
    ) -> BoxFuture<'static, Result<serde_json::Value>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |_| async move {
                    let account = this
                        .identity()
                        .account_id
                        .ok_or_else(|| failure("Sign in to continue"))?;
                    let lease = this.core.auth.lease(&account, false).await?;
                    this.core
                        .api(&lease, Method::POST, &path, Some(&body))
                        .await
                })?
                .receive()
                .await
        })
    }

    fn signed_in(&self) -> SignedIn {
        let identity = self.identity();
        (identity.generation, identity.account_id)
    }

    fn contacts_request(
        &self,
        signed_in: SignedIn,
        method: Method,
        path: &'static str,
        body: Option<serde_json::Value>,
    ) -> BoxFuture<'static, Result<serde_json::Value>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |_| async move {
                    let lease = this.contacts_lease(&signed_in, false).await?;
                    this.core.api(&lease, method, path, body.as_ref()).await
                })?
                .receive()
                .await
        })
    }

    fn open_contacts(
        &self,
        signed_in: SignedIn,
        action: &'static str,
        connection: Option<String>,
    ) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        Box::pin(async move {
            let cloud = this.clone();
            let bound = signed_in.clone();
            let url = this
                .runtime
                .service(
                    move |_| async move { cloud.contacts_page(&bound, action, connection).await },
                )?
                .receive()
                .await
                .inspect_err(|error| report_open_failure("session", error))?;
            if this.signed_in() != signed_in {
                return Err(ServiceError::Conflict);
            }
            this.core
                .host
                .hand_off(
                    url,
                    super::host::Handoff::Integration(GOOGLE_CONTACTS.into()),
                )
                .await
                .inspect_err(|error| report_open_failure("handoff", error))
        })
    }

    fn photo(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>>> {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .abandonable_service(move |_| async move {
                    fetch_google_photo(&url)
                        .await
                        .ok_or_else(|| failure("Photo is unavailable"))
                })?
                .receive()
                .await
        })
    }
}
