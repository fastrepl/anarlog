//! Periodic background cloud account refresh with bounded exponential backoff,
//! error deduplication, and immediate reset on sign-in or manual refresh.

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccountRefreshState {
    consecutive_failures: u32,
    next_delay: Duration,
    last_surfaced_error: Option<String>,
    needs_reauth: bool,
}

impl AccountRefreshState {
    pub(crate) fn new() -> Self {
        Self {
            consecutive_failures: 0,
            next_delay: BASE_INTERVAL,
            last_surfaced_error: None,
            needs_reauth: false,
        }
    }

    pub(crate) fn next_delay(&self) -> Duration {
        self.next_delay
    }

    pub(crate) fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub(crate) fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.next_delay = BASE_INTERVAL;
        self.last_surfaced_error = None;
        self.needs_reauth = false;
    }

    /// Keeps the last surfaced error: a failure that comes back between successful refreshes,
    /// such as one tied to the periodic credential renewal, would otherwise toast every time.
    pub(crate) fn record_success(&mut self) -> RefreshOutcome {
        self.consecutive_failures = 0;
        self.next_delay = BASE_INTERVAL;
        self.needs_reauth = false;
        RefreshOutcome {
            next_delay: self.next_delay,
            surface_error: None,
        }
    }

    pub(crate) fn record_failure(&mut self, error: &ServiceError) -> RefreshOutcome {
        if matches!(error, ServiceError::Cancelled | ServiceError::Closed) {
            return RefreshOutcome {
                next_delay: self.next_delay,
                surface_error: None,
            };
        }
        match classify_refresh_error(error) {
            RefreshErrorKind::SignedOut => {
                self.reset();
                RefreshOutcome {
                    next_delay: self.next_delay,
                    surface_error: None,
                }
            }
            RefreshErrorKind::AuthExpired => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.next_delay = MAX_BACKOFF;
                if self.needs_reauth {
                    return RefreshOutcome {
                        next_delay: self.next_delay,
                        surface_error: None,
                    };
                }
                self.needs_reauth = true;
                let message = error.to_string();
                self.last_surfaced_error = Some(message.clone());
                RefreshOutcome {
                    next_delay: self.next_delay,
                    surface_error: Some(message),
                }
            }
            RefreshErrorKind::Transient => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.next_delay = self.next_delay.saturating_mul(2).min(MAX_BACKOFF);
                if self.needs_reauth {
                    return RefreshOutcome {
                        next_delay: self.next_delay,
                        surface_error: None,
                    };
                }
                let message = error.to_string();
                let surface_error = if self.last_surfaced_error.as_deref() == Some(message.as_str())
                {
                    None
                } else {
                    self.last_surfaced_error = Some(message.clone());
                    Some(message)
                };
                RefreshOutcome {
                    next_delay: self.next_delay,
                    surface_error,
                }
            }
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

/// Shipping's session-expired toast: it stays, even after its action starts sign-in, until the
/// session renews or the account changes, because every cloud feature fails until then.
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
        let mut had_failure = false;
        // The identity generation whose session-expired toast is showing.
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
                state.reset();
                had_failure = false;
                run_now = true;
            }

            if !paused && run_now {
                if identity.account_id.is_some() {
                    was_signed_in = true;
                    let result = cloud.refresh(false).await;
                    let identity_changed = identities.has_changed().unwrap_or(false)
                        || cloud.identity().generation != identity.generation;
                    // Publish account claims even when CloudSync resumption fails (for example,
                    // after Pro lapses or replica credentials return 502) so plan-gated screens
                    // stay aligned with the renewed token.
                    let recovered = result.is_ok() && had_failure;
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
                            had_failure = false;
                            state.record_success();
                            if expired_generation.take().is_some() {
                                cx.update(|cx| toasts::dismiss(SESSION_EXPIRED_TOAST, cx));
                            }
                        }
                        Err(ServiceError::Closed) => break,
                        Err(ServiceError::Cancelled) => {}
                        Err(_) if identity_changed => {
                            had_failure = false;
                            state.reset();
                            run_now = true;
                            continue;
                        }
                        Err(_) if refresh_signals.has_changed().unwrap_or(false) => {
                            let signal = *refresh_signals.borrow_and_update();
                            had_failure = true;
                            state.reset();
                            run_now = signal.run_immediately;
                            continue;
                        }
                        Err(error) => {
                            had_failure = true;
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
                    had_failure = false;
                    state.reset();
                }
            }

            if this.upgrade().is_none() {
                break;
            }
            if identities.has_changed().unwrap_or(false) {
                state.reset();
                run_now = true;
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

        // A meaningfully different error surfaces once, then deduplicates again while staying capped.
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

        // Success resets delay immediately to 60s; the same error coming back stays quiet.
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

        // Fresh sign-in / manual refresh resets delay immediately to 60s and re-arms reporting.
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

        // Session expiry after a recovery still asks to sign in again.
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

        // Signed-out and cancellation errors never surface toasts or escalate backoff.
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

        // Session expiry surfaces once and jumps directly to the max backoff cap.
        let expired = failed(SESSION_EXPIRED);
        assert_eq!(
            state.record_failure(&expired),
            RefreshOutcome {
                next_delay: MAX_BACKOFF,
                surface_error: Some(SESSION_EXPIRED.into()),
            }
        );

        // Repeated auth expiry (even via alternate expiry messages) or transient errors
        // while needing re-auth do not re-emit toasts.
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

        // Fresh sign-in / manual refresh re-arms notifications and restores the 60s interval.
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

        // CloudSync permission rejection (e.g. lapsed Pro) and gateway 502 still publish
        // renewed account claims for the unchanged identity.
        let lapsed_pro_sync = Err(failed("This account does not have permission"));
        let gateway_502 = Err(failed("Cloud service returned HTTP 502 Bad Gateway"));
        assert!(should_publish_account(&lapsed_pro_sync, false));
        assert!(should_publish_account(&gateway_502, false));
        assert!(!should_publish_account(&lapsed_pro_sync, true));

        // Cancelled, closed, signed-out, and expired-session errors skip publication.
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

        // Supabase never accepts a rejected refresh token again, so the session renews with a new
        // one, stored by a finished sign-in or another app sharing the session.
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
