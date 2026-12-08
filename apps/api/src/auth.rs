use axum::{extract::Request, middleware::Next, response::Response};

use anlg_api_auth::AuthContext;
pub use anlg_api_auth::{AuthState, require_auth};

const DEVICE_FINGERPRINT_HEADER: &str = "x-device-fingerprint";

pub async fn sentry_and_analytics(mut request: Request, next: Next) -> Response {
    let device_fingerprint = request
        .headers()
        .get(DEVICE_FINGERPRINT_HEADER)
        .and_then(|h| h.to_str().ok())
        .map(String::from);

    if let Some(auth) = request.extensions().get::<AuthContext>() {
        let user_id = auth.claims.sub.clone();
        // NewSentryLayer gives each request its own hub, so this user stays on this request.
        sentry::configure_scope(|scope| {
            scope.set_user(Some(sentry::User {
                id: Some(user_id.clone()),
                ..Default::default()
            }));
        });
        request
            .extensions_mut()
            .insert(anlg_analytics::AuthenticatedUserId(user_id));
    }

    if let Some(fingerprint) = device_fingerprint {
        request
            .extensions_mut()
            .insert(anlg_analytics::DeviceFingerprint(fingerprint));
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Router, body::Body, http::Request, middleware, routing::get};
    use sentry::integrations::tower::NewSentryLayer;
    use tower::ServiceExt;

    use super::*;

    #[derive(Default)]
    struct Outbox(Mutex<Vec<sentry::protocol::Event<'static>>>);

    impl sentry::Transport for Outbox {
        fn send_envelope(&self, envelope: sentry::Envelope) {
            if let Some(event) = envelope.event() {
                self.0.lock().unwrap().push(event.clone());
            }
        }
    }

    async fn sign_in(mut request: Request<Body>, next: Next) -> Response {
        let sub = request
            .headers()
            .get("x-test-sub")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(sub) = sub {
            request.extensions_mut().insert(AuthContext {
                token: "token".to_string(),
                claims: anlg_api_auth::Claims {
                    sub,
                    email: Some("person@example.com".to_string()),
                    entitlements: Vec::new(),
                    subscription_status: None,
                    trial_end: None,
                    has_payment_method: None,
                    referral_extension: None,
                },
            });
        }
        next.run(request).await
    }

    #[tokio::test]
    async fn errors_carry_only_the_account_id_of_the_request_that_raised_them() {
        let outbox = Arc::new(Outbox::default());
        let _guard = sentry::init((
            "https://public@example.ingest.sentry.io/1",
            sentry::ClientOptions {
                transport: Some(Arc::new(outbox.clone())),
                before_send: Some(Arc::new(anlg_user_error::sanitize_sentry_event)),
                ..Default::default()
            },
        ));
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    sentry::capture_message("request_failed", sentry::Level::Error);
                }),
            )
            .route_layer(middleware::from_fn(sentry_and_analytics))
            .layer(middleware::from_fn(sign_in))
            .layer(NewSentryLayer::<Request<Body>>::new_from_top());
        let account = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";

        let signed_in = Request::get("/")
            .header("x-test-sub", account)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(signed_in).await.unwrap();
        app.oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        let events = outbox.0.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].user,
            Some(sentry::User {
                id: Some(account.to_string()),
                ..Default::default()
            })
        );
        assert_eq!(events[1].user, None);
    }
}
