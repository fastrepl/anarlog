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
        if sentry::types::Uuid::parse_str(&user_id).is_ok() {
            let account = user_id.clone();
            // NewSentryLayer gives each request its own hub, so the processor stays on this
            // request. Unlike the scope user, event processors never reach its transaction.
            sentry::configure_scope(|scope| {
                scope.add_event_processor(move |mut event| {
                    event.user = Some(sentry::User {
                        id: Some(account.clone()),
                        ..Default::default()
                    });
                    Some(event)
                });
            });
        }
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
