use anlg_api_auth::AuthContext;
use axum::{
    Extension, Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::{
    GoogleContacts, NangoConnectionError, NangoConnectionState, NangoIntegrationId,
    is_provider_auth_failure, state::AppState,
};

const CONNECTIONS_PATH: &str = "/v1/people/me/connections?personFields=names,emailAddresses,organizations,photos&pageSize=1000";

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GoogleContactsRequest {
    pub connection_id: String,
    #[serde(default)]
    pub page_token: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, utoipa::ToSchema)]
pub struct GoogleContact {
    pub resource_name: String,
    pub name: Option<String>,
    pub emails: Vec<String>,
    pub organization: Option<String>,
    pub job_title: Option<String>,
    pub photo_url: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct GoogleContactsPage {
    pub contacts: Vec<GoogleContact>,
    pub next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connections {
    #[serde(default)]
    connections: Vec<Person>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Person {
    resource_name: String,
    #[serde(default)]
    names: Vec<Field>,
    #[serde(default)]
    email_addresses: Vec<Field>,
    #[serde(default)]
    organizations: Vec<Field>,
    #[serde(default)]
    photos: Vec<Field>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Field {
    metadata: Metadata,
    display_name: Option<String>,
    value: Option<String>,
    name: Option<String>,
    title: Option<String>,
    url: Option<String>,
    #[serde(rename = "default")]
    generated: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Metadata {
    primary: bool,
}

fn primary(fields: &[Field]) -> Option<&Field> {
    fields
        .iter()
        .find(|field| field.metadata.primary)
        .or(fields.first())
}

fn text(value: Option<&String>) -> Option<String> {
    value
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl From<Person> for GoogleContact {
    fn from(mut person: Person) -> Self {
        person
            .email_addresses
            .sort_by_key(|email| !email.metadata.primary);
        person.photos.retain(|photo| !photo.generated);
        let organization = primary(&person.organizations);
        Self {
            name: primary(&person.names).and_then(|name| text(name.display_name.as_ref())),
            emails: person
                .email_addresses
                .iter()
                .filter_map(|email| text(email.value.as_ref()))
                .collect(),
            organization: organization.and_then(|field| text(field.name.as_ref())),
            job_title: organization.and_then(|field| text(field.title.as_ref())),
            photo_url: primary(&person.photos).and_then(|photo| text(photo.url.as_ref())),
            resource_name: person.resource_name,
        }
    }
}

pub enum GoogleContactsError {
    Connection(NangoConnectionError),
    RateLimited,
    Unavailable,
}

impl IntoResponse for GoogleContactsError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Connection(error) => return error.into_response(),
            Self::RateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                "Google Contacts is busy. Try again later.",
            ),
            Self::Unavailable => (
                StatusCode::BAD_GATEWAY,
                "Google Contacts request failed. Try again.",
            ),
        };
        anlg_api_error::error_response(status, "google_contacts_error", message)
    }
}

impl From<NangoConnectionError> for GoogleContactsError {
    fn from(error: NangoConnectionError) -> Self {
        Self::Connection(error)
    }
}

impl From<anlg_nango::Error> for GoogleContactsError {
    fn from(_: anlg_nango::Error) -> Self {
        Self::Unavailable
    }
}

impl From<reqwest::Error> for GoogleContactsError {
    fn from(_: reqwest::Error) -> Self {
        Self::Unavailable
    }
}

#[utoipa::path(
    post,
    path = "/google-contacts/list",
    operation_id = "google_contacts_list",
    request_body = GoogleContactsRequest,
    responses(
        (status = 200, description = "One page of the user's Google contacts", body = GoogleContactsPage),
        (status = 400, description = "Google Contacts is not connected"),
        (status = 401, description = "Unauthorized"),
        (status = 424, description = "Google Contacts requires reconnect"),
        (status = 429, description = "Google is rate limiting requests"),
        (status = 502, description = "Google Contacts is unavailable"),
    ),
    tag = "nango",
)]
pub async fn list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(request): Json<GoogleContactsRequest>,
) -> Result<Response, GoogleContactsError> {
    let connections = NangoConnectionState::from_config(&state.config);
    let proxy = connections
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            GoogleContacts::ID,
            &request.connection_id,
        )
        .await?
        .into_proxy()
        .base_url_override("https://people.googleapis.com")
        .retries(0);
    let path = match &request.page_token {
        Some(token) => format!(
            "{CONNECTIONS_PATH}&pageToken={}",
            urlencoding::encode(token)
        ),
        None => CONNECTIONS_PATH.to_owned(),
    };
    let response = proxy
        .get(path)?
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(refused(&connections, &request.connection_id, status, &body).await);
    }
    let page: Connections = response.json().await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(GoogleContactsPage {
            contacts: page.connections.into_iter().map(Into::into).collect(),
            next_page_token: text(page.next_page_token.as_ref()),
        }),
    )
        .into_response())
}

async fn refused(
    connections: &NangoConnectionState,
    connection_id: &str,
    status: StatusCode,
    body: &str,
) -> GoogleContactsError {
    tracing::warn!(
        upstream.status_code = status.as_u16(),
        "google_contacts_request_refused"
    );
    if is_provider_auth_failure(&format!("({}) {body}", status.as_u16())) {
        if connections
            .mark_reconnect_required(
                GoogleContacts::ID,
                connection_id,
                "Google Contacts access expired or was removed",
            )
            .await
            .is_err()
        {
            tracing::warn!("failed to persist google contacts reconnect_required");
        }
        return NangoConnectionError::ReconnectRequired(GoogleContacts::ID.to_owned()).into();
    }
    if status == StatusCode::TOO_MANY_REQUESTS || body.contains("RATE_LIMIT_EXCEEDED") {
        return GoogleContactsError::RateLimited;
    }
    GoogleContactsError::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::NangoConfig, routes::connect};
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param, query_param_is_missing},
    };

    fn auth() -> AuthContext {
        AuthContext {
            token: "user-jwt".into(),
            claims: serde_json::from_value(json!({"sub": "user-1"})).unwrap(),
        }
    }

    async fn connected() -> (MockServer, AppState) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/v1/nango_connections"))
            .and(query_param("user_id", "eq.user-1"))
            .and(query_param("integration_id", "eq.google-contacts"))
            .and(query_param("connection_id", "eq.contacts-1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{"connection_id": "contacts-1", "status": "connected"}])),
            )
            .mount(&server)
            .await;
        let state = AppState::new(NangoConfig::for_test(&server.uri(), &server.uri()));
        (server, state)
    }

    async fn page(state: &AppState, token: Option<&str>) -> (StatusCode, Value) {
        let response = list(
            State(state.clone()),
            Extension(auth()),
            Json(GoogleContactsRequest {
                connection_id: "contacts-1".into(),
                page_token: token.map(str::to_owned),
            }),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn connecting_and_reconnecting_request_only_the_read_only_contacts_scope() {
        for (mode, route) in [
            (connect::SessionMode::Connect, "/connect/sessions"),
            (
                connect::SessionMode::Reconnect,
                "/connect/sessions/reconnect",
            ),
        ] {
            let (server, state) = connected().await;
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({"data": {"token": "session", "expires_at": "2026-12-31T00:00:00Z"}}),
                ))
                .mount(&server)
                .await;
            let _ = connect::create_session(
                State(state),
                Extension(auth()),
                Json(connect::CreateSessionRequest {
                    integration_id: "google-contacts".into(),
                    mode,
                    connection_id: Some("contacts-1".into()),
                }),
            )
            .await
            .unwrap();
            let requests = server.received_requests().await.unwrap();
            let request = requests
                .iter()
                .find(|request| request.url.path() == route)
                .unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body["integrations_config_defaults"],
                json!({"google-contacts": {"connection_config": {
                    "oauth_scopes_override": "https://www.googleapis.com/auth/contacts.readonly"
                }}})
            );
        }
    }

    #[tokio::test]
    async fn pages_carry_only_the_fields_contacts_shows() {
        let (server, state) = connected().await;
        let google = || {
            Mock::given(method("GET"))
                .and(path("/proxy/v1/people/me/connections"))
                .and(header("provider-config-key", "google-contacts"))
                .and(header("connection-id", "contacts-1"))
                .and(header("base-url-override", "https://people.googleapis.com"))
                .and(query_param(
                    "personFields",
                    "names,emailAddresses,organizations,photos",
                ))
        };
        google()
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "connections": [{
                    "resourceName": "people/c1",
                    "etag": "private-etag",
                    "names": [
                        {"displayName": "Profile Name"},
                        {"displayName": " Ada Lovelace ", "metadata": {"primary": true}}
                    ],
                    "emailAddresses": [
                        {"value": "ada@home.example"},
                        {"value": "ada@work.example", "metadata": {"primary": true}}
                    ],
                    "organizations": [{"name": "Analytical Engines", "title": "Founder"}],
                    "photos": [{"url": "https://lh3.googleusercontent.com/ada=s100"}],
                    "phoneNumbers": [{"value": "+1 555 0100"}]
                }],
                "nextPageToken": "next/page=",
                "totalPeople": 2
            })))
            .mount(&server)
            .await;
        google()
            .and(query_param("pageToken", "next/page="))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "connections": [{
                    "resourceName": "people/c2",
                    "photos": [{"url": "https://lh3.googleusercontent.com/default", "default": true}]
                }]
            })))
            .mount(&server)
            .await;

        let (status, first) = page(&state, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            first,
            json!({
                "contacts": [{
                    "resource_name": "people/c1",
                    "name": "Ada Lovelace",
                    "emails": ["ada@work.example", "ada@home.example"],
                    "organization": "Analytical Engines",
                    "job_title": "Founder",
                    "photo_url": "https://lh3.googleusercontent.com/ada=s100"
                }],
                "next_page_token": "next/page="
            })
        );
        let (_, last) = page(&state, first["next_page_token"].as_str()).await;
        assert_eq!(last["contacts"][0]["photo_url"], Value::Null);
        assert_eq!(last["next_page_token"], Value::Null);
    }

    #[tokio::test]
    async fn refused_requests_ask_to_reconnect_only_when_access_is_gone() {
        for (upstream, body, expected) in [
            (401, "ada@home.example", StatusCode::FAILED_DEPENDENCY),
            (
                403,
                "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
                StatusCode::FAILED_DEPENDENCY,
            ),
            (403, "SERVICE_DISABLED", StatusCode::BAD_GATEWAY),
            (429, "", StatusCode::TOO_MANY_REQUESTS),
            (500, "ada@home.example", StatusCode::BAD_GATEWAY),
        ] {
            let (server, state) = connected().await;
            Mock::given(method("GET"))
                .and(path("/proxy/v1/people/me/connections"))
                .respond_with(ResponseTemplate::new(upstream).set_body_string(body))
                .mount(&server)
                .await;
            Mock::given(method("PATCH"))
                .and(path("/rest/v1/nango_connections"))
                .respond_with(ResponseTemplate::new(204))
                .expect(u64::from(expected == StatusCode::FAILED_DEPENDENCY))
                .mount(&server)
                .await;
            let (status, response) = page(&state, None).await;
            assert_eq!(status, expected, "{upstream} {body}");
            assert!(!response.to_string().contains("ada@"));
        }
    }
}
