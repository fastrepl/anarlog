use anlg_api_nango::{NangoConnectionError, NangoConnectionState, is_provider_auth_failure};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, CalendarError>;

pub async fn map_provider_error(
    nango_state: &NangoConnectionState,
    integration_id: &str,
    connection_id: &str,
    err: impl std::fmt::Display,
) -> CalendarError {
    let message = err.to_string();
    if integration_id == "outlook" && message.contains("MailboxNotEnabledForRESTAPI") {
        return CalendarError::MailboxUnavailable;
    }
    if !is_provider_auth_failure(&message) {
        // A calendar that is gone, forbidden or rate limited is the caller's state, and an outage
        // is the provider's; only the rest is this server failing.
        return match provider_status(&message) {
            Some(404 | 410) => CalendarError::CalendarNotFound,
            Some(403) if is_rate_limited(&message) => CalendarError::ProviderRateLimited,
            Some(403) => CalendarError::CalendarForbidden,
            Some(429) => CalendarError::ProviderRateLimited,
            Some(500..=599) => CalendarError::ProviderUnavailable,
            _ => CalendarError::Internal(message),
        };
    }

    if let Err(mark_err) = nango_state
        .mark_reconnect_required(integration_id, connection_id, &message)
        .await
    {
        tracing::warn!(
            error = %mark_err,
            integration_id,
            connection_id,
            "failed to persist calendar reconnect_required"
        );
    }

    CalendarError::NangoConnection(NangoConnectionError::ReconnectRequired(
        integration_id.to_string(),
    ))
}

/// The provider's status from a Nango proxy error, such as `API error (status 404): ...`.
fn provider_status(message: &str) -> Option<u16> {
    let (_, rest) = message.split_once("API error (status ")?;
    rest.get(..3)?.parse().ok()
}

/// Google reports quota and rate limits as 403.
fn is_rate_limited(message: &str) -> bool {
    let message = message.to_lowercase();
    ["ratelimitexceeded", "quotaexceeded", "dailylimitexceeded"]
        .iter()
        .any(|reason| message.contains(reason))
}

#[derive(Debug, Error)]
pub enum CalendarError {
    #[error("Authentication error: {0}")]
    #[allow(dead_code)]
    Auth(String),

    #[error("Invalid request: {0}")]
    BadRequest(String),

    #[error("Outlook mailbox is unavailable for calendar access")]
    MailboxUnavailable,

    #[error("Calendar is no longer available from the provider")]
    CalendarNotFound,

    #[error("Calendar provider denied access to the calendar")]
    CalendarForbidden,

    #[error("Calendar provider is rate limiting requests")]
    ProviderRateLimited,

    #[error("Calendar provider is unavailable")]
    ProviderUnavailable,

    #[error("Internal error: {0}")]
    Internal(String),

    #[error(transparent)]
    NangoConnection(#[from] anlg_api_nango::NangoConnectionError),
}

impl IntoResponse for CalendarError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::Auth(message) => (StatusCode::UNAUTHORIZED, "unauthorized", message),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::MailboxUnavailable => (
                StatusCode::FAILED_DEPENDENCY,
                "outlook_mailbox_unavailable",
                "This Microsoft account does not have an active cloud mailbox. Ask your Microsoft 365 administrator to enable Exchange Online, or connect a different Outlook account.".to_string(),
            ),
            Self::CalendarNotFound => (
                StatusCode::NOT_FOUND,
                "calendar_not_found",
                "This calendar is no longer available from the provider".to_string(),
            ),
            Self::CalendarForbidden => (
                StatusCode::FORBIDDEN,
                "calendar_access_denied",
                "The calendar provider denied access to this calendar".to_string(),
            ),
            Self::ProviderRateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                "calendar_provider_rate_limited",
                "The calendar provider is limiting requests; try again later".to_string(),
            ),
            Self::ProviderUnavailable => (
                StatusCode::BAD_GATEWAY,
                "calendar_provider_unavailable",
                "The calendar provider is unavailable".to_string(),
            ),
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

    #[tokio::test]
    async fn provider_statuses_map_to_the_condition_they_report() {
        let nango = anlg_nango::NangoClient::builder()
            .api_key("fixture-key")
            .api_base("http://127.0.0.1:1")
            .build()
            .unwrap();
        let state = NangoConnectionState::new(nango, "http://127.0.0.1:1", "fixture-key");
        for (status, body, expected) in [
            (
                404,
                r#"{"error":{"errors":[{"reason":"notFound"}]}}"#,
                StatusCode::NOT_FOUND,
            ),
            (
                410,
                r#"{"error":{"errors":[{"reason":"deleted"}]}}"#,
                StatusCode::NOT_FOUND,
            ),
            (
                403,
                r#"{"error":{"errors":[{"reason":"forbidden"}]}}"#,
                StatusCode::FORBIDDEN,
            ),
            (
                403,
                r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#,
                StatusCode::TOO_MANY_REQUESTS,
            ),
            (429, "Too Many Requests", StatusCode::TOO_MANY_REQUESTS),
            (503, "Service Unavailable", StatusCode::BAD_GATEWAY),
            (
                400,
                r#"{"error":{"errors":[{"reason":"badRequest"}]}}"#,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let error = anlg_google_calendar::Error::Http(Box::new(anlg_nango::Error::Api(
                status,
                body.to_string(),
            )));
            let response = map_provider_error(&state, "google-calendar", "fixture", error)
                .await
                .into_response();
            assert_eq!(response.status(), expected, "{status} {body}");
        }
    }

    #[tokio::test]
    async fn unavailable_outlook_mailbox_is_actionable_without_requesting_reauthorization() {
        let nango = anlg_nango::NangoClient::builder()
            .api_key("fixture-key")
            .api_base("http://127.0.0.1:1")
            .build()
            .unwrap();
        let state = NangoConnectionState::new(nango, "http://127.0.0.1:1", "fixture-key");
        let provider_error = r#"HTTP client error: API error (404 Not Found): {"error":{"code":"MailboxNotEnabledForRESTAPI","message":"The mailbox is either inactive, soft-deleted, or is hosted on-premise."}}"#;
        let error = map_provider_error(&state, "outlook", "fixture", provider_error).await;
        assert!(matches!(error, CalendarError::MailboxUnavailable));
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::FAILED_DEPENDENCY);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "outlook_mailbox_unavailable");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Exchange Online")
        );
        for (integration, message) in [
            ("google-calendar", provider_error),
            ("outlook", "API error (503 Service Unavailable)"),
            ("outlook", "API error (404 Not Found): ErrorItemNotFound"),
        ] {
            assert_eq!(
                map_provider_error(&state, integration, "fixture", message)
                    .await
                    .into_response()
                    .status(),
                StatusCode::INTERNAL_SERVER_ERROR
            );
        }
    }
}
