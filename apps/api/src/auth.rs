use axum::{extract::Request, middleware::Next, response::Response};

use anlg_api_auth::AuthContext;
pub use anlg_api_auth::{AuthState, require_auth};

pub async fn sentry_and_analytics(mut request: Request, next: Next) -> Response {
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

    if request
        .headers()
        .get(anlg_analytics::USAGE_DATA_HEADER)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"off"))
    {
        request
            .extensions_mut()
            .insert(anlg_analytics::AnalyticsOptOut);
    }

    next.run(request).await
}
