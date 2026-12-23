pub mod chatgpt_plan;
pub mod loopback;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anlg_db_execute::TransactionStatement;
use anlg_http::ANARLOG_USER_AGENT;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    config::{ProviderKind, ProviderServices},
    model::failure,
};
pub use loopback::{CHATGPT_CALLBACK_PORT, LoopbackServer};

pub type SecretWriter =
    Arc<dyn Fn(ProviderKind, String, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;

pub const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const CLAUDE_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
pub const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLAUDE_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
pub const CLAUDE_SCOPE: &str = "user:profile user:inference";
pub const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

pub const CHATGPT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CHATGPT_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const CHATGPT_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CHATGPT_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CHATGPT_SCOPE: &str = "openid profile email offline_access";
pub const CHATGPT_API_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const COPILOT_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
pub const COPILOT_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
pub const COPILOT_SESSION_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
pub const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.26.7";
pub const COPILOT_EDITOR_VERSION: &str = "vscode/1.99.3";
pub const COPILOT_PLUGIN_VERSION: &str = "copilot-chat/0.26.7";
pub const COPILOT_INTEGRATION_ID: &str = "vscode-chat";

pub const GROK_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const GROK_DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub const GROK_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const GROK_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

pub const KIMI_CODE_DOCS_URL: &str = "https://www.kimi.com/en/help/kimi-code/membership-guide";

const REFRESH_SKEW_MS: u64 = 120_000;
const MAX_OAUTH_RESPONSE_BYTES: usize = 65_536;
const MAX_AUTHORIZATION_INPUT_BYTES: usize = 8_192;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Credential {
    #[serde(rename = "type")]
    pub kind: String,
    pub refresh: String,
    pub access: String,
    pub expires: u64,
    #[serde(rename = "accountId", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(
        rename = "reauthRequired",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reauth_required: Option<String>,
    #[serde(rename = "clientId", default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Fresh,
    NeedsRefresh,
    Reauth(String),
}

impl Credential {
    pub fn status(&self, now: u64) -> Status {
        match &self.reauth_required {
            Some(reason) => Status::Reauth(reason.clone()),
            None if self.access.is_empty()
                || self.expires <= now.saturating_add(REFRESH_SKEW_MS) =>
            {
                Status::NeedsRefresh
            }
            None => Status::Fresh,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeConnectSession {
    pub url: String,
    pub verifier: String,
    pub state: String,
    pub expires_at_ms: u64,
    pub plan: Option<chatgpt_plan::PlanRequest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceConnectSession {
    pub user_code: String,
    pub verification_url: String,
    pub device_code: String,
    pub interval_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAuthorization {
    pub code: String,
    pub state: Option<String>,
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePollOutcome {
    Pending,
    Connected(Credential),
}

#[derive(Clone, Debug)]
pub struct OAuthEndpoints {
    pub claude_token_url: String,
    pub chatgpt_token_url: String,
    pub copilot_device_code_url: String,
    pub copilot_access_token_url: String,
    pub copilot_session_token_url: String,
    pub grok_device_code_url: String,
    pub grok_token_url: String,
    pub chatgpt_plan_token_url: String,
    pub chatgpt_plan_discovery_url: String,
    pub chatgpt_plan_issuer: String,
    pub strict_verification_hosts: bool,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            claude_token_url: CLAUDE_TOKEN_URL.into(),
            chatgpt_token_url: CHATGPT_TOKEN_URL.into(),
            copilot_device_code_url: COPILOT_DEVICE_CODE_URL.into(),
            copilot_access_token_url: COPILOT_ACCESS_TOKEN_URL.into(),
            copilot_session_token_url: COPILOT_SESSION_TOKEN_URL.into(),
            grok_device_code_url: GROK_DEVICE_CODE_URL.into(),
            grok_token_url: GROK_TOKEN_URL.into(),
            chatgpt_plan_token_url: chatgpt_plan::TOKEN_URL.into(),
            chatgpt_plan_discovery_url: chatgpt_plan::DISCOVERY_URL.into(),
            chatgpt_plan_issuer: chatgpt_plan::ISSUER.into(),
            strict_verification_hosts: true,
        }
    }
}

pub fn is_oauth_provider(provider: &str) -> bool {
    matches!(provider, "claude" | "chatgpt" | "grok" | "github_copilot")
}

pub fn is_subscription_provider(provider: &str) -> bool {
    is_oauth_provider(provider) || provider == "kimi_code"
}

pub fn provider_display_name(provider: &str) -> &'static str {
    match provider {
        "claude" => "Claude",
        "chatgpt" => "ChatGPT",
        "grok" => "Grok",
        "github_copilot" => "GitHub Copilot",
        "kimi_code" => "Kimi Code",
        _ => "Subscription",
    }
}

pub fn subscription_twin_id(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("chatgpt"),
        "anthropic" => Some("claude"),
        "xai" => Some("grok"),
        "moonshot" => Some("kimi_code"),
        _ => None,
    }
}

pub fn parse(secret: &str) -> Option<Credential> {
    let trimmed = secret.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Credential>(trimmed)
        .ok()
        .filter(|c| c.kind == "oauth" && (!c.refresh.is_empty() || c.reauth_required.is_some()))
}

pub fn serialize(credential: &Credential) -> Result<String> {
    serde_json::to_string(credential).map_err(failure)
}

pub fn is_reauth_required(secret: &str) -> Option<String> {
    parse(secret).and_then(|credential| credential.reauth_required)
}

pub fn random_url_token(byte_length: usize) -> String {
    let mut output = Vec::with_capacity(byte_length);
    while output.len() < byte_length {
        let mut entropy = [0u8; 48];
        entropy[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        entropy[16..32].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        entropy[32..48].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let digest = Sha256::digest(entropy);
        let needed = (byte_length - output.len()).min(digest.len());
        output.extend_from_slice(&digest[..needed]);
    }
    URL_SAFE_NO_PAD.encode(output)
}

pub fn create_pkce() -> Pkce {
    let verifier = random_url_token(32);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    Pkce {
        verifier,
        challenge,
    }
}

pub fn encode_authorize_query(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn claude_authorize_url(challenge: &str, state: &str) -> String {
    format!(
        "{CLAUDE_AUTHORIZE_URL}?{}",
        encode_authorize_query(&[
            ("code", "true"),
            ("client_id", CLAUDE_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", CLAUDE_REDIRECT_URI),
            ("scope", CLAUDE_SCOPE),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
        ])
    )
}

pub fn chatgpt_authorize_url(challenge: &str, state: &str) -> String {
    format!(
        "{CHATGPT_AUTHORIZE_URL}?{}",
        encode_authorize_query(&[
            ("response_type", "code"),
            ("client_id", CHATGPT_CLIENT_ID),
            ("redirect_uri", CHATGPT_REDIRECT_URI),
            ("scope", CHATGPT_SCOPE),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "codex_cli_rs"),
        ])
    )
}

pub fn start_claude_connect() -> CodeConnectSession {
    let pkce = create_pkce();
    let state = random_url_token(32);
    CodeConnectSession {
        url: claude_authorize_url(&pkce.challenge, &state),
        verifier: pkce.verifier,
        state,
        expires_at_ms: now_ms().saturating_add(15 * 60_000),
        plan: None,
    }
}

pub fn start_chatgpt_connect() -> CodeConnectSession {
    let pkce = create_pkce();
    let state = random_url_token(16);
    CodeConnectSession {
        url: chatgpt_authorize_url(&pkce.challenge, &state),
        verifier: pkce.verifier,
        state,
        expires_at_ms: now_ms().saturating_add(15 * 60_000),
        plan: None,
    }
}

pub fn parse_authorization_input(input: &str) -> Result<ParsedAuthorization> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(failure("Paste the authorization code to continue."));
    }
    if trimmed.len() > MAX_AUTHORIZATION_INPUT_BYTES || trimmed.contains(['\r', '\n']) {
        return Err(failure("Paste a valid authorization code to continue."));
    }

    if let Ok(url) = url::Url::parse(trimmed) {
        let mut code = None;
        let mut state = None;
        let mut client_id = None;
        for (key, value) in url.query_pairs() {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match key.as_ref() {
                "code" if code.is_none() => code = Some(value.to_owned()),
                "state" if state.is_none() => state = Some(value.to_owned()),
                "client_id" if client_id.is_none() => client_id = Some(value.to_owned()),
                _ => {}
            }
        }
        if let Some(code) = code {
            return Ok(ParsedAuthorization {
                code,
                state,
                client_id,
            });
        }
    }

    if let Some((code_part, state_part)) = trimmed.split_once('#') {
        let code = code_part.trim();
        let state = state_part.trim();
        if code.is_empty() {
            return Err(failure("Paste the authorization code to continue."));
        }
        return Ok(ParsedAuthorization {
            code: code.to_owned(),
            state: (!state.is_empty()).then(|| state.to_owned()),
            client_id: None,
        });
    }

    Ok(ParsedAuthorization {
        code: trimmed.to_owned(),
        state: None,
        client_id: None,
    })
}

pub fn looks_like_authorization_input(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = parse_authorization_input(trimmed) else {
        return false;
    };
    if trimmed.contains("://") && !parsed.code.is_empty() {
        return true;
    }
    if trimmed.contains('#') && !parsed.code.is_empty() && parsed.state.is_some() {
        return true;
    }
    parsed.code.starts_with("ac_")
}

pub fn parse_chatgpt_account_id(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt)?;
    if let Some(nested) = payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(nested.to_owned());
    }
    if let Some(direct) = payload
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(direct.to_owned());
    }
    payload
        .get("organizations")
        .and_then(Value::as_array)
        .and_then(|orgs| orgs.first())
        .and_then(|first| first.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub fn parse_chatgpt_residency(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt)?;
    let residency = payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_compute_residency"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            payload
                .get("chatgpt_compute_residency")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })?;
    (residency != "no_constraint").then(|| residency.to_owned())
}

fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&decoded).ok()
}

pub fn chatgpt_codex_url(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    if parsed.host_str() != Some("api.openai.com") {
        return url.to_owned();
    }
    let path = parsed.path();
    let suffix = if path == "/v1" {
        ""
    } else if let Some(rest) = path.strip_prefix("/v1/") {
        rest
    } else {
        path.trim_start_matches('/')
    };
    let mut out = if suffix.is_empty() {
        CHATGPT_API_BASE_URL.to_owned()
    } else {
        format!("{CHATGPT_API_BASE_URL}/{suffix}")
    };
    if let Some(query) = parsed.query() {
        out.push('?');
        out.push_str(query);
    }
    out
}

pub async fn complete_code_connect(
    provider: &str,
    session: &CodeConnectSession,
    raw_input: &str,
) -> Result<Credential> {
    complete_code_connect_with_endpoints(provider, session, raw_input, &OAuthEndpoints::default())
        .await
}

pub async fn complete_code_connect_with_endpoints(
    provider: &str,
    session: &CodeConnectSession,
    raw_input: &str,
    endpoints: &OAuthEndpoints,
) -> Result<Credential> {
    if now_ms() >= session.expires_at_ms {
        return Err(failure("This sign-in expired. Try connecting again."));
    }
    let parsed = parse_authorization_input(raw_input)?;
    if let Some(state) = parsed.state.as_deref()
        && state != session.state
    {
        return Err(failure("This sign-in expired. Try connecting again."));
    }
    if session.plan.is_some() {
        return Err(failure(
            "This sign-in needs Anarlog's ChatGPT plan connection.",
        ));
    }
    let client = oauth_client()?;
    let request = match provider {
        "claude" => client
            .post(&endpoints.claude_token_url)
            .header("Accept", "application/json")
            .json(&json!({
                "grant_type": "authorization_code",
                "client_id": CLAUDE_CLIENT_ID,
                "code": parsed.code,
                "state": parsed.state.as_deref().unwrap_or(&session.state),
                "redirect_uri": CLAUDE_REDIRECT_URI,
                "code_verifier": session.verifier,
            })),
        "chatgpt" => client
            .post(&endpoints.chatgpt_token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", CHATGPT_CLIENT_ID),
                ("code", parsed.code.as_str()),
                ("redirect_uri", CHATGPT_REDIRECT_URI),
                ("code_verifier", session.verifier.as_str()),
            ]),
        _ => {
            return Err(failure(
                "This provider does not use authorization code sign-in.",
            ));
        }
    };
    let fallback = format!(
        "Could not connect {} subscription.",
        provider_display_name(provider)
    );
    let (status, body) = send_json_request(request, &fallback).await?;
    credential_from_token_response(&body, status, &fallback, None)
}

pub async fn complete_chatgpt_plan_connect(
    services: &ProviderServices,
    session: &CodeConnectSession,
    raw_input: &str,
    endpoints: &OAuthEndpoints,
) -> Result<Credential> {
    if now_ms() >= session.expires_at_ms {
        return Err(failure("This sign-in expired. Try connecting again."));
    }
    let parsed = parse_authorization_input(raw_input)?;
    if parsed.state.as_deref() != Some(session.state.as_str()) {
        return Err(failure("This sign-in expired. Try connecting again."));
    }
    chatgpt_plan::complete(services, session, parsed, endpoints).await
}

pub async fn start_device_connect(provider: &str) -> Result<DeviceConnectSession> {
    start_device_connect_with_endpoints(provider, &OAuthEndpoints::default()).await
}

pub async fn start_device_connect_with_endpoints(
    provider: &str,
    endpoints: &OAuthEndpoints,
) -> Result<DeviceConnectSession> {
    let client = oauth_client()?;
    let (request, fallback) = match provider {
        "github_copilot" => (
            client
                .post(&endpoints.copilot_device_code_url)
                .header("Accept", "application/json")
                .header("User-Agent", COPILOT_USER_AGENT)
                .json(&json!({
                    "client_id": COPILOT_CLIENT_ID,
                    "scope": "read:user",
                })),
            "Could not start GitHub Copilot login.",
        ),
        "grok" => (
            client
                .post(&endpoints.grok_device_code_url)
                .header("Accept", "application/json")
                .form(&[("client_id", GROK_CLIENT_ID), ("scope", GROK_SCOPE)]),
            "Could not start Grok login.",
        ),
        _ => return Err(failure("This provider does not use device sign-in.")),
    };
    let (status, body) = send_json_request(request, fallback).await?;
    let user_code = string_field(&body, "user_code");
    let device_code = string_field(&body, "device_code");
    let verification_url = string_field(&body, "verification_uri_complete")
        .or_else(|| string_field(&body, "verification_uri"));
    let (Some(user_code), Some(device_code), Some(verification_url)) =
        (user_code, device_code, verification_url)
    else {
        return Err(failure(oauth_error_message(&body, fallback)));
    };
    if !status.is_success() {
        return Err(failure(oauth_error_message(&body, fallback)));
    }
    validate_verification_url(
        provider,
        verification_url,
        endpoints.strict_verification_hosts,
    )?;
    let interval_secs = body["interval"].as_u64().unwrap_or(5).max(1);
    let expires_in_secs = body["expires_in"].as_u64().unwrap_or(900).clamp(30, 1800);
    Ok(DeviceConnectSession {
        user_code: user_code.to_owned(),
        verification_url: verification_url.to_owned(),
        device_code: device_code.to_owned(),
        interval_ms: interval_secs.saturating_mul(1000),
        expires_at_ms: now_ms().saturating_add(expires_in_secs.saturating_mul(1000)),
    })
}

fn validate_verification_url(provider: &str, raw: &str, strict_hosts: bool) -> Result<()> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| failure("The provider returned an invalid sign-in URL."))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(failure("The provider returned an invalid sign-in URL."));
    }
    if !strict_hosts {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(failure("The provider returned an invalid sign-in URL."));
        }
        return Ok(());
    }
    let host_ok = match provider {
        "github_copilot" => parsed.host_str() == Some("github.com"),
        "grok" => matches!(parsed.host_str(), Some("auth.x.ai" | "accounts.x.ai")),
        _ => false,
    };
    if parsed.scheme() != "https" || !host_ok {
        return Err(failure("The provider returned an invalid sign-in URL."));
    }
    Ok(())
}

pub async fn poll_device_connect_once(
    provider: &str,
    session: &mut DeviceConnectSession,
) -> Result<DevicePollOutcome> {
    poll_device_connect_once_with_endpoints(provider, session, &OAuthEndpoints::default()).await
}

pub async fn poll_device_connect_once_with_endpoints(
    provider: &str,
    session: &mut DeviceConnectSession,
    endpoints: &OAuthEndpoints,
) -> Result<DevicePollOutcome> {
    if now_ms() >= session.expires_at_ms {
        return Err(failure(
            "This sign-in code expired. Start connecting again.",
        ));
    }
    let client = oauth_client()?;
    let (request, fallback) = match provider {
        "github_copilot" => (
            client
                .post(&endpoints.copilot_access_token_url)
                .header("Accept", "application/json")
                .header("User-Agent", COPILOT_USER_AGENT)
                .json(&json!({
                    "client_id": COPILOT_CLIENT_ID,
                    "device_code": session.device_code,
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                })),
            "GitHub Copilot authorization failed.",
        ),
        "grok" => (
            client
                .post(&endpoints.grok_token_url)
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", GROK_CLIENT_ID),
                    ("device_code", session.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ]),
            "Grok authorization failed.",
        ),
        _ => return Err(failure("This provider does not use device sign-in.")),
    };
    let (status, body) = send_json_request(request, fallback).await?;
    match string_field(&body, "error") {
        Some("authorization_pending") => return Ok(DevicePollOutcome::Pending),
        Some("slow_down") => {
            let server_interval_ms = body["interval"]
                .as_u64()
                .map(|secs| secs.max(1).saturating_mul(1000))
                .unwrap_or(0);
            session.interval_ms = session
                .interval_ms
                .saturating_add(5_000)
                .max(server_interval_ms);
            return Ok(DevicePollOutcome::Pending);
        }
        Some("expired_token") => {
            return Err(failure(
                "This sign-in code expired. Start connecting again.",
            ));
        }
        Some("access_denied") => {
            return Err(failure("Authorization was declined. Try connecting again."));
        }
        _ => {}
    }

    let Some(access_token) = string_field(&body, "access_token") else {
        if status.is_success() && string_field(&body, "error").is_none() {
            return Ok(DevicePollOutcome::Pending);
        }
        return Err(failure(oauth_error_message(&body, fallback)));
    };

    if provider == "github_copilot" {
        let credential = exchange_copilot_session_token(access_token, endpoints, None).await?;
        return Ok(DevicePollOutcome::Connected(credential));
    }

    let credential = credential_from_token_response(&body, status, fallback, None)?;
    Ok(DevicePollOutcome::Connected(credential))
}

pub async fn wait_for_device_connect(
    provider: &str,
    session: DeviceConnectSession,
    cancel: CancellationToken,
) -> Result<Credential> {
    wait_for_device_connect_with_endpoints(provider, session, cancel, &OAuthEndpoints::default())
        .await
}

pub async fn wait_for_device_connect_with_endpoints(
    provider: &str,
    mut session: DeviceConnectSession,
    cancel: CancellationToken,
    endpoints: &OAuthEndpoints,
) -> Result<Credential> {
    loop {
        let delay = Duration::from_millis(session.interval_ms.max(25));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
            result = poll_device_connect_once_with_endpoints(provider, &mut session, endpoints) => result?,
        };
        if let DevicePollOutcome::Connected(credential) = outcome {
            return Ok(credential);
        }
    }
}

async fn exchange_copilot_session_token(
    github_token: &str,
    endpoints: &OAuthEndpoints,
    previous_account_id: Option<String>,
) -> Result<Credential> {
    let client = oauth_client()?;
    let request = client
        .get(&endpoints.copilot_session_token_url)
        .bearer_auth(github_token)
        .header("Accept", "application/json")
        .header("User-Agent", COPILOT_USER_AGENT)
        .header("Editor-Version", COPILOT_EDITOR_VERSION)
        .header("Editor-Plugin-Version", COPILOT_PLUGIN_VERSION)
        .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID);
    let fallback =
        "GitHub did not grant Copilot access. Check your subscription and sign in again.";
    let (status, body) = send_json_request(request, fallback).await?;
    let token = string_field(&body, "token");
    if !status.is_success() || token.is_none() {
        return Err(failure(oauth_error_message(&body, fallback)));
    }
    let now = now_ms();
    let expires = body["expires_at"]
        .as_u64()
        .unwrap_or(now / 1000 + 1500)
        .saturating_mul(1000);
    Ok(Credential {
        kind: "oauth".into(),
        refresh: github_token.to_owned(),
        access: token.unwrap().to_owned(),
        expires,
        account_id: previous_account_id,
        reauth_required: None,
        client_id: None,
    })
}

#[derive(Clone, Default)]
pub struct CredentialCoordinator {
    providers: Arc<Mutex<HashMap<String, Arc<ProviderCoord>>>>,
}

#[derive(Default)]
struct ProviderCoord {
    refresh: tokio::sync::Mutex<()>,
    mutation: tokio::sync::Mutex<()>,
    epoch: AtomicU64,
}

impl CredentialCoordinator {
    fn provider(&self, provider: &str) -> Arc<ProviderCoord> {
        let mut guard = self
            .providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(provider.to_owned())
            .or_insert_with(|| Arc::new(ProviderCoord::default()))
            .clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoredCredential {
    Keyring(Credential),
    LegacyRow(Credential),
}

impl StoredCredential {
    fn credential(&self) -> &Credential {
        match self {
            Self::Keyring(credential) | Self::LegacyRow(credential) => credential,
        }
    }

    fn into_credential(self) -> Credential {
        match self {
            Self::Keyring(credential) | Self::LegacyRow(credential) => credential,
        }
    }
}

enum RefreshCommit {
    Proceed,
    Superseded(Result<String>),
}

async fn read_stored_credential(
    services: &ProviderServices,
    runtime_services: &desktop_runtime::Services,
    provider: &str,
) -> Result<Option<StoredCredential>> {
    if let Some(raw) = (services.secret)(ProviderKind::Llm, provider.to_owned()).await? {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(parse(trimmed).map(StoredCredential::Keyring));
        }
    }
    let row_key = format!("ai_provider:llm:{provider}");
    let provider_id = provider.to_owned();
    let legacy_raw = runtime_services
        .submit(move |runtime_services| async move {
            let rows = runtime_services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id IN (?1, 'legacy_settings_document')"
                        .into(),
                    vec![json!(row_key)],
                )
                .await
                .map_err(failure)?;
            let mut provider_row: Option<Value> = None;
            let mut legacy_doc: Option<Value> = None;
            for row in &rows {
                let Some(id) = row["id"].as_str() else {
                    continue;
                };
                let Some(raw_json) = row["value_json"].as_str() else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(raw_json) else {
                    continue;
                };
                if id == row_key {
                    provider_row = Some(parsed);
                } else if id == "legacy_settings_document" {
                    legacy_doc = Some(parsed);
                }
            }
            let config = provider_row.as_ref().or_else(|| {
                legacy_doc
                    .as_ref()
                    .map(|doc| &doc["ai"]["llm"][&provider_id])
            });
            Ok(config
                .and_then(|value| value["api_key"].as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned))
        })?
        .receive()
        .await?;
    Ok(legacy_raw
        .as_deref()
        .and_then(parse)
        .map(StoredCredential::LegacyRow))
}

async fn verify_refresh_commit(
    services: &ProviderServices,
    runtime_services: &desktop_runtime::Services,
    provider: &str,
    coord: &ProviderCoord,
    start_epoch: u64,
    started_from: &Credential,
) -> Result<RefreshCommit> {
    let current_epoch = coord.epoch.load(Ordering::SeqCst);
    let current_stored = read_stored_credential(services, runtime_services, provider).await?;
    if current_epoch == start_epoch
        && current_stored.as_ref().map(StoredCredential::credential) == Some(started_from)
    {
        return Ok(RefreshCommit::Proceed);
    }
    let name = provider_display_name(provider);
    let status = match &current_stored {
        Some(StoredCredential::LegacyRow(_)) if current_epoch != start_epoch => None,
        stored => stored
            .as_ref()
            .map(|stored| stored.credential().status(now_ms())),
    };
    Ok(RefreshCommit::Superseded(match (status, current_stored) {
        (Some(Status::Fresh), Some(latest)) => serialize(latest.credential()),
        (Some(Status::Reauth(reason)), Some(StoredCredential::Keyring(_))) => {
            Err(failure(reauth_error_message(provider, Some(&reason))))
        }
        (Some(_), _) => Err(failure(format!(
            "{name} subscription changed while refreshing. Try again."
        ))),
        (None, _) => Err(failure(format!("{name} subscription was disconnected."))),
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSubscriptionSave {
    pub encoded: String,
    pub base_url: String,
    prior_provider_row: Option<Option<String>>,
}

impl PendingSubscriptionSave {
    pub fn new(encoded: String, base_url: String) -> Self {
        Self {
            encoded,
            base_url,
            prior_provider_row: None,
        }
    }

    pub fn settings_dirty(&self) -> bool {
        self.prior_provider_row.is_some()
    }
}

#[derive(Debug)]
pub struct SaveCredentialError {
    pub error: ServiceError,
    pub pending: PendingSubscriptionSave,
    pub settings_dirty: bool,
}

#[derive(Debug)]
pub struct DisconnectCredentialError {
    pub error: ServiceError,
    pub settings_changed: bool,
}

impl std::fmt::Display for DisconnectCredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

struct PriorProviderRow {
    raw: Option<String>,
    had_inline_api_key: bool,
}

struct PriorDisconnectSettings {
    provider_row: Option<String>,
    legacy_entry: Option<String>,
    active_provider: Option<String>,
    active_model: Option<String>,
}

async fn write_subscription_provider_row_preserving_inline_key(
    services: &ProviderServices,
    provider: &str,
    base_url: &str,
) -> Result<PriorProviderRow> {
    let key = format!("ai_provider:llm:{provider}");
    let base_url = base_url.to_owned();
    services
        .runtime
        .submit(move |runtime_services| async move {
            let existing = runtime_services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id = ?1 LIMIT 1".into(),
                    vec![json!(key)],
                )
                .await
                .map_err(failure)?;
            let prior_raw = existing
                .first()
                .and_then(|row| row["value_json"].as_str())
                .map(str::to_owned);
            let mut config: Value = prior_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let had_inline_api_key = config
                .get("api_key")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.trim().is_empty());
            if let Some(object) = config.as_object_mut() {
                object.insert("type".into(), json!("llm"));
                object.insert("base_url".into(), json!(base_url));
                if !had_inline_api_key {
                    object.insert("api_key".into(), json!(""));
                }
            }
            runtime_services
                .executor
                .execute_transaction(vec![TransactionStatement {
                    sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
                    params: vec![json!(key), json!(config.to_string())],
                    expected_rows_affected: Some(1),
                }])
                .await
                .map_err(failure)?;
            Ok(PriorProviderRow {
                raw: prior_raw,
                had_inline_api_key,
            })
        })?
        .receive()
        .await
}

async fn restore_subscription_provider_row(
    services: &ProviderServices,
    provider: &str,
    prior_raw: Option<String>,
) -> Result<()> {
    let key = format!("ai_provider:llm:{provider}");
    let statement = match prior_raw {
        Some(raw) => TransactionStatement {
            sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
            params: vec![json!(key), json!(raw)],
            expected_rows_affected: Some(1),
        },
        None => TransactionStatement {
            sql: "DELETE FROM app_settings WHERE id = ?1".into(),
            params: vec![json!(key)],
            expected_rows_affected: None,
        },
    };
    let result = match services.runtime.submit(move |runtime_services| async move {
        runtime_services
            .executor
            .execute_transaction(vec![statement])
            .await
            .map_err(failure)?;
        Ok(())
    }) {
        Ok(reply) => reply.receive().await,
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        tracing::warn!(
            %error,
            provider,
            "could not restore prior subscription settings row after keyring write failed"
        );
    }
    result
}

async fn clear_subscription_provider_inline_key(
    services: &ProviderServices,
    provider: &str,
) -> Result<()> {
    let key = format!("ai_provider:llm:{provider}");
    services
        .runtime
        .submit(move |runtime_services| async move {
            let existing = runtime_services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id = ?1 LIMIT 1".into(),
                    vec![json!(key)],
                )
                .await
                .map_err(failure)?;
            let Some(raw) = existing
                .first()
                .and_then(|row| row["value_json"].as_str())
            else {
                return Ok(());
            };
            let Ok(mut config) = serde_json::from_str::<Value>(raw) else {
                return Ok(());
            };
            let Some(object) = config.as_object_mut() else {
                return Ok(());
            };
            object.insert("api_key".into(), json!(""));
            runtime_services
                .executor
                .execute_transaction(vec![TransactionStatement {
                    sql: "UPDATE app_settings SET value_json = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1".into(),
                    params: vec![json!(key), json!(config.to_string())],
                    expected_rows_affected: Some(1),
                }])
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

pub async fn commit_subscription_credential(
    services: &ProviderServices,
    provider: &str,
    mut pending: PendingSubscriptionSave,
    cancel: &CancellationToken,
) -> std::result::Result<(), SaveCredentialError> {
    if cancel.is_cancelled() {
        let settings_dirty = pending.settings_dirty();
        return Err(SaveCredentialError {
            error: ServiceError::Cancelled,
            pending,
            settings_dirty,
        });
    }
    let coord = services.subscription_coordinator.provider(provider);
    let _mutation_lock = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let settings_dirty = pending.settings_dirty();
            return Err(SaveCredentialError {
                error: ServiceError::Cancelled,
                pending,
                settings_dirty,
            });
        }
        guard = coord.mutation.lock() => guard,
    };
    if cancel.is_cancelled() {
        let settings_dirty = pending.settings_dirty();
        return Err(SaveCredentialError {
            error: ServiceError::Cancelled,
            pending,
            settings_dirty,
        });
    }
    let prior_row = match write_subscription_provider_row_preserving_inline_key(
        services,
        provider,
        &pending.base_url,
    )
    .await
    {
        Ok(prior_row) => prior_row,
        Err(error) => {
            let settings_dirty = pending.settings_dirty();
            return Err(SaveCredentialError {
                error,
                pending,
                settings_dirty,
            });
        }
    };
    let rollback_target = pending.prior_provider_row.clone().unwrap_or(prior_row.raw);
    if cancel.is_cancelled() {
        return match restore_subscription_provider_row(services, provider, rollback_target.clone())
            .await
        {
            Ok(()) => {
                pending.prior_provider_row = None;
                Err(SaveCredentialError {
                    error: ServiceError::Cancelled,
                    pending,
                    settings_dirty: false,
                })
            }
            Err(rollback_error) => {
                pending.prior_provider_row = Some(rollback_target);
                Err(SaveCredentialError {
                    error: failure(format!(
                        "{} sign-in was cancelled, but previous settings could not be restored ({rollback_error}).",
                        provider_display_name(provider)
                    )),
                    pending,
                    settings_dirty: true,
                })
            }
        };
    }
    if let Err(keyring_error) = (services.secret_write)(
        ProviderKind::Llm,
        provider.to_owned(),
        pending.encoded.clone(),
    )
    .await
    {
        return match restore_subscription_provider_row(services, provider, rollback_target.clone())
            .await
        {
            Ok(()) => {
                pending.prior_provider_row = None;
                Err(SaveCredentialError {
                    error: keyring_error,
                    pending,
                    settings_dirty: false,
                })
            }
            Err(rollback_error) => {
                pending.prior_provider_row = Some(rollback_target);
                Err(SaveCredentialError {
                    error: failure(format!(
                        "Could not save {} credentials to secure storage ({keyring_error}), and could not restore previous settings ({rollback_error}).",
                        provider_display_name(provider)
                    )),
                    pending,
                    settings_dirty: true,
                })
            }
        };
    }
    coord.epoch.fetch_add(1, Ordering::SeqCst);
    if prior_row.had_inline_api_key
        && let Err(error) = clear_subscription_provider_inline_key(services, provider).await
    {
        tracing::warn!(
            %error,
            provider,
            "could not clear legacy inline api_key after saving subscription credential to keyring"
        );
    }
    Ok(())
}

pub async fn rollback_dirty_subscription_settings(
    services: &ProviderServices,
    provider: &str,
    pending: PendingSubscriptionSave,
) -> std::result::Result<(), SaveCredentialError> {
    let Some(prior_raw) = pending.prior_provider_row.clone() else {
        return Ok(());
    };
    let coord = services.subscription_coordinator.provider(provider);
    let _mutation_lock = coord.mutation.lock().await;
    match restore_subscription_provider_row(services, provider, prior_raw).await {
        Ok(()) => Ok(()),
        Err(error) => Err(SaveCredentialError {
            error: failure(format!(
                "Could not restore previous {} settings ({error}).",
                provider_display_name(provider)
            )),
            pending,
            settings_dirty: true,
        }),
    }
}

pub async fn commit_chatgpt_credential(
    services: &ProviderServices,
    pending: PendingSubscriptionSave,
    cancel: &CancellationToken,
    endpoints: &OAuthEndpoints,
) -> std::result::Result<Option<String>, SaveCredentialError> {
    let coord = services.subscription_coordinator.provider("chatgpt");
    let _refresh_lock = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let settings_dirty = pending.settings_dirty();
            return Err(SaveCredentialError {
                error: ServiceError::Cancelled,
                pending,
                settings_dirty,
            });
        }
        guard = coord.refresh.lock() => guard,
    };
    let new = parse(&pending.encoded);
    let replaced = match &new {
        Some(new) => chatgpt_plan::replaced(services, new).await,
        None => Ok(None),
    };
    commit_subscription_credential(services, "chatgpt", pending, cancel).await?;
    let previous = match replaced {
        Ok(None) => return Ok(None),
        Ok(Some(previous)) => previous,
        Err(error) => {
            tracing::error!(%error, "could not read the previous ChatGPT credential");
            return Ok(Some(
                "Connected ChatGPT, but Anarlog couldn't check its previous ChatGPT connection, so it may still be signed in there.".into(),
            ));
        }
    };
    if chatgpt_plan::sign_out_replaced(&previous, endpoints).await {
        return Ok(None);
    }
    let separate_account =
        previous.account_id.is_some() && previous.account_id != new.and_then(|new| new.account_id);
    Ok(Some(if separate_account {
        "Connected ChatGPT, but Anarlog couldn't confirm it signed out of the previous ChatGPT account. You can remove Anarlog in that account's ChatGPT Settings.".into()
    } else {
        "Connected ChatGPT, but ChatGPT didn't confirm Anarlog was signed out of the previous connection.".into()
    }))
}

pub async fn save_subscription_credential(
    services: &ProviderServices,
    provider: &str,
    encoded: String,
    base_url: String,
    cancel: &CancellationToken,
) -> Result<()> {
    commit_subscription_credential(
        services,
        provider,
        PendingSubscriptionSave::new(encoded, base_url),
        cancel,
    )
    .await
    .map_err(|failure| failure.error)
}

pub async fn disconnect_subscription_credential(
    services: &ProviderServices,
    provider: &str,
    clear_active: bool,
) -> std::result::Result<(), DisconnectCredentialError> {
    remove_subscription_credential(services, provider, clear_active)
        .await
        .map(|_| ())
}

pub async fn disconnect_chatgpt_credential(
    services: &ProviderServices,
    clear_active: bool,
    endpoints: &OAuthEndpoints,
) -> (std::result::Result<(), DisconnectCredentialError>, bool) {
    let coord = services.subscription_coordinator.provider("chatgpt");
    let refresh_lock = coord.refresh.lock().await;
    let removed = remove_subscription_credential(services, "chatgpt", clear_active).await;
    drop(refresh_lock);
    match removed {
        Ok(Ok(removed)) => {
            let removed = removed.as_deref().and_then(parse);
            let revoked = chatgpt_plan::sign_out(services, removed.as_ref(), endpoints).await;
            (Ok(()), revoked)
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "could not read the ChatGPT credential before disconnecting");
            (Ok(()), false)
        }
        Err(error) => (Err(error), true),
    }
}

async fn remove_subscription_credential(
    services: &ProviderServices,
    provider: &str,
    clear_active: bool,
) -> std::result::Result<Result<Option<String>>, DisconnectCredentialError> {
    let coord = services.subscription_coordinator.provider(provider);
    let _mutation_lock = coord.mutation.lock().await;
    let stored = (services.secret)(ProviderKind::Llm, provider.to_owned()).await;
    let key = format!("ai_provider:llm:{provider}");
    let legacy_path = (!provider.is_empty()
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then(|| format!("$.ai.llm.\"{provider}\""));
    let provider_id = provider.to_owned();
    let key_for_delete = key.clone();
    let legacy_path_for_delete = legacy_path.clone();
    let prior = match services.runtime.submit(move |runtime_services| async move {
        let rows = runtime_services
            .executor
            .execute(
                "SELECT id, value_json FROM app_settings WHERE id IN (?1, 'legacy_settings_document', 'current_llm_provider', 'current_llm_model')"
                    .into(),
                vec![json!(key_for_delete)],
            )
            .await
            .map_err(failure)?;
        let mut prior = PriorDisconnectSettings {
            provider_row: None,
            legacy_entry: None,
            active_provider: None,
            active_model: None,
        };
        for row in &rows {
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            let Some(raw) = row["value_json"].as_str() else {
                continue;
            };
            if id == key_for_delete {
                prior.provider_row = Some(raw.to_owned());
            } else if id == "legacy_settings_document" && legacy_path_for_delete.is_some() {
                if let Ok(doc) = serde_json::from_str::<Value>(raw)
                    && let Some(entry) = doc
                        .get("ai")
                        .and_then(|ai| ai.get("llm"))
                        .and_then(|llm| llm.get(&provider_id))
                {
                    prior.legacy_entry = Some(entry.to_string());
                }
            } else if id == "current_llm_provider" {
                prior.active_provider = Some(raw.to_owned());
            } else if id == "current_llm_model" {
                prior.active_model = Some(raw.to_owned());
            }
        }
        let mut statements = vec![TransactionStatement {
            sql: "DELETE FROM app_settings WHERE id = ?1".into(),
            params: vec![json!(key_for_delete)],
            expected_rows_affected: None,
        }];
        if let Some(legacy_path) = legacy_path_for_delete {
            statements.push(TransactionStatement {
                sql: "UPDATE app_settings SET value_json = json_remove(value_json, ?1), updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = 'legacy_settings_document' AND json_valid(value_json) AND json_type(value_json, ?1) IS NOT NULL".into(),
                params: vec![json!(legacy_path)],
                expected_rows_affected: None,
            });
        }
        if clear_active {
            for setting_key in ["current_llm_provider", "current_llm_model"] {
                statements.push(TransactionStatement {
                    sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
                    params: vec![json!(setting_key), json!(json!("").to_string())],
                    expected_rows_affected: Some(1),
                });
            }
        }
        runtime_services
            .executor
            .execute_transaction(statements)
            .await
            .map_err(failure)?;
        Ok(prior)
    }) {
        Ok(reply) => match reply.receive().await {
            Ok(prior) => prior,
            Err(error) => {
                return Err(DisconnectCredentialError {
                    error,
                    settings_changed: false,
                });
            }
        },
        Err(error) => {
            return Err(DisconnectCredentialError {
                error,
                settings_changed: false,
            });
        }
    };

    if let Err(keyring_error) =
        (services.secret_write)(ProviderKind::Llm, provider.to_owned(), String::new()).await
    {
        let restore_result = match services.runtime.submit(move |runtime_services| async move {
            let mut statements = Vec::new();
            if let Some(raw) = prior.provider_row {
                statements.push(TransactionStatement {
                    sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
                    params: vec![json!(key), json!(raw)],
                    expected_rows_affected: Some(1),
                });
            }
            if let (Some(legacy_path), Some(entry_json)) = (legacy_path, prior.legacy_entry) {
                statements.push(TransactionStatement {
                    sql: "UPDATE app_settings SET value_json = json_set(value_json, ?1, json(?2)), updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = 'legacy_settings_document' AND json_valid(value_json)".into(),
                    params: vec![json!(legacy_path), json!(entry_json)],
                    expected_rows_affected: None,
                });
            }
            if clear_active {
                for (setting_key, prior_value) in [
                    ("current_llm_provider", prior.active_provider),
                    ("current_llm_model", prior.active_model),
                ] {
                    match prior_value {
                        Some(raw) => statements.push(TransactionStatement {
                            sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
                            params: vec![json!(setting_key), json!(raw)],
                            expected_rows_affected: Some(1),
                        }),
                        None => statements.push(TransactionStatement {
                            sql: "DELETE FROM app_settings WHERE id = ?1".into(),
                            params: vec![json!(setting_key)],
                            expected_rows_affected: None,
                        }),
                    }
                }
            }
            if !statements.is_empty() {
                runtime_services
                    .executor
                    .execute_transaction(statements)
                    .await
                    .map_err(failure)?;
            }
            Ok(())
        }) {
            Ok(reply) => reply.receive().await,
            Err(error) => Err(error),
        };
        return match restore_result {
            Ok(()) => Err(DisconnectCredentialError {
                error: keyring_error,
                settings_changed: false,
            }),
            Err(restore_error) => {
                coord.epoch.fetch_add(1, Ordering::SeqCst);
                Err(DisconnectCredentialError {
                    error: failure(format!(
                        "Could not remove {} credentials from the keyring ({keyring_error}), and could not restore settings ({restore_error}).",
                        provider_display_name(provider)
                    )),
                    settings_changed: true,
                })
            }
        };
    }

    coord.epoch.fetch_add(1, Ordering::SeqCst);
    Ok(stored)
}

pub async fn resolve(
    services: &ProviderServices,
    provider: &str,
    secret: String,
) -> Result<String> {
    resolve_with_endpoints(services, provider, secret, &OAuthEndpoints::default()).await
}

pub async fn resolve_with_endpoints(
    services: &ProviderServices,
    provider: &str,
    secret: String,
    endpoints: &OAuthEndpoints,
) -> Result<String> {
    if !needs_refresh(provider, &secret) {
        return Ok(secret);
    }
    let (refresh_services, provider, endpoints) =
        (services.clone(), provider.to_owned(), endpoints.clone());
    services
        .runtime
        .service(move |runtime_services| async move {
            refresh_stored_credential(&refresh_services, &runtime_services, &provider, &endpoints)
                .await
        })?
        .receive()
        .await
}

pub async fn resolve_in_service(
    services: &ProviderServices,
    runtime_services: &desktop_runtime::Services,
    provider: &str,
    secret: String,
    endpoints: &OAuthEndpoints,
) -> Result<String> {
    if !needs_refresh(provider, &secret) {
        return Ok(secret);
    }
    desktop_runtime::shielded(refresh_stored_credential(
        services,
        runtime_services,
        provider,
        endpoints,
    ))
    .await
}

fn needs_refresh(provider: &str, secret: &str) -> bool {
    is_oauth_provider(provider)
        && parse(secret).is_some_and(|credential| credential.status(now_ms()) != Status::Fresh)
}

async fn refresh_stored_credential(
    services: &ProviderServices,
    runtime_services: &desktop_runtime::Services,
    provider: &str,
    endpoints: &OAuthEndpoints,
) -> Result<String> {
    let coord = services.subscription_coordinator.provider(provider);
    let _refresh_lock = coord.refresh.lock().await;

    let (start_epoch, mut credential, started_from) = {
        let _mutation_lock = coord.mutation.lock().await;
        let epoch = coord.epoch.load(Ordering::SeqCst);
        let now = now_ms();
        let Some(stored) = read_stored_credential(services, runtime_services, provider).await?
        else {
            return Err(failure(format!(
                "{} subscription is disconnected.",
                provider_display_name(provider)
            )));
        };
        let current = stored.into_credential();
        match current.status(now) {
            Status::Fresh => return serialize(&current),
            Status::Reauth(reason) => {
                return Err(failure(reauth_error_message(provider, Some(&reason))));
            }
            Status::NeedsRefresh => {}
        }
        let started_from = current.clone();
        (epoch, current, started_from)
    };

    let client = oauth_client()?;
    let request = match provider {
        "claude" => client
            .post(&endpoints.claude_token_url)
            .header("Accept", "application/json")
            .json(&json!({
                "grant_type": "refresh_token",
                "client_id": CLAUDE_CLIENT_ID,
                "refresh_token": credential.refresh,
            })),
        "chatgpt" => match chatgpt_plan::refresh_request(&client, endpoints, &credential) {
            Some(request) => request,
            None => client
                .post(&endpoints.chatgpt_token_url)
                .header("Accept", "application/json")
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", CHATGPT_CLIENT_ID),
                    ("refresh_token", credential.refresh.as_str()),
                ]),
        },
        "grok" => client
            .post(&endpoints.grok_token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", GROK_CLIENT_ID),
                ("refresh_token", credential.refresh.as_str()),
            ]),
        "github_copilot" => client
            .get(&endpoints.copilot_session_token_url)
            .bearer_auth(&credential.refresh)
            .header("Accept", "application/json")
            .header("User-Agent", COPILOT_USER_AGENT)
            .header("Editor-Version", COPILOT_EDITOR_VERSION)
            .header("Editor-Plugin-Version", COPILOT_PLUGIN_VERSION)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID),
        _ => return Err(failure("Unknown subscription provider.")),
    };
    let response = request.send().await.map_err(|_| {
        failure(format!(
            "Could not reach {} to refresh your subscription. Check your connection and try again.",
            provider_display_name(provider)
        ))
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    let data = read_limited_bytes(response).await?;
    let body: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    if !status.is_success() {
        if let Some(reason) = report_refresh_refusal(provider, status, &headers, &body) {
            let _mutation_lock = coord.mutation.lock().await;
            match verify_refresh_commit(
                services,
                runtime_services,
                provider,
                &coord,
                start_epoch,
                &started_from,
            )
            .await?
            {
                RefreshCommit::Proceed => {
                    mark_reauth_required(services, provider, &mut credential, reason.clone()).await;
                    return Err(failure(reauth_error_message(provider, Some(&reason))));
                }
                RefreshCommit::Superseded(result) => return result,
            }
        }
        return Err(failure(format!(
            "{} subscription refresh failed ({status}). Try again.",
            provider_display_name(provider)
        )));
    }
    if !body.is_object() {
        return Err(failure("Invalid subscription response."));
    }
    let now = now_ms();
    let updated = if provider == "github_copilot" {
        let token = string_field(&body, "token")
            .ok_or_else(|| failure("Subscription refresh did not return access."))?;
        let expires = body["expires_at"]
            .as_u64()
            .unwrap_or(now / 1000 + 1500)
            .saturating_mul(1000);
        Credential {
            kind: "oauth".into(),
            refresh: credential.refresh,
            access: token.to_owned(),
            expires,
            account_id: credential.account_id,
            reauth_required: None,
            client_id: None,
        }
    } else {
        credential_from_token_response(
            &body,
            status,
            "Subscription refresh did not return access.",
            Some(&credential),
        )?
    };
    let encoded = serialize(&updated)?;
    let _mutation_lock = coord.mutation.lock().await;
    match verify_refresh_commit(
        services,
        runtime_services,
        provider,
        &coord,
        start_epoch,
        &started_from,
    )
    .await?
    {
        RefreshCommit::Proceed => {
            (services.secret_write)(ProviderKind::Llm, provider.into(), encoded.clone()).await?;
            Ok(encoded)
        }
        RefreshCommit::Superseded(result) => result,
    }
}

async fn mark_reauth_required(
    services: &ProviderServices,
    provider: &str,
    credential: &mut Credential,
    reason: String,
) {
    credential.access.clear();
    credential.expires = 0;
    credential.reauth_required = Some(reason);
    if let Ok(encoded) = serialize(credential)
        && let Err(error) =
            (services.secret_write)(ProviderKind::Llm, provider.into(), encoded).await
    {
        tracing::warn!(%error, provider, "could not persist subscription re-authentication state");
    }
}

fn is_rate_limited_response(
    provider: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &Value,
) -> bool {
    let code = status.as_u16();
    if code == 429 {
        return true;
    }
    if provider != "github_copilot" || code != 403 {
        return false;
    }
    if headers.contains_key(reqwest::header::RETRY_AFTER) {
        return true;
    }
    if headers
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        == Some("0")
    {
        return true;
    }
    let message = body["message"]
        .as_str()
        .or_else(|| body["error_description"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    message.contains("rate limit") || message.contains("abuse detection")
}

fn report_refresh_refusal(
    provider: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &Value,
) -> Option<String> {
    let code = status.as_u16();
    if status.is_server_error() || is_rate_limited_response(provider, status, headers, body) {
        return None;
    }
    let error_code = string_field(body, "error");
    if !matches!(code, 400 | 401 | 403)
        && !matches!(
            error_code,
            Some("invalid_grant" | "invalid_token" | "unauthorized_client" | "access_denied")
        )
    {
        return None;
    }
    crate::telemetry::capture_operational_error_with_status_and_code(
        "subscription_refresh",
        Some("refresh"),
        "Subscription refresh refused",
        Some(provider),
        Some(code),
        Some(oauth_error_code(body)),
    );
    Some(oauth_error_detail(body).unwrap_or_else(|| status.to_string()))
}

pub fn asks_to_reconnect(error: &str) -> bool {
    error.contains("Reconnect ") && error.contains(" in Settings → Intelligence.")
}

pub fn reauth_error_message(provider: &str, detail: Option<&str>) -> String {
    let name = provider_display_name(provider);
    match detail.map(str::trim).filter(|value| !value.is_empty()) {
        Some(detail) => format!(
            "Your {name} subscription session expired ({detail}). Reconnect {name} in Settings → Intelligence."
        ),
        None => format!(
            "Your {name} subscription session expired. Reconnect {name} in Settings → Intelligence."
        ),
    }
}

fn credential_from_token_response(
    body: &Value,
    status: reqwest::StatusCode,
    fallback: &str,
    previous: Option<&Credential>,
) -> Result<Credential> {
    let access = string_field(body, "access_token");
    if !status.is_success() || access.is_none() {
        return Err(failure(oauth_error_message(body, fallback)));
    }
    let access = access.unwrap();
    let refresh = string_field(body, "refresh_token")
        .map(str::to_owned)
        .or_else(|| previous.map(|prev| prev.refresh.clone()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| access.to_owned());
    let expires_in = body["expires_in"].as_u64().unwrap_or(3600);
    let client_id = previous.and_then(|prev| prev.client_id.clone());
    let account_id = if client_id.is_some() {
        previous.and_then(|prev| prev.account_id.clone())
    } else {
        string_field(body, "id_token")
            .and_then(parse_chatgpt_account_id)
            .or_else(|| parse_chatgpt_account_id(access))
            .or_else(|| string_field(body, "account_id").map(str::to_owned))
            .or_else(|| previous.and_then(|prev| prev.account_id.clone()))
    };
    Ok(Credential {
        kind: "oauth".into(),
        refresh,
        access: access.to_owned(),
        expires: now_ms().saturating_add(expires_in.saturating_mul(1000)),
        account_id,
        reauth_required: None,
        client_id,
    })
}

fn oauth_client() -> Result<reqwest::Client> {
    let client = anlg_http::client_builder()
        .user_agent(ANARLOG_USER_AGENT)
        .timeout(OAUTH_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    #[cfg(test)]
    let client = client.no_proxy();
    client.build().map_err(failure)
}

async fn send_json_request(
    request: reqwest::RequestBuilder,
    fallback: &str,
) -> Result<(reqwest::StatusCode, Value)> {
    let response = request.send().await.map_err(|_| failure(fallback))?;
    let status = response.status();
    let data = read_limited_bytes(response).await?;
    if data.is_empty() {
        return Ok((status, json!({})));
    }
    let body = serde_json::from_slice::<Value>(&data).unwrap_or(Value::Null);
    Ok((status, body))
}

async fn read_limited_bytes(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_OAUTH_RESPONSE_BYTES as u64)
    {
        return Err(failure("Oversized subscription response."));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failure("Invalid subscription response."))?
    {
        if data.len().saturating_add(chunk.len()) > MAX_OAUTH_RESPONSE_BYTES {
            return Err(failure("Oversized subscription response."));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn oauth_error_detail(body: &Value) -> Option<String> {
    let raw = string_field(body, "error_description")
        .or_else(|| {
            body.get("error")
                .and_then(|error| string_field(error, "message"))
        })
        .or_else(|| string_field(body, "error"))
        .or_else(|| string_field(body, "message"))?;
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .take(200)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn oauth_error_code(body: &Value) -> &'static str {
    const CODES: &[&str] = &[
        "invalid_grant",
        "invalid_request",
        "invalid_client",
        "invalid_scope",
        "invalid_token",
        "unauthorized_client",
        "unsupported_grant_type",
        "access_denied",
        "invalid_request_error",
        "authentication_error",
        "permission_error",
        "not_found_error",
        "refresh_token_expired",
        "refresh_token_reused",
        "refresh_token_invalidated",
    ];
    let error = &body["error"];
    [
        error.as_str(),
        error["code"].as_str(),
        body["code"].as_str(),
        error["type"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find_map(|code| CODES.iter().copied().find(|known| *known == code))
    .unwrap_or("other")
}

fn oauth_error_message(body: &Value, fallback: &str) -> String {
    oauth_error_detail(body).unwrap_or_else(|| fallback.to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn keyring_writer(identifier: String) -> SecretWriter {
    store_writer(anlg_desktop_identity::SecureStore::keyring(&identifier))
}

pub fn store_writer<F, S>(store: anlg_desktop_identity::SecureStore<F>) -> SecretWriter
where
    F: Fn(&str, &str) -> keyring::Result<S> + Send + Sync + 'static,
    S: anlg_desktop_identity::SecretSlot,
{
    let store = Arc::new(store);
    Arc::new(move |kind, provider, value| {
        let store = store.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let key = format!("{}:{provider}", kind.key());
                if value.is_empty() {
                    store.delete(super::config::PROVIDER_KEYS, &key)
                } else {
                    store.write(super::config::PROVIDER_KEYS, &key, &value)
                }
                .map_err(failure)
            })
            .await
            .map_err(failure)?
        })
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, body_string_contains, header, method, path},
    };

    use super::*;

    fn test_jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{header}.{body}.sig")
    }

    async fn stored_credential(
        services: &ProviderServices,
        provider: &str,
    ) -> Option<StoredCredential> {
        let (read_services, provider) = (services.clone(), provider.to_owned());
        services
            .runtime
            .service(move |runtime_services| async move {
                read_stored_credential(&read_services, &runtime_services, &provider).await
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }

    fn mock_endpoints(server: &MockServer) -> OAuthEndpoints {
        let base = server.uri();
        OAuthEndpoints {
            claude_token_url: format!("{base}/v1/oauth/token"),
            chatgpt_token_url: format!("{base}/oauth/token"),
            copilot_device_code_url: format!("{base}/login/device/code"),
            copilot_access_token_url: format!("{base}/login/oauth/access_token"),
            copilot_session_token_url: format!("{base}/copilot_internal/v2/token"),
            grok_device_code_url: format!("{base}/oauth2/device/code"),
            grok_token_url: format!("{base}/oauth2/token"),
            chatgpt_plan_token_url: format!("{base}/api/accounts/oauth/token"),
            chatgpt_plan_discovery_url: format!("{base}/.well-known/openid-configuration"),
            chatgpt_plan_issuer: base.clone(),
            strict_verification_hosts: false,
        }
    }

    #[test]
    fn credential_status_follows_marker_then_expiry() {
        let now = 1_000_000;
        let credential = |access: &str, expires: u64, reauth: Option<&str>| Credential {
            kind: "oauth".into(),
            refresh: "refresh".into(),
            access: access.into(),
            expires,
            account_id: None,
            reauth_required: reauth.map(str::to_owned),
            client_id: None,
        };
        let skew_edge = now + REFRESH_SKEW_MS;
        for (case, expected) in [
            (credential("a", skew_edge + 1, None), Status::Fresh),
            (credential("a", skew_edge, None), Status::NeedsRefresh),
            (credential("", skew_edge + 1, None), Status::NeedsRefresh),
            (
                credential("a", skew_edge + 1, Some("revoked")),
                Status::Reauth("revoked".into()),
            ),
        ] {
            assert_eq!(case.status(now), expected, "{case:?}");
        }
    }

    #[test]
    fn pkce_and_authorize_urls_match_provider_contracts() {
        let pkce = create_pkce();
        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(
            pkce.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
        );

        let claude = start_claude_connect();
        assert!(
            claude
                .url
                .starts_with("https://claude.ai/oauth/authorize?code=true&")
        );
        assert!(!claude.url.contains('+'));
        assert!(
            claude
                .url
                .contains("scope=user%3Aprofile%20user%3Ainference&")
        );
        assert_eq!(
            claude.state.len(),
            43,
            "Anthropic requires 32-byte base64url state"
        );
        let parsed_claude = url::Url::parse(&claude.url).unwrap();
        let params: HashMap<_, _> = parsed_claude.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some(CLAUDE_CLIENT_ID)
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some(CLAUDE_REDIRECT_URI)
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );

        let chatgpt = start_chatgpt_connect();
        assert!(!chatgpt.url.contains('+'));
        assert!(
            chatgpt
                .url
                .contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback")
        );
        let parsed_chatgpt = url::Url::parse(&chatgpt.url).unwrap();
        let params: HashMap<_, _> = parsed_chatgpt.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some(CHATGPT_CLIENT_ID)
        );
        assert_eq!(
            params.get("originator").map(String::as_str),
            Some("codex_cli_rs")
        );
        assert_eq!(
            params.get("codex_cli_simplified_flow").map(String::as_str),
            Some("true")
        );

        assert_eq!(
            parse_authorization_input("abc123#xyz").unwrap(),
            ParsedAuthorization {
                code: "abc123".into(),
                state: Some("xyz".into()),
                client_id: None,
            }
        );
        assert_eq!(
            parse_authorization_input("http://localhost:1455/auth/callback?code=codex-1&state=s1")
                .unwrap(),
            ParsedAuthorization {
                code: "codex-1".into(),
                state: Some("s1".into()),
                client_id: None,
            }
        );
        assert!(parse_authorization_input("  ").is_err());
        assert!(parse_authorization_input("line1\nline2").is_err());

        let jwt = test_jwt(json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_workspace",
                "chatgpt_compute_residency": "us"
            }
        }));
        assert_eq!(
            parse_chatgpt_account_id(&jwt).as_deref(),
            Some("acct_workspace")
        );
        assert_eq!(parse_chatgpt_residency(&jwt).as_deref(), Some("us"));
        assert_eq!(
            chatgpt_codex_url("https://api.openai.com/v1/responses"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[tokio::test]
    async fn claude_and_chatgpt_code_exchange_verify_state_and_extract_credentials() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);

        let claude_session = CodeConnectSession {
            url: claude_authorize_url("chal", "expected-claude-state"),
            verifier: "claude-verifier".into(),
            state: "expected-claude-state".into(),
            expires_at_ms: now_ms() + 60_000,
            plan: None,
        };
        assert!(
            complete_code_connect_with_endpoints(
                "claude",
                &claude_session,
                "ac_123#wrong-state",
                &endpoints,
            )
            .await
            .is_err()
        );

        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .and(body_json(json!({
                "grant_type": "authorization_code",
                "client_id": CLAUDE_CLIENT_ID,
                "code": "ac_123",
                "state": "expected-claude-state",
                "redirect_uri": CLAUDE_REDIRECT_URI,
                "code_verifier": "claude-verifier",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "claude-access",
                "refresh_token": "claude-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let claude_cred = complete_code_connect_with_endpoints(
            "claude",
            &claude_session,
            "ac_123#expected-claude-state",
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(claude_cred.access, "claude-access");
        assert_eq!(claude_cred.refresh, "claude-refresh");
        assert_eq!(claude_cred.reauth_required, None);
        assert_eq!(parse(&serialize(&claude_cred).unwrap()), Some(claude_cred));

        let id_token = test_jwt(json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct_codex" }
        }));
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=codex-code"))
            .and(body_string_contains("code_verifier=chatgpt-verifier"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "chatgpt-access",
                "refresh_token": "chatgpt-refresh",
                "id_token": id_token,
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let chatgpt_session = CodeConnectSession {
            url: chatgpt_authorize_url("chal", "cgpt-state"),
            verifier: "chatgpt-verifier".into(),
            state: "cgpt-state".into(),
            expires_at_ms: now_ms() + 60_000,
            plan: None,
        };
        let chatgpt_cred = complete_code_connect_with_endpoints(
            "chatgpt",
            &chatgpt_session,
            "http://localhost:1455/auth/callback?code=codex-code&state=cgpt-state",
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(chatgpt_cred.access, "chatgpt-access");
        assert_eq!(chatgpt_cred.refresh, "chatgpt-refresh");
        assert_eq!(chatgpt_cred.account_id.as_deref(), Some("acct_codex"));
    }

    #[tokio::test]
    async fn copilot_and_grok_device_flows_poll_slow_down_and_exchange_tokens() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);

        Mock::given(method("POST"))
            .and(path("/login/device/code"))
            .and(header("user-agent", COPILOT_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "gh-dev-1",
                "user_code": "ABCD-1234",
                "verification_uri": format!("{}/login/device", server.uri()),
                "interval": 1,
                "expires_in": 600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut copilot = start_device_connect_with_endpoints("github_copilot", &endpoints)
            .await
            .unwrap();
        assert_eq!(copilot.user_code, "ABCD-1234");
        assert_eq!(copilot.interval_ms, 1000);

        Mock::given(method("POST"))
            .and(path("/login/oauth/access_token"))
            .and(header("user-agent", COPILOT_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "error": "slow_down"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        assert_eq!(
            poll_device_connect_once_with_endpoints("github_copilot", &mut copilot, &endpoints)
                .await
                .unwrap(),
            DevicePollOutcome::Pending
        );
        assert_eq!(copilot.interval_ms, 6000);

        Mock::given(method("POST"))
            .and(path("/login/oauth/access_token"))
            .and(header("user-agent", COPILOT_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "gho_secret"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .and(header("authorization", "Bearer gho_secret"))
            .and(header("user-agent", COPILOT_USER_AGENT))
            .and(header("editor-version", COPILOT_EDITOR_VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "token": "copilot-session-tok",
                "expires_at": (now_ms() / 1000) + 1800
            })))
            .expect(1)
            .mount(&server)
            .await;

        let DevicePollOutcome::Connected(copilot_cred) =
            poll_device_connect_once_with_endpoints("github_copilot", &mut copilot, &endpoints)
                .await
                .unwrap()
        else {
            panic!("expected Copilot connection");
        };
        assert_eq!(copilot_cred.refresh, "gho_secret");
        assert_eq!(copilot_cred.access, "copilot-session-tok");

        Mock::given(method("POST"))
            .and(path("/oauth2/device/code"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .and(body_string_contains(GROK_CLIENT_ID))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "grok-dev-1",
                "user_code": "GROK-9999",
                "verification_uri_complete": format!("{}/verify?code=GROK-9999", server.uri()),
                "interval": 1,
                "expires_in": 600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .and(body_string_contains("device_code=grok-dev-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "grok-access",
                "refresh_token": "grok-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut grok = start_device_connect_with_endpoints("grok", &endpoints)
            .await
            .unwrap();
        let DevicePollOutcome::Connected(grok_cred) =
            poll_device_connect_once_with_endpoints("grok", &mut grok, &endpoints)
                .await
                .unwrap()
        else {
            panic!("expected Grok connection");
        };
        assert_eq!(grok_cred.access, "grok-access");
        assert_eq!(grok_cred.refresh, "grok-refresh");
    }

    #[tokio::test]
    async fn refresh_400_and_401_mark_reauth_required_and_stop_retry_loop() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let expired = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "stale-refresh".into(),
            access: "old-access".into(),
            expires: 1,
            account_id: Some("acct_1".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "chatgpt".into()), expired.clone());

        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": "access_denied",
                "error_description": "Upstream maintenance"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let transient = resolve_with_endpoints(&services, "chatgpt", expired.clone(), &endpoints)
            .await
            .unwrap_err();
        assert!(transient.to_string().contains("503"));
        let stored_after_503 = secrets
            .lock()
            .unwrap()
            .get(&(ProviderKind::Llm, "chatgpt".into()))
            .cloned()
            .unwrap();
        assert_eq!(is_reauth_required(&stored_after_503), None);

        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Rate limited"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let rate_limited =
            resolve_with_endpoints(&services, "chatgpt", expired.clone(), &endpoints)
                .await
                .unwrap_err();
        assert!(rate_limited.to_string().contains("429"));
        let stored_after_429 = secrets
            .lock()
            .unwrap()
            .get(&(ProviderKind::Llm, "chatgpt".into()))
            .cloned()
            .unwrap();
        assert_eq!(is_reauth_required(&stored_after_429), None);

        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Refresh token expired"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let first_err = resolve_with_endpoints(&services, "chatgpt", expired.clone(), &endpoints)
            .await
            .unwrap_err();
        assert!(first_err.to_string().contains("Reconnect ChatGPT"));
        assert!(first_err.to_string().contains("Refresh token expired"));

        let stored = secrets
            .lock()
            .unwrap()
            .get(&(ProviderKind::Llm, "chatgpt".into()))
            .cloned()
            .unwrap();
        let parsed = parse(&stored).unwrap();
        assert_eq!(parsed.access, "");
        assert_eq!(parsed.expires, 0);
        assert_eq!(
            parsed.reauth_required.as_deref(),
            Some("Refresh token expired")
        );

        let second_err = resolve_with_endpoints(&services, "chatgpt", stored, &endpoints)
            .await
            .unwrap_err();
        assert!(second_err.to_string().contains("Reconnect ChatGPT"));

        let expired_copilot = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "revoked-gho".into(),
            access: "old-copilot".into(),
            expires: 1,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets.lock().unwrap().insert(
            (ProviderKind::Llm, "github_copilot".into()),
            expired_copilot.clone(),
        );
        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "message": "Bad credentials"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let copilot_err =
            resolve_with_endpoints(&services, "github_copilot", expired_copilot, &endpoints)
                .await
                .unwrap_err();
        assert!(copilot_err.to_string().contains("Reconnect GitHub Copilot"));
        let stored_copilot = secrets
            .lock()
            .unwrap()
            .get(&(ProviderKind::Llm, "github_copilot".into()))
            .cloned()
            .unwrap();
        assert_eq!(
            is_reauth_required(&stored_copilot).as_deref(),
            Some("Bad credentials")
        );
        assert!(
            resolve_with_endpoints(&services, "github_copilot", stored_copilot, &endpoints)
                .await
                .is_err()
        );

        let fresh = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "fresh-refresh".into(),
            access: "fresh-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_1".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "chatgpt".into()), fresh.clone());
        assert_eq!(
            resolve_with_endpoints(&services, "chatgpt", expired, &endpoints)
                .await
                .unwrap(),
            fresh
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn store_writer_round_trips_and_deletes_on_empty_value() {
        #[derive(Default)]
        struct MemoryKeychain {
            entries: Mutex<HashMap<(String, String), String>>,
        }
        struct MemorySlot {
            keychain: Arc<MemoryKeychain>,
            key: (String, String),
        }
        impl anlg_desktop_identity::SecretSlot for MemorySlot {
            fn get(&self) -> keyring::Result<String> {
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .get(&self.key)
                    .cloned()
                    .ok_or(keyring::Error::NoEntry)
            }
            fn set(&self, value: &str) -> keyring::Result<()> {
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .insert(self.key.clone(), value.to_owned());
                Ok(())
            }
            fn delete(&self) -> keyring::Result<()> {
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .remove(&self.key)
                    .map(|_| ())
                    .ok_or(keyring::Error::NoEntry)
            }
        }

        let keychain = Arc::new(MemoryKeychain::default());
        let make_store = || {
            let keychain = keychain.clone();
            anlg_desktop_identity::SecureStore::new(
                "com.hyprnote.stable",
                move |service, account| {
                    Ok(MemorySlot {
                        keychain: keychain.clone(),
                        key: (service.to_owned(), account.to_owned()),
                    })
                },
            )
        };
        let reader = super::super::config::store_secrets(make_store());
        let writer = store_writer(make_store());

        let credential = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "r1".into(),
            access: "a1".into(),
            expires: now_ms() + 60_000,
            account_id: Some("acct_1".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        writer(ProviderKind::Llm, "chatgpt".into(), credential.clone())
            .await
            .unwrap();
        assert_eq!(
            reader(ProviderKind::Llm, "chatgpt".into()).await.unwrap(),
            Some(credential)
        );

        writer(ProviderKind::Llm, "chatgpt".into(), String::new())
            .await
            .unwrap();
        assert_eq!(
            reader(ProviderKind::Llm, "chatgpt".into()).await.unwrap(),
            None
        );
    }

    async fn serve_one_gated_response(
        status_line: &'static str,
        body: String,
    ) -> (
        String,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::Notify,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let arrived_task = arrived.clone();
        let release_task = release.clone();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            arrived_task.notify_one();
            release_task.notified().await;
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        (format!("http://{addr}/oauth/token"), arrived, release, task)
    }

    #[tokio::test]
    async fn delayed_refresh_does_not_restore_disconnected_or_overwrite_reconnected_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let expired = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "old-refresh".into(),
            access: "old-access".into(),
            expires: 1,
            account_id: Some("acct_old".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        save_subscription_credential(
            &services,
            "chatgpt",
            expired.clone(),
            "https://api.openai.com/v1".into(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let (token_url, arrived, release, server_task) = serve_one_gated_response(
            "200 OK",
            json!({
                "access_token": "stale-refreshed-access",
                "refresh_token": "stale-refreshed-refresh",
                "expires_in": 3600
            })
            .to_string(),
        )
        .await;
        let endpoints = OAuthEndpoints {
            chatgpt_token_url: token_url,
            strict_verification_hosts: false,
            ..OAuthEndpoints::default()
        };
        let refresh_services = services.clone();
        let refresh_expired = expired.clone();
        let refresh_task = tokio::spawn(async move {
            resolve_with_endpoints(&refresh_services, "chatgpt", refresh_expired, &endpoints).await
        });
        arrived.notified().await;
        disconnect_subscription_credential(&services, "chatgpt", true)
            .await
            .unwrap();
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into())),
            None
        );
        release.notify_one();
        server_task.await.unwrap();
        assert!(refresh_task.await.unwrap().is_err());
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into())),
            None,
            "delayed 200 refresh must not restore a disconnected credential"
        );

        let insert_legacy_row = |cred: String| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |runtime_services| async move {
                        runtime_services
                            .executor
                            .execute_transaction(vec![TransactionStatement {
                                sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                                params: vec![
                                    json!("ai_provider:llm:chatgpt"),
                                    json!(json!({
                                        "type": "llm",
                                        "base_url": "https://api.openai.com/v1",
                                        "api_key": cred
                                    }).to_string()),
                                ],
                                expected_rows_affected: Some(1),
                            }])
                            .await
                            .map_err(failure)?;
                        Ok(())
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
            }
        };

        insert_legacy_row(expired.clone()).await;
        let (token_url, arrived, release, server_task) = serve_one_gated_response(
            "200 OK",
            json!({
                "access_token": "migrated-access",
                "refresh_token": "migrated-refresh",
                "expires_in": 3600
            })
            .to_string(),
        )
        .await;
        let endpoints = OAuthEndpoints {
            chatgpt_token_url: token_url,
            strict_verification_hosts: false,
            ..OAuthEndpoints::default()
        };
        let refresh_services = services.clone();
        let refresh_expired = expired.clone();
        let refresh_task = tokio::spawn(async move {
            resolve_with_endpoints(&refresh_services, "chatgpt", refresh_expired, &endpoints).await
        });
        arrived.notified().await;
        release.notify_one();
        server_task.await.unwrap();
        let migrated = refresh_task.await.unwrap().unwrap();
        assert_eq!(parse(&migrated).unwrap().access, "migrated-access");
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(migrated)
        );

        secrets
            .lock()
            .unwrap()
            .remove(&(ProviderKind::Llm, "chatgpt".into()));
        insert_legacy_row(expired.clone()).await;
        let (token_url, arrived, release, server_task) = serve_one_gated_response(
            "400 Bad Request",
            json!({
                "error": "invalid_grant",
                "error_description": "Refresh token expired"
            })
            .to_string(),
        )
        .await;
        let endpoints = OAuthEndpoints {
            chatgpt_token_url: token_url,
            strict_verification_hosts: false,
            ..OAuthEndpoints::default()
        };
        let refresh_services = services.clone();
        let refresh_expired = expired.clone();
        let refresh_task = tokio::spawn(async move {
            resolve_with_endpoints(&refresh_services, "chatgpt", refresh_expired, &endpoints).await
        });
        arrived.notified().await;
        disconnect_subscription_credential(&services, "chatgpt", false)
            .await
            .unwrap();
        release.notify_one();
        server_task.await.unwrap();
        assert!(refresh_task.await.unwrap().is_err());
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into())),
            None,
            "delayed terminal refresh must not write a reauth marker after disconnect"
        );

        let fresh_reconnected = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "new-account-refresh".into(),
            access: "new-account-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_new".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        for (status_line, response_body) in [
            (
                "200 OK",
                json!({
                    "access_token": "old-account-refreshed",
                    "refresh_token": "old-account-refresh-2",
                    "expires_in": 3600
                })
                .to_string(),
            ),
            (
                "400 Bad Request",
                json!({
                    "error": "invalid_grant",
                    "error_description": "Old account revoked"
                })
                .to_string(),
            ),
        ] {
            save_subscription_credential(
                &services,
                "chatgpt",
                expired.clone(),
                "https://api.openai.com/v1".into(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let (token_url, arrived, release, server_task) =
                serve_one_gated_response(status_line, response_body).await;
            let endpoints = OAuthEndpoints {
                chatgpt_token_url: token_url,
                strict_verification_hosts: false,
                ..OAuthEndpoints::default()
            };
            let refresh_services = services.clone();
            let refresh_expired = expired.clone();
            let refresh_task = tokio::spawn(async move {
                resolve_with_endpoints(&refresh_services, "chatgpt", refresh_expired, &endpoints)
                    .await
            });
            arrived.notified().await;
            save_subscription_credential(
                &services,
                "chatgpt",
                fresh_reconnected.clone(),
                "https://api.openai.com/v1".into(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            release.notify_one();
            server_task.await.unwrap();
            assert_eq!(refresh_task.await.unwrap().unwrap(), fresh_reconnected);
            let stored = secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned()
                .unwrap();
            assert_eq!(stored, fresh_reconnected);
            assert_eq!(is_reauth_required(&stored), None);
        }

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cancelled_result = save_subscription_credential(
            &services,
            "chatgpt",
            expired,
            "https://api.openai.com/v1".into(),
            &cancelled,
        )
        .await;
        assert!(matches!(cancelled_result, Err(ServiceError::Cancelled)));
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(fresh_reconnected)
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn disconnect_removes_legacy_settings_document_credential_alongside_provider_row() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let legacy_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "legacy-refresh".into(),
            access: "legacy-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let current_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "current-refresh".into(),
            access: "current-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_current".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let expired_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "expired-refresh".into(),
            access: "expired-access".into(),
            expires: 1,
            account_id: Some("acct_legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        let legacy_doc = json!({
            "ai": {
                "llm": {
                    "chatgpt": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": legacy_cred
                    },
                    "openai": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": "keep-openai-key"
                    }
                }
            },
            "general": {
                "theme": "dark"
            }
        });
        runtime
            .submit(move |runtime_services| async move {
                runtime_services
                    .executor
                    .execute_transaction(vec![
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("legacy_settings_document"),
                                json!(legacy_doc.to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("current_llm_provider"),
                                json!(json!("chatgpt").to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("current_llm_model"),
                                json!(json!("gpt-5.4").to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                    ])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        save_subscription_credential(
            &services,
            "chatgpt",
            current_cred,
            "https://api.openai.com/v1".into(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        disconnect_subscription_credential(&services, "chatgpt", false)
            .await
            .unwrap();

        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into())),
            None
        );
        assert_eq!(
            stored_credential(&services, "chatgpt").await,
            None,
            "subscription reader must not fall back to legacy_settings_document after disconnect"
        );
        let prefs = super::super::config::preferences(&runtime).await.unwrap();
        assert!(
            prefs.provider(ProviderKind::Llm, "chatgpt").is_null(),
            "legacy chatgpt provider entry must be removed during disconnect"
        );
        assert!(
            services
                .connection(&prefs, ProviderKind::Llm, false)
                .await
                .is_err(),
            "connection() must not fall back to legacy_settings_document after disconnect"
        );
        assert_eq!(
            prefs.provider(ProviderKind::Llm, "openai")["api_key"].as_str(),
            Some("keep-openai-key"),
            "unrelated legacy providers must be preserved"
        );
        assert!(
            resolve_with_endpoints(
                &services,
                "chatgpt",
                expired_cred,
                &OAuthEndpoints::default()
            )
            .await
            .is_err()
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn commit_overwrites_incomplete_chunked_keyring_entry_and_fails_on_write_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const WINDOWS_MAX_UTF16_UNITS: usize = 1280;

        #[derive(Default)]
        struct ChunkedKeychain {
            entries: Mutex<HashMap<(String, String), String>>,
            fail_writes: AtomicBool,
        }
        struct ChunkedSlot {
            keychain: Arc<ChunkedKeychain>,
            key: (String, String),
        }
        impl anlg_desktop_identity::SecretSlot for ChunkedSlot {
            fn get(&self) -> keyring::Result<String> {
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .get(&self.key)
                    .cloned()
                    .ok_or(keyring::Error::NoEntry)
            }
            fn set(&self, value: &str) -> keyring::Result<()> {
                if self.keychain.fail_writes.load(Ordering::SeqCst) {
                    return Err(keyring::Error::Invalid(
                        "keychain".into(),
                        "simulated access denied".into(),
                    ));
                }
                if value.encode_utf16().count() > WINDOWS_MAX_UTF16_UNITS {
                    return Err(keyring::Error::TooLong(
                        "password encoded as UTF-16".into(),
                        2560,
                    ));
                }
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .insert(self.key.clone(), value.to_owned());
                Ok(())
            }
            fn delete(&self) -> keyring::Result<()> {
                self.keychain
                    .entries
                    .lock()
                    .unwrap()
                    .remove(&self.key)
                    .map(|_| ())
                    .ok_or(keyring::Error::NoEntry)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let keychain = Arc::new(ChunkedKeychain::default());
        let make_store = || {
            let keychain = keychain.clone();
            anlg_desktop_identity::SecureStore::new(
                "com.hyprnote.stable",
                move |service, account| {
                    Ok(ChunkedSlot {
                        keychain: keychain.clone(),
                        key: (service.to_owned(), account.to_owned()),
                    })
                },
            )
        };
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: super::super::config::store_secrets(make_store()),
            secret_write: store_writer(make_store()),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let large_prior = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "r".repeat(1600),
            access: "a".repeat(1600),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_corrupt".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        (services.secret_write)(ProviderKind::Llm, "chatgpt".into(), large_prior)
            .await
            .unwrap();
        {
            let mut entries = keychain.entries.lock().unwrap();
            let chunk_key = entries
                .keys()
                .find(|(_, account)| account.contains(":chunk:"))
                .cloned()
                .expect("expected chunked keyring entry");
            entries.remove(&chunk_key);
        }
        assert!(
            (services.secret)(ProviderKind::Llm, "chatgpt".into())
                .await
                .is_err(),
            "missing chunk must make read fail with incomplete-credential error"
        );

        let replacement = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "recovered-refresh".into(),
            access: "recovered-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_recovered".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(replacement.clone(), "https://api.openai.com/v1".into()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            (services.secret)(ProviderKind::Llm, "chatgpt".into())
                .await
                .unwrap(),
            Some(replacement.clone())
        );

        keychain.fail_writes.store(true, Ordering::SeqCst);
        let failed = commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(replacement.clone(), "https://changed.example/v1".into()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(!failed.settings_dirty);
        assert!(!failed.pending.settings_dirty());
        assert!(failed.error.to_string().contains("simulated access denied"));
        let prefs = super::super::config::preferences(&runtime).await.unwrap();
        assert_eq!(
            prefs.provider(ProviderKind::Llm, "chatgpt")["base_url"].as_str(),
            Some("https://api.openai.com/v1"),
            "failed keyring write must restore prior provider settings row"
        );
        assert_eq!(
            (services.secret)(ProviderKind::Llm, "chatgpt".into())
                .await
                .unwrap(),
            Some(replacement)
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_reconnect_preserves_live_credential_and_overlapping_rotating_refresh() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::Notify,
        };

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let account_a_v1 = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "acct-a-refresh-v1".into(),
            access: "acct-a-access-v1".into(),
            expires: 1,
            account_id: Some("acct_a".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let account_b = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "acct-b-refresh".into(),
            access: "acct-b-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_b".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        save_subscription_credential(
            &services,
            "chatgpt",
            account_a_v1.clone(),
            "https://api.openai.com/v1".into(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let arrived_task = arrived.clone();
        let release_task = release.clone();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            arrived_task.notify_one();
            release_task.notified().await;
            let body = json!({
                "access_token": "acct-a-access-v2",
                "refresh_token": "acct-a-refresh-v2",
                "expires_in": 3600
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });

        let endpoints = OAuthEndpoints {
            chatgpt_token_url: format!("http://{addr}/oauth/token"),
            strict_verification_hosts: false,
            ..OAuthEndpoints::default()
        };
        let refresh_services = services.clone();
        let refresh_input = account_a_v1.clone();
        let refresh_task = tokio::spawn(async move {
            resolve_with_endpoints(&refresh_services, "chatgpt", refresh_input, &endpoints).await
        });
        arrived.notified().await;

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "CREATE TRIGGER fail_chatgpt_upsert BEFORE INSERT ON app_settings WHEN NEW.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated settings write failure'); END".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let failed = commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(account_b.clone(), "https://api.openai.com/v1".into()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            failed
                .error
                .to_string()
                .contains("simulated settings write failure")
        );
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(account_a_v1),
            "pending reconnect must not expose the new credential in the live keyring before settings commit"
        );

        release.notify_one();
        server_task.await.unwrap();
        let rotated = refresh_task.await.unwrap().unwrap();
        let parsed_rotated = parse(&rotated).unwrap();
        assert_eq!(parsed_rotated.refresh, "acct-a-refresh-v2");
        assert_eq!(parsed_rotated.access, "acct-a-access-v2");
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(rotated.clone()),
            "rotating refresh must commit v2 instead of being discarded by a failed reconnect"
        );

        let pending = failed.pending;
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(rotated)
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute("DROP TRIGGER IF EXISTS fail_chatgpt_upsert".into(), vec![])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        commit_subscription_credential(&services, "chatgpt", pending, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(account_b)
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn disconnect_failure_preserves_live_credential_and_reports_unrecoverable_settings_change()
     {
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let fail_secret_writes = Arc::new(AtomicBool::new(false));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                let fail_secret_writes = fail_secret_writes.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    let fail_secret_writes = fail_secret_writes.clone();
                    Box::pin(async move {
                        if fail_secret_writes.load(Ordering::SeqCst) {
                            return Err(failure("simulated keyring delete failure"));
                        }
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let live_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "live-refresh".into(),
            access: "live-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_live".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let legacy_doc = json!({
            "ai": {
                "llm": {
                    "chatgpt": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": "legacy-chatgpt-key"
                    },
                    "openai": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": "keep-openai-key"
                    }
                }
            }
        });
        runtime
            .submit(move |runtime_services| async move {
                runtime_services
                    .executor
                    .execute_transaction(vec![
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("legacy_settings_document"),
                                json!(legacy_doc.to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("current_llm_provider"),
                                json!(json!("chatgpt").to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                        TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("current_llm_model"),
                                json!(json!("gpt-5.4").to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        },
                    ])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        save_subscription_credential(
            &services,
            "chatgpt",
            live_cred.clone(),
            "https://api.openai.com/v1".into(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "CREATE TRIGGER fail_chatgpt_delete BEFORE DELETE ON app_settings WHEN OLD.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated settings delete failure'); END".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let db_err = disconnect_subscription_credential(&services, "chatgpt", true)
            .await
            .unwrap_err();
        assert!(!db_err.settings_changed);
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(live_cred.clone()),
            "settings failure during disconnect must preserve the live keyring credential"
        );
        let prefs = super::super::config::preferences(&runtime).await.unwrap();
        assert_eq!(prefs.text("current_llm_provider"), "chatgpt");
        assert_eq!(prefs.text("current_llm_model"), "gpt-5.4");
        assert_eq!(
            services
                .connection(&prefs, ProviderKind::Llm, false)
                .await
                .unwrap()
                .api_key,
            live_cred
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute("DROP TRIGGER IF EXISTS fail_chatgpt_delete".into(), vec![])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        fail_secret_writes.store(true, Ordering::SeqCst);
        let keyring_err = disconnect_subscription_credential(&services, "chatgpt", true)
            .await
            .unwrap_err();
        assert!(!keyring_err.settings_changed);
        assert_eq!(
            secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .cloned(),
            Some(live_cred.clone())
        );
        let prefs = super::super::config::preferences(&runtime).await.unwrap();
        assert_eq!(prefs.text("current_llm_provider"), "chatgpt");
        assert_eq!(prefs.text("current_llm_model"), "gpt-5.4");
        assert_eq!(
            prefs.provider(ProviderKind::Llm, "chatgpt")["base_url"].as_str(),
            Some("https://api.openai.com/v1")
        );
        let legacy_rows = runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "SELECT value_json FROM app_settings WHERE id = 'legacy_settings_document'"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let restored_legacy: Value =
            serde_json::from_str(legacy_rows[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            restored_legacy["ai"]["llm"]["chatgpt"]["api_key"].as_str(),
            Some("legacy-chatgpt-key")
        );
        assert_eq!(
            restored_legacy["ai"]["llm"]["openai"]["api_key"].as_str(),
            Some("keep-openai-key")
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "CREATE TRIGGER fail_chatgpt_restore BEFORE INSERT ON app_settings WHEN NEW.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated restore failure'); END".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let unrecoverable = disconnect_subscription_credential(&services, "chatgpt", true)
            .await
            .unwrap_err();
        assert!(unrecoverable.settings_changed);
        assert!(
            unrecoverable
                .error
                .to_string()
                .contains("simulated keyring delete failure")
        );
        assert!(
            unrecoverable
                .error
                .to_string()
                .contains("simulated restore failure")
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn copilot_rate_limited_403_stays_retryable_without_marking_reauth() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let expired_copilot = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "gho_rate_limited".into(),
            access: "old-copilot".into(),
            expires: 1,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets.lock().unwrap().insert(
            (ProviderKind::Llm, "github_copilot".into()),
            expired_copilot.clone(),
        );

        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .set_body_json(json!({"message": "API rate limit exceeded"})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("retry-after", "30")
                    .set_body_json(json!({"message": "You have exceeded a secondary rate limit"})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/v2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "token": "fresh-copilot-token",
                "expires_at": (now_ms() / 1000) + 1800
            })))
            .mount(&server)
            .await;

        for attempt in 0..2 {
            let err = resolve_with_endpoints(
                &services,
                "github_copilot",
                expired_copilot.clone(),
                &endpoints,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("Try again"),
                "attempt {attempt} should stay retryable: {err}"
            );
            let stored = secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "github_copilot".into()))
                .cloned()
                .unwrap();
            assert_eq!(
                is_reauth_required(&stored),
                None,
                "attempt {attempt} must not mark reauth_required"
            );
        }

        let resolved =
            resolve_with_endpoints(&services, "github_copilot", expired_copilot, &endpoints)
                .await
                .unwrap();
        assert_eq!(parse(&resolved).unwrap().access, "fresh-copilot-token");

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn commit_reports_dirty_settings_when_keyring_write_and_rollback_fail_and_recovers() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let fail_secret_writes = Arc::new(AtomicBool::new(true));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                let fail_secret_writes = fail_secret_writes.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    let fail_secret_writes = fail_secret_writes.clone();
                    Box::pin(async move {
                        if fail_secret_writes.load(Ordering::SeqCst) {
                            return Err(failure("simulated keyring write failure"));
                        }
                        let mut map = secrets.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let legacy_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "legacy-refresh".into(),
            access: "legacy-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let replacement_cred = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "new-refresh".into(),
            access: "new-access".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct_new".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let legacy_doc = json!({
            "ai": {
                "llm": {
                    "chatgpt": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": legacy_cred
                    }
                }
            }
        });
        runtime
            .submit(move |runtime_services| async move {
                runtime_services
                    .executor
                    .execute_transaction(vec![TransactionStatement {
                        sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                        params: vec![
                            json!("legacy_settings_document"),
                            json!(legacy_doc.to_string()),
                        ],
                        expected_rows_affected: Some(1),
                    }])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let clean_err = commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(
                replacement_cred.clone(),
                "https://api.openai.com/v1".into(),
            ),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(!clean_err.settings_dirty);
        assert!(!clean_err.pending.settings_dirty());
        assert_eq!(
            stored_credential(&services, "chatgpt")
                .await
                .map(StoredCredential::into_credential)
                .map(|c| c.access),
            Some("legacy-access".into()),
            "successful rollback must not shadow legacy_settings_document"
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "CREATE TRIGGER fail_chatgpt_rollback BEFORE DELETE ON app_settings WHEN OLD.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated rollback failure'); END".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let dirty_err = commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(
                replacement_cred.clone(),
                "https://api.openai.com/v1".into(),
            ),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(dirty_err.settings_dirty);
        assert!(dirty_err.pending.settings_dirty());
        let msg = dirty_err.error.to_string();
        assert!(msg.contains("simulated keyring write failure"), "{msg}");
        assert!(msg.contains("simulated rollback failure"), "{msg}");
        assert_eq!(
            stored_credential(&services, "chatgpt").await,
            None,
            "unrolled-back dedicated row shadows legacy_settings_document until repaired"
        );

        let still_dirty =
            rollback_dirty_subscription_settings(&services, "chatgpt", dirty_err.pending)
                .await
                .unwrap_err();
        assert!(still_dirty.settings_dirty);
        assert!(still_dirty.pending.settings_dirty());
        assert!(
            still_dirty
                .error
                .to_string()
                .contains("simulated rollback failure")
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "DROP TRIGGER IF EXISTS fail_chatgpt_rollback".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        rollback_dirty_subscription_settings(&services, "chatgpt", still_dirty.pending)
            .await
            .unwrap();
        assert_eq!(
            stored_credential(&services, "chatgpt")
                .await
                .map(StoredCredential::into_credential)
                .map(|c| c.access),
            Some("legacy-access".into()),
            "repair rollback must delete the shadowing row and restore legacy credential access"
        );

        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "CREATE TRIGGER fail_chatgpt_rollback BEFORE DELETE ON app_settings WHEN OLD.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated rollback failure'); END".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let dirty_again = commit_subscription_credential(
            &services,
            "chatgpt",
            PendingSubscriptionSave::new(
                replacement_cred.clone(),
                "https://api.openai.com/v1".into(),
            ),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(dirty_again.settings_dirty);
        runtime
            .submit(|runtime_services| async move {
                runtime_services
                    .executor
                    .execute(
                        "DROP TRIGGER IF EXISTS fail_chatgpt_rollback".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let retried_clean = commit_subscription_credential(
            &services,
            "chatgpt",
            dirty_again.pending,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            !retried_clean.settings_dirty,
            "retrying commit after DB recovers must roll back to the original absent row"
        );
        assert_eq!(
            stored_credential(&services, "chatgpt")
                .await
                .map(StoredCredential::into_credential)
                .map(|c| c.access),
            Some("legacy-access".into())
        );

        fail_secret_writes.store(false, Ordering::SeqCst);
        commit_subscription_credential(
            &services,
            "chatgpt",
            retried_clean.pending,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            stored_credential(&services, "chatgpt")
                .await
                .map(StoredCredential::into_credential)
                .map(|c| c.access),
            Some("new-access".into())
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refresh_cancelled_mid_request_still_saves_the_rotated_credential() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        secrets.lock().unwrap().insert((kind, provider), value);
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let expired = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "refresh-1".into(),
            access: "access-1".into(),
            expires: 1,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "claude".into()), expired.clone());
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(500))
                    .set_body_json(json!({
                        "access_token": "access-2",
                        "refresh_token": "refresh-2",
                        "expires_in": 28800
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cancellation = CancellationToken::new();
        let refresh = resolve_with_endpoints(&services, "claude", expired, &endpoints);
        let cancel_once_sent = async {
            while server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancellation.cancel();
        };
        tokio::select! {
            _ = refresh => panic!("refresh finished before the caller was cancelled"),
            _ = async { cancel_once_sent.await; cancellation.cancelled().await } => {}
        }

        let mut stored = None;
        for _ in 0..100 {
            stored = secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, "claude".into()))
                .and_then(|raw| parse(raw));
            if stored.as_ref().is_some_and(|c| c.refresh == "refresh-2") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let stored = stored.unwrap();
        assert_eq!(stored.refresh, "refresh-2");
        assert_eq!(stored.access, "access-2");

        runtime.shutdown().await.unwrap();
    }

    fn memory_services(
        runtime: &desktop_runtime::RuntimeHandle,
        secrets: &Arc<Mutex<HashMap<(ProviderKind, String), String>>>,
    ) -> ProviderServices {
        ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        secrets.lock().unwrap().insert((kind, provider), value);
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        }
    }

    fn expired_credential() -> String {
        serialize(&Credential {
            kind: "oauth".into(),
            refresh: "refresh-1".into(),
            access: "access-1".into(),
            expires: 1,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn refresh_in_flight_at_quit_still_saves_the_rotated_credential() {
        let rotated = json!({
            "access_token": "access-2",
            "refresh_token": "refresh-2",
            "expires_in": 28800
        })
        .to_string();
        let (claude_url, claude_arrived, claude_release, claude_server) =
            serve_one_gated_response("200 OK", rotated.clone()).await;
        let (chatgpt_url, chatgpt_arrived, chatgpt_release, chatgpt_server) =
            serve_one_gated_response("200 OK", rotated).await;
        let endpoints = OAuthEndpoints {
            claude_token_url: claude_url,
            chatgpt_token_url: chatgpt_url,
            strict_verification_hosts: false,
            ..OAuthEndpoints::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> = Default::default();
        let services = memory_services(&runtime, &secrets);
        let expired = expired_credential();
        let legacy_row = json!({ "type": "llm", "api_key": expired }).to_string();
        runtime
            .submit(move |runtime_services| async move {
                runtime_services
                    .executor
                    .execute_transaction(vec![TransactionStatement {
                        sql: "INSERT INTO app_settings (id,value_json,updated_at) VALUES ('ai_provider:llm:claude',?1,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                        params: vec![json!(legacy_row)],
                        expected_rows_affected: Some(1),
                    }])
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "chatgpt".into()), expired.clone());

        let meeting_ai = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        meeting_ai.spawn({
            let (services, expired, endpoints) =
                (services.clone(), expired.clone(), endpoints.clone());
            async move { resolve_with_endpoints(&services, "claude", expired, &endpoints).await }
        });
        let _discovery = runtime
            .abandonable_service(move |runtime_services| async move {
                resolve_in_service(&services, &runtime_services, "chatgpt", expired, &endpoints)
                    .await
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            claude_arrived.notified().await;
            chatgpt_arrived.notified().await;
        })
        .await
        .expect("the token requests never arrived");
        meeting_ai.shutdown_background();
        let quit = runtime.shutdown();
        tokio::pin!(quit);
        assert!(futures::poll!(&mut quit).is_pending());
        claude_release.notify_one();
        chatgpt_release.notify_one();
        quit.await.unwrap();
        claude_server.await.unwrap();
        chatgpt_server.await.unwrap();

        for provider in ["claude", "chatgpt"] {
            let stored = secrets
                .lock()
                .unwrap()
                .get(&(ProviderKind::Llm, provider.into()))
                .and_then(|raw| parse(raw))
                .unwrap();
            assert_eq!(stored.refresh, "refresh-2", "{provider}");
            assert_eq!(stored.access, "access-2", "{provider}");
        }
    }

    #[tokio::test]
    async fn refreshes_from_every_busy_service_slot_do_not_wait_for_another_slot() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> = Default::default();
        let services = memory_services(&runtime, &secrets);
        let expired = expired_credential();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "claude".into()), expired.clone());
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "access-2",
                "refresh_token": "refresh-2",
                "expires_in": 28800
            })))
            .mount(&server)
            .await;

        let every_slot_busy = Arc::new(tokio::sync::Barrier::new(4));
        let replies = (0..4)
            .map(|_| {
                let (services, endpoints, expired, every_slot_busy) = (
                    services.clone(),
                    endpoints.clone(),
                    expired.clone(),
                    every_slot_busy.clone(),
                );
                runtime
                    .service(move |runtime_services| async move {
                        every_slot_busy.wait().await;
                        resolve_in_service(
                            &services,
                            &runtime_services,
                            "claude",
                            expired,
                            &endpoints,
                        )
                        .await
                    })
                    .unwrap()
                    .receive()
            })
            .collect::<Vec<_>>();
        let resolved =
            tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(replies))
                .await
                .expect("refreshes waited for a service slot their own jobs hold");
        for credential in resolved {
            assert_eq!(parse(&credential.unwrap()).unwrap().access, "access-2");
        }

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refresh_rejected_with_a_nested_error_body_reports_the_provider_reason() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider| {
                    let secrets = secrets.clone();
                    Box::pin(
                        async move { Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let secrets = secrets.clone();
                Arc::new(move |kind, provider, value| {
                    let secrets = secrets.clone();
                    Box::pin(async move {
                        secrets.lock().unwrap().insert((kind, provider), value);
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let expired = serialize(&Credential {
            kind: "oauth".into(),
            refresh: "refresh-1".into(),
            access: "access-1".into(),
            expires: 1,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert((ProviderKind::Llm, "claude".into()), expired.clone());
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "Invalid request format"
                },
                "request_id": "req_test"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let error = resolve_with_endpoints(&services, "claude", expired, &endpoints)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("(Invalid request format)"),
            "{error}"
        );
        let stored = secrets
            .lock()
            .unwrap()
            .get(&(ProviderKind::Llm, "claude".into()))
            .cloned()
            .unwrap();
        assert_eq!(
            is_reauth_required(&stored).as_deref(),
            Some("Invalid request format")
        );

        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn refused_refresh_reports_only_its_oauth_code_and_status_to_sentry() {
        use reqwest::StatusCode;

        let _consent = crate::telemetry::consent_test_guard();
        for (provider, status, body, expected) in [
            (
                "claude",
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_grant", "error_description": "Refresh token not found or invalid"}),
                "invalid_grant",
            ),
            (
                "claude",
                StatusCode::BAD_REQUEST,
                json!({"error": {"code": "private_code_123", "message": "private message"}}),
                "other",
            ),
            (
                "chatgpt",
                StatusCode::UNAUTHORIZED,
                json!({"code": "refresh_token_reused"}),
                "refresh_token_reused",
            ),
        ] {
            crate::telemetry::set_crash_reporting_enabled(true);
            let reports = crate::telemetry::capture_sanitized(|| {
                let reason = report_refresh_refusal(provider, status, &Default::default(), &body);
                assert!(reason.is_some());
            });
            crate::telemetry::set_crash_reporting_enabled(false);

            assert_eq!(reports.len(), 1);
            let tag = |key: &str| reports[0].tags.get(key).map(String::as_str);
            assert_eq!(tag("anarlog.operation"), Some("subscription_refresh"));
            assert_eq!(tag("error.code"), Some(expected));
            assert_eq!(tag("http.response.status_code"), Some(status.as_str()));
            let sent = serde_json::to_string(&reports[0]).unwrap();
            assert!(!sent.contains("Refresh token not found"), "{sent}");
            assert!(!sent.contains("private_code_123"), "{sent}");
            assert!(!sent.contains("private message"), "{sent}");
        }
    }

    struct PlanFixture {
        server: MockServer,
        endpoints: OAuthEndpoints,
        runtime: desktop_runtime::RuntimeHandle,
        secrets: Arc<Mutex<HashMap<(ProviderKind, String), String>>>,
        services: ProviderServices,
        _directory: tempfile::TempDir,
    }

    impl PlanFixture {
        async fn new() -> Self {
            let server = MockServer::start().await;
            let endpoints = mock_endpoints(&server);
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: directory.path().join("library.sqlite"),
                })
                .unwrap();
            ready.receive().await.unwrap();
            let secrets = Arc::new(Mutex::new(HashMap::new()));
            let services = memory_services(&runtime, &secrets);
            let fixture = Self {
                server,
                endpoints,
                runtime,
                secrets,
                services,
                _directory: directory,
            };
            chatgpt_plan::test_support::mount_openid(&fixture.server).await;
            fixture
        }

        fn id_token(&self, claims: Value) -> String {
            chatgpt_plan::test_support::id_token(claims)
        }

        fn claims(&self, nonce: &str) -> Value {
            json!({
                "iss": self.server.uri(),
                "aud": "oaiapp_test",
                "exp": now_ms() / 1000 + 600,
                "sub": "user-sub",
                "email": "person@example.com",
                "nonce": nonce,
            })
        }

        async fn mount_token(&self, id_token: &str, scope: &str) {
            self.mount_token_for("oaiapp_test", id_token, scope).await;
        }

        async fn mount_token_for(&self, client_id: &str, id_token: &str, scope: &str) {
            self.server.reset().await;
            chatgpt_plan::test_support::mount_openid(&self.server).await;
            Mock::given(method("POST"))
                .and(path("/api/accounts/oauth/token"))
                .and(body_string_contains("grant_type=authorization_code"))
                .and(body_string_contains(format!("client_id={client_id}")))
                .and(body_string_contains(
                    "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "plan-access",
                    "refresh_token": "plan-refresh",
                    "id_token": id_token,
                    "scope": scope,
                    "expires_in": 3600
                })))
                .mount(&self.server)
                .await;
        }

        async fn connect(&self, session: &CodeConnectSession) -> Result<Credential> {
            let port = session
                .plan
                .as_ref()
                .unwrap()
                .redirect_uri
                .split(':')
                .nth(2)
                .unwrap()
                .split('/')
                .next()
                .unwrap()
                .to_owned();
            let callback = format!(
                "http://127.0.0.1:{port}/auth/callback?code=plan-code&state={}&client_id=oaiapp_test",
                session.state
            );
            complete_chatgpt_plan_connect(&self.services, session, &callback, &self.endpoints).await
        }

        fn registration(&self) -> chatgpt_plan::Registration {
            serde_json::from_str(
                self.secrets
                    .lock()
                    .unwrap()
                    .get(&(ProviderKind::Llm, chatgpt_plan::REGISTRATION_SLOT.into()))
                    .unwrap(),
            )
            .unwrap()
        }
    }

    #[tokio::test]
    async fn chatgpt_plan_sign_in_keeps_issued_client_and_rejects_unverified_results() {
        let fixture = PlanFixture::new().await;
        let registration = chatgpt_plan::registration(&fixture.services).await.unwrap();
        assert!(registration.host_id.starts_with("urn:uuid:"));
        let session = chatgpt_plan::start(&registration, None, 4321);
        assert!(session.url.contains("client_id=dynamic_agent_client"));
        assert!(session.url.contains("agent_name_hint=Anarlog"));
        assert!(session.url.contains("chatgpt.tokens.use.direct"));
        let nonce = session.plan.as_ref().unwrap().nonce.clone();

        let mut tampered = fixture.id_token(fixture.claims(&nonce));
        tampered.replace_range(tampered.len() - 4.., "AAAA");
        let wrong_nonce = fixture.id_token(fixture.claims("other-nonce"));
        let full = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
        for (id_token, scope) in [
            (tampered.as_str(), full),
            (wrong_nonce.as_str(), full),
            (
                &fixture.id_token(fixture.claims(&nonce)) as &str,
                "openid profile email offline_access",
            ),
        ] {
            fixture.mount_token(id_token, scope).await;
            assert!(fixture.connect(&session).await.is_err());
        }

        fixture
            .mount_token(&fixture.id_token(fixture.claims(&nonce)), full)
            .await;
        let credential = fixture.connect(&session).await.unwrap();
        assert_eq!(credential.client_id.as_deref(), Some("oaiapp_test"));
        assert_eq!(credential.account_id.as_deref(), Some("user-sub"));
        assert!(chatgpt_plan::is_plan_credential(&credential));
        let saved = fixture.registration();
        assert_eq!(saved.host_id, registration.host_id);
        let account = saved.account("oaiapp_test").unwrap();
        assert_eq!(account.subject, "user-sub");
        assert_eq!(account.email.as_deref(), Some("person@example.com"));

        let returning = chatgpt_plan::start(&saved, Some(account), 5432);
        assert!(returning.url.contains("client_id=oaiapp_test"));
        assert!(returning.url.contains("id_token_hint="));
        assert!(!returning.url.contains("agent_name_hint"));

        fixture.runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chatgpt_plan_refresh_and_sign_out_use_the_issued_client() {
        let fixture = PlanFixture::new().await;
        let registration = chatgpt_plan::Registration {
            host_id: "urn:uuid:00000000-0000-4000-8000-000000000000".into(),
            accounts: vec![chatgpt_plan::Account {
                client_id: "oaiapp_test".into(),
                subject: "user-sub".into(),
                email: Some("person@example.com".into()),
                id_token: Some("old-id-token".into()),
            }],
        };
        fixture.secrets.lock().unwrap().insert(
            (ProviderKind::Llm, chatgpt_plan::REGISTRATION_SLOT.into()),
            serde_json::to_string(&registration).unwrap(),
        );
        let expired = Credential {
            kind: "oauth".into(),
            refresh: "plan-refresh-1".into(),
            access: "plan-access-1".into(),
            expires: 1,
            account_id: Some("user-sub".into()),
            reauth_required: None,
            client_id: Some("oaiapp_test".into()),
        };
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("client_id=oaiapp_test"))
            .and(body_string_contains("refresh_token=plan-refresh-1"))
            .and(body_string_contains(
                "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "plan-access-2",
                "refresh_token": "plan-refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&fixture.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&fixture.server)
            .await;
        fixture.secrets.lock().unwrap().insert(
            (ProviderKind::Llm, "chatgpt".into()),
            serialize(&expired).unwrap(),
        );
        let resolved = resolve_with_endpoints(
            &fixture.services,
            "chatgpt",
            serialize(&expired).unwrap(),
            &fixture.endpoints,
        )
        .await
        .unwrap();
        let refreshed = parse(&resolved).unwrap();
        assert_eq!(refreshed.access, "plan-access-2");
        assert_eq!(refreshed.refresh, "plan-refresh-2");
        assert_eq!(refreshed.client_id.as_deref(), Some("oaiapp_test"));

        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .and(body_string_contains("token=plan-refresh-2"))
            .and(body_string_contains("token_type_hint=refresh_token"))
            .and(body_string_contains("client_id=oaiapp_test"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&fixture.server)
            .await;
        let mut locked = fixture.services.clone();
        locked.secret_write =
            Arc::new(|_, _, _| Box::pin(async { Err(failure("The keychain is locked.")) }));
        let (kept_connected, _) =
            disconnect_chatgpt_credential(&locked, false, &fixture.endpoints).await;
        assert!(kept_connected.is_err());
        assert_eq!(fixture.active().refresh, "plan-refresh-2");
        let (disconnected, revoked) =
            disconnect_chatgpt_credential(&fixture.services, false, &fixture.endpoints).await;
        assert!(disconnected.is_ok());
        assert!(revoked);
        assert_eq!(
            fixture.secrets.lock().unwrap()[&(ProviderKind::Llm, "chatgpt".into())],
            ""
        );
        let kept = fixture.registration();
        assert_eq!(kept.host_id, registration.host_id);
        let account = kept.account("oaiapp_test").unwrap();
        assert_eq!(account.subject, "user-sub");
        assert_eq!(account.id_token, None);

        fixture.runtime.shutdown().await.unwrap();
    }

    fn plan_credential(client_id: &str, subject: &str, refresh: &str) -> Credential {
        Credential {
            kind: "oauth".into(),
            refresh: refresh.into(),
            access: format!("{refresh}-access"),
            expires: u64::MAX,
            account_id: Some(subject.into()),
            reauth_required: None,
            client_id: Some(client_id.into()),
        }
    }

    impl PlanFixture {
        fn seed(&self, accounts: Vec<chatgpt_plan::Account>, active: &Credential) {
            let mut secrets = self.secrets.lock().unwrap();
            secrets.insert(
                (ProviderKind::Llm, chatgpt_plan::REGISTRATION_SLOT.into()),
                serde_json::to_string(&chatgpt_plan::Registration {
                    host_id: "urn:uuid:00000000-0000-4000-8000-000000000001".into(),
                    accounts,
                })
                .unwrap(),
            );
            secrets.insert(
                (ProviderKind::Llm, "chatgpt".into()),
                serialize(active).unwrap(),
            );
        }

        fn active(&self) -> Credential {
            parse(
                self.secrets
                    .lock()
                    .unwrap()
                    .get(&(ProviderKind::Llm, "chatgpt".into()))
                    .unwrap(),
            )
            .unwrap()
        }

        async fn mount_revoke(&self, status: u16) {
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&self.server)
                .await;
        }

        async fn revocations(&self) -> Vec<(String, String)> {
            self.server
                .received_requests()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|request| request.url.path() == "/oauth/revoke")
                .map(|request| {
                    let body = String::from_utf8_lossy(&request.body).into_owned();
                    let field = |name: &str| {
                        body.split('&')
                            .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                            .unwrap_or_default()
                            .to_owned()
                    };
                    (field("token"), field("client_id"))
                })
                .collect()
        }

        async fn complete_picked(&self, session: &CodeConnectSession) -> Result<Credential> {
            let callback = format!(
                "http://127.0.0.1:4321/auth/callback?code=plan-code&state={}",
                session.state
            );
            complete_chatgpt_plan_connect(&self.services, session, &callback, &self.endpoints).await
        }

        async fn save(
            &self,
            services: &ProviderServices,
            credential: &Credential,
            cancel: &CancellationToken,
        ) -> std::result::Result<Option<String>, SaveCredentialError> {
            commit_chatgpt_credential(
                services,
                PendingSubscriptionSave::new(
                    serialize(credential).unwrap(),
                    chatgpt_plan::API_BASE_URL.into(),
                ),
                cancel,
                &self.endpoints,
            )
            .await
        }
    }

    fn first_account() -> chatgpt_plan::Account {
        chatgpt_plan::Account {
            client_id: "oaiapp_first".into(),
            subject: "first-sub".into(),
            email: Some("first@example.com".into()),
            id_token: Some("first-id-token".into()),
        }
    }

    const FULL_PLAN_SCOPE: &str =
        "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

    #[tokio::test]
    async fn chatgpt_plan_switches_accounts_and_signs_out_the_previous_one_only_after_saving() {
        let fixture = PlanFixture::new().await;
        let first = first_account();
        fixture.seed(
            vec![first.clone()],
            &plan_credential("oaiapp_first", "first-sub", "first-refresh"),
        );

        let registration = chatgpt_plan::registration(&fixture.services).await.unwrap();
        let picked = chatgpt_plan::start(&registration, registration.account("oaiapp_first"), 4321);
        assert!(picked.url.contains("client_id=oaiapp_first"));
        assert!(picked.url.contains("id_token_hint=first-id-token"));
        let mut wrong_account = fixture.claims(&picked.plan.as_ref().unwrap().nonce);
        wrong_account["aud"] = json!("oaiapp_first");
        wrong_account["sub"] = json!("second-sub");
        fixture
            .mount_token_for(
                "oaiapp_first",
                &fixture.id_token(wrong_account),
                FULL_PLAN_SCOPE,
            )
            .await;
        fixture.mount_revoke(200).await;
        let refused = fixture
            .complete_picked(&picked)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("different ChatGPT account"), "{refused}");
        assert!(
            refused.contains("current ChatGPT connection is unchanged"),
            "{refused}"
        );
        assert!(fixture.revocations().await.is_empty());
        assert_eq!(fixture.registration().accounts, vec![first.clone()]);

        let added = chatgpt_plan::start(&fixture.registration(), None, 4321);
        assert!(added.url.contains("client_id=dynamic_agent_client"));
        let mut second = fixture.claims(&added.plan.as_ref().unwrap().nonce);
        second["sub"] = json!("second-sub");
        second["email"] = json!("second@example.com");
        fixture
            .mount_token(&fixture.id_token(second), FULL_PLAN_SCOPE)
            .await;
        fixture.mount_revoke(200).await;
        let credential = fixture.connect(&added).await.unwrap();
        assert_eq!(credential.client_id.as_deref(), Some("oaiapp_test"));
        assert!(fixture.revocations().await.is_empty());

        let mut locked = fixture.services.clone();
        locked.secret_write =
            Arc::new(|_, _, _| Box::pin(async { Err(failure("The keychain is locked.")) }));
        assert!(
            fixture
                .save(&locked, &credential, &CancellationToken::new())
                .await
                .is_err()
        );
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            fixture
                .save(&fixture.services, &credential, &cancelled)
                .await
                .is_err()
        );
        assert!(fixture.revocations().await.is_empty());
        assert_eq!(fixture.active().refresh, "first-refresh");

        assert_eq!(
            fixture
                .save(&fixture.services, &credential, &CancellationToken::new())
                .await
                .unwrap(),
            None
        );
        assert_eq!(fixture.active().client_id.as_deref(), Some("oaiapp_test"));
        assert_eq!(
            fixture.revocations().await,
            [("first-refresh".to_owned(), "oaiapp_first".to_owned())]
        );
        let saved = fixture.registration();
        assert_eq!(saved.account("oaiapp_first"), Some(&first));
        assert_eq!(
            saved.account("oaiapp_test").unwrap().label(),
            "second@example.com"
        );

        let again = chatgpt_plan::start(&saved, saved.account("oaiapp_test"), 4321);
        let mut same = fixture.claims(&again.plan.as_ref().unwrap().nonce);
        same["sub"] = json!("second-sub");
        fixture
            .mount_token(&fixture.id_token(same), FULL_PLAN_SCOPE)
            .await;
        fixture.mount_revoke(200).await;
        let reconnected = fixture.complete_picked(&again).await.unwrap();
        assert_eq!(
            fixture
                .save(&fixture.services, &reconnected, &CancellationToken::new())
                .await
                .unwrap(),
            None
        );
        assert!(fixture.revocations().await.is_empty());

        let back = chatgpt_plan::start(&saved, saved.account("oaiapp_first"), 4321);
        assert!(back.url.contains("login_hint=first%40example.com"));
        assert!(!back.url.contains("agent_name_hint"));
        let mut first_again = fixture.claims(&back.plan.as_ref().unwrap().nonce);
        first_again["aud"] = json!("oaiapp_first");
        first_again["sub"] = json!("first-sub");
        fixture
            .mount_token_for(
                "oaiapp_first",
                &fixture.id_token(first_again),
                FULL_PLAN_SCOPE,
            )
            .await;
        fixture.mount_revoke(400).await;
        let switched_back = fixture.complete_picked(&back).await.unwrap();
        assert!(fixture.revocations().await.is_empty());
        let notice = fixture
            .save(&fixture.services, &switched_back, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert!(notice.contains("previous ChatGPT account"), "{notice}");
        assert_eq!(
            fixture.revocations().await,
            [("plan-refresh".to_owned(), "oaiapp_test".to_owned())]
        );
        assert_eq!(fixture.active().client_id.as_deref(), Some("oaiapp_first"));
        assert_eq!(fixture.registration().accounts.len(), 2);

        let other_workspace = chatgpt_plan::start(&fixture.registration(), None, 4321);
        let mut same_person = fixture.claims(&other_workspace.plan.as_ref().unwrap().nonce);
        same_person["sub"] = json!("first-sub");
        fixture
            .mount_token(&fixture.id_token(same_person), FULL_PLAN_SCOPE)
            .await;
        fixture.mount_revoke(400).await;
        let workspace = fixture.connect(&other_workspace).await.unwrap();
        let notice = fixture
            .save(&fixture.services, &workspace, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert!(notice.contains("didn't confirm"), "{notice}");
        assert!(!notice.contains("remove Anarlog"), "{notice}");

        let mut unreadable = fixture.services.clone();
        unreadable.secret = {
            let secrets = fixture.secrets.clone();
            Arc::new(move |kind, provider| {
                let secrets = secrets.clone();
                Box::pin(async move {
                    if provider == "chatgpt" {
                        return Err(failure("The keychain is locked."));
                    }
                    Ok(secrets.lock().unwrap().get(&(kind, provider)).cloned())
                })
            })
        };
        let notice = fixture
            .save(&unreadable, &switched_back, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert!(notice.contains("couldn't check"), "{notice}");
        assert!(!notice.contains("remove Anarlog"), "{notice}");

        let mut unknown = plan_credential("oaiapp_first", "first-sub", "first-refresh");
        unknown.account_id = None;
        fixture.seed(fixture.registration().accounts, &unknown);
        fixture.mount_revoke(400).await;
        let notice = fixture
            .save(&fixture.services, &workspace, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert!(notice.contains("didn't confirm"), "{notice}");
        assert!(!notice.contains("remove Anarlog"), "{notice}");

        fixture.runtime.shutdown().await.unwrap();
    }

    #[test]
    fn chatgpt_plan_inference_uses_only_the_openai_api_outside_tests() {
        for saved in [
            "",
            "not a url",
            "https://chatgpt.com/backend-api/codex",
            "https://gateway.example.com/v1",
            "https://api.openai.com.example.com/v1",
            "http://127.0.0.1:8080/v1",
            "https://api.openai.com/v1/",
        ] {
            assert_eq!(
                chatgpt_plan::pinned_inference_base(saved, false),
                chatgpt_plan::API_BASE_URL,
                "{saved}"
            );
        }
        assert_eq!(
            chatgpt_plan::pinned_inference_base("http://127.0.0.1:8080/v1/", true),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            chatgpt_plan::pinned_inference_base("https://gateway.example.com/v1", true),
            chatgpt_plan::API_BASE_URL
        );
    }

    #[test]
    fn chatgpt_plan_auth_failures_ask_to_reconnect() {
        let invalid_user = json!({"error": {"code": "subscription_sharing_invalid_user"}});
        assert!(asks_to_reconnect(
            &chatgpt_plan::request_error(401, &json!({})).to_string()
        ));
        assert!(asks_to_reconnect(
            &chatgpt_plan::request_error(400, &invalid_user).to_string()
        ));
        let usage = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded"}});
        assert!(!asks_to_reconnect(
            &chatgpt_plan::request_error(429, &usage).to_string()
        ));
        assert!(!asks_to_reconnect(
            &chatgpt_plan::request_error(403, &json!({})).to_string()
        ));
    }

    #[tokio::test]
    async fn chatgpt_plan_registration_updates_wait_for_the_registration_lock_but_not_network() {
        let fixture = PlanFixture::new().await;
        let registration = chatgpt_plan::registration(&fixture.services).await.unwrap();
        let session = chatgpt_plan::start(&registration, None, 4321);
        fixture
            .mount_token(
                &fixture.id_token(fixture.claims(&session.plan.as_ref().unwrap().nonce)),
                FULL_PLAN_SCOPE,
            )
            .await;
        let coord = fixture
            .services
            .subscription_coordinator
            .provider(chatgpt_plan::REGISTRATION_SLOT);
        let held = coord.mutation.lock().await;
        let connecting = tokio::spawn({
            let services = fixture.services.clone();
            let endpoints = fixture.endpoints.clone();
            let callback = format!(
                "http://127.0.0.1:4321/auth/callback?code=plan-code&state={}&client_id=oaiapp_test",
                session.state
            );
            async move {
                complete_chatgpt_plan_connect(&services, &session, &callback, &endpoints).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !fixture
                .server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .any(|request| request.url.path() == "/jwks")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut connecting = connecting;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut connecting)
                .await
                .is_err()
        );
        assert!(fixture.registration().accounts.is_empty());
        drop(held);
        let credential = connecting.await.unwrap().unwrap();
        assert_eq!(credential.client_id.as_deref(), Some("oaiapp_test"));
        assert!(fixture.registration().account("oaiapp_test").is_some());

        fixture.runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chatgpt_plan_cleans_up_an_unwanted_grant_only_apart_from_the_working_connection() {
        let fixture = PlanFixture::new().await;
        fixture.seed(
            vec![first_account()],
            &plan_credential("oaiapp_first", "first-sub", "first-refresh"),
        );
        let declined = "openid profile email offline_access";
        let new_account = |fixture: &PlanFixture, subject: &str| {
            let session = chatgpt_plan::start(&fixture.registration(), None, 4321);
            let mut claims = fixture.claims(&session.plan.as_ref().unwrap().nonce);
            claims["sub"] = json!(subject);
            (session, claims)
        };

        let (session, _) = new_account(&fixture, "second-sub");
        fixture.server.reset().await;
        chatgpt_plan::test_support::mount_openid(&fixture.server).await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&fixture.server)
            .await;
        fixture.mount_revoke(200).await;
        assert!(fixture.connect(&session).await.is_err());
        assert!(fixture.revocations().await.is_empty());

        let (session, claims) = new_account(&fixture, "second-sub");
        fixture
            .mount_token(&fixture.id_token(claims), declined)
            .await;
        fixture.mount_revoke(200).await;
        let error = fixture.connect(&session).await.unwrap_err().to_string();
        assert!(error.contains("wasn't allowed"), "{error}");
        assert!(
            error.contains("signed out of that ChatGPT sign-in"),
            "{error}"
        );
        assert_eq!(
            fixture.revocations().await,
            [("plan-refresh".to_owned(), "oaiapp_test".to_owned())]
        );
        assert_eq!(fixture.active().refresh, "first-refresh");
        assert_eq!(
            fixture
                .registration()
                .account("oaiapp_test")
                .map(|account| (account.subject.clone(), account.id_token.clone())),
            Some(("second-sub".to_owned(), None))
        );

        let (session, claims) = new_account(&fixture, "third-sub");
        fixture
            .mount_token(&fixture.id_token(claims), declined)
            .await;
        fixture.mount_revoke(400).await;
        let error = fixture.connect(&session).await.unwrap_err().to_string();
        assert!(
            error.contains("remove Anarlog in that account's ChatGPT Settings"),
            "{error}"
        );

        let (session, claims) = new_account(&fixture, "third-sub");
        let mut tampered = fixture.id_token(claims);
        tampered.replace_range(tampered.len() - 4.., "AAAA");
        fixture.mount_token(&tampered, FULL_PLAN_SCOPE).await;
        fixture.mount_revoke(400).await;
        let error = fixture.connect(&session).await.unwrap_err().to_string();
        assert!(error.contains("didn't verify"), "{error}");
        assert!(
            error.contains("current ChatGPT connection is unchanged"),
            "{error}"
        );
        assert!(!error.contains("remove Anarlog"), "{error}");
        assert_eq!(fixture.revocations().await.len(), 1);

        let registration = fixture.registration();
        let picked = chatgpt_plan::start(&registration, registration.account("oaiapp_first"), 4321);
        let mut claims = fixture.claims(&picked.plan.as_ref().unwrap().nonce);
        claims["aud"] = json!("oaiapp_first");
        claims["sub"] = json!("first-sub");
        fixture
            .mount_token_for("oaiapp_first", &fixture.id_token(claims), declined)
            .await;
        fixture.mount_revoke(200).await;
        let error = fixture
            .complete_picked(&picked)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("wasn't allowed"), "{error}");
        assert!(
            error.contains("current ChatGPT connection is unchanged"),
            "{error}"
        );
        assert!(fixture.revocations().await.is_empty());
        assert_eq!(fixture.active().refresh, "first-refresh");
        assert_eq!(
            fixture.registration().account("oaiapp_first"),
            Some(&first_account())
        );

        let same_client = plan_credential("oaiapp_first", "first-sub", "unsaved-refresh");
        chatgpt_plan::abandon(&fixture.services, &same_client, &fixture.endpoints).await;
        assert!(fixture.revocations().await.is_empty());
        let separate = plan_credential("oaiapp_test", "second-sub", "unsaved-refresh");
        let outcome = chatgpt_plan::abandon(&fixture.services, &separate, &fixture.endpoints).await;
        assert!(
            outcome.contains("signed out of that ChatGPT sign-in"),
            "{outcome}"
        );
        assert_eq!(
            fixture.revocations().await,
            [("unsaved-refresh".to_owned(), "oaiapp_test".to_owned())]
        );
        assert_eq!(fixture.active().refresh, "first-refresh");

        fixture.runtime.shutdown().await.unwrap();
    }

    #[test]
    fn reconnect_prompt_is_recognized_only_for_subscription_sign_in_failures() {
        assert!(asks_to_reconnect(&reauth_error_message("claude", None)));
        assert!(asks_to_reconnect(&reauth_error_message(
            "chatgpt",
            Some("Refresh token expired")
        )));
        assert!(asks_to_reconnect(
            "Provider returned HTTP 401. Reconnect ChatGPT in Settings → Intelligence."
        ));
        assert!(!asks_to_reconnect(
            "This meeting is too long for the selected model to summarize. Choose a model with a larger context in Settings → Intelligence."
        ));
        assert!(!asks_to_reconnect("Provider returned HTTP 500."));
    }
}
