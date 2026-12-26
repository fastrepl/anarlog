use std::time::Duration;

use anlg_nango::{
    ConnectionListItem, CreateConnectionRequest, EndUser, ListConnectionsParams, NangoAuthWebhook,
    NangoClient,
};
use serde_json::{Value, json};

use super::identity::{account_identity_from_tags, fetch_identity, fetch_microsoft_user_id};
use crate::error::{NangoError, Result};
use crate::integrations::{GoogleCalendar, NangoIntegrationId, Outlook};
use crate::state::AppState;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(4);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

enum Lookup {
    Existing(Box<ConnectionListItem>, String),
    NotConnected,
    ConnectionRemoved,
}

pub(crate) async fn merge_into_existing_connection(
    state: &AppState,
    end_user_id: &str,
    payload: &NangoAuthWebhook,
) -> Result<bool> {
    let integration_id = payload.provider_config_key.as_str();
    if !matches!(integration_id, GoogleCalendar::ID | Outlook::ID) {
        return Ok(false);
    }

    let lookup = tokio::time::timeout(
        LOOKUP_TIMEOUT,
        find_existing_connection(
            &state.nango,
            end_user_id,
            integration_id,
            &payload.connection_id,
        ),
    )
    .await;
    let (existing, account_identity) = match lookup {
        Ok(Ok(Lookup::Existing(existing, account_identity))) => (*existing, account_identity),
        Ok(Ok(Lookup::NotConnected)) => return Ok(false),
        Ok(Ok(Lookup::ConnectionRemoved)) => {
            tracing::info!("nango connection no longer exists, skipping it");
            return Ok(true);
        }
        Ok(Err(_)) | Err(_) => {
            tracing::warn!("failed to check whether the account is already connected");
            return Ok(false);
        }
    };
    let existing_connection_id = existing.connection_id.clone();

    let transfer = tokio::time::timeout(
        TRANSFER_TIMEOUT,
        move_credentials(
            &state.nango,
            end_user_id,
            integration_id,
            &payload.connection_id,
            existing,
            account_identity,
        ),
    )
    .await;
    match transfer {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(_) => {
            tracing::warn!("timed out moving credentials, keeping both connections");
            return Ok(false);
        }
    }

    state
        .supabase
        .upsert_connection(
            end_user_id,
            integration_id,
            &existing_connection_id,
            &payload.provider,
        )
        .await
        .map_err(|_| {
            tracing::error!("failed_to_upsert_nango_connection");
            NangoError::Internal("failed to store connection".to_string())
        })?;

    let cleanup = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        state
            .nango
            .delete_connection(&payload.connection_id, integration_id),
    )
    .await;
    if !matches!(cleanup, Ok(Ok(()))) {
        tracing::error!("failed_to_delete_duplicate_nango_connection");
    }

    tracing::info!("nango connection merged into the existing one for the same account");

    Ok(true)
}

async fn find_existing_connection(
    nango: &NangoClient,
    end_user_id: &str,
    integration_id: &str,
    connection_id: &str,
) -> std::result::Result<Lookup, String> {
    let mut connections = nango
        .list_connections(ListConnectionsParams {
            end_user_id: Some(end_user_id.to_string()),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    connections.retain(|connection| connection.provider_config_key == integration_id);

    let Some(created) = connections
        .iter()
        .find(|connection| connection.connection_id == connection_id)
        .map(|connection| connection.id)
    else {
        return match nango.get_connection(connection_id, integration_id).await {
            Err(anlg_nango::Error::Api(404 | 410, _)) => Ok(Lookup::ConnectionRemoved),
            _ => Ok(Lookup::NotConnected),
        };
    };
    connections.retain(|connection| connection.id < created);
    connections.sort_by_key(|connection| connection.id);
    if connections.is_empty() {
        return Ok(Lookup::NotConnected);
    }

    let (Some(identity), _) = fetch_identity(nango, integration_id, connection_id).await? else {
        return Ok(Lookup::NotConnected);
    };

    for connection in connections {
        let existing_identity = match account_identity_from_tags(connection.tags.as_ref()) {
            Some(existing_identity) => Some(existing_identity),
            None => fetch_identity(nango, integration_id, &connection.connection_id)
                .await
                .ok()
                .and_then(|(existing_identity, _)| existing_identity),
        };
        if !existing_identity.is_some_and(|existing| existing.eq_ignore_ascii_case(&identity)) {
            continue;
        }
        if integration_id == Outlook::ID
            && !is_same_microsoft_user(nango, &connection.connection_id, connection_id).await
        {
            continue;
        }
        return Ok(Lookup::Existing(Box::new(connection), identity));
    }

    Ok(Lookup::NotConnected)
}

async fn is_same_microsoft_user(nango: &NangoClient, first: &str, second: &str) -> bool {
    let (first, second) = futures_util::future::join(
        fetch_microsoft_user_id(nango, Outlook::ID, first),
        fetch_microsoft_user_id(nango, Outlook::ID, second),
    )
    .await;
    matches!((first, second), (Ok(Some(first)), Ok(Some(second))) if first == second)
}

async fn move_credentials(
    nango: &NangoClient,
    end_user_id: &str,
    integration_id: &str,
    connection_id: &str,
    existing: ConnectionListItem,
    account_identity: String,
) -> bool {
    let Ok(created) = nango
        .get_connection_with_refresh_token(connection_id, integration_id)
        .await
    else {
        tracing::warn!("failed to read credentials of the duplicate connection");
        return false;
    };
    let (Some(access_token), Some(refresh_token)) = (
        nonempty_str(&created.credentials["access_token"]),
        nonempty_str(&created.credentials["refresh_token"]),
    ) else {
        tracing::warn!("duplicate connection has no refresh token, keeping both connections");
        return false;
    };
    let mut credentials = json!({
        "type": "OAUTH2",
        "access_token": access_token,
        "refresh_token": refresh_token,
    });
    if let Some(expires_at) = nonempty_str(&created.credentials["expires_at"]) {
        credentials["expires_at"] = json!(expires_at);
    }

    let mut tags = existing.tags.unwrap_or_default();
    tags.insert("account_identity".to_string(), account_identity);
    let (email, display_name) = existing
        .end_user
        .map(|user| (user.email, user.display_name))
        .unwrap_or_default();

    let imported = nango
        .create_connection(CreateConnectionRequest {
            provider_config_key: integration_id.to_string(),
            connection_id: Some(existing.connection_id),
            credentials,
            metadata: existing.metadata.filter(Value::is_object),
            connection_config: Some(created.connection_config).filter(Value::is_object),
            end_user: Some(EndUser {
                id: end_user_id.to_string(),
                email,
                display_name,
                tags: Some(tags),
            }),
        })
        .await;
    if imported.is_err() {
        tracing::warn!("failed to move credentials to the existing connection");
        return false;
    }

    true
}

fn nonempty_str(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use anlg_nango::{AuthOperation, NangoWebhookEndUser, WebhookType};
    use wiremock::matchers::{body_partial_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::NangoConfig;
    use crate::routes::webhook::handle_auth_webhook;

    fn connection(id: i64, connection_id: &str, integration_id: &str, tags: Value) -> Value {
        json!({
            "id": id,
            "connection_id": connection_id,
            "provider_config_key": integration_id,
            "provider": integration_id,
            "created": "2026-01-01T00:00:00Z",
            "errors": [],
            "end_user": null,
            "tags": tags,
            "metadata": {"keep": connection_id},
            "connection_config": {"oauth_scopes_override": connection_id},
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "last_fetched_at": "2026-01-01T00:00:00Z",
            "credentials": {
                "type": "OAUTH2",
                "access_token": format!("{connection_id}-access"),
                "refresh_token": format!("{connection_id}-refresh"),
                "expires_at": "2026-01-01T01:00:00Z",
                "raw": {}
            }
        })
    }

    async fn mount_account(
        nango: &MockServer,
        connection_id: &str,
        endpoint: &str,
        response: Value,
    ) {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("connection-id", connection_id))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .mount(nango)
            .await;
    }

    async fn expect_saved_row(supabase: &MockServer, connection_id: &str, times: u64) {
        Mock::given(method("POST"))
            .and(path("/rest/v1/nango_connections"))
            .and(body_partial_json(json!({
                "user_id": "user-abc",
                "connection_id": connection_id,
                "status": "connected"
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(times)
            .mount(supabase)
            .await;
    }

    fn creation_webhook(integration_id: &str) -> NangoAuthWebhook {
        NangoAuthWebhook {
            r#type: WebhookType::Auth,
            operation: AuthOperation::Creation,
            connection_id: "conn-new".to_string(),
            auth_mode: "OAUTH2".to_string(),
            provider_config_key: integration_id.to_string(),
            provider: integration_id.to_string(),
            environment: "DEV".to_string(),
            success: true,
            tags: None,
            end_user: Some(NangoWebhookEndUser {
                end_user_id: "user-abc".to_string(),
                end_user_email: None,
                tags: None,
            }),
            error: None,
        }
    }

    fn delay(stalled: bool) -> Duration {
        Duration::from_secs(if stalled { 60 } else { 0 })
    }

    async fn connect_again(
        integration_id: &str,
        merged: bool,
        stalled: Option<&str>,
        mounts: &[(&str, &str, Value)],
    ) {
        let nango = MockServer::start().await;
        let supabase = MockServer::start().await;
        let state = AppState::new(NangoConfig::for_test(&nango.uri(), &supabase.uri()));

        Mock::given(method("GET"))
            .and(path("/connections"))
            .and(query_param("endUserId", "user-abc"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"connections": [
                    connection(2, "conn-new", integration_id, json!({})),
                    connection(1, "conn-old", integration_id, json!({
                        "end_user_id": "user-abc",
                        "account_identity": "Person@example.com"
                    })),
                ]})),
            )
            .mount(&nango)
            .await;
        for (connection_id, endpoint, response) in mounts {
            mount_account(&nango, connection_id, endpoint, response.clone()).await;
        }
        Mock::given(method("GET"))
            .and(path("/connections/conn-new"))
            .and(query_param("refresh_token", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(connection(
                2,
                "conn-new",
                integration_id,
                json!({}),
            )))
            .mount(&nango)
            .await;

        let times = u64::from(merged);
        Mock::given(method("POST"))
            .and(path("/connections"))
            .and(body_partial_json(json!({
                "connection_id": "conn-old",
                "provider_config_key": integration_id,
                "credentials": {
                    "type": "OAUTH2",
                    "access_token": "conn-new-access",
                    "refresh_token": "conn-new-refresh",
                    "expires_at": "2026-01-01T01:00:00Z"
                },
                "metadata": {"keep": "conn-old"},
                "connection_config": {"oauth_scopes_override": "conn-new"},
                "end_user": {"id": "user-abc"}
            })))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(connection(1, "conn-old", integration_id, json!({})))
                    .set_delay(delay(stalled == Some("import"))),
            )
            .expect(u64::from(merged || stalled == Some("import")))
            .mount(&nango)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/connections/conn-new"))
            .respond_with(ResponseTemplate::new(200).set_delay(delay(stalled == Some("delete"))))
            .expect(times)
            .mount(&nango)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/connections/conn-old"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&nango)
            .await;
        expect_saved_row(&supabase, "conn-old", times).await;
        expect_saved_row(&supabase, "conn-new", 1 - times).await;

        handle_auth_webhook(&state, creation_webhook(integration_id))
            .await
            .unwrap();

        nango.verify().await;
        supabase.verify().await;
    }

    #[tokio::test]
    async fn reconnecting_google_account_keeps_one_connection() {
        let primary = "/proxy/calendar/v3/calendars/primary";
        for (account, merged) in [("person@example.com", true), ("other@example.com", false)] {
            connect_again(
                "google-calendar",
                merged,
                None,
                &[("conn-new", primary, json!({"id": account}))],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn outlook_accounts_sharing_an_address_stay_separate() {
        let me = "/proxy/v1.0/me";
        for (existing_id, merged) in [("microsoft-1", true), ("microsoft-2", false)] {
            let account = |id: &str| json!({"id": id, "mail": "person@example.com"});
            connect_again(
                "outlook",
                merged,
                None,
                &[
                    ("conn-new", me, account("microsoft-1")),
                    ("conn-old", me, account(existing_id)),
                ],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn stalled_nango_requests_do_not_lose_the_connection() {
        let mounts = [(
            "conn-new",
            "/proxy/calendar/v3/calendars/primary",
            json!({"id": "person@example.com"}),
        )];
        futures_util::future::join(
            connect_again("google-calendar", false, Some("import"), &mounts),
            connect_again("google-calendar", true, Some("delete"), &mounts),
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_creation_does_not_restore_a_merged_connection() {
        let nango = MockServer::start().await;
        let supabase = MockServer::start().await;
        let state = AppState::new(NangoConfig::for_test(&nango.uri(), &supabase.uri()));
        Mock::given(method("GET"))
            .and(path("/connections"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"connections": [
                    connection(1, "conn-old", "google-calendar", json!({})),
                ]})),
            )
            .mount(&nango)
            .await;
        Mock::given(method("GET"))
            .and(path("/connections/conn-new"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"error": {"code": "not_found"}})),
            )
            .expect(1)
            .mount(&nango)
            .await;
        expect_saved_row(&supabase, "conn-new", 0).await;

        handle_auth_webhook(&state, creation_webhook("google-calendar"))
            .await
            .unwrap();

        nango.verify().await;
        supabase.verify().await;
    }
}
