//! Periodic background cloud account refresh with bounded exponential backoff,
//! consecutive-error deduplication, and immediate reset on sign-in or manual refresh.

use std::{pin::pin, time::Duration};

use desktop_runtime::ServiceError;
use futures::future::{Either, select};
use gpui::Context;

use super::ApplicationView;
use crate::product::cloud::{
    CloudServices, RefreshErrorKind, auth::SecureAuthProvider, classify_refresh_error,
};

pub(crate) const BASE_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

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

    pub(crate) fn record_success(&mut self) -> RefreshOutcome {
        self.reset();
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
                let surface_error = (self.last_surfaced_error.as_deref() != Some(message.as_str()))
                    .then(|| message.clone());
                self.last_surfaced_error = Some(message);
                RefreshOutcome {
                    next_delay: self.next_delay,
                    surface_error,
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

pub(super) fn watch(cloud: CloudServices, cx: &mut Context<ApplicationView>) {
    let mut identities = cloud.identities();
    let mut refresh_signals = cloud.refresh_signals();
    cx.spawn(async move |this, cx| {
        let mut state = AccountRefreshState::new();
        let mut run_now = true;
        let mut was_signed_in = identities.borrow().account_id.is_some();
        let mut had_failure = false;
        loop {
            let paused = this
                .update(cx, |this, _| this.writers_paused || this.closing)
                .unwrap_or(true);
            let identity_updated = identities.has_changed().unwrap_or(false);
            let identity = identities.borrow_and_update().clone();
            let _ = *refresh_signals.borrow_and_update();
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
                                let _ = this.update(cx, |this, cx| {
                                    this.status(&format!("Account refresh: {message}"), cx)
                                });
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

        // Success resets delay immediately to 60s and re-arms identical errors.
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
                surface_error: Some("Cloud request failed; retry when online".into()),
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
}
