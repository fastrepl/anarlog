use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anlg_supabase_auth::{Claims, session::Session};
use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::future::BoxFuture;
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, watch};
use zeroize::Zeroizing;

use super::transport::{SESSION_EXPIRED, Transport, failure, is_session_expired_response, text};

pub(crate) const SIGN_IN_TO_CONTINUE: &str = "Sign in to continue";
pub(crate) const SIGN_IN_TO_RENEW: &str = "Sign in again to renew this session";
pub(crate) const SESSION_EXPIRED_LOCAL: &str = "Session expired";
pub(crate) const STORED_SESSION_INVALID: &str = "Stored session is invalid. Sign out to clear it";
/// Supabase never accepts a refresh token it rejected, and every lease caller would otherwise
/// resend it. A gateway 401 can clear, so the same token is tried again after this long; a
/// different token, from a new sign-in or another app sharing the session, is sent at once.
const REJECTED_REFRESH_RETRY: Duration = Duration::from_secs(600);

pub trait SecureStore: Send + Sync {
    fn read(&self, key: String) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>>;
    fn write(&self, key: String, value: Zeroizing<String>) -> BoxFuture<'static, Result<()>>;
    fn remove(&self, key: String) -> BoxFuture<'static, Result<()>>;
}

pub struct KeyringStore {
    service: Arc<str>,
}

impl KeyringStore {
    pub fn new(service: impl Into<Arc<str>>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl SecureStore for KeyringStore {
    fn read(&self, key: String) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>> {
        let service = self.service.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let entry = keyring::Entry::new(&service, &key).map_err(|_| storage_error())?;
                match entry.get_password() {
                    Ok(value) => Ok(Some(Zeroizing::new(value))),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(_) => Err(storage_error()),
                }
            })
            .await
            .map_err(|_| storage_error())?
        })
    }

    fn write(&self, key: String, value: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
        let service = self.service.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                keyring::Entry::new(&service, &key)
                    .map_err(|_| storage_error())?
                    .set_password(&value)
                    .map_err(|_| storage_error())
            })
            .await
            .map_err(|_| storage_error())?
        })
    }

    fn remove(&self, key: String) -> BoxFuture<'static, Result<()>> {
        let service = self.service.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let entry = keyring::Entry::new(&service, &key).map_err(|_| storage_error())?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(_) => Err(storage_error()),
                }
            })
            .await
            .map_err(|_| storage_error())?
        })
    }
}

fn storage_error() -> ServiceError {
    failure("Secure credential storage is locked or unavailable. Unlock it and retry")
}

/// Where the signed-in session persists.
pub trait SessionStore: Send + Sync {
    fn load(&self) -> BoxFuture<'static, Result<Option<Session>>>;
    fn save(&self, session: &Session) -> BoxFuture<'static, Result<()>>;
    fn clear(&self) -> BoxFuture<'static, Result<()>>;
}

/// A sandbox profile's session: one item of this app's secure store.
pub struct KeychainSession {
    store: Arc<dyn SecureStore>,
    key: String,
}

impl KeychainSession {
    pub fn new(store: Arc<dyn SecureStore>, key: String) -> Self {
        Self { store, key }
    }
}

impl SessionStore for KeychainSession {
    fn load(&self) -> BoxFuture<'static, Result<Option<Session>>> {
        let read = self.store.read(self.key.clone());
        Box::pin(async move {
            read.await?
                .map(|value| {
                    serde_json::from_str(&value).map_err(|_| failure(STORED_SESSION_INVALID))
                })
                .transpose()
        })
    }

    fn save(&self, session: &Session) -> BoxFuture<'static, Result<()>> {
        let value = serde_json::to_string(session);
        let store = self.store.clone();
        let key = self.key.clone();
        Box::pin(async move {
            let value = value.map_err(|_| failure("Could not persist session"))?;
            store.write(key, Zeroizing::new(value)).await
        })
    }

    fn clear(&self) -> BoxFuture<'static, Result<()>> {
        self.store.remove(self.key.clone())
    }
}

/// A channel run's session, kept where and how the shipping app keeps it: its supabase-js
/// storage map, which the Tauri app reads after a rollback and the bundled CLI shares.
pub struct ShippingSession {
    store: Arc<anlg_desktop_identity::session::SessionStore>,
    /// The key shipping's supabase-js client reads.
    key: String,
}

impl ShippingSession {
    pub fn new(store: anlg_desktop_identity::session::SessionStore, supabase: &Url) -> Self {
        Self {
            store: Arc::new(store),
            key: anlg_desktop_identity::session::storage_key(
                supabase.host_str().unwrap_or_default(),
            ),
        }
    }

    fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&anlg_desktop_identity::session::SessionStore, &str) -> Result<T>
        + Send
        + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let store = self.store.clone();
        let key = self.key.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || work(&store, &key))
                .await
                .map_err(|_| storage_error())?
        })
    }
}

impl SessionStore for ShippingSession {
    fn load(&self) -> BoxFuture<'static, Result<Option<Session>>> {
        self.blocking(|store, key| {
            let map = store.load();
            // The desktop key first; the CLI may have saved its login under its own.
            let value = map.get(key).or_else(|| {
                map.iter()
                    .find(|(name, _)| {
                        name.ends_with(anlg_desktop_identity::session::SESSION_KEY_SUFFIX)
                    })
                    .map(|(_, value)| value)
            });
            // Like supabase-js, an unreadable session reads as signed out and stays stored.
            Ok(value.and_then(|value| match serde_json::from_str(value) {
                Ok(session) => Some(session),
                Err(error) => {
                    tracing::warn!(%error, "ignoring an unreadable stored session");
                    None
                }
            }))
        })
    }

    fn save(&self, session: &Session) -> BoxFuture<'static, Result<()>> {
        let value = serde_json::to_string(session);
        self.blocking(move |store, key| {
            let value = value.map_err(|_| failure("Could not persist session"))?;
            // Rewrite the stored map, other entries included, with this one session in it.
            let mut map = store.load();
            map.retain(|name, _| {
                !name.ends_with(anlg_desktop_identity::session::SESSION_KEY_SUFFIX)
            });
            map.insert(key.to_owned(), value);
            store.save(&map).map_err(|error| failure(&error))
        })
    }

    fn clear(&self) -> BoxFuture<'static, Result<()>> {
        self.blocking(|store, _| store.clear().map_err(|error| failure(&error)))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub account_id: Option<Arc<str>>,
    pub email: Option<Arc<str>>,
    pub created_at: Option<Arc<str>>,
    pub generation: u64,
}

pub struct AuthLease {
    pub identity: Identity,
    pub cancelled: CancellationToken,
    token: Zeroizing<String>,
    expires_at: u64,
}

impl fmt::Debug for AuthLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthLease")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl AuthLease {
    pub fn access_token(&self) -> Result<&str> {
        self.check()?;
        Ok(self.token.as_str())
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    pub fn check(&self) -> Result<()> {
        if self.cancelled.is_cancelled() || now() >= self.expires_at {
            Err(ServiceError::Cancelled)
        } else {
            Ok(())
        }
    }
}

pub trait SecureAuthProvider: Send + Sync {
    fn identity(&self) -> Identity;
    fn identities(&self) -> watch::Receiver<Identity>;
    fn credential(&self, account: Arc<str>) -> BoxFuture<'static, Result<AuthLease>>;
}

struct State {
    session: Option<Session>,
    cancel: CancellationToken,
    rejected_refresh: Option<(Zeroizing<String>, Instant)>,
    /// The refresh tokens Supabase spent since the store last saved a renewal; the store may
    /// still hold any of them. Empty when nothing is unsaved.
    unsaved: Vec<Zeroizing<String>>,
    /// Every refresh token Supabase spent since sign-in. A stored session holding one is stale.
    spent: Vec<Zeroizing<String>>,
}

#[derive(Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    started: u64,
    verifier: String,
    /// The redeemed code and its refresh token, so the same callback delivered again after a
    /// later step failed finishes sign-in instead of presenting the spent single-use code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redeemed: Option<RedeemedCode>,
}

#[derive(Serialize, Deserialize)]
struct RedeemedCode {
    code: String,
    refresh_token: String,
}

pub(crate) struct Auth {
    pub store: Arc<dyn SecureStore>,
    pub transport: Transport,
    session: Arc<dyn SessionStore>,
    state: Mutex<State>,
    writing: Arc<Mutex<()>>,
    identity: watch::Sender<Identity>,
}

impl Auth {
    /// Keeps a sandbox profile's session in `store`. A channel run must pass the shipping
    /// app's session store to `with_session`.
    pub async fn new(transport: Transport, store: Arc<dyn SecureStore>) -> Result<Arc<Self>> {
        let key = transport.config.secrets.session().ok_or_else(|| {
            failure("A channel run keeps its sign-in in the shipping app's session store")
        })?;
        let session = Arc::new(KeychainSession::new(store.clone(), key));
        Self::with_session(transport, store, session).await
    }

    pub async fn with_session(
        transport: Transport,
        store: Arc<dyn SecureStore>,
        session: Arc<dyn SessionStore>,
    ) -> Result<Arc<Self>> {
        let (identity, _) = watch::channel(Identity::default());
        let this = Arc::new(Self {
            store,
            transport,
            session,
            identity,
            state: Mutex::new(State {
                session: None,
                cancel: CancellationToken::new(),
                rejected_refresh: None,
                unsaved: Vec::new(),
                spent: Vec::new(),
            }),
            writing: Arc::default(),
        });
        if let Some(session) = this.session.load().await? {
            this.validate_session(&session)?;
            let mut state = this.state.lock().await;
            this.announce(&mut state, Some(&session));
            state.session = Some(session);
        }
        Ok(this)
    }

    pub fn secrets(&self) -> &super::SecretNames {
        &self.transport.config.secrets
    }

    pub fn identity(&self) -> Identity {
        self.identity.borrow().clone()
    }

    pub fn identities(&self) -> watch::Receiver<Identity> {
        self.identity.subscribe()
    }

    fn announce(&self, state: &mut State, session: Option<&Session>) {
        state.cancel.cancel();
        state.cancel = CancellationToken::new();
        let generation = self.identity.borrow().generation + 1;
        let user = session.and_then(|session| session.user.as_ref());
        crate::telemetry::set_account(
            user.map(|user| user.id.as_str()),
            user.and_then(|user| user.email.as_deref()),
        );
        self.identity.send_replace(Identity {
            account_id: user.map(|user| user.id.as_str().into()),
            email: user.and_then(|user| user.email.as_deref()).map(Into::into),
            created_at: user
                .and_then(|user| user.created_at.as_deref())
                .map(Into::into),
            generation,
        });
    }

    fn validate_session(&self, session: &Session) -> Result<()> {
        let user = session
            .user
            .as_ref()
            .ok_or_else(|| failure("Session has no user"))?;
        super::transport::uuid(&user.id)?;
        if session.access_token.is_empty() || user.is_anonymous == Some(true) {
            return Err(failure("A registered account is required"));
        }
        Ok(())
    }

    pub async fn lease(&self, account: &str, force: bool) -> Result<AuthLease> {
        let mut state = self.state.lock().await;
        if self.identity.borrow().account_id.as_deref() != Some(account) {
            return Err(ServiceError::Conflict);
        }
        if !state.unsaved.is_empty() {
            // The token on disk is spent, so a quit lets this save of the renewal finish too.
            desktop_runtime::shielded(self.settle_unsaved(&mut state, account, true)).await;
        }
        let needs_refresh = |session: &Session| {
            force || session.requires_refresh(SystemTime::now(), Duration::from_secs(90))
        };
        let session = state
            .session
            .as_ref()
            .ok_or_else(|| failure(SIGN_IN_TO_CONTINUE))?;
        if needs_refresh(session) && state.unsaved.is_empty() {
            // Another app sharing the session, such as the CLI, may have rotated it since it
            // was read; refreshing with the old token would fail and sign this app out. With a
            // renewal still unsaved, the store was read above and holds nothing newer.
            if let Some(stored) = self.session.load().await?
                && stored.user.as_ref().map(|user| user.id.as_str()) == Some(account)
                && !stored
                    .refresh_token()
                    .is_some_and(|token| state.spent.iter().any(|spent| **spent == token))
            {
                state.session = Some(stored);
            }
        }
        let session = state
            .session
            .as_ref()
            .ok_or_else(|| failure(SIGN_IN_TO_CONTINUE))?;
        if needs_refresh(session) {
            let refresh_token = session
                .refresh_token()
                .ok_or_else(|| failure(SIGN_IN_TO_RENEW))?
                .to_owned();
            if state.rejected_refresh.as_ref().is_some_and(|(token, at)| {
                token.as_str() == refresh_token && at.elapsed() < REJECTED_REFRESH_RETRY
            }) {
                return Err(failure(SESSION_EXPIRED));
            }
            let url = self
                .transport
                .config
                .supabase
                .join("/auth/v1/token?grant_type=refresh_token")
                .map_err(|_| failure("Invalid auth route"))?;
            // Once the server answers, it has spent the old refresh token, so a quit lets this
            // refresh and its save finish instead of abandoning the job mid-way.
            desktop_runtime::shielded(async {
                let response = self
                    .transport
                    .send(
                        Method::POST,
                        url,
                        None,
                        Some(&json!({"refresh_token": refresh_token})),
                        &[("apikey", self.transport.config.anon_key.clone())],
                    )
                    .await?;
                if is_session_expired_response(response.status, &response.body) {
                    state.rejected_refresh =
                        Some((Zeroizing::new(refresh_token.clone()), Instant::now()));
                }
                let mut renewed: Session = serde_json::from_value(Transport::checked(response)?)
                    .map_err(|_| failure("Invalid refreshed session"))?;
                self.validate_session(&renewed)?;
                if renewed.user.as_ref().map(|user| user.id.as_str()) != Some(account) {
                    return Err(ServiceError::Conflict);
                }
                normalize_expiry(&mut renewed);
                // Kept and marked unsaved before the save, so a lease dropped mid-save still has it.
                state.session = Some(renewed.clone());
                let first = state.unsaved.is_empty();
                state.spent.push(Zeroizing::new(refresh_token.clone()));
                state.unsaved.push(Zeroizing::new(refresh_token));
                if !first {
                    self.settle_unsaved(&mut state, account, false).await;
                } else if self
                    .persist(&renewed)
                    .await
                    .inspect_err(|error| tracing::warn!(%error, "renewed session not saved"))
                    .is_ok()
                {
                    state.unsaved.clear();
                }
                Ok(())
            })
            .await?;
        }
        let session = state
            .session
            .as_ref()
            .ok_or_else(|| failure(SIGN_IN_TO_CONTINUE))?;
        if session.expires_soon(SystemTime::now(), Duration::ZERO) {
            return Err(failure(SESSION_EXPIRED_LOCAL));
        }
        Ok(AuthLease {
            identity: self.identity(),
            cancelled: state.cancel.clone(),
            token: Zeroizing::new(session.access_token.clone()),
            expires_at: session.expires_at.unwrap_or(0),
        })
    }

    async fn persist(&self, session: &Session) -> Result<()> {
        self.write_session(self.session.save(session)).await
    }

    /// Session saves run one at a time and to completion even when their caller is dropped. One
    /// that would start while another is still in flight, such as a save a dropped lease left,
    /// fails at once, so it neither lands out of order nor waits on a write that may never finish.
    async fn write_session(&self, write: BoxFuture<'static, Result<()>>) -> Result<()> {
        let turn = self
            .writing
            .clone()
            .try_lock_owned()
            .map_err(|_| storage_error())?;
        tokio::spawn(async move {
            let _turn = turn;
            write.await
        })
        .await
        .map_err(|_| storage_error())?
    }

    /// Settles an unsaved renewal with the store, which may still hold a token Supabase spent:
    /// the renewal is saved over one, and a store already holding it counts as saved. With
    /// `adopt`, a newer session of this account that another app such as the CLI saved is
    /// taken up, as it is before any refresh. Anything else (an empty or unreadable store, or
    /// another account's session) is left as it is, and the renewal is served from memory.
    async fn settle_unsaved(&self, state: &mut State, account: &str, adopt: bool) {
        // Nothing is settled while a write is still in flight, such as one a dropped lease left:
        // it may yet land a spent token over whatever this finds.
        if self.writing.try_lock().is_err() {
            return;
        }
        let Some(session) = state.session.as_ref() else {
            return;
        };
        let Ok(Some(stored)) = self.session.load().await else {
            return;
        };
        if stored.user.as_ref().map(|user| user.id.as_str()) != Some(account) {
            return;
        }
        let token = stored.refresh_token();
        if token.is_some_and(|token| state.spent.iter().any(|spent| spent.as_str() == token)) {
            if self.persist(session).await.is_err() {
                return;
            }
        } else if token != session.refresh_token() {
            if !adopt {
                return;
            }
            state.session = Some(stored);
        }
        state.unsaved.clear();
    }

    /// Shipping's browser hand-off: the web `/auth` page signs in and returns to the app with
    /// a one-time code and this request's `state`; the code is redeemed with the PKCE verifier.
    pub async fn begin_sign_in(&self) -> Result<Url> {
        self.begin_sign_in_with(false).await
    }

    /// Starts sign-in, optionally requesting a fresh account picker (`account=switch`) when
    /// switching from a personal email to a work email during onboarding.
    pub async fn begin_sign_in_with(&self, switch_account: bool) -> Result<Url> {
        let _state = self.state.lock().await;
        let pkce = crate::meeting::subscription::create_pkce();
        let pending = PendingLogin {
            state: uuid::Uuid::new_v4().to_string(),
            started: now(),
            verifier: pkce.verifier,
            redeemed: None,
        };
        self.store
            .write(
                self.secrets().pending_sign_in(),
                Zeroizing::new(
                    serde_json::to_string(&pending)
                        .map_err(|_| failure("Could not start sign in"))?,
                ),
            )
            .await?;
        let mut url = self.transport.config.web_flow("/auth")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("desktop_state", &pending.state);
            pairs.append_pair("code_challenge", &pkce.challenge);
            if switch_account {
                pairs.append_pair("account", "switch");
            }
        }
        Ok(url)
    }

    pub async fn deep_link(&self, url: Url) -> Result<Identity> {
        let callback = &self.transport.config.callback;
        if url.scheme() != callback.scheme()
            || url.host_str() != callback.host_str()
            || url.path() != callback.path()
            || url.fragment().is_some()
            || !url.username().is_empty()
        {
            return Err(failure("Unexpected sign-in callback"));
        }
        let mut state = self.state.lock().await;
        // A sign-in can't be saved while an earlier save is still in flight, so it is refused
        // before its single-use code is spent.
        if self.writing.try_lock().is_err() {
            return Err(storage_error());
        }
        let pending = self
            .store
            .read(self.secrets().pending_sign_in())
            .await?
            .ok_or_else(|| failure("No sign-in request is pending"))?;
        // A request saved by a build without PKCE has no verifier and can't be completed.
        let mut pending: PendingLogin = serde_json::from_str(&pending)
            .map_err(|_| failure("Sign-in request is no longer valid. Start sign-in again"))?;
        let pairs = url.query_pairs().collect::<Vec<_>>();
        let parameter = |name| -> Result<String> {
            let values = pairs
                .iter()
                .filter(|(key, _)| key == name)
                .collect::<Vec<_>>();
            if values.len() != 1 || values[0].1.is_empty() {
                return Err(failure("Invalid sign-in callback"));
            }
            Ok(values[0].1.to_string())
        };
        if parameter("state")? != pending.state || now().saturating_sub(pending.started) > 900 {
            return Err(failure(
                "Sign-in request expired or belongs to another device",
            ));
        }
        let code = parameter("code")?;
        let refresh_token = match &pending.redeemed {
            Some(redeemed) if redeemed.code == code => redeemed.refresh_token.clone(),
            _ => {
                let exchange = self
                    .transport
                    .send(
                        Method::POST,
                        self.transport
                            .config
                            .web
                            .join("/api/desktop-auth/token")
                            .map_err(|_| failure("Invalid auth endpoint"))?,
                        None,
                        Some(&json!({"code": code, "code_verifier": pending.verifier})),
                        &[],
                    )
                    .await?;
                if exchange.status == StatusCode::BAD_REQUEST {
                    return Err(failure(
                        "Sign-in code expired or was already used. Start sign-in again",
                    ));
                }
                let exchange = Transport::checked(exchange)?;
                let refresh_token = text(&exchange, "refresh_token")?.to_owned();
                pending.redeemed = Some(RedeemedCode {
                    code,
                    refresh_token: refresh_token.clone(),
                });
                self.store
                    .write(
                        self.secrets().pending_sign_in(),
                        Zeroizing::new(
                            serde_json::to_string(&pending)
                                .map_err(|_| failure("Could not continue sign in"))?,
                        ),
                    )
                    .await?;
                refresh_token
            }
        };
        // Exchanging the redeemed refresh token proves it and returns the account.
        let response = self
            .transport
            .send(
                Method::POST,
                self.transport
                    .config
                    .supabase
                    .join("/auth/v1/token?grant_type=refresh_token")
                    .map_err(|_| failure("Invalid auth endpoint"))?,
                None,
                Some(&json!({"refresh_token": refresh_token})),
                &[("apikey", self.transport.config.anon_key.clone())],
            )
            .await?;
        let mut session: Session = serde_json::from_value(Transport::checked(response)?)
            .map_err(|_| failure("Invalid session response"))?;
        normalize_expiry(&mut session);
        self.validate_session(&session)?;
        self.persist(&session).await?;
        // The stored sign-in replaces any unsaved renewal, even if the cleanup below fails.
        state.unsaved.clear();
        state.spent.clear();
        self.store.remove(self.secrets().pending_sign_in()).await?;
        self.announce(&mut state, Some(&session));
        state.session = Some(session);
        Ok(self.identity())
    }

    /// Removes this device's end-to-end encryption keys for the account: the enrollment key
    /// always, the recovery key and one still waiting to be claimed only when asked. A waiting
    /// key may already be the one the server requires, if its claim's response was lost.
    pub async fn remove_device_keys(&self, account: &str, recovery: bool) -> Result<()> {
        let secrets = self.secrets();
        let mut slots = vec![secrets.enrollment(account)?];
        if recovery {
            slots.push(secrets.recovery(account)?);
            slots.push(secrets.pending_recovery(account)?);
        }
        for slot in slots {
            self.store.remove(slot).await?;
        }
        Ok(())
    }

    pub async fn sign_out(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let old = state.session.take();
        state.unsaved.clear();
        state.spent.clear();
        self.announce(&mut state, None);
        let removed = self.session.clear().await;
        let pending_removed = self.store.remove(self.secrets().pending_sign_in()).await;
        if let Some(session) = old {
            // Local erasure must not depend on reachability of the logout endpoint.
            let _ = self
                .transport
                .send(
                    Method::POST,
                    self.transport
                        .config
                        .supabase
                        .join("/auth/v1/logout?scope=local")
                        .map_err(|_| failure("Invalid auth endpoint"))?,
                    Some(&session.access_token),
                    None,
                    &[("apikey", self.transport.config.anon_key.clone())],
                )
                .await;
        }
        removed?;
        pending_removed
    }

    #[cfg(test)]
    pub(crate) async fn expire_refresh_rejection(&self) {
        if let Some((_, at)) = self.state.lock().await.rejected_refresh.as_mut()
            && let Some(earlier) = at.checked_sub(REJECTED_REFRESH_RETRY)
        {
            *at = earlier;
        }
    }

    pub async fn claims(&self, account: &str) -> Result<Claims> {
        let lease = self.lease(account, false).await?;
        Claims::decode_insecure(lease.access_token()?)
            .map_err(|_| failure("Invalid account claims"))
    }
}

/// Supabase's `expires_at` is on the server's clock. On a device whose clock runs ahead, a
/// renewed session would already look expired, so every lease would renew it again.
fn normalize_expiry(session: &mut Session) {
    if let Some(duration) = session.expires_in {
        session.expires_at = Some(now().saturating_add(duration));
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
