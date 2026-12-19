use std::{pin::pin, time::Duration};

use desktop_runtime::ServiceError;
use futures::future::{Either, select};
use gpui::{App, Context};

use super::{ApplicationView, toasts};
use crate::product::cloud::{
    CloudServices, RefreshErrorKind, auth::SecureAuthProvider, classify_refresh_error,
};

pub(crate) const BASE_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
pub(crate) const SESSION_EXPIRED_TOAST: &str = "auth-session-expired";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefreshOutcome {
    pub next_delay: Duration,
    pub surface_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refresh {
    Healthy { recovering: bool },
    Failing { failures: u32, delay: Duration },
    Expired { failures: u32 },
}

#[derive(Clone, Copy, Debug)]
enum Event<'a> {
    Succeeded,
    Failed(&'a ServiceError),
    Reset { recovering: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccountRefreshState {
    refresh: Refresh,
    last_surfaced_error: Option<String>,
}

impl AccountRefreshState {
    pub(crate) fn new() -> Self {
        Self {
            refresh: Refresh::Healthy { recovering: false },
            last_surfaced_error: None,
        }
    }

    pub(crate) fn next_delay(&self) -> Duration {
        match self.refresh {
            Refresh::Healthy { .. } => BASE_INTERVAL,
            Refresh::Failing { delay, .. } => delay,
            Refresh::Expired { .. } => MAX_BACKOFF,
        }
    }

    pub(crate) fn consecutive_failures(&self) -> u32 {
        match self.refresh {
            Refresh::Healthy { .. } => 0,
            Refresh::Failing { failures, .. } | Refresh::Expired { failures } => failures,
        }
    }

    fn recovering(&self) -> bool {
        self.refresh != Refresh::Healthy { recovering: false }
    }

    pub(crate) fn reset(&mut self) {
        self.step(Event::Reset {
            recovering: self.recovering(),
        });
    }

    pub(crate) fn record_success(&mut self) -> RefreshOutcome {
        self.step(Event::Succeeded)
    }

    pub(crate) fn record_failure(&mut self, error: &ServiceError) -> RefreshOutcome {
        self.step(Event::Failed(error))
    }

    fn step(&mut self, event: Event<'_>) -> RefreshOutcome {
        let failures = self.consecutive_failures().saturating_add(1);
        let mut surface_error = None;
        self.refresh = match (self.refresh, event) {
            (_, Event::Succeeded) => Refresh::Healthy { recovering: false },
            (refresh, Event::Failed(ServiceError::Cancelled | ServiceError::Closed)) => refresh,
            (refresh, Event::Failed(error)) => {
                let message = error.to_string();
                match (refresh, classify_refresh_error(error)) {
                    (_, RefreshErrorKind::SignedOut) => {
                        self.last_surfaced_error = None;
                        Refresh::Healthy { recovering: true }
                    }
                    (Refresh::Expired { .. }, _) => Refresh::Expired { failures },
                    (
                        Refresh::Healthy { .. } | Refresh::Failing { .. },
                        RefreshErrorKind::AuthExpired,
                    ) => {
                        self.last_surfaced_error = Some(message.clone());
                        surface_error = Some(message);
                        Refresh::Expired { failures }
                    }
                    (
                        Refresh::Healthy { .. } | Refresh::Failing { .. },
                        RefreshErrorKind::Transient,
                    ) => {
                        if self.last_surfaced_error.as_deref() != Some(message.as_str()) {
                            self.last_surfaced_error = Some(message.clone());
                            surface_error = Some(message);
                        }
                        let delay = self.next_delay().saturating_mul(2).min(MAX_BACKOFF);
                        Refresh::Failing { failures, delay }
                    }
                }
            }
            (_, Event::Reset { recovering }) => {
                self.last_surfaced_error = None;
                Refresh::Healthy { recovering }
            }
        };
        RefreshOutcome {
            next_delay: self.next_delay(),
            surface_error,
        }
    }
}

pub(crate) fn should_publish_account(
    result: &desktop_runtime::Result<()>,
    identity_changed: bool,
) -> bool {
    if identity_changed {
        return false;
    }
    match result {
        Ok(()) => true,
        Err(ServiceError::Closed | ServiceError::Cancelled) => false,
        Err(error) => matches!(classify_refresh_error(error), RefreshErrorKind::Transient),
    }
}

fn show_session_expired(cloud: CloudServices, cx: &mut App) {
    let message =
        crate::i18n::t_resolved("Your session has expired. Sign in again to reconnect.", cx);
    let sign_in = crate::i18n::t_resolved("Sign in again", cx);
    toasts::show(
        toasts::Toast::error(message.text)
            .locale(message.locale)
            .id(SESSION_EXPIRED_TOAST)
            .sticky()
            .keep_on_action()
            .localized_action(sign_in, move |_, cx| {
                let started = cloud.sign_in();
                cx.spawn(async move |cx| match started.await {
                    Ok(()) | Err(ServiceError::Cancelled | ServiceError::Closed) => {}
                    Err(error) => {
                        tracing::warn!(%error, "sign-in from the session-expired toast did not start");
                        cx.update(|cx| {
                            let failed =
                                crate::i18n::t_resolved("Couldn't open sign-in. Try again.", cx);
                            toasts::show(
                                toasts::Toast::error(failed.text)
                                    .locale(failed.locale)
                                    .id(failed.text),
                                cx,
                            );
                        });
                    }
                })
                .detach();
            }),
        cx,
    );
}

pub(super) fn watch(cloud: CloudServices, cx: &mut Context<ApplicationView>) {
    let mut identities = cloud.identities();
    let mut refresh_signals = cloud.refresh_signals();
    cx.spawn(async move |this, cx| {
        let mut state = AccountRefreshState::new();
        let mut run_now = true;
        let mut was_signed_in = identities.borrow().account_id.is_some();
        let mut expired_generation = None;
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            let identity_updated = identities.has_changed().unwrap_or(false);
            let identity = identities.borrow_and_update().clone();
            let _ = *refresh_signals.borrow_and_update();
            if expired_generation.is_some_and(|generation| generation != identity.generation) {
                expired_generation = None;
                cx.update(|cx| toasts::dismiss(SESSION_EXPIRED_TOAST, cx));
            }
            if identity_updated {
                state.step(Event::Reset { recovering: false });
                run_now = true;
            }

            if !paused && run_now {
                if identity.account_id.is_some() {
                    was_signed_in = true;
                    let result = cloud.refresh(false).await;
                    let identity_changed = identities.has_changed().unwrap_or(false)
                        || cloud.identity().generation != identity.generation;
                    let recovered = result.is_ok() && state.recovering();
                    if should_publish_account(&result, identity_changed) {
                        let _ = this.update(cx, |this, cx| {
                            let installed_client =
                                this.workspace.read(cx).automation_client().is_none()
                                    && cloud
                                        .automation_client_for_identity(&identity)
                                        .ok()
                                        .map(|client| {
                                            this.workspace.update(cx, |view, cx| {
                                                view.set_automation_client(Some(client), cx);
                                            });
                                        })
                                        .is_some();
                            cloud.publish_account(cx);
                            if installed_client {
                                this.refresh_brief_after_account_or_client(true, cx);
                            } else if recovered {
                                this.refresh_brief_after_integrations_changed(cx);
                            }
                        });
                    }
                    match result {
                        Ok(()) => {
                            state.record_success();
                            if expired_generation.take().is_some() {
                                cx.update(|cx| toasts::dismiss(SESSION_EXPIRED_TOAST, cx));
                            }
                        }
                        Err(ServiceError::Closed) => break,
                        Err(ServiceError::Cancelled) => {}
                        Err(_) if identity_changed => {
                            state.step(Event::Reset { recovering: false });
                            run_now = true;
                            continue;
                        }
                        Err(_) if refresh_signals.has_changed().unwrap_or(false) => {
                            let signal = *refresh_signals.borrow_and_update();
                            state.step(Event::Reset { recovering: true });
                            run_now = signal.run_immediately;
                            continue;
                        }
                        Err(error) => {
                            let outcome = state.record_failure(&error);
                            if let Some(message) = outcome.surface_error {
                                if classify_refresh_error(&error) == RefreshErrorKind::AuthExpired {
                                    expired_generation = Some(identity.generation);
                                    let cloud = cloud.clone();
                                    cx.update(|cx| show_session_expired(cloud, cx));
                                } else {
                                    let _ = this.update(cx, |this, cx| {
                                        this.status(&format!("Account refresh: {message}"), cx)
                                    });
                                }
                            } else {
                                tracing::warn!(
                                    %error,
                                    consecutive_failures = state.consecutive_failures(),
                                    next_delay = ?outcome.next_delay,
                                    "background account refresh failed"
                                );
                            }
                        }
                    }
                } else {
                    if was_signed_in {
                        let _ = cloud.refresh(false).await;
                        was_signed_in = false;
                    }
                    state.step(Event::Reset { recovering: false });
                }
            }

            if this.upgrade().is_none() {
                break;
            }
            if identities.has_changed().unwrap_or(false) {
                continue;
            }
            if refresh_signals.has_changed().unwrap_or(false) {
                let signal = *refresh_signals.borrow_and_update();
                state.reset();
                run_now = signal.run_immediately;
                continue;
            }

            let delay = if paused {
                BASE_INTERVAL
            } else {
                state.next_delay()
            };
            enum Wake {
                Identity,
                RefreshSignal,
                Timer,
                Closed,
            }
            let wake = {
                let identity_changed = pin!(identities.changed());
                let signal_changed = pin!(refresh_signals.changed());
                let wake_events = select(identity_changed, signal_changed);
                let timer = pin!(cx.background_executor().timer(delay));
                match select(wake_events, timer).await {
                    Either::Left((Either::Left((Ok(()), _)), _)) => Wake::Identity,
                    Either::Left((Either::Right((Ok(()), _)), _)) => Wake::RefreshSignal,
                    Either::Left((Either::Left((Err(_), _)) | Either::Right((Err(_), _)), _)) => {
                        Wake::Closed
                    }
                    Either::Right(_) => Wake::Timer,
                }
            };
            match wake {
                Wake::Identity => {
                    state.reset();
                    run_now = true;
                }
                Wake::RefreshSignal => {
                    let signal = *refresh_signals.borrow_and_update();
                    state.reset();
                    run_now = signal.run_immediately;
                }
                Wake::Closed => break,
                Wake::Timer => {
                    run_now = true;
                }
            }

            if this.upgrade().is_none() {
                break;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::product::cloud::{
        SESSION_EXPIRED,
        auth::{SESSION_EXPIRED_LOCAL, SIGN_IN_TO_CONTINUE, SIGN_IN_TO_RENEW},
    };

    fn failed(message: &str) -> ServiceError {
        ServiceError::Failed(message.into())
    }

    #[test]
    fn each_refresh_state_moves_on_each_event_as_the_table_says() {
        let healthy = |recovering| Refresh::Healthy { recovering };
        let failing = |failures, seconds| Refresh::Failing {
            failures,
            delay: Duration::from_secs(seconds),
        };
        let expired = |failures| Refresh::Expired { failures };
        let gateway = failed("Cloud service returned HTTP 502 Bad Gateway");
        let signed_out = failed(SIGN_IN_TO_CONTINUE);
        let session = failed(SESSION_EXPIRED);
        let transient = Event::Failed(&gateway);
        let auth = Event::Failed(&session);
        let gone = Event::Failed(&signed_out);
        let cancelled = Event::Failed(&ServiceError::Cancelled);
        let closed = Event::Failed(&ServiceError::Closed);
        let clear = Event::Reset { recovering: false };
        let keep = Event::Reset { recovering: true };
        let gateway_shown = Some(gateway.to_string());
        let session_shown = Some(SESSION_EXPIRED.to_string());
        let rows = [
            (healthy(false), Event::Succeeded, healthy(false), None),
            (healthy(false), cancelled, healthy(false), None),
            (
                healthy(false),
                transient,
                failing(1, 120),
                gateway_shown.clone(),
            ),
            (healthy(false), auth, expired(1), session_shown.clone()),
            (healthy(false), gone, healthy(true), None),
            (healthy(false), keep, healthy(true), None),
            (healthy(true), Event::Succeeded, healthy(false), None),
            (healthy(true), closed, healthy(true), None),
            (
                healthy(true),
                transient,
                failing(1, 120),
                gateway_shown.clone(),
            ),
            (healthy(true), clear, healthy(false), None),
            (failing(2, 240), Event::Succeeded, healthy(false), None),
            (failing(2, 240), cancelled, failing(2, 240), None),
            (
                failing(2, 240),
                transient,
                failing(3, 480),
                gateway_shown.clone(),
            ),
            (
                failing(5, 900),
                transient,
                failing(6, 900),
                gateway_shown.clone(),
            ),
            (failing(2, 240), auth, expired(3), session_shown.clone()),
            (failing(2, 240), gone, healthy(true), None),
            (failing(2, 240), clear, healthy(false), None),
            (failing(2, 240), keep, healthy(true), None),
            (expired(3), Event::Succeeded, healthy(false), None),
            (expired(3), closed, expired(3), None),
            (expired(3), transient, expired(4), None),
            (expired(3), auth, expired(4), None),
            (expired(3), gone, healthy(true), None),
            (expired(3), clear, healthy(false), None),
            (expired(3), keep, healthy(true), None),
        ];
        for (from, event, to, surfaced) in rows {
            let mut state = AccountRefreshState {
                refresh: from,
                last_surfaced_error: None,
            };
            let outcome = state.step(event);
            assert_eq!(state.refresh, to, "{from:?} on {event:?}");
            assert_eq!(
                outcome,
                RefreshOutcome {
                    next_delay: state.next_delay(),
                    surface_error: surfaced,
                },
                "{from:?} on {event:?}"
            );
        }

        let mut state = AccountRefreshState::new();
        state.record_failure(&gateway);
        state.reset();
        assert!(state.recovering());
        assert_eq!(state.refresh, healthy(true));
    }

    #[test]
    fn background_refresh_backs_off_and_deduplicates_consecutive_identical_errors() {
        let mut state = AccountRefreshState::new();
        assert_eq!(state.next_delay(), Duration::from_secs(60));

        let gateway = failed("Cloud service returned HTTP 502 Bad Gateway");
        let first = state.record_failure(&gateway);
        assert_eq!(
            first,
            RefreshOutcome {
                next_delay: Duration::from_secs(120),
                surface_error: Some("Cloud service returned HTTP 502 Bad Gateway".into()),
            }
        );

        let expected_delays = [240, 480, 900, 900];
        for seconds in expected_delays {
            let repeated = state.record_failure(&gateway);
            assert_eq!(
                repeated,
                RefreshOutcome {
                    next_delay: Duration::from_secs(seconds),
                    surface_error: None,
                }
            );
        }

        let offline = failed("Cloud request failed; retry when online");
        let changed = state.record_failure(&offline);
        assert_eq!(
            changed,
            RefreshOutcome {
                next_delay: MAX_BACKOFF,
                surface_error: Some("Cloud request failed; retry when online".into()),
            }
        );
        assert_eq!(
            state.record_failure(&offline),
            RefreshOutcome {
                next_delay: MAX_BACKOFF,
                surface_error: None,
            }
        );

        assert_eq!(
            state.record_success(),
            RefreshOutcome {
                next_delay: BASE_INTERVAL,
                surface_error: None,
            }
        );
        assert_eq!(
            state.record_failure(&offline),
            RefreshOutcome {
                next_delay: Duration::from_secs(120),
                surface_error: None,
            }
        );

        state.reset();
        assert_eq!(state.next_delay(), BASE_INTERVAL);
        assert_eq!(
            state.record_failure(&offline),
            RefreshOutcome {
                next_delay: Duration::from_secs(120),
                surface_error: Some("Cloud request failed; retry when online".into()),
            }
        );
    }

    #[test]
    fn a_failure_that_recurs_between_successful_refreshes_surfaces_once() {
        let mut state = AccountRefreshState::new();
        let malformed = failed("Malformed cloud response");
        assert_eq!(
            state.record_failure(&malformed).surface_error.as_deref(),
            Some("Malformed cloud response")
        );

        for _ in 0..5 {
            assert_eq!(state.record_success().next_delay, BASE_INTERVAL);
            assert_eq!(
                state.record_failure(&malformed),
                RefreshOutcome {
                    next_delay: Duration::from_secs(120),
                    surface_error: None,
                }
            );
        }

        state.record_success();
        assert_eq!(
            state.record_failure(&failed(SESSION_EXPIRED)).surface_error,
            Some(SESSION_EXPIRED.into())
        );
        state.record_success();
        assert_eq!(
            state.record_failure(&failed(SESSION_EXPIRED)).surface_error,
            Some(SESSION_EXPIRED.into())
        );
    }

    #[test]
    fn background_refresh_surfaces_auth_expiry_once_and_ignores_signed_out_or_cancelled() {
        let mut state = AccountRefreshState::new();

        assert_eq!(
            state.record_failure(&failed(SIGN_IN_TO_CONTINUE)),
            RefreshOutcome {
                next_delay: BASE_INTERVAL,
                surface_error: None,
            }
        );
        assert_eq!(
            state.record_failure(&ServiceError::Cancelled),
            RefreshOutcome {
                next_delay: BASE_INTERVAL,
                surface_error: None,
            }
        );
        assert_eq!(
            state.record_failure(&ServiceError::Closed),
            RefreshOutcome {
                next_delay: BASE_INTERVAL,
                surface_error: None,
            }
        );

        let expired = failed(SESSION_EXPIRED);
        assert_eq!(
            state.record_failure(&expired),
            RefreshOutcome {
                next_delay: MAX_BACKOFF,
                surface_error: Some(SESSION_EXPIRED.into()),
            }
        );

        for error in [
            expired.clone(),
            failed("Cloud request failed; retry when online"),
            failed(SIGN_IN_TO_RENEW),
            failed(SESSION_EXPIRED_LOCAL),
            expired.clone(),
        ] {
            assert_eq!(
                state.record_failure(&error),
                RefreshOutcome {
                    next_delay: MAX_BACKOFF,
                    surface_error: None,
                }
            );
        }

        state.reset();
        assert_eq!(
            state.record_failure(&expired),
            RefreshOutcome {
                next_delay: MAX_BACKOFF,
                surface_error: Some(SESSION_EXPIRED.into()),
            }
        );
    }

    #[test]
    fn account_publication_runs_on_sync_failures_while_honoring_identity_guard() {
        assert!(should_publish_account(&Ok(()), false));
        assert!(!should_publish_account(&Ok(()), true));

        let lapsed_pro_sync = Err(failed("This account does not have permission"));
        let gateway_502 = Err(failed("Cloud service returned HTTP 502 Bad Gateway"));
        assert!(should_publish_account(&lapsed_pro_sync, false));
        assert!(should_publish_account(&gateway_502, false));
        assert!(!should_publish_account(&lapsed_pro_sync, true));

        assert!(!should_publish_account(
            &Err(ServiceError::Cancelled),
            false
        ));
        assert!(!should_publish_account(&Err(ServiceError::Closed), false));
        assert!(!should_publish_account(
            &Err(failed(SIGN_IN_TO_CONTINUE)),
            false
        ));
        assert!(!should_publish_account(
            &Err(failed(SESSION_EXPIRED)),
            false
        ));
    }

    #[gpui::test]
    fn revoked_refresh_token_keeps_a_sign_in_again_toast_until_the_session_renews(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{
            sync::{Arc, Mutex},
            time::{SystemTime, UNIX_EPOCH},
        };

        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use futures::{StreamExt as _, executor::block_on, future::BoxFuture};
        use gpui::AppContext as _;
        use serde_json::json;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path, query_param},
        };
        use zeroize::Zeroizing;

        use crate::product::cloud::{
            CloudConfig, CloudHost, SecretNames, auth::SecureStore, host::Handoff,
        };

        #[derive(Default)]
        struct Store(Mutex<std::collections::HashMap<String, Zeroizing<String>>>);
        impl SecureStore for Store {
            fn read(
                &self,
                key: String,
            ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>>
            {
                let value = self.0.lock().unwrap().get(&key).cloned();
                Box::pin(async move { Ok(value) })
            }
            fn write(
                &self,
                key: String,
                value: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                self.0.lock().unwrap().insert(key, value);
                Box::pin(async { Ok(()) })
            }
            fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                self.0.lock().unwrap().remove(&key);
                Box::pin(async { Ok(()) })
            }
        }

        struct Host(futures::channel::mpsc::UnboundedSender<reqwest::Url>);
        impl CloudHost for Host {
            fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn hand_off(
                &self,
                url: reqwest::Url,
                _: Handoff,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                let _ = self.0.unbounded_send(url);
                Box::pin(async { Ok(()) })
            }
            fn copy_text(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn export_recovery(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn flush_editor(
                &self,
                _: desktop_runtime::SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        fn until(
            cx: &mut gpui::TestAppContext,
            toasts: &gpui::Entity<toasts::Toasts>,
            ready: impl Fn(&gpui::App) -> bool + 'static,
        ) {
            let (tx, rx) = futures::channel::oneshot::channel();
            let _observation = cx.update(|cx| {
                let mut tx = Some(tx);
                if ready(cx)
                    && let Some(tx) = tx.take()
                {
                    let _ = tx.send(());
                }
                cx.observe(toasts, move |_, cx| {
                    if ready(cx)
                        && let Some(tx) = tx.take()
                    {
                        let _ = tx.send(());
                    }
                })
            });
            cx.foreground_executor().block_test(rx).unwrap();
        }

        const ACCOUNT: &str = "11111111-1111-4111-8111-111111111111";
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let session = |expires_at: u64| {
            let claims = URL_SAFE_NO_PAD.encode(json!({"sub": ACCOUNT}).to_string());
            json!({
                "access_token": format!("header.{claims}.sig"),
                "refresh_token": "fixture-refresh",
                "token_type": "bearer",
                "expires_at": expires_at,
                "expires_in": 3600,
                "user": {
                    "id": ACCOUNT,
                    "email": "user@example.invalid",
                    "is_anonymous": false,
                    "aud": "authenticated",
                    "role": "authenticated",
                    "app_metadata": {},
                    "user_metadata": {},
                    "created_at": "2026-01-01T00:00:00Z"
                }
            })
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        let revoked = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "code": 400,
                    "error_code": "refresh_token_not_found",
                    "msg": "Invalid Refresh Token: Refresh Token Not Found"
                })))
                .mount_as_scoped(&server),
        );

        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: root.join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            block_on(state.changed()).unwrap();
        }
        let store = Arc::new(Store::default());
        rt.block_on(store.write(
            "expired-session:session".into(),
            Zeroizing::new(session(now.saturating_sub(300)).to_string()),
        ))
        .unwrap();
        let (hand_offs, mut handed_off) = futures::channel::mpsc::unbounded();
        let host = Arc::new(Host(hand_offs));
        let cloud = rt
            .block_on(CloudServices::new(
                runtime.clone(),
                CloudConfig {
                    supabase: server.uri().parse().unwrap(),
                    api: server.uri().parse().unwrap(),
                    web: server.uri().parse().unwrap(),
                    anon_key: "fixture-anon".into(),
                    callback: "anarlog-dev://auth/callback".parse().unwrap(),
                    secrets: SecretNames::Sandbox("expired-session".into()),
                    device_fingerprint: "fixture-device".into(),
                    device_name: "Fixture device".into(),
                },
                store.clone(),
                host,
            ))
            .unwrap();

        let view_runtime = runtime.clone();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                view_runtime,
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root.clone(),
                    database_dir: root.clone(),
                    pointer: Some(root.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let main_window: gpui::AnyWindowHandle = window.into();
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        cx.update(|cx| app.update(cx, |app, cx| app.watch_cloud(cloud.clone(), cx)));

        let toasts = cx.read(|cx| app.read(cx).toasts.clone());
        let offers_sign_in = {
            let toasts = toasts.clone();
            move |cx: &gpui::App| toasts.read(cx).has_active_action(SESSION_EXPIRED_TOAST)
        };
        until(cx, &toasts, offers_sign_in.clone());
        cx.executor().advance_clock(Duration::from_secs(30));
        cx.run_until_parked();
        assert!(
            cx.read(&offers_sign_in),
            "the expired session stays on screen"
        );

        let started = cx
            .update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    toasts::trigger_action(SESSION_EXPIRED_TOAST, window, cx)
                })
            })
            .unwrap();
        assert!(started);
        let sign_in = cx
            .foreground_executor()
            .block_test(handed_off.next())
            .unwrap();
        assert_eq!(sign_in.path(), "/auth");
        cx.run_until_parked();
        assert!(
            cx.read(&offers_sign_in),
            "sign-in can be retried until the session renews"
        );

        drop(revoked);
        let mut renewed = session(now.saturating_sub(300));
        renewed["refresh_token"] = json!("renewed-refresh");
        rt.block_on(store.write(
            "expired-session:session".into(),
            Zeroizing::new(renewed.to_string()),
        ))
        .unwrap();
        rt.block_on(
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .and(body_json(json!({"refresh_token": "renewed-refresh"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(session(now + 3600)))
                .mount(&server),
        );
        cloud.notify_manual_refresh(true);
        until(cx, &toasts, |cx| {
            !toasts::is_showing(SESSION_EXPIRED_TOAST, cx)
        });

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        drop(server);
        block_on(runtime.shutdown()).unwrap();
    }
}
