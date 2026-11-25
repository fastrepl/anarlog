use anlg_api_auth::AuthContext;
use anlg_api_nango::NangoConnectionState;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::contacts::{
    CrmContact, CrmContactContext, CrmContactQuery, CrmDeal, CrmLoggedNote, CrmNote, CrmNoteInput,
    matching_contacts,
};
use crate::error::{CrmError, Result, map_provider_error};
use crate::providers::{CrmProvider, MAX_CONTACT_RESULTS, resolve};

#[derive(Debug, Deserialize, ToSchema)]
pub struct CrmSearchContactsRequest {
    pub provider: String,
    pub connection_id: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CrmSearchContactsResponse {
    pub contacts: Vec<CrmContact>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CrmContactContextRequest {
    pub provider: String,
    pub connection_id: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmContactContextResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<CrmContact>,
    pub deals: Vec<CrmDeal>,
    pub notes: Vec<CrmNote>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CrmLogNoteRequest {
    pub provider: String,
    pub connection_id: String,
    #[serde(default)]
    pub contact_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub occurred_at: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmLogNoteResponse {
    #[serde(flatten)]
    pub logged: CrmLoggedNote,
}

fn validate_provider_connection(
    provider_id: &str,
    connection_id: &str,
) -> Result<&'static CrmProvider> {
    let provider = resolve(provider_id)
        .ok_or_else(|| CrmError::BadRequest(format!("unknown CRM provider: {provider_id}")))?;
    if connection_id.trim().is_empty() {
        return Err(CrmError::BadRequest(
            "connection_id is required".to_string(),
        ));
    }
    Ok(provider)
}

fn build_query(email: Option<String>, name: Option<String>) -> CrmContactQuery {
    CrmContactQuery {
        email: email
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
        name: name.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()),
    }
}

#[utoipa::path(
    post,
    path = "/search-contacts",
    operation_id = "crm_search_contacts",
    request_body = CrmSearchContactsRequest,
    responses(
        (status = 200, description = "Matching CRM contacts", body = CrmSearchContactsResponse),
        (status = 400, description = "Unknown provider or missing query"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "No Nango connection for the provider"),
        (status = 424, description = "CRM connection requires reconnect"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = [])),
    tag = "crm",
)]
pub async fn search_contacts(
    Extension(auth): Extension<AuthContext>,
    Extension(nango_state): Extension<NangoConnectionState>,
    Json(req): Json<CrmSearchContactsRequest>,
) -> Result<Json<CrmSearchContactsResponse>> {
    let provider = validate_provider_connection(&req.provider, &req.connection_id)?;
    let query = build_query(req.email, req.name);
    if query.email.is_none() && query.name.is_none() {
        return Err(CrmError::BadRequest(
            "email or name is required".to_string(),
        ));
    }

    let http = nango_state
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            provider.nango_integration_id,
            &req.connection_id,
        )
        .await?;

    let limit = req
        .limit
        .map(|limit| limit as usize)
        .unwrap_or(MAX_CONTACT_RESULTS)
        .clamp(1, 50);
    // Fetch extra candidates upstream: `matching_contacts` may drop provider
    // hits, so requesting only `limit` records can hide later matches.
    let fetch = (limit * 2).clamp(10, 100);
    let contacts = match (provider.search)(http, query.clone(), fetch).await {
        Ok(contacts) => contacts,
        Err(err) => {
            return Err(map_provider_error(
                &nango_state,
                provider.nango_integration_id,
                &req.connection_id,
                err,
            )
            .await);
        }
    };
    Ok(Json(CrmSearchContactsResponse {
        contacts: matching_contacts(contacts, &query, limit),
    }))
}

#[utoipa::path(
    post,
    path = "/contact-context",
    operation_id = "crm_contact_context",
    request_body = CrmContactContextRequest,
    responses(
        (status = 200, description = "CRM contact profile with recent deals and notes", body = CrmContactContextResponse),
        (status = 400, description = "Unknown provider or missing query"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "No Nango connection for the provider"),
        (status = 424, description = "CRM connection requires reconnect"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = [])),
    tag = "crm",
)]
pub async fn contact_context(
    Extension(auth): Extension<AuthContext>,
    Extension(nango_state): Extension<NangoConnectionState>,
    Json(req): Json<CrmContactContextRequest>,
) -> Result<Json<CrmContactContextResponse>> {
    let provider = validate_provider_connection(&req.provider, &req.connection_id)?;
    let query = build_query(req.email, req.name);
    if query.email.is_none() && query.name.is_none() {
        return Err(CrmError::BadRequest(
            "email or name is required".to_string(),
        ));
    }

    let http = nango_state
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            provider.nango_integration_id,
            &req.connection_id,
        )
        .await?;

    let limit = req
        .limit
        .map(|limit| limit as usize)
        .unwrap_or(MAX_CONTACT_RESULTS)
        .clamp(1, 20);
    let CrmContactContext {
        contact,
        deals,
        notes,
    } = match (provider.context)(http, query, limit).await {
        Ok(context) => context,
        Err(err) => {
            return Err(map_provider_error(
                &nango_state,
                provider.nango_integration_id,
                &req.connection_id,
                err,
            )
            .await);
        }
    };
    Ok(Json(CrmContactContextResponse {
        contact,
        deals,
        notes,
    }))
}

#[utoipa::path(
    post,
    path = "/log-note",
    operation_id = "crm_log_note",
    request_body = CrmLogNoteRequest,
    responses(
        (status = 200, description = "Meeting note logged to CRM", body = CrmLogNoteResponse),
        (status = 400, description = "Unknown provider or invalid note request"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "No matching contact or connection"),
        (status = 409, description = "Multiple CRM contacts matched the provided name"),
        (status = 424, description = "CRM connection requires reconnect"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = [])),
    tag = "crm",
)]
pub async fn log_note(
    Extension(auth): Extension<AuthContext>,
    Extension(nango_state): Extension<NangoConnectionState>,
    Json(req): Json<CrmLogNoteRequest>,
) -> Result<Json<CrmLogNoteResponse>> {
    let provider = validate_provider_connection(&req.provider, &req.connection_id)?;
    let contact_id = req
        .contact_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let query = build_query(req.email, req.name);
    if contact_id.is_none() && query.email.is_none() && query.name.is_none() {
        return Err(CrmError::BadRequest(
            "contact_id, email, or name is required".to_string(),
        ));
    }
    if req.body.trim().is_empty() && req.title.trim().is_empty() {
        return Err(CrmError::BadRequest(
            "title or body is required".to_string(),
        ));
    }

    let http = nango_state
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            provider.nango_integration_id,
            &req.connection_id,
        )
        .await?;

    let input = CrmNoteInput {
        contact_id,
        query,
        title: req.title,
        body: req.body,
        occurred_at: req.occurred_at,
    };
    let logged = match (provider.log_note)(http, input).await {
        Ok(logged) => logged,
        Err(err) => {
            return Err(map_provider_error(
                &nango_state,
                provider.nango_integration_id,
                &req.connection_id,
                err,
            )
            .await);
        }
    };
    Ok(Json(CrmLogNoteResponse { logged }))
}

#[cfg(test)]
mod tests {
    use anlg_api_auth::AuthContext;
    use anlg_api_nango::{NangoConfig, NangoConnectionState};
    use axum::{
        Extension, Router,
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn setup_app(server: &MockServer) -> Router {
        Mock::given(method("GET"))
            .and(path("/rest/v1/nango_connections"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!([{"status": "connected"}])),
            )
            .mount(server)
            .await;

        let config = NangoConfig::new(
            &anlg_api_env::NangoEnv {
                nango_api_base: Some(server.uri()),
                nango_api_key: "fixture-key".to_string(),
                nango_webhook_signing_key: "fixture-signing".to_string(),
            },
            &anlg_api_env::SupabaseEnv {
                supabase_url: server.uri(),
                supabase_anon_key: "fixture-anon".to_string(),
                supabase_service_role_key: "service-key".to_string(),
            },
            Some("service-key".to_string()),
        );
        let auth = AuthContext {
            token: "user-token".to_string(),
            claims: serde_json::from_value(json!({"sub": "user-1"})).unwrap(),
        };
        crate::router()
            .layer(Extension(NangoConnectionState::from_config(&config)))
            .layer(Extension(auth))
    }

    async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::post(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn routes_validate_requests_and_map_not_found_conflict_and_reconnect_required() {
        let server = MockServer::start().await;
        let app = setup_app(&server).await;

        // 400 validation errors on /contact-context and /log-note
        let (status, body) = post_json(
            &app,
            "/contact-context",
            json!({"provider": "unknown", "connection_id": "conn-1", "email": "ada@acme.com"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let (status, body) = post_json(
            &app,
            "/contact-context",
            json!({"provider": "hubspot", "connection_id": "conn-1"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let (status, body) = post_json(
            &app,
            "/log-note",
            json!({"provider": "hubspot", "connection_id": "conn-1", "email": "ada@acme.com", "title": " ", "body": ""}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        // 404 contact_not_found on /log-note
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        let (status, body) = post_json(
            &app,
            "/log-note",
            json!({"provider": "hubspot", "connection_id": "conn-1", "email": "missing@acme.com", "title": "Sync", "body": "Summary"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "contact_not_found");

        // 424 reconnect_required on HubSpot 403 MISSING_SCOPES
        let scope_server = MockServer::start().await;
        let scope_app = setup_app(&scope_server).await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "status": "error",
                "message": "This app hasn't been granted all required scopes to make this call.",
                "category": "MISSING_SCOPES"
            })))
            .mount(&scope_server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/rest/v1/nango_connections"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&scope_server)
            .await;

        let (status, body) = post_json(
            &scope_app,
            "/contact-context",
            json!({"provider": "hubspot", "connection_id": "conn-1", "email": "ada@acme.com"}),
        )
        .await;
        assert_eq!(status, StatusCode::FAILED_DEPENDENCY);
        assert_eq!(body["error"]["code"], "reconnect_required");

        // 409 ambiguous_contact on name-only multi-match
        let ambig_server = MockServer::start().await;
        let ambig_app = setup_app(&ambig_server).await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"id": "1", "properties": {"firstname": "Ada", "lastname": "Lovelace"}},
                    {"id": "2", "properties": {"firstname": "Ada", "lastname": "Lovelace"}}
                ]
            })))
            .mount(&ambig_server)
            .await;
        let (status, body) = post_json(
            &ambig_app,
            "/log-note",
            json!({"provider": "hubspot", "connection_id": "conn-1", "name": "Ada Lovelace", "title": "Sync", "body": "Summary"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "ambiguous_contact");
    }
}
