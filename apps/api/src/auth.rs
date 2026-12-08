use axum::{extract::Request, middleware::Next, response::Response};

use anlg_api_auth::AuthContext;
pub use anlg_api_auth::{AuthState, require_auth};

pub async fn sentry_and_analytics(mut request: Request, next: Next) -> Response {
    if let Some(auth) = request.extensions().get::<AuthContext>() {
        let user_id = auth.claims.sub.clone();
        request
            .extensions_mut()
            .insert(anlg_analytics::AuthenticatedUserId(user_id));
    }

    next.run(request).await
}
