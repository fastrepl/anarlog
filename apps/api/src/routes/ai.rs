use crate::{PAID_ENTITLEMENTS, proxy, rate_limit};
use crate::{
    auth::{self, AuthState},
    env::RuntimeConfig,
    service::Region,
};
use anlg_api_auth::AuthContext;
use axum::{
    Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
};
use std::{num::NonZeroU32, sync::Arc, time::Duration};

pub(crate) async fn track_event_stream_session(
    State(gate): State<anlg_transcribe_proxy::SessionGate>,
    request: Request,
    next: Next,
) -> Response {
    let (is_event_stream, request) = proxy::classify_event_stream_request(request).await;
    if !is_event_stream {
        return next.run(request).await;
    }
    let permit = match gate.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return proxy::draining_replay_response(),
    };
    let response = next.run(request).await;
    proxy::attach_permit_to_response(response, permit)
}

async fn identify_llm_account(mut request: Request, next: Next) -> Response {
    if let Some(account) = request
        .extensions()
        .get::<AuthContext>()
        .map(|auth| llm_account(&auth.claims))
    {
        request.extensions_mut().insert(account);
    }
    next.run(request).await
}

fn llm_account(claims: &anlg_api_auth::Claims) -> anlg_llm_proxy::LlmAccount {
    let plan = if !claims.is_paid() {
        anlg_llm_proxy::LlmPlan::Free
    } else if claims.has_active_trial() {
        anlg_llm_proxy::LlmPlan::Trial
    } else {
        anlg_llm_proxy::LlmPlan::Paid
    };
    anlg_llm_proxy::LlmAccount {
        user_id: claims.sub.clone(),
        plan,
    }
}

pub(crate) fn llm_rate_limit_builder() -> rate_limit::RateLimitStateBuilder {
    rate_limit::RateLimitState::builder()
        .pro(
            governor::Quota::with_period(Duration::from_secs(1))
                .unwrap()
                .allow_burst(NonZeroU32::new(30).unwrap()),
        )
        .free(
            governor::Quota::with_period(Duration::from_hours(12))
                .unwrap()
                .allow_burst(NonZeroU32::new(5).unwrap()),
        )
}

pub(crate) fn router(
    env: &RuntimeConfig,
    session_gate: anlg_transcribe_proxy::SessionGate,
    analytics: Arc<anlg_analytics::AnalyticsClient>,
) -> Router {
    build_ai_routes(
        env,
        session_gate,
        analytics,
        llm_rate_limit_builder().build(),
    )
}

pub(crate) fn build_ai_routes(
    env: &RuntimeConfig,
    session_gate: anlg_transcribe_proxy::SessionGate,
    analytics: Arc<anlg_analytics::AnalyticsClient>,
    llm_rate_limit: rate_limit::RateLimitState,
) -> Router {
    let mut llm_config =
        anlg_llm_proxy::LlmProxyConfig::new(env.llm.as_ref().expect("AI configuration resolved"))
            .with_analytics(analytics.clone())
            .with_spend_ledger(anlg_llm_proxy::SpendLedger::new(
                &env.supabase.supabase_url,
                &env.supabase.supabase_service_role_key,
            ));
    let mut stt_config = anlg_transcribe_proxy::SttProxyConfig::new(
        env.stt.as_ref().expect("AI configuration resolved"),
        &env.supabase,
    )
    .with_anarlog_routing(anlg_transcribe_proxy::AnarlogRoutingConfig::default())
    .with_analytics(analytics.clone());
    if env.anarlog_region == Region::Eu {
        llm_config = llm_config.with_eu_residency();
        stt_config = stt_config.with_eu_residency();
    }

    let stt_rate_limit = rate_limit::RateLimitState::builder()
        .pro(
            governor::Quota::with_period(Duration::from_mins(5))
                .unwrap()
                .allow_burst(NonZeroU32::new(20).unwrap()),
        )
        .free(
            governor::Quota::with_period(Duration::from_hours(24))
                .unwrap()
                .allow_burst(NonZeroU32::new(3).unwrap()),
        )
        .build();
    let auth_state = AuthState::new(&env.supabase.supabase_url);
    let auth_state_paid = auth_state.clone().with_required_entitlements(
        PAID_ENTITLEMENTS
            .iter()
            .map(|value| (*value).to_string())
            .collect(),
    );
    let research_config = env.research.clone();
    let pyannote_config = env
        .pyannote
        .as_ref()
        .map(anlg_api_pyannote::PyannoteConfig::new);
    let callbacks = Router::new().nest(
        "/stt",
        anlg_transcribe_proxy::callback_router(stt_config.clone()),
    );
    let paid_routes = if research_config.is_none() && pyannote_config.is_none() {
        Router::new()
    } else {
        let mut routes = Router::new();
        if let Some(config) = research_config {
            routes = routes.merge(anlg_api_research::router(config));
        }
        if let Some(config) = pyannote_config {
            routes = routes.nest("/pyannote", anlg_api_pyannote::router(config));
        }
        routes
            .route_layer(middleware::from_fn(auth::sentry_and_analytics))
            .route_layer(middleware::from_fn_with_state(
                auth_state_paid.clone(),
                auth::require_auth,
            ))
    };

    let stt_routes = Router::new()
        .merge(anlg_transcribe_proxy::listen_router_with_session_gate(
            stt_config.clone(),
            session_gate.clone(),
        ))
        .nest(
            "/stt",
            anlg_transcribe_proxy::router_with_session_gate(stt_config, session_gate.clone()),
        )
        .route_layer(middleware::from_fn_with_state(
            stt_rate_limit,
            rate_limit::rate_limit,
        ));

    let llm_completion_routes = Router::new()
        .merge(anlg_llm_proxy::chat_completions_router(llm_config.clone()))
        .nest(
            "/llm",
            anlg_llm_proxy::completions_router(llm_config.clone()),
        )
        .route_layer(middleware::from_fn_with_state(
            llm_rate_limit,
            rate_limit::rate_limit,
        ))
        .route_layer(middleware::from_fn_with_state(
            session_gate,
            track_event_stream_session,
        ))
        .route_layer(middleware::from_fn(identify_llm_account));
    let llm_models_route = Router::new()
        .nest("/llm", anlg_llm_proxy::models_router(llm_config))
        .route_layer(middleware::from_fn(identify_llm_account));

    let authenticated = stt_routes
        .merge(llm_completion_routes)
        .merge(llm_models_route)
        .route_layer(middleware::from_fn(auth::sentry_and_analytics))
        .route_layer(middleware::from_fn_with_state(
            auth_state,
            auth::require_auth,
        ));
    authenticated.merge(paid_routes).merge(callbacks)
}
