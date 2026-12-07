use anlg_api_nango::{NangoConnectionError, NangoConnectionState, is_provider_auth_failure};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, CrmError>;

#[derive(Debug, Error)]
pub enum CrmError {
    #[error("Invalid request: {0}")]
    BadRequest(String),

    #[error("Contact not found: {0}")]
    NotFound(String),

    #[error("Ambiguous contact match: {0}")]
    AmbiguousContact(String),

    #[error("CRM provider request failed: {0}")]
    Provider(String),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error(transparent)]
    NangoConnection(#[from] anlg_api_nango::NangoConnectionError),
}

fn contains_exact_token(haystack: &str, token: &str) -> bool {
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(token) {
        let index = start + offset;
        let before_ok = haystack[..index]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
        let after_index = index + token.len();
        let after_ok = haystack[after_index..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
        if before_ok && after_ok {
            return true;
        }
        start = after_index;
    }
    false
}

/// Detects provider auth failures including CRM-specific missing OAuth scope
/// responses (such as HubSpot 403 `MISSING_SCOPES`, Salesforce `INSUFFICIENT_ACCESS`
/// or `INVALID_SESSION_ID`, and Attio/Pipedrive missing-scope responses) while
/// preserving non-auth 403s and transient failures.
pub(crate) fn is_crm_auth_failure(message: &str) -> bool {
    if is_provider_auth_failure(message) {
        return true;
    }
    let lower = message.to_lowercase();
    if lower.contains("missing_scopes")
        || lower.contains("missing_scope")
        || lower.contains("insufficient_scope")
        || lower.contains("insufficient_scopes")
        || lower.contains("invalid_session_id")
        || lower.contains("missing_oauth_scope")
        || lower.contains("invalid_scope")
        || lower.contains("scope_not_allowed")
        || lower.contains("scope_required")
        || lower.contains("hasn't been granted all required scopes")
        || lower.contains("does not have the required scope")
        || lower.contains("does not have required scope")
        || lower.contains("lacks required scope")
        || contains_exact_token(&lower, "insufficient_access")
    {
        return true;
    }
    let is_forbidden = lower.contains("status 403") || lower.contains("(403");
    is_forbidden && lower.contains("oauth") && lower.contains("scope")
}

pub async fn map_provider_error(
    nango_state: &NangoConnectionState,
    integration_id: &str,
    connection_id: &str,
    err: CrmError,
) -> CrmError {
    let CrmError::Provider(ref message) = err else {
        return err;
    };
    if !is_crm_auth_failure(message) {
        return err;
    }

    if let Err(mark_err) = nango_state
        .mark_reconnect_required(integration_id, connection_id, message)
        .await
    {
        tracing::warn!(
            error = %mark_err,
            integration_id,
            connection_id,
            "failed to persist crm reconnect_required"
        );
    }

    CrmError::NangoConnection(NangoConnectionError::ReconnectRequired(
        integration_id.to_string(),
    ))
}

impl IntoResponse for CrmError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, "contact_not_found", message),
            Self::AmbiguousContact(message) => (StatusCode::CONFLICT, "ambiguous_contact", message),
            Self::Provider(message) => (StatusCode::BAD_GATEWAY, "provider_error", message),
            Self::Internal(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_server_error",
                message,
            ),
            Self::NangoConnection(err) => return err.into_response(),
        };

        anlg_api_error::error_response(status, code, &message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn map_provider_error_marks_reconnect_required_on_auth_and_missing_scope_failures() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/rest/v1/nango_connections"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        let config = anlg_api_nango::NangoConfig::new(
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
        let state = NangoConnectionState::from_config(&config);

        for failure_msg in [
            "API error (status 401): invalid_grant",
            r#"API error (status 403): {"status":"error","message":"This app hasn't been granted all required scopes to make this call.","category":"MISSING_SCOPES"}"#,
        ] {
            let err = map_provider_error(
                &state,
                "hubspot",
                "conn-1",
                CrmError::Provider(failure_msg.to_string()),
            )
            .await;
            let response = err.into_response();
            assert_eq!(response.status(), StatusCode::FAILED_DEPENDENCY);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], "reconnect_required");
        }

        for non_auth_msg in [
            r#"API error (status 403): {"message":"Forbidden"}"#,
            r#"API error (status 403): {"errorCode":"INSUFFICIENT_ACCESS_OR_READONLY"}"#,
            "API error (status 503): unavailable",
        ] {
            let err = map_provider_error(
                &state,
                "hubspot",
                "conn-1",
                CrmError::Provider(non_auth_msg.to_string()),
            )
            .await;
            assert_eq!(err.into_response().status(), StatusCode::BAD_GATEWAY);
        }
    }

    #[test]
    fn recognizes_crm_missing_scope_errors_without_misclassifying_generic_forbidden() {
        for auth_err in [
            r#"API error (status 403): {"category":"MISSING_SCOPES"}"#,
            r#"API error (status 403): [{"errorCode":"INSUFFICIENT_ACCESS","message":"API access denied"}]"#,
            r#"API error (status 401): [{"errorCode":"INVALID_SESSION_ID"}]"#,
            r#"API error (status 403): {"code":"insufficient_scope","message":"Token does not have required scope"}"#,
            r#"API error (status 403): {"error":"Token does not have the required scope for notes"}"#,
            r#"API error (status 403): {"error":"OAuth token missing required scope"}"#,
        ] {
            assert!(
                is_crm_auth_failure(auth_err),
                "expected auth failure: {auth_err}"
            );
        }

        for non_auth in [
            r#"API error (status 403): {"message":"Forbidden"}"#,
            r#"API error (status 403): {"error":"rate_limit_exceeded"}"#,
            r#"API error (status 403): [{"errorCode":"INSUFFICIENT_ACCESS_OR_READONLY","message":"insufficient access rights on object id"}]"#,
            r#"API error (status 403): [{"errorCode":"INSUFFICIENT_ACCESS_ON_CROSS_REFERENCE_ENTITY"}]"#,
            "API error (status 503): service unavailable",
        ] {
            assert!(
                !is_crm_auth_failure(non_auth),
                "expected non-auth failure: {non_auth}"
            );
        }
    }
}
