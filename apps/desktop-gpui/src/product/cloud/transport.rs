use std::time::Duration;

use desktop_runtime::{Result, ServiceError};
use futures::StreamExt;
use reqwest::{Client, Method, StatusCode, Url, header::HeaderValue};
use serde_json::Value;

#[derive(Clone)]
pub struct CloudConfig {
    pub supabase: Url,
    pub api: Url,
    pub web: Url,
    pub anon_key: String,
    pub callback: Url,
    pub secrets: super::SecretNames,
    pub device_fingerprint: String,
    pub device_name: String,
}

impl CloudConfig {
    pub fn validate(&self) -> Result<()> {
        for url in [&self.supabase, &self.api, &self.web] {
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            if (url.scheme() != "https" && !(url.scheme() == "http" && local))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(failure(
                    "Cloud endpoints require HTTPS (or loopback fixtures)",
                ));
            }
        }
        if matches!(&self.secrets, super::SecretNames::Sandbox(namespace) if namespace.is_empty())
            || self.anon_key.is_empty()
            || self.device_fingerprint.is_empty()
            || self.callback.query().is_some()
            || self.callback.fragment().is_some()
            || matches!(self.callback.scheme(), "http" | "https" | "file")
        {
            return Err(failure("Invalid cloud configuration"));
        }
        Ok(())
    }

    pub fn web_flow(&self, path: &str) -> Result<Url> {
        let mut url = self
            .web
            .join(path)
            .map_err(|_| failure("Invalid web route"))?;
        url.query_pairs_mut()
            .append_pair("flow", "desktop")
            .append_pair("scheme", self.callback.scheme());
        Ok(url)
    }
}

#[derive(Clone)]
pub(crate) struct Transport {
    pub config: CloudConfig,
    pub client: Client,
}

pub(crate) struct Response {
    pub status: StatusCode,
    pub body: Value,
}

pub(crate) const SESSION_EXPIRED: &str = "Your session has expired. Sign in again";

fn parse_response_body(status: StatusCode, bytes: &[u8]) -> Result<Value> {
    if status == StatusCode::NO_CONTENT || bytes.is_empty() {
        return Ok(Value::Null);
    }
    if status.is_success() {
        serde_json::from_slice(bytes).map_err(|_| failure("Malformed cloud response"))
    } else {
        // Non-success responses from proxies/gateways (e.g. Cloudflare 502/503 HTML or
        // plain-text 401/403/404) are often not JSON; parse best-effort and preserve trimmed
        // text so callers can match known plain-text error codes (like `subscription_required`)
        // or map the HTTP status instead of misreporting a malformed response.
        Ok(serde_json::from_slice(bytes).unwrap_or_else(|_| {
            let text = String::from_utf8_lossy(bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Value::Null
            } else {
                Value::String(trimmed.to_owned())
            }
        }))
    }
}

pub(super) fn is_session_expired_response(status: StatusCode, body: &Value) -> bool {
    if status == StatusCode::UNAUTHORIZED {
        return true;
    }
    if !status.is_client_error() {
        return false;
    }
    let code = body
        .get("error_code")
        .and_then(Value::as_str)
        .or_else(|| body.get("code").and_then(Value::as_str));
    if matches!(
        code,
        Some(
            "refresh_token_not_found"
                | "refresh_token_already_used"
                | "session_expired"
                | "session_not_found"
                | "bad_jwt"
        )
    ) {
        return true;
    }
    body.get("error").and_then(Value::as_str) == Some("invalid_grant")
}

fn http_status_error(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("Cloud service returned HTTP {} {reason}", status.as_u16()),
        None => format!("Cloud service returned HTTP {}", status.as_u16()),
    }
}

pub(super) fn check_directory_size(
    existing: usize,
    batch: &[Value],
    bytes: &mut usize,
) -> Result<()> {
    *bytes += serde_json::to_vec(batch)
        .map_err(|_| failure("Invalid directory page"))?
        .len();
    if existing + batch.len() > 16_384 || *bytes > 16 * 1024 * 1024 {
        return Err(failure("Cloud directory exceeds the response limit"));
    }
    Ok(())
}

impl Transport {
    pub fn new(config: CloudConfig) -> Result<Self> {
        config.validate()?;
        let client = Client::builder()
            .user_agent(format!(
                "{}/{}",
                anlg_http::ANARLOG_USER_AGENT,
                crate::platform::package::VERSION
            ))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| failure("Could not initialize cloud transport"))?;
        Ok(Self { config, client })
    }

    pub async fn send(
        &self,
        method: Method,
        url: Url,
        bearer: Option<&str>,
        body: Option<&Value>,
        headers: &[(&str, String)],
    ) -> Result<Response> {
        let targets_api = bearer.is_some()
            && url.origin() == self.config.api.origin()
            && (url.origin() != self.config.supabase.origin()
                || !(url.path().starts_with("/auth/") || url.path().starts_with("/rest/")));
        let mut request = self
            .client
            .request(method, url)
            .header("Accept", "application/json");
        if let Some(bearer) = bearer {
            let mut header = HeaderValue::from_str(&format!("Bearer {bearer}"))
                .map_err(|_| failure("Invalid authorization credential"))?;
            header.set_sensitive(true);
            request = request.header("Authorization", header);
            if targets_api {
                request = request.header(
                    "x-anarlog-client-version",
                    format!("desktop@{}", crate::platform::package::VERSION),
                );
                if let Some((name, value)) = anlg_host::usage_data_header() {
                    request = request.header(name, value);
                }
            }
        }
        for (key, value) in headers {
            request = request.header(*key, value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| failure("Cloud request failed; retry when online"))?;
        let status = response.status();
        const LIMIT: usize = 16 * 1024 * 1024;
        if response
            .content_length()
            .is_some_and(|length| length > LIMIT as u64)
        {
            return Err(failure("Cloud response exceeds size limit"));
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| failure("Cloud response interrupted"))?;
            if bytes.len().saturating_add(chunk.len()) > LIMIT {
                return Err(failure("Cloud response exceeds size limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = parse_response_body(status, &bytes)?;
        Ok(Response { status, body })
    }

    pub fn checked(response: Response) -> Result<Value> {
        if response.status.is_success() {
            return Ok(response.body);
        }
        if is_session_expired_response(response.status, &response.body) {
            return Err(failure(SESSION_EXPIRED));
        }
        match response.status {
            StatusCode::FORBIDDEN => {
                if is_subscription_required(&response.body) {
                    Err(failure(crate::product::integrations::PRO_REQUIRED))
                } else {
                    Err(failure("This account does not have permission"))
                }
            }
            StatusCode::CONFLICT => Err(ServiceError::Conflict),
            StatusCode::TOO_MANY_REQUESTS => {
                Err(failure("Too many requests. Please try again later"))
            }
            status => Err(failure(&http_status_error(status))),
        }
    }

    /// `checked` for PostgREST and API calls whose client-error rejections reach the user as
    /// written (seat limits, permissions, or explicit API errors). Sign-in, Pro entitlement,
    /// conflict and rate-limit responses keep their own handling.
    pub fn checked_reason(response: Response) -> Result<Value> {
        if is_session_expired_response(response.status, &response.body) {
            return Err(failure(SESSION_EXPIRED));
        }
        let rejected = response.status.is_client_error()
            && !matches!(
                response.status,
                StatusCode::UNAUTHORIZED | StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS
            );
        if rejected
            && !is_subscription_required(&response.body)
            && let Some(message) = error_message(&response.body)
        {
            return Err(failure(message));
        }
        Self::checked(response)
    }
}

pub(crate) fn is_subscription_required(body: &Value) -> bool {
    body.as_str() == Some("subscription_required")
        || body["error"]["code"].as_str() == Some("subscription_required")
}

fn error_message(body: &Value) -> Option<&str> {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty())
}

pub(crate) fn failure(message: &str) -> ServiceError {
    ServiceError::Failed(message.to_owned().into())
}

pub(crate) fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failure("Cloud response is missing a required field"))
}

pub(crate) fn first(value: &Value) -> Result<&Value> {
    value
        .as_array()
        .and_then(|rows| rows.first())
        .ok_or_else(|| failure("Cloud response is missing a result"))
}

pub(crate) fn uuid(value: &str) -> Result<&str> {
    uuid::Uuid::parse_str(value).map_err(|_| failure("Invalid identifier"))?;
    Ok(value)
}
