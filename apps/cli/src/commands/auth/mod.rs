mod storage;

use std::io::{IsTerminal, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anlg_supabase_auth::session::{AppMetadata, Session, SessionUser, UserMetadata};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cli::AuthCommand;
use crate::{Error, Result, output};

use self::storage::{AuthStore, Backend};

const WEB_APP_URL: &str = "https://anarlog.so";
const API_URL: &str = "https://api.anarlog.so";
const MAX_CALLBACK_BYTES: usize = 32 * 1024;

pub async fn run(command: &AuthCommand, json: bool) -> Result<()> {
    let environment = Environment::current();
    let store = AuthStore::new(environment.bundle_id)?;

    match command {
        AuthCommand::Login => login(&store, environment, json).await,
        AuthCommand::Status => status(&store, json),
        AuthCommand::Logout => logout(&store, json),
    }
}

pub(crate) fn current_session() -> Result<Option<Session>> {
    let store = AuthStore::new(Environment::current().bundle_id)?;
    storage::find_session(&store.load()?.data)
}

async fn login(store: &AuthStore, environment: Environment, json: bool) -> Result<()> {
    if anlg_http::is_device_only() {
        return Err(Error::operation("sign in", anlg_http::REFUSED));
    }
    let request = LoginRequest::new();
    let login_url = login_url(environment.scheme, &request)?;
    if json {
        eprintln!("Open this URL in any browser:\n{login_url}\n");
        eprintln!("After signing in, choose Copy URL and paste the callback link below.");
    } else {
        output::emit(&format!(
            "Open this URL in any browser:\n\n{login_url}\n\nAfter signing in, choose Copy URL and paste the callback link below."
        ));
    }

    let callback = read_callback_url()?;
    let code = parse_callback_code(&callback, environment.scheme, &request.state)?;
    let tokens = exchange_code(&code, &request.verifier).await?;
    let session = verify_and_build_session(tokens).await?;
    let user_id = session
        .user
        .as_ref()
        .map(|user| user.id.clone())
        .ok_or_else(|| Error::operation("complete login", "account identity is missing"))?;
    let email = session.user.as_ref().and_then(|user| user.email.clone());
    let storage_key = storage_key(&session.access_token)?;
    let mut data = store.load()?.data;
    data.retain(|key, _| !key.ends_with("-auth-token"));
    data.insert(
        storage_key,
        serde_json::to_string(&session)
            .map_err(|error| Error::operation("serialize login", error.to_string()))?,
    );
    let backend = store.save(&data)?;

    emit_status(
        "auth.login",
        AuthStatus::signed_in(user_id, email, session.expires_at, backend, store),
        json,
    )
}

fn status(store: &AuthStore, json: bool) -> Result<()> {
    let loaded = store.load()?;
    let Some(session) = storage::find_session(&loaded.data)? else {
        return emit_status("auth.status", AuthStatus::signed_out(store), json);
    };
    let user = session
        .user
        .ok_or_else(|| Error::operation("read login", "stored account identity is missing"))?;

    emit_status(
        "auth.status",
        AuthStatus::signed_in(
            user.id,
            user.email,
            session.expires_at,
            loaded.backend,
            store,
        ),
        json,
    )
}

fn logout(store: &AuthStore, json: bool) -> Result<()> {
    store.remove_sessions()?;
    emit_status("auth.logout", AuthStatus::signed_out(store), json)
}

fn emit_status(command: &'static str, status: AuthStatus, json: bool) -> Result<()> {
    if json {
        output::emit(&output::json(command, &status, None)?);
        return Ok(());
    }

    if !status.signed_in {
        output::emit("Not signed in.");
        return Ok(());
    }

    let identity = status.email.as_deref().unwrap_or_else(|| {
        status
            .user_id
            .as_deref()
            .expect("signed-in status has an identity")
    });
    if status.expired {
        output::emit(&format!(
            "Signed in as {identity}. The access token has expired; open Anarlog or run the login command again to refresh it."
        ));
    } else {
        output::emit(&format!("Signed in as {identity}."));
    }
    Ok(())
}

struct LoginRequest {
    state: String,
    verifier: String,
    challenge: String,
}

impl LoginRequest {
    fn new() -> Self {
        let mut entropy = [0u8; 48];
        for chunk in entropy.chunks_mut(16) {
            chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        }
        let verifier = URL_SAFE_NO_PAD.encode(Sha256::digest(entropy));
        Self {
            state: uuid::Uuid::new_v4().to_string(),
            challenge: URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            verifier,
        }
    }
}

fn login_url(scheme: &str, request: &LoginRequest) -> Result<Url> {
    let mut url = Url::parse(WEB_APP_URL)
        .map_err(|error| Error::operation("build login URL", error.to_string()))?;
    url.set_path("/auth");
    url.query_pairs_mut()
        .append_pair("flow", "desktop")
        .append_pair("scheme", scheme)
        .append_pair("desktop_state", &request.state)
        .append_pair("code_challenge", &request.challenge);
    Ok(url)
}

fn read_callback_url() -> Result<String> {
    let input = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("Callback URL (input hidden): ")
            .map_err(|error| Error::operation("read callback URL", error.to_string()))?
    } else {
        let mut input = String::new();
        std::io::stdin()
            .lock()
            .take((MAX_CALLBACK_BYTES + 1) as u64)
            .read_to_string(&mut input)
            .map_err(|error| Error::operation("read callback URL", error.to_string()))?;
        input
    };
    let input = input.trim();
    if input.is_empty() || input.len() > MAX_CALLBACK_BYTES {
        return Err(Error::operation(
            "read callback URL",
            "callback URL is missing or too large",
        ));
    }
    Ok(input.to_string())
}

fn parse_callback_code(value: &str, expected_scheme: &str, expected_state: &str) -> Result<String> {
    let url = Url::parse(value)
        .map_err(|_| Error::operation("read callback URL", "callback URL is invalid"))?;
    if url.scheme() != expected_scheme
        || url.host_str() != Some("auth")
        || url.path() != "/callback"
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(Error::operation(
            "read callback URL",
            format!("expected {expected_scheme}://auth/callback"),
        ));
    }

    let mut code = None;
    let mut state = None;
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Err(Error::operation(
                "read callback URL",
                "callback URL contains duplicate parameters",
            ));
        }
    }

    if state.as_deref() != Some(expected_state) {
        return Err(Error::operation(
            "read callback URL",
            "callback URL belongs to another login attempt",
        ));
    }
    code.filter(|code| !code.is_empty()).ok_or_else(|| {
        Error::operation(
            "read callback URL",
            "callback URL does not contain a sign-in code",
        )
    })
}

#[derive(Deserialize)]
struct SessionTokens {
    access_token: String,
    refresh_token: String,
}

async fn exchange_code(code: &str, verifier: &str) -> Result<SessionTokens> {
    let client = anlg_http::client_builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("anarlog-cli/{}", crate::VERSION))
        .build()
        .map_err(|error| Error::operation("complete login", error.to_string()))?;
    let response = client
        .post(format!("{WEB_APP_URL}/api/desktop-auth/token"))
        .json(&json!({"code": code, "code_verifier": verifier}))
        .send()
        .await
        .map_err(|error| Error::operation("complete login", error.to_string()))?;
    if response.status() == reqwest::StatusCode::BAD_REQUEST {
        return Err(Error::operation(
            "complete login",
            "the sign-in code expired or was already used; run the login command again",
        ));
    }
    if !response.status().is_success() {
        return Err(Error::operation(
            "complete login",
            format!(
                "Anarlog could not redeem the sign-in code (HTTP {})",
                response.status().as_u16()
            ),
        ));
    }
    response
        .json::<SessionTokens>()
        .await
        .ok()
        .filter(|tokens| !tokens.access_token.is_empty() && !tokens.refresh_token.is_empty())
        .ok_or_else(|| Error::operation("complete login", "sign-in response is invalid"))
}

async fn verify_and_build_session(tokens: SessionTokens) -> Result<Session> {
    let claims = decode_token_claims(&tokens.access_token)?;
    let client = anlg_http::client_builder()
        .timeout(Duration::from_secs(15))
        .user_agent(format!("anarlog-cli/{}", crate::VERSION))
        .build()
        .map_err(|error| Error::operation("verify login", error.to_string()))?;
    let response = client
        .get(format!("{API_URL}/v1/cloud-api/settings"))
        .bearer_auth(&tokens.access_token)
        .send()
        .await
        .map_err(|error| Error::operation("verify login", error.to_string()))?;
    if !response.status().is_success() {
        let reason = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            "Anarlog rejected the callback session".to_string()
        } else {
            format!(
                "Anarlog could not verify the callback session (HTTP {})",
                response.status().as_u16()
            )
        };
        return Err(Error::operation("verify login", reason));
    }

    let now = unix_timestamp();
    if claims.exp <= now {
        return Err(Error::operation(
            "verify login",
            "callback session has expired",
        ));
    }
    validate_issuer(&claims.iss)?;

    Ok(Session {
        access_token: tokens.access_token,
        refresh_token: Some(tokens.refresh_token),
        token_type: "bearer".to_string(),
        expires_in: Some(claims.exp - now),
        expires_at: Some(claims.exp),
        user: Some(SessionUser {
            id: claims.sub,
            aud: claims.aud.as_str().map(str::to_string),
            role: claims.role,
            email: claims.email,
            phone: claims.phone,
            email_confirmed_at: None,
            confirmed_at: None,
            recovery_sent_at: None,
            last_sign_in_at: None,
            app_metadata: claims
                .app_metadata
                .and_then(|value| serde_json::from_value::<AppMetadata>(value).ok()),
            user_metadata: claims
                .user_metadata
                .and_then(|value| serde_json::from_value::<UserMetadata>(value).ok()),
            identities: Vec::new(),
            created_at: None,
            updated_at: None,
            is_anonymous: claims.is_anonymous,
            extra: Map::new(),
        }),
        extra: Map::new(),
    })
}

#[derive(Deserialize)]
struct TokenClaims {
    sub: String,
    exp: u64,
    iss: String,
    #[serde(default)]
    aud: Value,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    phone: Option<String>,
    #[serde(default)]
    app_metadata: Option<Value>,
    #[serde(default)]
    user_metadata: Option<Value>,
    #[serde(default)]
    is_anonymous: Option<bool>,
}

fn decode_token_claims(token: &str) -> Result<TokenClaims> {
    let mut parts = token.split('.');
    let _header = parts.next();
    let payload = parts.next();
    let signature = parts.next();
    if payload.is_none() || signature.is_none() || parts.next().is_some() {
        return Err(Error::operation(
            "verify login",
            "callback session is invalid",
        ));
    }
    let payload = URL_SAFE_NO_PAD
        .decode(payload.expect("payload checked above"))
        .map_err(|_| Error::operation("verify login", "callback session is invalid"))?;
    let claims: TokenClaims = serde_json::from_slice(&payload)
        .map_err(|_| Error::operation("verify login", "callback session is invalid"))?;
    if claims.sub.trim().is_empty() {
        return Err(Error::operation(
            "verify login",
            "callback account identity is missing",
        ));
    }
    Ok(claims)
}

fn validate_issuer(issuer: &str) -> Result<Url> {
    let url = Url::parse(issuer)
        .map_err(|_| Error::operation("verify login", "callback issuer is invalid"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.path() != "/auth/v1"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(Error::operation(
            "verify login",
            "callback issuer is invalid",
        ));
    }
    Ok(url)
}

fn storage_key(access_token: &str) -> Result<String> {
    let issuer = validate_issuer(&decode_token_claims(access_token)?.iss)?;
    let project = issuer
        .host_str()
        .and_then(|host| host.split('.').next())
        .filter(|project| !project.is_empty())
        .ok_or_else(|| Error::operation("complete login", "callback issuer is invalid"))?;
    Ok(format!("sb-{project}-auth-token"))
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[derive(Serialize)]
struct AuthStatus {
    signed_in: bool,
    user_id: Option<String>,
    email: Option<String>,
    expires_at: Option<u64>,
    expired: bool,
    storage: Option<&'static str>,
    storage_path: String,
}

impl AuthStatus {
    fn signed_in(
        user_id: String,
        email: Option<String>,
        expires_at: Option<u64>,
        backend: Backend,
        store: &AuthStore,
    ) -> Self {
        Self {
            signed_in: true,
            user_id: Some(user_id),
            email,
            expires_at,
            expired: expires_at.is_none_or(|expires_at| expires_at <= unix_timestamp()),
            storage: Some(backend.as_str()),
            storage_path: store.path().display().to_string(),
        }
    }

    fn signed_out(store: &AuthStore) -> Self {
        Self {
            signed_in: false,
            user_id: None,
            email: None,
            expires_at: None,
            expired: false,
            storage: None,
            storage_path: store.path().display().to_string(),
        }
    }
}

#[derive(Clone, Copy)]
struct Environment {
    scheme: &'static str,
    bundle_id: &'static str,
}

impl Environment {
    fn current() -> Self {
        let executable = std::env::args_os()
            .next()
            .map(std::path::PathBuf::from)
            .and_then(|path| {
                path.file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        Self::for_executable(&executable)
    }

    fn for_executable(executable: &str) -> Self {
        if executable.contains("nightly") {
            return Self {
                scheme: "anarlog-nightly",
                bundle_id: "com.hyprnote.nightly",
            };
        }
        if executable.contains("staging") {
            return Self {
                scheme: "anarlog-staging",
                bundle_id: "com.hyprnote.staging",
            };
        }
        if executable.contains("dev") {
            return Self {
                scheme: "anarlog-dev",
                bundle_id: "com.hyprnote.dev",
            };
        }
        Self {
            scheme: "anarlog",
            bundle_id: "com.hyprnote.stable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(payload: Value) -> String {
        format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        )
    }

    #[test]
    fn each_channel_uses_its_own_login_callback_and_token_store() {
        let environment = Environment::for_executable("anarlog-nightly");
        assert_eq!(environment.scheme, "anarlog-nightly");
        assert_eq!(environment.bundle_id, "com.hyprnote.nightly");
        let request = LoginRequest::new();
        let url = login_url(environment.scheme, &request).unwrap();
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "scheme" && value == "anarlog-nightly")
        );
        assert!(!url.as_str().contains(&request.verifier));
        assert_eq!(
            request.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(request.verifier.as_bytes()))
        );
        assert_eq!(
            Environment::for_executable("anarlog").bundle_id,
            "com.hyprnote.stable"
        );
        let request = LoginRequest {
            state: "login-state".into(),
            verifier: "verifier".into(),
            challenge: "challenge".into(),
        };
        assert_eq!(
            login_url("anarlog", &request).unwrap().as_str(),
            "https://anarlog.so/auth?flow=desktop&scheme=anarlog&desktop_state=login-state&code_challenge=challenge"
        );
    }

    #[test]
    fn parses_desktop_code_callback() {
        assert_eq!(
            parse_callback_code(
                "anarlog://auth/callback?code=one%2Dtime&state=login-state&method=google",
                "anarlog",
                "login-state"
            )
            .unwrap(),
            "one-time"
        );
    }

    #[test]
    fn rejects_wrong_or_incomplete_callback_urls() {
        for callback in [
            "https://auth/callback?code=code&state=login-state",
            "anarlog://auth/callback?code=&state=login-state",
            "anarlog://auth/callback?code=code",
            "anarlog://auth/callback?code=code&state=other-state",
            "anarlog://auth/callback?code=one&code=two&state=login-state",
        ] {
            assert!(
                parse_callback_code(callback, "anarlog", "login-state").is_err(),
                "accepted {callback}"
            );
        }
    }

    #[test]
    fn rejects_a_pasted_token_callback_without_a_code() {
        assert!(
            parse_callback_code(
                "anarlog://auth/callback?access_token=access&refresh_token=refresh&state=login-state",
                "anarlog",
                "login-state"
            )
            .is_err()
        );
    }

    #[test]
    fn derives_desktop_storage_key_from_validated_issuer_shape() {
        let access_token = token(serde_json::json!({
            "sub": "user-1",
            "exp": 4_000_000_000_u64,
            "iss": "https://project-ref.supabase.co/auth/v1"
        }));

        assert_eq!(
            storage_key(&access_token).unwrap(),
            "sb-project-ref-auth-token"
        );
    }

    #[test]
    fn rejects_non_https_or_malformed_issuers() {
        for issuer in [
            "http://project.supabase.co/auth/v1",
            "https://project.supabase.co/other",
            "https://user:secret@project.supabase.co/auth/v1",
            "https://project.supabase.co/auth/v1?key=value",
        ] {
            assert!(validate_issuer(issuer).is_err(), "accepted {issuer}");
        }
    }
}
