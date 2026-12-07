mod ai;
mod billing;
mod core;
mod sync;

use axum::Router;

pub(super) use ai::router as ai;
#[cfg(test)]
pub(super) use ai::{build_ai_routes, llm_rate_limit_builder, track_event_stream_session};
pub(super) use billing::router as billing;
pub(super) use core::router as core;
pub(super) use sync::router as sync;
#[cfg(test)]
pub(super) use sync::{SyncLiveSessionGate, build_sync_routes};

fn subscription_aliases(router: Router) -> Router {
    Router::new()
        .nest("/subscription", router.clone())
        .nest("/rpc", router.clone())
        .nest("/billing", router)
}
