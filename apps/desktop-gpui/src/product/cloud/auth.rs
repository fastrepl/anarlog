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

/// This app's sign-in. The store it shares with apps such as the CLI may hold another session.
enum Account {
    SignedOut,
    SignedIn(SignedIn),
}

struct SignedIn {
    session: Session,
    /// Cancelled when this sign-in ends, and with it every lease it gave out.
    cancel: CancellationToken,
    /// Whether nothing waits to be saved: the store holds `session`, or a sign-in replaced it.
    saved: bool,
    /// Every refresh token Supabase spent since sign-in. A stored session holding one is stale.
    spent: Vec<Zeroizing<String>>,
    rejected: Option<(Zeroizing<String>, Instant)>,
}

enum Event {
    SignedIn(Session),
    SignedOut,
    /// A session of the account read from the store. With `true`, a newer one that another app
    /// saved replaces the session in memory.
    Stored(Session, bool),
    Saved,
    /// The store took another sign-in. Nothing of this one is saved over it, and the tokens it
    /// spent no longer mark a stored copy as stale.
    Replaced,
    /// Supabase renewed the session's refresh token, or refused it with `None`.
    Renewed(Option<Session>),
}

impl Account {
    /// The only place the account changes. Returns a session to save over a stale store.
    fn apply(&mut self, event: Event) -> Result<Option<Session>> {
        if let (Account::SignedIn(old), Event::SignedIn(_) | Event::SignedOut) = (&self, &event) {
            old.cancel.cancel();
        }
        match (&mut *self, event) {
            (_, Event::SignedIn(session)) => {
                *self = Account::SignedIn(SignedIn {
                    session,
                    cancel: CancellationToken::new(),
                    saved: true,
                    spent: Vec::new(),
                    rejected: None,
                });
            }
            (_, Event::SignedOut) => *self = Account::SignedOut,
            (Account::SignedOut, Event::Replaced) => {}
            (Account::SignedOut, _) => return Err(failure(SIGN_IN_TO_CONTINUE)),
            (Account::SignedIn(account), Event::Stored(stored, adopt)) => {
                let token = stored.refresh_token();
                if token.is_some_and(|token| account.spent.iter().any(|spent| **spent == token)) {
                    return Ok((!account.saved).then(|| account.session.clone()));
                }
                if !account.saved && token == account.session.refresh_token() {
                    account.saved = true;
                } else if adopt {
                    (account.session, account.saved) = (stored, true);
                }
            }
            (Account::SignedIn(account), Event::Saved) => account.saved = true,
            (Account::SignedIn(account), Event::Replaced) => {
                (account.saved, account.spent) = (true, Vec::new());
            }
            (Account::SignedIn(account), Event::Renewed(None)) => {
                let token = account.session.refresh_token().unwrap_or_default();
                account.rejected = Some((Zeroizing::new(token.into()), Instant::now()));
                return Err(failure(SESSION_EXPIRED));
            }
            (Account::SignedIn(account), Event::Renewed(Some(renewed))) => {
                if user_id(&renewed) != user_id(&account.session) {
                    return Err(ServiceError::Conflict);
                }
                let spent = std::mem::replace(&mut account.session, renewed);
                let token = spent.refresh_token().unwrap_or_default();
                account.spent.push(Zeroizing::new(token.into()));
                // Kept and marked unsaved before the save, so a lease dropped mid-save still has it.
                let saved = std::mem::replace(&mut account.saved, false);
                return Ok(saved.then(|| account.session.clone()));
            }
        }
        Ok(None)
    }

    fn signed_in(&self) -> Result<&SignedIn> {
        match self {
            Account::SignedIn(account) => Ok(account),
            Account::SignedOut => Err(failure(SIGN_IN_TO_CONTINUE)),
        }
    }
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
    state: Mutex<Account>,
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
            state: Mutex::new(Account::SignedOut),
            writing: Arc::default(),
        });
        if let Some(session) = this.session.load().await? {
            this.validate_session(&session)?;
            let mut state = this.state.lock().await;
            state.apply(Event::SignedIn(session.clone()))?;
            this.announce(Some(&session));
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

    fn announce(&self, session: Option<&Session>) {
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
        let refresh = |session: &Session| {
            force || session.requires_refresh(SystemTime::now(), Duration::from_secs(90))
        };
        if !state.signed_in()?.saved {
            // The token on disk is spent, so a quit lets this save of the renewal finish too.
            desktop_runtime::shielded(self.settle(&mut state, account, true)).await?;
        }
        let signed_in = state.signed_in()?;
        if signed_in.saved && refresh(&signed_in.session) {
            // Another app sharing the session, such as the CLI, may have rotated it since it
            // was read; refreshing with the old token would fail and sign this app out. With a
            // renewal still unsaved, the store was read above and holds nothing newer.
            self.settle(&mut state, account, true).await?;
        }
        let signed_in = state.signed_in()?;
        if refresh(&signed_in.session) {
            let token = signed_in.session.refresh_token();
            let token = Zeroizing::new(token.ok_or_else(|| failure(SIGN_IN_TO_RENEW))?.to_owned());
            if signed_in.rejected.as_ref().is_some_and(|(rejected, at)| {
                *rejected == token && at.elapsed() < REJECTED_REFRESH_RETRY
            }) {
                return Err(failure(SESSION_EXPIRED));
            }
            // Once the server answers, it has spent the old refresh token, so a quit lets this
            // refresh and its save finish instead of abandoning the job mid-way.
            desktop_runtime::shielded(async {
                match state.apply(Event::Renewed(self.renew(&token).await?))? {
                    Some(renewed) => self.save(&mut state, renewed).await,
                    None => self.settle(&mut state, account, false).await,
                }
            })
            .await?;
        }
        let session = &state.signed_in()?.session;
        if session.expires_soon(SystemTime::now(), Duration::ZERO) {
            return Err(failure(SESSION_EXPIRED_LOCAL));
        }
        Ok(AuthLease {
            identity: self.identity(),
            cancelled: state.signed_in()?.cancel.clone(),
            token: Zeroizing::new(session.access_token.clone()),
            expires_at: session.expires_at.unwrap_or(0),
        })
    }

    /// Exchanges a refresh token with Supabase for a session, or `None` when Supabase refuses it.
    async fn renew(&self, refresh_token: &str) -> Result<Option<Session>> {
        let supabase = &self.transport.config.supabase;
        let url = supabase.join("/auth/v1/token?grant_type=refresh_token");
        let url = url.map_err(|_| failure("Invalid auth route"))?;
        let body = json!({"refresh_token": refresh_token});
        let headers = [("apikey", self.transport.config.anon_key.clone())];
        let response = self
            .transport
            .send(Method::POST, url, None, Some(&body), &headers);
        let response = response.await?;
        if is_session_expired_response(response.status, &response.body) {
            return Ok(None);
        }
        let mut session: Session = serde_json::from_value(Transport::checked(response)?)
            .map_err(|_| failure("Invalid refreshed session"))?;
        self.validate_session(&session)?;
        normalize_expiry(&mut session);
        Ok(Some(session))
    }

    /// Session saves run one at a time and to completion even when their caller is dropped. One
    /// that would start while another is still in flight, such as a save a dropped lease left,
    /// fails at once, so it neither lands out of order nor waits on a write that may never finish.
    async fn persist(&self, session: &Session) -> Result<()> {
        let write = self.session.save(session);
        let turn = self.writing.clone().try_lock_owned();
        let turn = turn.map_err(|_| storage_error())?;
        tokio::spawn(async move {
            let _turn = turn;
            write.await
        })
        .await
        .map_err(|_| storage_error())?
    }

    async fn save(&self, account: &mut Account, session: Session) -> Result<()> {
        if let Err(error) = self.persist(&session).await {
            tracing::warn!(%error, "renewed session not saved");
            return Ok(());
        }
        account.apply(Event::Saved).map(drop)
    }

    /// Settles the account with the store, which may still hold a token Supabase spent: an
    /// unsaved renewal is saved over one. With `adopt`, a newer session of this account that
    /// another app such as the CLI saved is taken up. Anything else is left as it is.
    async fn settle(&self, account: &mut Account, id: &str, adopt: bool) -> Result<()> {
        let saved = account.signed_in()?.saved;
        // Nothing unsaved is settled while a write is still in flight, such as one a dropped
        // lease left: it may yet land a spent token over whatever this finds.
        if !saved && self.writing.try_lock().is_err() {
            return Ok(());
        }
        let stored = match self.session.load().await {
            Ok(Some(stored)) if user_id(&stored) == Some(id) => stored,
            Err(error) if saved => return Err(error),
            _ => return Ok(()),
        };
        match account.apply(Event::Stored(stored, adopt))? {
            Some(session) => self.save(account, session).await,
            None => Ok(()),
        }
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
        self.save_pending(&pending, "Could not start sign in")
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

    async fn save_pending(&self, pending: &PendingLogin, error: &str) -> Result<()> {
        let value = serde_json::to_string(pending).map_err(|_| failure(error))?;
        let key = self.secrets().pending_sign_in();
        self.store.write(key, Zeroizing::new(value)).await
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
                let transport = &self.transport;
                let url = transport.config.web.join("/api/desktop-auth/token");
                let url = url.map_err(|_| failure("Invalid auth endpoint"))?;
                let body = json!({"code": code, "code_verifier": pending.verifier});
                let exchange = transport.send(Method::POST, url, None, Some(&body), &[]);
                let exchange = exchange.await?;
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
                self.save_pending(&pending, "Could not continue sign in")
                    .await?;
                refresh_token
            }
        };
        // Exchanging the redeemed refresh token proves it and returns the account.
        let session = self.renew(&refresh_token).await?;
        let session = session.ok_or_else(|| failure(SESSION_EXPIRED))?;
        self.persist(&session).await?;
        // The stored sign-in replaces any unsaved renewal, even if the cleanup below fails.
        state.apply(Event::Replaced)?;
        self.store.remove(self.secrets().pending_sign_in()).await?;
        state.apply(Event::SignedIn(session.clone()))?;
        self.announce(Some(&session));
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
        let old = state.signed_in().map(|old| old.session.clone());
        state.apply(Event::SignedOut)?;
        self.announce(None);
        let removed = self.session.clear().await;
        let pending_removed = self.store.remove(self.secrets().pending_sign_in()).await;
        if let Ok(session) = old {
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
        if let Account::SignedIn(account) = &mut *self.state.lock().await
            && let Some((_, at)) = account.rejected.as_mut()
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

fn user_id(session: &Session) -> Option<&str> {
    session.user.as_ref().map(|user| user.id.as_str())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "180dc97e-633a-4766-9184-799f89db530b";
    const B: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";

    fn session(user: &str, refresh: &str) -> Session {
        serde_json::from_value(json!({
            "access_token": format!("{refresh}-access"), "refresh_token": refresh,
            "token_type": "bearer", "expires_in": 3600, "expires_at": 1,
            "user": {"id": user, "aud": "authenticated", "app_metadata": {}, "user_metadata": {}}
        }))
        .unwrap()
    }

    /// "out", or account A signed in as "<refresh token> saved|unsaved" after Supabase spent
    /// the token "spent".
    fn account(state: &str) -> Account {
        let Some((refresh, saved)) = state.split_once(' ') else {
            return Account::SignedOut;
        };
        Account::SignedIn(SignedIn {
            session: session(A, refresh),
            cancel: CancellationToken::new(),
            saved: saved == "saved",
            spent: vec![Zeroizing::new("spent".into())],
            rejected: None,
        })
    }

    /// What `apply` returns, the account it leaves in `account`'s notation, and whether the
    /// leases given out before were cancelled.
    fn outcome(mut account: Account, event: Event) -> String {
        let leases = account.signed_in().map(|account| account.cancel.clone());
        let returned = match account.apply(event) {
            Ok(None) => "-".to_owned(),
            Ok(Some(session)) => format!("save {}", session.refresh_token().unwrap()),
            Err(error) => error.to_string(),
        };
        let now = match &account {
            Account::SignedOut => "out".to_owned(),
            Account::SignedIn(account) => {
                let saved = if account.saved { "saved" } else { "unsaved" };
                format!("{} {saved}", account.session.refresh_token().unwrap())
            }
        };
        let cancelled = leases.is_ok_and(|leases| leases.is_cancelled());
        format!(
            "{returned}; {now}{}",
            if cancelled { "; cancelled" } else { "" }
        )
    }

    #[test]
    fn account_transitions_save_a_renewal_only_over_a_spent_token_and_never_take_up_a_stale_one() {
        let sign_in = |user, refresh| Event::SignedIn(session(user, refresh));
        let stored = |refresh, adopt| Event::Stored(session(A, refresh), adopt);
        let renewed = |user, refresh| Event::Renewed(Some(session(user, refresh)));
        let conflict = format!("{}; r1 saved", ServiceError::Conflict);
        let refused = format!("{SESSION_EXPIRED}; r1 saved");
        let rows = [
            ("out", sign_in(A, "r1"), "-; r1 saved"),
            ("r1 unsaved", sign_in(B, "b1"), "-; b1 saved; cancelled"),
            ("r1 unsaved", Event::SignedOut, "-; out; cancelled"),
            ("out", Event::SignedOut, "-; out"),
            ("out", stored("r1", true), "Sign in to continue; out"),
            ("out", renewed(A, "r2"), "Sign in to continue; out"),
            ("out", Event::Renewed(None), "Sign in to continue; out"),
            ("out", Event::Saved, "Sign in to continue; out"),
            ("out", Event::Replaced, "-; out"),
            // A stored session holding a spent token is stale: it is never taken up, and an
            // unsaved renewal is saved over it.
            ("r1 saved", stored("spent", true), "-; r1 saved"),
            ("r1 unsaved", stored("spent", true), "save r1; r1 unsaved"),
            // A store holding the session counts as saved, and another app's newer session of
            // the account replaces it only when asked to.
            ("r1 unsaved", stored("r1", false), "-; r1 saved"),
            ("r1 unsaved", stored("cli", false), "-; r1 unsaved"),
            ("r1 unsaved", stored("cli", true), "-; cli saved"),
            ("r1 saved", stored("cli", true), "-; cli saved"),
            ("r1 unsaved", Event::Saved, "-; r1 saved"),
            // A renewal is kept unsaved, and saved at once only over the session it renews.
            ("r1 saved", renewed(A, "r2"), "save r2; r2 unsaved"),
            ("r1 unsaved", renewed(A, "r2"), "-; r2 unsaved"),
            ("r1 saved", renewed(B, "b1"), &conflict),
            ("r1 saved", Event::Renewed(None), &refused),
            // Another sign-in saved over the account retires its unsaved renewal.
            ("r1 unsaved", Event::Replaced, "-; r1 saved"),
        ];
        for (row, (start, event, expected)) in rows.into_iter().enumerate() {
            assert_eq!(
                outcome(account(start), event),
                expected,
                "row {row}: {start}"
            );
        }

        // The token a renewal replaced is spent, so a store still holding it gets the renewal.
        let mut renewing = account("r1 saved");
        renewing.apply(renewed(A, "r2")).unwrap();
        assert_eq!(outcome(renewing, stored("r1", true)), "save r2; r2 unsaved");
        // A renewal that keeps its refresh token is saved like any other, and a stored copy of
        // the session it renewed stays stale.
        let mut kept = account("r1 saved");
        assert!(kept.apply(renewed(A, "r1")).unwrap().is_some());
        kept.apply(Event::Saved).unwrap();
        assert_eq!(outcome(kept, stored("r1", true)), "-; r1 saved");
        // A refused token is remembered, so it is not sent again within the retry window.
        let mut refusing = account("r1 saved");
        assert!(refusing.apply(Event::Renewed(None)).is_err());
        let rejected = refusing.signed_in().unwrap().rejected.as_ref();
        assert_eq!(rejected.map(|(token, _)| token.as_str()), Some("r1"));
    }
}
