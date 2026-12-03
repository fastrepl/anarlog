use std::sync::Arc;

use anlg_calendar::CalendarProviderType;
use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::future::BoxFuture;
use reqwest::Method;
use serde_json::json;

use super::{CloudServices, auth::SecureAuthProvider, transport::failure};
use crate::{
    meeting::config::CloudAccess,
    product::local::calendar::{AccessToken, CalendarAuth},
    workspace::automation_runner::AutomationClient,
};

impl CloudServices {
    pub fn provider_access(&self) -> BoxFuture<'static, Result<CloudAccess>> {
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |_| async move {
                    let account = this
                        .identity()
                        .account_id
                        .ok_or_else(|| failure("Sign in to use Anarlog AI"))?;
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

    /// Constructs an account-bound `AutomationClient` without performing an eager token refresh,
    /// so offline launches with an expired stored token still install the client and lease fresh
    /// credentials on demand once connectivity recovers.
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

    /// The account's integration connections with their status (shipping `useConnections`).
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
    ) -> Result<(String, &'static str)> {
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
            let token = value["token"]
                .as_str()
                .filter(|token| !token.is_empty())
                .ok_or_else(|| failure("Integration handoff is missing"))?
                .to_owned();
            let effective_action = match value["mode"].as_str() {
                Some("connect") => "connect",
                Some("reconnect") => "reconnect",
                _ => action,
            };
            return Ok((token, effective_action));
        }
    }

    /// Opens the web integration page like shipping's `openIntegrationUrl`: connect and
    /// reconnect hand over a Nango session; disconnect confirms on the page itself.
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
                    let (effective_action, effective_connection, session_token) = if action
                        != "disconnect"
                    {
                        let account = this
                            .identity()
                            .account_id
                            .ok_or_else(|| failure("Sign in to continue"))?;
                        let (token, effective_action) = this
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
                        (effective_action, effective_connection, Some(token))
                    } else {
                        (action, connection, None)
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
                    if let Some(token) = session_token {
                        url.query_pairs_mut().append_pair("handoff", "nango");
                        url.set_fragment(Some(
                            &url::form_urlencoded::Serializer::new(String::new())
                                .append_pair("session_token", &token)
                                .finish(),
                        ));
                    }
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
            let (token, _) = this
                .create_integration_session(&account, integration, "connect", None)
                .await?;
            let mut url = this
                .core
                .auth
                .transport
                .config
                .web_flow("/app/integration")?;
            url.query_pairs_mut()
                .append_pair("integration_id", integration)
                .append_pair("action", "connect")
                .append_pair("handoff", "nango");
            url.set_fragment(Some(
                &url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("session_token", &token)
                    .finish(),
            ));
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            this.core.host.open_url(url).await
        })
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
}
