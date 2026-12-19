use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use desktop_runtime::{Result, ServiceError};
use rsa::signature::Verifier as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    CodeConnectSession, Credential, OAuthEndpoints, ParsedAuthorization, create_pkce,
    encode_authorize_query, failure, now_ms, oauth_client, oauth_error_message, random_url_token,
    send_json_request, string_field,
};
use crate::meeting::config::{ProviderKind, ProviderServices};

pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub const ISSUER: &str = "https://auth.openai.com";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const API_BASE_URL: &str = "https://api.openai.com/v1";
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
pub const REGISTRATION_SLOT: &str = "chatgpt_registration";

const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const AGENT_NAME: &str = "Anarlog";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const FALLBACK: &str = "Could not connect your ChatGPT plan.";
const REVOKE_ATTEMPTS: u32 = 3;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    #[serde(rename = "hostId")]
    pub host_id: String,
    #[serde(default)]
    pub accounts: Vec<Account>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    #[serde(rename = "clientId")]
    pub client_id: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(rename = "idToken", default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

impl Account {
    pub fn label(&self) -> &str {
        self.email.as_deref().unwrap_or("your ChatGPT account")
    }
}

impl Registration {
    pub fn parse(raw: &str) -> Option<Self> {
        serde_json::from_str::<Self>(raw.trim())
            .ok()
            .filter(|registration| registration.host_id.starts_with("urn:uuid:"))
    }

    fn new_host() -> Self {
        Self {
            host_id: format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            accounts: Vec::new(),
        }
    }

    pub fn labels(&self) -> Vec<(String, String)> {
        self.accounts
            .iter()
            .map(|account| {
                let label = account.label();
                let shared = self
                    .accounts
                    .iter()
                    .filter(|other| other.label() == label)
                    .count()
                    > 1;
                let label = if shared {
                    let tail = account.client_id.chars().rev().take(4).collect::<Vec<_>>();
                    format!("{label} (…{})", tail.into_iter().rev().collect::<String>())
                } else {
                    label.to_owned()
                };
                (account.client_id.clone(), label)
            })
            .collect()
    }

    pub fn account(&self, client_id: &str) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|account| account.client_id == client_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanRequest {
    pub nonce: String,
    pub redirect_uri: String,
    pub client_id: Option<String>,
    pub subject: Option<String>,
}

pub fn is_plan_credential(credential: &Credential) -> bool {
    credential.client_id.is_some()
}

async fn write_registration(
    services: &ProviderServices,
    registration: &Registration,
) -> Result<()> {
    let encoded = serde_json::to_string(registration).map_err(failure)?;
    (services.secret_write)(ProviderKind::Llm, REGISTRATION_SLOT.into(), encoded).await
}

pub async fn registration(services: &ProviderServices) -> Result<Registration> {
    let coord = services
        .subscription_coordinator
        .provider(REGISTRATION_SLOT);
    let _mutation_lock = coord.mutation.lock().await;
    stored_registration(services).await
}

async fn update_registration(
    services: &ProviderServices,
    change: impl FnOnce(&mut Registration),
) -> Result<()> {
    let coord = services
        .subscription_coordinator
        .provider(REGISTRATION_SLOT);
    let _mutation_lock = coord.mutation.lock().await;
    let mut current = stored_registration(services).await?;
    change(&mut current);
    write_registration(services, &current).await
}

async fn stored_registration(services: &ProviderServices) -> Result<Registration> {
    let stored = (services.secret)(ProviderKind::Llm, REGISTRATION_SLOT.into()).await?;
    if let Some(registration) = stored.as_deref().and_then(Registration::parse) {
        return Ok(registration);
    }
    let registration = Registration::new_host();
    write_registration(services, &registration).await?;
    Ok(registration)
}

pub fn start(
    registration: &Registration,
    account: Option<&Account>,
    port: u16,
) -> CodeConnectSession {
    let pkce = create_pkce();
    let state = random_url_token(32);
    let nonce = random_url_token(32);
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
    let mut params = vec![
        (
            "client_id",
            account.map_or(DYNAMIC_CLIENT, |account| account.client_id.as_str()),
        ),
        ("ext_agent_host_id", registration.host_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri.as_str()),
        ("scope", SCOPE),
        ("resource", RESOURCE),
        ("state", state.as_str()),
        ("nonce", nonce.as_str()),
        ("code_challenge_method", "S256"),
        ("code_challenge", pkce.challenge.as_str()),
    ];
    match account {
        None => params.push(("agent_name_hint", AGENT_NAME)),
        Some(account) => {
            if let Some(hint) = account.id_token.as_deref() {
                params.push(("id_token_hint", hint));
            }
            if let Some(email) = account.email.as_deref() {
                params.push(("login_hint", email));
            }
        }
    }
    let url = format!("{AUTHORIZE_URL}?{}", encode_authorize_query(&params));
    CodeConnectSession {
        url,
        verifier: pkce.verifier,
        state,
        expires_at_ms: now_ms().saturating_add(15 * 60_000),
        plan: Some(PlanRequest {
            nonce,
            redirect_uri,
            client_id: account.map(|account| account.client_id.clone()),
            subject: account.map(|account| account.subject.clone()),
        }),
    }
}

pub async fn complete(
    services: &ProviderServices,
    session: &CodeConnectSession,
    parsed: ParsedAuthorization,
    endpoints: &OAuthEndpoints,
) -> Result<Credential> {
    let plan = session
        .plan
        .as_ref()
        .ok_or_else(|| failure("This sign-in expired. Try connecting again."))?;
    let client_id = match (&plan.client_id, parsed.client_id) {
        (Some(saved), Some(returned)) if returned != *saved => {
            return Err(failure(
                "ChatGPT returned a different app registration. Try connecting again.",
            ));
        }
        (Some(saved), _) => saved.clone(),
        (None, Some(issued)) if issued != DYNAMIC_CLIENT => issued,
        (None, _) => {
            return Err(failure(
                "ChatGPT didn't finish registering Anarlog. Try connecting again.",
            ));
        }
    };
    let request = oauth_client()?
        .post(&endpoints.chatgpt_plan_token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", parsed.code.as_str()),
            ("code_verifier", session.verifier.as_str()),
            ("redirect_uri", plan.redirect_uri.as_str()),
            ("resource", RESOURCE),
        ]);
    let (status, body) = send_json_request(request, FALLBACK).await?;
    let (Some(access), true) = (string_field(&body, "access_token"), status.is_success()) else {
        return Err(failure(oauth_error_message(&body, FALLBACK)));
    };
    let Some(refresh) = string_field(&body, "refresh_token") else {
        return Err(failure(
            "ChatGPT didn't grant ongoing access. Try connecting again.",
        ));
    };
    let identity = match string_field(&body, "id_token") {
        Some(id_token) => verify_id_token(id_token, &client_id, &plan.nonce, endpoints)
            .await
            .map(|identity| (identity, id_token)),
        None => Err(failure(
            "ChatGPT didn't confirm your account. Try connecting again.",
        )),
    };
    let (identity, id_token) = match identity {
        Ok(verified) => verified,
        Err(error) => {
            let cleanup = discard(services, &client_id, refresh, None, endpoints).await;
            return Err(failure(format!("{error} {cleanup}")));
        }
    };
    if plan
        .subject
        .as_deref()
        .is_some_and(|subject| subject != identity.subject)
    {
        let cleanup = discard(
            services,
            &client_id,
            refresh,
            Some(&identity.subject),
            endpoints,
        )
        .await;
        return Err(failure(format!(
            "You signed in with a different ChatGPT account than the one you picked, so nothing changed. Choose Use another account to add it. {cleanup}"
        )));
    }
    let granted = string_field(&body, "scope").unwrap_or_default();
    let plan_allowed = granted.split_whitespace().any(|scope| scope == PLAN_SCOPE);
    let saved = update_registration(services, |current| {
        if plan_allowed {
            current
                .accounts
                .retain(|account| account.client_id != client_id);
            current.accounts.push(Account {
                client_id: client_id.clone(),
                subject: identity.subject.clone(),
                email: identity.email.clone(),
                id_token: Some(id_token.to_owned()),
            });
        } else if current.account(&client_id).is_none() {
            current.accounts.push(Account {
                client_id: client_id.clone(),
                subject: identity.subject.clone(),
                email: identity.email.clone(),
                id_token: None,
            });
        }
    })
    .await;
    if let Err(error) = saved {
        let cleanup = discard(
            services,
            &client_id,
            refresh,
            Some(&identity.subject),
            endpoints,
        )
        .await;
        return Err(failure(format!("{error} {cleanup}")));
    }
    if !plan_allowed {
        let cleanup = discard(
            services,
            &client_id,
            refresh,
            Some(&identity.subject),
            endpoints,
        )
        .await;
        return Err(failure(format!(
            "ChatGPT plan use wasn't allowed for Anarlog, so nothing was connected. Connect again and allow Anarlog to use your ChatGPT plan, or add an API key instead. {cleanup}"
        )));
    }
    let expires_in = body["expires_in"].as_u64().unwrap_or(3600);
    Ok(Credential {
        kind: "oauth".into(),
        refresh: refresh.to_owned(),
        access: access.to_owned(),
        expires: now_ms().saturating_add(expires_in.saturating_mul(1000)),
        account_id: Some(identity.subject),
        reauth_required: None,
        client_id: Some(client_id),
    })
}

pub fn refresh_request(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    credential: &Credential,
) -> Option<reqwest::RequestBuilder> {
    let client_id = credential.client_id.as_deref()?;
    Some(
        client
            .post(&endpoints.chatgpt_plan_token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", credential.refresh.as_str()),
                ("resource", RESOURCE),
            ]),
    )
}

struct Identity {
    subject: String,
    email: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Value,
    exp: u64,
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
}

async fn discovery(endpoints: &OAuthEndpoints) -> Result<Value> {
    let request = oauth_client()?
        .get(&endpoints.chatgpt_plan_discovery_url)
        .header("Accept", "application/json");
    let (status, body) = send_json_request(request, FALLBACK).await?;
    if !status.is_success() || body["issuer"] != endpoints.chatgpt_plan_issuer.as_str() {
        return Err(failure(FALLBACK));
    }
    Ok(body)
}

async fn verify_id_token(
    id_token: &str,
    client_id: &str,
    nonce: &str,
    endpoints: &OAuthEndpoints,
) -> Result<Identity> {
    let rejected =
        || failure("ChatGPT's account confirmation didn't verify. Try connecting again.");
    let (signing_input, signature) = id_token.rsplit_once('.').ok_or_else(rejected)?;
    let (header, payload) = signing_input.split_once('.').ok_or_else(rejected)?;
    if payload.contains('.') {
        return Err(rejected());
    }
    let header: Value = URL_SAFE_NO_PAD
        .decode(header)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(rejected)?;
    if header["alg"] != "RS256" {
        return Err(rejected());
    }
    let jwks_uri = discovery(endpoints).await?["jwks_uri"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(rejected)?;
    let (status, jwks) = send_json_request(
        oauth_client()?
            .get(&jwks_uri)
            .header("Accept", "application/json"),
        FALLBACK,
    )
    .await?;
    if !status.is_success() {
        return Err(failure(FALLBACK));
    }
    let keys = jwks["keys"].as_array().ok_or_else(rejected)?;
    let key = match header["kid"].as_str() {
        Some(kid) => keys.iter().find(|key| key["kid"] == kid),
        None if keys.len() == 1 => keys.first(),
        None => None,
    }
    .filter(|key| key["kty"] == "RSA")
    .ok_or_else(rejected)?;
    let component = |name: &str| {
        key[name]
            .as_str()
            .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
            .map(|bytes| rsa::BigUint::from_bytes_be(&bytes))
    };
    let public_key = component("n")
        .zip(component("e"))
        .and_then(|(n, e)| rsa::RsaPublicKey::new(n, e).ok())
        .ok_or_else(rejected)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|bytes| rsa::pkcs1v15::Signature::try_from(bytes.as_slice()).ok())
        .ok_or_else(rejected)?;
    rsa::pkcs1v15::VerifyingKey::<rsa::sha2::Sha256>::new(public_key)
        .verify(signing_input.as_bytes(), &signature)
        .map_err(|_| rejected())?;
    let claims: Claims = URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(rejected)?;
    let audience_matches = match &claims.aud {
        Value::String(aud) => aud == client_id,
        Value::Array(auds) => auds.iter().any(|aud| aud.as_str() == Some(client_id)),
        _ => false,
    };
    if claims.iss != endpoints.chatgpt_plan_issuer
        || !audience_matches
        || claims.exp.saturating_mul(1000) <= now_ms()
        || claims.nonce.as_deref() != Some(nonce)
        || claims.sub.trim().is_empty()
    {
        return Err(rejected());
    }
    Ok(Identity {
        subject: claims.sub,
        email: claims.email.filter(|email| !email.trim().is_empty()),
    })
}

async fn active(services: &ProviderServices) -> Result<Option<Credential>> {
    Ok((services.secret)(ProviderKind::Llm, "chatgpt".into())
        .await?
        .and_then(|raw| super::parse(&raw))
        .filter(is_plan_credential))
}

async fn discard(
    services: &ProviderServices,
    client_id: &str,
    refresh: &str,
    subject: Option<&str>,
    endpoints: &OAuthEndpoints,
) -> &'static str {
    let Some(active) = crate::log_err!(active(services).await) else {
        return "Anarlog couldn't check your current ChatGPT connection, so it didn't sign out of that sign-in.";
    };
    if active
        .as_ref()
        .is_some_and(|active| active.client_id.as_deref() == Some(client_id))
    {
        return "Your current ChatGPT connection is unchanged.";
    }
    let grant = Credential {
        kind: "oauth".into(),
        refresh: refresh.to_owned(),
        access: String::new(),
        expires: 0,
        account_id: None,
        reauth_required: None,
        client_id: Some(client_id.to_owned()),
    };
    if revoke(&grant, endpoints).await {
        return "Anarlog signed out of that ChatGPT sign-in.";
    }
    let separate = match (&active, subject) {
        (None, _) => true,
        (Some(active), Some(subject)) => active.account_id.as_deref() != Some(subject),
        (Some(_), None) => false,
    };
    if separate {
        "ChatGPT didn't confirm Anarlog was signed out of that sign-in. You can remove Anarlog in that account's ChatGPT Settings."
    } else {
        "ChatGPT didn't confirm Anarlog was signed out of that sign-in. Your current ChatGPT connection is unchanged."
    }
}

pub async fn abandon(
    services: &ProviderServices,
    credential: &Credential,
    endpoints: &OAuthEndpoints,
) -> &'static str {
    match credential.client_id.as_deref() {
        Some(client_id) if is_plan_credential(credential) => {
            discard(
                services,
                client_id,
                &credential.refresh,
                credential.account_id.as_deref(),
                endpoints,
            )
            .await
        }
        _ => "",
    }
}

pub async fn replaced(services: &ProviderServices, new: &Credential) -> Result<Option<Credential>> {
    if !is_plan_credential(new) {
        return Ok(None);
    }
    Ok(active(services)
        .await?
        .filter(|previous| previous.client_id != new.client_id))
}

pub async fn sign_out_replaced(previous: &Credential, endpoints: &OAuthEndpoints) -> bool {
    revoke(previous, endpoints).await
}

pub async fn sign_out(
    services: &ProviderServices,
    credential: Option<&Credential>,
    endpoints: &OAuthEndpoints,
) -> bool {
    let Some(credential) = credential.filter(|credential| is_plan_credential(credential)) else {
        return true;
    };
    let revoked = revoke(credential, endpoints).await;
    crate::log_err!(
        update_registration(services, |current| {
            for account in &mut current.accounts {
                if Some(account.client_id.as_str()) == credential.client_id.as_deref() {
                    account.id_token = None;
                }
            }
        })
        .await
    );
    revoked
}

async fn revoke(credential: &Credential, endpoints: &OAuthEndpoints) -> bool {
    let (Some(client_id), false) = (
        credential.client_id.as_deref(),
        credential.refresh.is_empty(),
    ) else {
        return true;
    };
    let Ok(endpoint) = discovery(endpoints).await.and_then(|body| {
        body["revocation_endpoint"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| failure(FALLBACK))
    }) else {
        return false;
    };
    let Ok(client) = oauth_client() else {
        return false;
    };
    for attempt in 0..REVOKE_ATTEMPTS {
        let sent = client
            .post(&endpoint)
            .form(&[
                ("token", credential.refresh.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ])
            .send()
            .await;
        match sent {
            Ok(response) if response.status().is_success() => return true,
            Ok(response) if !response.status().is_server_error() => return false,
            _ => {}
        }
        if attempt + 1 < REVOKE_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt))).await;
        }
    }
    false
}

pub fn inference_base(base_url: &str) -> String {
    pinned_inference_base(base_url, cfg!(test))
}

pub(super) fn pinned_inference_base(base_url: &str, allow_test_server: bool) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let test_server = allow_test_server
        && reqwest::Url::parse(base)
            .is_ok_and(|url| url.scheme() == "http" && url.host_str() == Some("127.0.0.1"));
    if test_server {
        base.to_owned()
    } else {
        API_BASE_URL.to_owned()
    }
}

pub fn request_error(status: u16, body: &Value) -> ServiceError {
    let code = body["error"]["code"].as_str().unwrap_or_default();
    let message = match code {
        "subscription_sharing_user_not_eligible" => {
            "Your ChatGPT plan can't be used in Anarlog for this account or workspace.".to_owned()
        }
        "subscription_sharing_usage_limit_exceeded" => format!(
            "You've reached the ChatGPT plan limit for Anarlog. Check usage in ChatGPT Settings → Usage ({USAGE_URL})."
        ),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            "ChatGPT couldn't check your plan right now. Try again in a few minutes.".to_owned()
        }
        "subscription_sharing_invalid_user" => super::reauth_error_message("chatgpt", None),
        "subscription_sharing_unsupported_capability" => format!(
            "ChatGPT plan usage doesn't support this request ({}).",
            body["error"]["param"]
                .as_str()
                .unwrap_or("unsupported input")
        ),
        _ if status == 401 => super::reauth_error_message("chatgpt", None),
        _ if status == 403 => {
            "ChatGPT didn't allow this request for your plan or region.".to_owned()
        }
        _ if status == 503 => {
            "ChatGPT plan usage is unavailable right now. Try again in a few minutes.".to_owned()
        }
        _ => format!("ChatGPT returned HTTP {status}."),
    };
    failure(message)
}

#[cfg(test)]
pub(crate) mod test_support {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use rsa::{
        signature::{SignatureEncoding as _, Signer as _},
        traits::PublicKeyParts as _,
    };
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn key() -> rsa::RsaPrivateKey {
        let hex =
            |parts: &[&str]| rsa::BigUint::parse_bytes(parts.concat().as_bytes(), 16).unwrap();
        rsa::RsaPrivateKey::from_components(
            hex(&[
                "ab6fa84f88c9807a458b7ba7662cfdde0a7918f79a601e3f0e2f2b042fe5465b",
                "95d4b84df4147a5496cdf4fda899b79566ebc36ccdeff4b576b8b774add86d24",
                "e4ced1f8a494414c72d66172c80a2ccb310d50755063b760c796770e1fc94f32",
                "921ff53b021f97984c8b6438bb261ee598592f3a6ee9877b63c8b3af0cb2ee34",
                "8fb04db8a3f79c8b0c3da4f4af22f99cc36cc8ff9f0bc71b0fde83973843bb32",
                "c2b57cb31b85df9f22d9018f1157eee71c800a1340519933344a4e9cdddc3501",
                "e7c236947a105a2c2791b80b80a3a72bfc52b9bb0352daf4a5e9ffcf1428d9a0",
                "4c848b2d2323ef84eb90ddcf3d6f6f0818cfe21cbfdc61f2c7baba44e9a19aa9",
            ]),
            rsa::BigUint::from(65_537u32),
            hex(&[
                "131630de7e03b52ea7cc823d5e7656e36036204dfcdd83b0908336de55f8c84f",
                "0d0cec621d71243783bcb57082536ee98ed663e11ac282f3ab1ea0aa386ab6a8",
                "1b635d6439ea99a489ca8d79ea849b7d19de7a1d3d90848b9d5d06af4761b1d4",
                "1709c0d34b86b9e986682485de6c3d976151589d4058f6b109a8803cd6849b59",
                "87187124f36a27f135074b26537ff282a44090d3f2e8f20b8ae759fbfd273bba",
                "e9badbf69bc8fb489a5a0892a21ac9f58f09de09059e65ccbbef51061a16e833",
                "267d13ee8c9298782b0afdc55947d243a6cc244d602ff33a66dd3cc680938e72",
                "287eddfc964802e7d4762e984218f951f7144617954f1952017ff8a60dbdfd41",
            ]),
            vec![
                hex(&[
                    "d4cf5c34eb5374cea89b8446e74d13c8d0974670bafa3c46aeb823d76c11f4df",
                    "c95d33a53039b364947094c11a73b23fce26537967301c3fa71e163024bbae54",
                    "d62df5cf06de5ff1d0c35f5148d9ab1b2d0e5562f02edddc5a3a6cfdd25a500d",
                    "5159943b836a9e1251148341e1a10f0d1088f5825df334ee6b49169f6e2653b1",
                ]),
                hex(&[
                    "ce3ab36655d1d760b658cf85b53b10dfde4d4559f055a4fc72df279e494d05c5",
                    "5185b24fbaffdc1bc3a0a6e1e7796addc22fec90e9de8c54e7ac6c7108e02b61",
                    "cdd6c290a0fe78821b0cd70ec59013229cff4539064e33023947590185a8e3db",
                    "d1fe8c17d7084e621e36912a216eff95f8fd2fb9ed794d41bb4c40293fc3cc79",
                ]),
            ],
        )
        .unwrap()
    }

    pub async fn mount_openid(server: &MockServer) {
        let public = key().to_public_key();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": server.uri(),
                "jwks_uri": format!("{}/jwks", server.uri()),
                "revocation_endpoint": format!("{}/oauth/revoke", server.uri()),
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "keys": [{
                    "kty": "RSA",
                    "kid": "test-key",
                    "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
                    "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
                }]
            })))
            .mount(server)
            .await;
    }

    pub fn id_token(claims: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"test-key"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let input = format!("{header}.{payload}");
        let signature =
            rsa::pkcs1v15::SigningKey::<rsa::sha2::Sha256>::new(key()).sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }
}
