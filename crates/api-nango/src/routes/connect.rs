use anlg_api_auth::AuthContext;
use axum::{Extension, Json, extract::State};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::Result;
use crate::state::AppState;

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSessionRequest {
    pub integration_id: String,
    #[serde(default = "default_session_mode")]
    pub mode: SessionMode,
    #[serde(default)]
    pub connection_id: Option<String>,
}

fn default_session_mode() -> SessionMode {
    SessionMode::Auto
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Auto,
    Connect,
    Reconnect,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionResponse {
    pub token: String,
    pub expires_at: String,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

#[utoipa::path(
    post,
    path = "/session",
    request_body(content = CreateSessionRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Session created", body = SessionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nango",
)]
pub async fn create_session(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<CreateSessionRequest>,
) -> Result<Json<SessionResponse>> {
    let user_id = auth.claims.sub;

    match body.mode {
        SessionMode::Connect => {
            // Always create a new connection
        }
        SessionMode::Reconnect => {
            let connection_id = body.connection_id.as_deref().ok_or_else(|| {
                crate::error::NangoError::BadRequest(
                    "connection_id is required for reconnect mode".to_string(),
                )
            })?;

            let owns = state
                .supabase
                .verify_connection_ownership(
                    &auth.token,
                    &user_id,
                    connection_id,
                    &body.integration_id,
                )
                .await?;

            if !owns {
                return Err(crate::error::NangoError::Forbidden(
                    "connection not found or not owned by user".to_string(),
                ));
            }

            let reconnect_req = anlg_nango::ReconnectSessionRequest {
                connection_id: connection_id.to_string(),
                integration_id: body.integration_id.clone(),
                integrations_config_defaults: crate::integrations::integrations_config_defaults(
                    &body.integration_id,
                ),
            };

            match state.nango.reconnect_session(reconnect_req).await {
                Ok(session) => {
                    return Ok(Json(SessionResponse {
                        token: session.token,
                        expires_at: session.expires_at,
                        mode: "reconnect".to_string(),
                        connection_id: Some(connection_id.to_string()),
                    }));
                }
                Err(anlg_nango::Error::Api(status @ (404 | 410), _response_body)) => {
                    tracing::warn!(
                        upstream.status_code = status,
                        "reconnect session failed with missing connection, cleaning stale local row"
                    );
                    state
                        .supabase
                        .delete_connection_by_connection(&body.integration_id, connection_id)
                        .await?;
                }
                Err(err) => {
                    log_nango_session_error("reconnect", &err);
                    return Err(err.into());
                }
            }
        }
        SessionMode::Auto => {
            if let Some(existing) = state
                .supabase
                .lookup_connection(&auth.token, &user_id, &body.integration_id)
                .await?
            {
                let reconnect_req = anlg_nango::ReconnectSessionRequest {
                    connection_id: existing.connection_id.clone(),
                    integration_id: body.integration_id.clone(),
                    integrations_config_defaults: crate::integrations::integrations_config_defaults(
                        &body.integration_id,
                    ),
                };

                match state.nango.reconnect_session(reconnect_req).await {
                    Ok(session) => {
                        return Ok(Json(SessionResponse {
                            token: session.token,
                            expires_at: session.expires_at,
                            mode: "reconnect".to_string(),
                            connection_id: Some(existing.connection_id),
                        }));
                    }
                    Err(anlg_nango::Error::Api(status @ (404 | 410), _response_body)) => {
                        tracing::warn!(
                            anarlog.connection.status = %existing.status,
                            upstream.status_code = status,
                            "reconnect session failed with missing connection, cleaning stale local row"
                        );
                        state
                            .supabase
                            .delete_connection_by_connection(
                                &body.integration_id,
                                &existing.connection_id,
                            )
                            .await?;
                    }
                    Err(err) => {
                        log_nango_session_error("auto_reconnect", &err);
                        return Err(err.into());
                    }
                }
            }
        }
    }

    let email = auth.claims.email;

    let mut tags = std::collections::HashMap::new();
    tags.insert("end_user_id".to_string(), user_id.clone());
    if let Some(ref e) = email {
        tags.insert("end_user_email".to_string(), e.clone());
    }

    let req = anlg_nango::CreateConnectSessionRequest {
        end_user: anlg_nango::EndUser {
            id: user_id,
            display_name: None,
            email,
            tags: Some(tags),
        },
        organization: None,
        allowed_integrations: Some(vec![body.integration_id.clone()]),
        integrations_config_defaults: crate::integrations::integrations_config_defaults(
            &body.integration_id,
        ),
    };

    let session = state
        .nango
        .create_connect_session(req)
        .await
        .inspect_err(|err| log_nango_session_error("connect", err))?;

    Ok(Json(SessionResponse {
        token: session.token,
        expires_at: session.expires_at,
        mode: "connect".to_string(),
        connection_id: None,
    }))
}

fn log_nango_session_error(stage: &'static str, err: &anlg_nango::Error) {
    let status = match err {
        anlg_nango::Error::Api(status, _) => Some(*status),
        _ => None,
    };
    tracing::warn!(
        anarlog.error.stage = stage,
        upstream.status_code = status,
        "nango_session_creation_failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NangoConfig;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn auth_context() -> AuthContext {
        AuthContext {
            token: "user-jwt".to_string(),
            claims: serde_json::from_value(serde_json::json!({
                "sub": "user-1",
                "email": "alice@example.com",
                "entitlements": ["hyprnote_pro"]
            }))
            .unwrap(),
        }
    }

    #[tokio::test]
    async fn reconnect_falls_back_to_fresh_connect_when_nango_connection_is_gone() {
        for missing_status in [404u16, 410] {
            let nango_mock = MockServer::start().await;
            let supabase_mock = MockServer::start().await;
            let state = AppState::new(NangoConfig::for_test(
                &nango_mock.uri(),
                &supabase_mock.uri(),
            ));

            Mock::given(method("GET"))
                .and(path("/rest/v1/nango_connections"))
                .and(query_param("user_id", "eq.user-1"))
                .and(query_param("connection_id", "eq.stale-conn"))
                .and(query_param("integration_id", "eq.hubspot"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    { "connection_id": "stale-conn" }
                ])))
                .expect(1)
                .mount(&supabase_mock)
                .await;

            Mock::given(method("POST"))
                .and(path("/connect/sessions/reconnect"))
                .respond_with(ResponseTemplate::new(missing_status).set_body_string("not found"))
                .expect(1)
                .mount(&nango_mock)
                .await;

            Mock::given(method("DELETE"))
                .and(path("/rest/v1/nango_connections"))
                .and(query_param("integration_id", "eq.hubspot"))
                .and(query_param("connection_id", "eq.stale-conn"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&supabase_mock)
                .await;

            Mock::given(method("POST"))
                .and(path("/connect/sessions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": {
                        "token": "fresh-connect-token",
                        "expires_at": "2026-12-03T00:00:00Z"
                    }
                })))
                .expect(1)
                .mount(&nango_mock)
                .await;

            let Json(resp) = create_session(
                State(state),
                Extension(auth_context()),
                Json(CreateSessionRequest {
                    integration_id: "hubspot".to_string(),
                    mode: SessionMode::Reconnect,
                    connection_id: Some("stale-conn".to_string()),
                }),
            )
            .await
            .unwrap();

            assert_eq!(resp.token, "fresh-connect-token");
            assert_eq!(resp.mode, "connect");
            assert_eq!(resp.connection_id, None);
            nango_mock.verify().await;
            supabase_mock.verify().await;
        }
    }

    #[tokio::test]
    async fn reconnect_rejects_unowned_connection_and_propagates_upstream_errors() {
        let nango_mock = MockServer::start().await;
        let supabase_mock = MockServer::start().await;
        let state = AppState::new(NangoConfig::for_test(
            &nango_mock.uri(),
            &supabase_mock.uri(),
        ));

        Mock::given(method("GET"))
            .and(path("/rest/v1/nango_connections"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&supabase_mock)
            .await;

        let err = create_session(
            State(state),
            Extension(auth_context()),
            Json(CreateSessionRequest {
                integration_id: "hubspot".to_string(),
                mode: SessionMode::Reconnect,
                connection_id: Some("other-users-conn".to_string()),
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, crate::error::NangoError::Forbidden(_)));

        let nango_mock = MockServer::start().await;
        let supabase_mock = MockServer::start().await;
        let state = AppState::new(NangoConfig::for_test(
            &nango_mock.uri(),
            &supabase_mock.uri(),
        ));
        Mock::given(method("GET"))
            .and(path("/rest/v1/nango_connections"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "connection_id": "conn-1" }
            ])))
            .expect(1)
            .mount(&supabase_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/connect/sessions/reconnect"))
            .respond_with(ResponseTemplate::new(503).set_body_string("upstream unavailable"))
            .expect(1)
            .mount(&nango_mock)
            .await;

        let err = create_session(
            State(state),
            Extension(auth_context()),
            Json(CreateSessionRequest {
                integration_id: "hubspot".to_string(),
                mode: SessionMode::Reconnect,
                connection_id: Some("conn-1".to_string()),
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, crate::error::NangoError::Nango(_)));
    }
}
