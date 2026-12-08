mod anarlog;
mod passthrough;
mod session;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    extract::{
        FromRequestParts, State, WebSocketUpgrade,
        ws::{CloseFrame, Message as WsMessage, WebSocket},
    },
    http::{HeaderName, StatusCode, header::RETRY_AFTER, request::Parts},
    response::{IntoResponse, Response},
};
use owhisper_client::Provider;
use sentry::SentryFutureExt;

use crate::anarlog_routing::{RoutingMode, should_use_anarlog_routing};
use crate::provider_selector::SelectedProvider;
use crate::query_params::{QueryParams, QueryValue};
use crate::relay::{
    OnCloseCallback, StartupFailoverMode, StreamingProxy, StreamingRunOutcome,
    TerminalProviderError,
};
use crate::session_gate::SessionPermit;

use super::AppState;

use anlg_analytics::{AnalyticsOptOut, AuthenticatedUserId};

pub enum ProxyBuildError {
    SessionInitFailed(String),
    ProxyError(crate::ProxyError),
}

impl From<crate::ProxyError> for ProxyBuildError {
    fn from(error: crate::ProxyError) -> Self {
        Self::ProxyError(error)
    }
}

pub fn parse_param<T: std::str::FromStr>(params: &QueryParams, key: &str, default: T) -> T {
    params
        .get_first(key)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Clone)]
pub struct AnalyticsContext {
    pub user_id: Option<String>,
    pub opted_out: bool,
}

pub struct DrainPermit(SessionPermit);

impl FromRequestParts<AppState> for DrainPermit {
    type Rejection = Response;

    async fn from_request_parts(
        _parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match state.session_gate.try_acquire() {
            Ok(permit) => Ok(Self(permit)),
            Err(_) => {
                tracing::info!("stt_ws_rejected_draining");
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    [
                        (RETRY_AFTER, "2"),
                        (HeaderName::from_static("fly-replay"), "elsewhere=true"),
                    ],
                    "server is draining existing sessions",
                )
                    .into_response())
            }
        }
    }
}

pub fn build_on_close_callback(
    config: &crate::config::SttProxyConfig,
    provider: Provider,
    analytics_ctx: &AnalyticsContext,
) -> Option<OnCloseCallback> {
    if analytics_ctx.opted_out {
        return None;
    }
    let analytics = config.analytics.as_ref()?.clone();
    let provider_name = format!("{:?}", provider).to_lowercase();
    let user_id = analytics_ctx.user_id.clone();

    Some(Arc::new(move |duration| {
        let analytics = analytics.clone();
        let provider_name = provider_name.clone();
        let user_id = user_id.clone();
        Box::pin(async move {
            analytics
                .report_stt(crate::analytics::SttEvent {
                    user_id,
                    provider: provider_name,
                    duration,
                })
                .await;
        }) as Pin<Box<dyn Future<Output = ()> + Send>>
    }))
}

impl<S> FromRequestParts<S> for AnalyticsContext
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let user_id = parts
            .extensions
            .get::<AuthenticatedUserId>()
            .map(|id| id.0.clone());
        let opted_out = parts.extensions.get::<AnalyticsOptOut>().is_some();
        Ok(AnalyticsContext { user_id, opted_out })
    }
}

enum LiveCandidate {
    Ready {
        provider: Provider,
        proxy: Box<StreamingProxy>,
    },
    Deferred {
        selected: SelectedProvider,
    },
}

impl LiveCandidate {
    fn provider(&self) -> Provider {
        match self {
            Self::Ready { provider, .. } => *provider,
            Self::Deferred { selected } => selected.provider(),
        }
    }
}

fn record_session_observability(
    span: &tracing::Span,
    provider: Provider,
    is_anarlog_routing: bool,
    params: &QueryParams,
) {
    let provider_name = format!("{:?}", provider).to_lowercase();
    let routing_strategy = if is_anarlog_routing {
        "anarlog"
    } else {
        "direct"
    };
    let model = super::model_resolution::telemetry_model(provider, params.get_first("model"));
    let sample_rate: u32 = parse_param(params, "sample_rate", 16000);
    let channels: u8 = parse_param(params, "channels", 1);
    let languages = params.get_languages();
    let languages_str = languages
        .iter()
        .map(|l| l.iso639().to_string())
        .collect::<Vec<_>>()
        .join(",");

    span.record("anarlog.stt.provider.name", provider_name.as_str());
    span.record("anarlog.stt.routing_strategy", routing_strategy);
    span.record("anarlog.stt.model", model);
    span.record("anarlog.audio.sample_rate_hz", sample_rate);
    span.record("anarlog.audio.channel_count", channels as i64);
    if !languages_str.is_empty() {
        span.record("anarlog.stt.language_codes", languages_str.as_str());
    }

    tracing::info!(
        parent: span,
        anarlog.stt.provider.name = %provider_name,
        anarlog.stt.routing_strategy = %routing_strategy,
        anarlog.stt.model = %model,
        anarlog.audio.sample_rate_hz = sample_rate,
        anarlog.audio.channel_count = channels,
        "stt_ws_session_started"
    );

    sentry::configure_scope(|scope| {
        scope.set_tag("anarlog.stt.provider.name", &provider_name);
        scope.set_tag("anarlog.stt.routing_strategy", routing_strategy);
        scope.set_tag("anarlog.stt.model", model);
        let languages: Vec<_> = languages.iter().map(|l| l.iso639().to_string()).collect();
        if !languages.is_empty() {
            scope.set_tag("anarlog.stt.language_codes", languages.join(","));
        }

        let keywords = params
            .get("keyword")
            .or_else(|| params.get("keywords"))
            .map(|v| match v {
                QueryValue::Single(s) => s.split(',').count(),
                QueryValue::Multi(vec) => vec.len(),
            })
            .unwrap_or(0);

        let mut ctx = BTreeMap::new();
        ctx.insert("anarlog.audio.sample_rate_hz".into(), sample_rate.into());
        ctx.insert("anarlog.audio.channel_count".into(), channels.into());
        ctx.insert("anarlog.stt.keyword_count".into(), keywords.into());
        ctx.insert("anarlog.stt.language_count".into(), languages.len().into());
        scope.set_context("anarlog.stt.request", sentry::protocol::Context::Other(ctx));
    });
}

fn record_selection_failure(span: &tracing::Span, resp: Response) -> Response {
    span.record("http.response.status_code", resp.status().as_u16() as i64);
    anlg_observability::mark_span_as_error(span, "provider_selection_failed");
    tracing::warn!(
        parent: span,
        error.type = "provider_selection_failed",
        "stt_provider_selection_failed"
    );
    resp
}

fn record_session_init_failure(span: &tracing::Span, provider: Provider) -> Response {
    span.record(
        "http.response.status_code",
        StatusCode::BAD_GATEWAY.as_u16() as i64,
    );
    anlg_observability::mark_span_as_error(span, "session_init_failed");
    tracing::error!(
        parent: span,
        error.type = "session_init_failed",
        anarlog.stt.provider.name = ?provider,
        "session_init_failed"
    );
    sentry::configure_scope(|scope| {
        scope.set_tag("error.type", "session_init_failed");
    });
    (StatusCode::BAD_GATEWAY, "provider session unavailable").into_response()
}

fn proxy_error_terminal_error(err: &crate::ProxyError) -> TerminalProviderError {
    match err {
        crate::ProxyError::ConnectionTimeout => {
            TerminalProviderError::synthetic(504, "provider connection timed out")
        }
        crate::ProxyError::ConnectionFailed(_) => {
            TerminalProviderError::synthetic(502, "provider connection failed")
        }
        crate::ProxyError::InvalidRequest(_) => {
            TerminalProviderError::synthetic(400, "invalid provider request")
        }
    }
}

async fn send_terminal_provider_error(
    mut socket: WebSocket,
    provider: &str,
    error: TerminalProviderError,
) {
    let payload = error.serialized_payload(provider);
    let _ = socket.send(WsMessage::Text(payload.into())).await;
    let _ = socket
        .send(WsMessage::Close(Some(CloseFrame {
            code: error.close_code,
            reason: error.close_reason.into(),
        })))
        .await;
}

enum RecordedFailure {
    None,
    Synthetic {
        provider: String,
        error: TerminalProviderError,
    },
    WithheldProviderError {
        provider: String,
        error: TerminalProviderError,
    },
}

impl RecordedFailure {
    fn failover_mode_for(&self, remaining: usize) -> StartupFailoverMode {
        if remaining > 0 {
            StartupFailoverMode::FailoverWithReplay
        } else if !matches!(self, Self::None) {
            StartupFailoverMode::ReportPreCommitFailure
        } else {
            StartupFailoverMode::Disabled
        }
    }

    fn record_synthetic(&mut self, provider: String, error: TerminalProviderError) {
        if !matches!(self, Self::WithheldProviderError { .. }) {
            *self = Self::Synthetic { provider, error };
        }
    }

    fn record_withheld(&mut self, provider: String, error: TerminalProviderError) {
        *self = Self::WithheldProviderError { provider, error };
    }

    fn into_connect_failure_error(
        self,
        provider: String,
        connect_error: TerminalProviderError,
    ) -> (String, TerminalProviderError) {
        match self {
            Self::WithheldProviderError { provider, error } => (provider, error),
            Self::None | Self::Synthetic { .. } => (provider, connect_error),
        }
    }

    fn into_exhaustion_error(self) -> (String, TerminalProviderError) {
        match self {
            Self::WithheldProviderError { provider, error }
            | Self::Synthetic { provider, error } => (provider, error),
            Self::None => (
                "anarlog".to_string(),
                TerminalProviderError::synthetic(503, "provider unavailable"),
            ),
        }
    }
}

fn handle_upgrade_with_failover(
    ws: WebSocketUpgrade,
    permit: SessionPermit,
    candidates: Vec<LiveCandidate>,
    state: AppState,
    params: QueryParams,
    analytics_ctx: AnalyticsContext,
) -> Response {
    let hub = sentry::Hub::current();
    ws.on_upgrade(move |socket| {
        async move {
            let _permit = permit;
            let total = candidates.len();
            let mut client_socket = Some(socket);
            let mut replay_messages = Vec::new();
            let mut recorded_failure = RecordedFailure::None;

            for (attempt, candidate) in candidates.into_iter().enumerate() {
                let remaining = total - attempt - 1;
                let (provider, proxy) = match candidate {
                    LiveCandidate::Ready { provider, proxy } => (provider, *proxy),
                    LiveCandidate::Deferred { selected } => {
                        let provider = selected.provider();
                        let provider_name = format!("{:?}", provider).to_lowercase();
                        match anarlog::build_proxy(
                            &state,
                            &selected,
                            &params,
                            analytics_ctx.clone(),
                        )
                        .await
                        {
                            Ok(proxy) => (provider, proxy),
                            Err(ProxyBuildError::SessionInitFailed(_)) => {
                                tracing::warn!(
                                    error.type = "session_init_failed",
                                    anarlog.stt.provider.name = %provider_name,
                                    anarlog.attempt.number = attempt + 1,
                                    anarlog.remaining_provider_count = remaining,
                                    "streaming_session_init_failed_trying_next"
                                );
                                recorded_failure.record_synthetic(
                                    provider_name,
                                    TerminalProviderError::synthetic(
                                        502,
                                        "provider session unavailable",
                                    ),
                                );
                                continue;
                            }
                            Err(ProxyBuildError::ProxyError(_)) => {
                                tracing::warn!(
                                    error.type = "invalid_provider_request",
                                    anarlog.stt.provider.name = %provider_name,
                                    anarlog.attempt.number = attempt + 1,
                                    anarlog.remaining_provider_count = remaining,
                                    "streaming_candidate_build_failed_trying_next"
                                );
                                recorded_failure.record_synthetic(
                                    provider_name,
                                    TerminalProviderError::synthetic(
                                        400,
                                        "invalid provider request",
                                    ),
                                );
                                continue;
                            }
                        }
                    }
                };

                let provider_name = format!("{:?}", provider).to_lowercase();
                match proxy.connect().await {
                    Ok(connected) => {
                        if attempt > 0 {
                            tracing::info!(
                                anarlog.stt.provider.name = %provider_name,
                                anarlog.attempt.number = attempt + 1,
                                "streaming_upstream_fallback_succeeded"
                            );
                            sentry::configure_scope(|scope| {
                                scope.set_tag("anarlog.stt.provider.name", &provider_name);
                            });
                        }
                        let Some(socket) = client_socket.take() else {
                            return;
                        };
                        let failover_mode = recorded_failure.failover_mode_for(remaining);
                        match connected
                            .run_with_failover(
                                socket,
                                std::mem::take(&mut replay_messages),
                                failover_mode,
                            )
                            .await
                        {
                            StreamingRunOutcome::Finished => return,
                            StreamingRunOutcome::RetryableStartupFailure {
                                client_socket: recovered_socket,
                                replay_messages: recovered_messages,
                                error_type,
                                terminal_error,
                            } => {
                                if remaining > 0 {
                                    tracing::warn!(
                                        error.type = error_type,
                                        anarlog.stt.provider.name = %provider_name,
                                        anarlog.attempt.number = attempt + 1,
                                        anarlog.remaining_provider_count = remaining,
                                        "streaming_upstream_startup_failed_trying_next"
                                    );
                                } else {
                                    tracing::warn!(
                                        error.type = error_type,
                                        anarlog.stt.provider.name = %provider_name,
                                        anarlog.attempt.number = attempt + 1,
                                        anarlog.remaining_provider_count = remaining,
                                        "streaming_upstream_startup_failed"
                                    );
                                }
                                if let Some(error) = terminal_error {
                                    recorded_failure.record_withheld(provider_name, error);
                                } else {
                                    recorded_failure.record_synthetic(
                                        provider_name,
                                        TerminalProviderError::synthetic(
                                            503,
                                            "provider unavailable",
                                        ),
                                    );
                                }
                                client_socket = Some(*recovered_socket);
                                replay_messages = recovered_messages;
                                continue;
                            }
                        }
                    }
                    Err(err) => {
                        let error_type = match err {
                            crate::ProxyError::ConnectionTimeout => "upstream_connect_timeout",
                            crate::ProxyError::ConnectionFailed(_) => "upstream_connect_failed",
                            crate::ProxyError::InvalidRequest(_) => "invalid_provider_request",
                        };
                        let can_failover = matches!(
                            err,
                            crate::ProxyError::ConnectionFailed(_)
                                | crate::ProxyError::ConnectionTimeout
                        );
                        let connect_error = proxy_error_terminal_error(&err);

                        if can_failover && remaining > 0 {
                            tracing::warn!(
                                error.type = error_type,
                                anarlog.stt.provider.name = %provider_name,
                                anarlog.attempt.number = attempt + 1,
                                anarlog.remaining_provider_count = remaining,
                                "streaming_upstream_connect_failed_trying_next"
                            );
                            recorded_failure.record_synthetic(provider_name, connect_error);
                            continue;
                        }

                        tracing::error!(
                            error.type = "websocket_proxy_error",
                            anarlog.stt.provider.name = %provider_name,
                            anarlog.attempt.number = attempt + 1,
                            "websocket_proxy_error"
                        );
                        if let Some(socket) = client_socket.take() {
                            let (err_provider, terminal_error) = recorded_failure
                                .into_connect_failure_error(provider_name, connect_error);
                            send_terminal_provider_error(socket, &err_provider, terminal_error)
                                .await;
                        }
                        return;
                    }
                }
            }

            tracing::error!(
                error.type = "all_streaming_providers_failed",
                "all_streaming_providers_failed"
            );
            if let Some(socket) = client_socket.take() {
                let (err_provider, terminal_error) = recorded_failure.into_exhaustion_error();
                send_terminal_provider_error(socket, &err_provider, terminal_error).await;
            }
        }
        .bind_hub(sentry::Hub::new_from_top(hub))
    })
    .into_response()
}

#[tracing::instrument(
    name = "stt.ws.upgrade",
    skip(state, permit, analytics_ctx, ws, params),
    fields(
        anarlog.subsystem = "stt",
        http.response.status_code = tracing::field::Empty,
        anarlog.stt.provider.name = tracing::field::Empty,
        anarlog.stt.routing_strategy = tracing::field::Empty,
        anarlog.stt.model = tracing::field::Empty,
        anarlog.stt.language_codes = tracing::field::Empty,
        anarlog.audio.sample_rate_hz = tracing::field::Empty,
        anarlog.audio.channel_count = tracing::field::Empty,
        error.type = tracing::field::Empty,
        otel.status_code = tracing::field::Empty
    )
)]
pub async fn handler(
    State(state): State<AppState>,
    DrainPermit(permit): DrainPermit,
    analytics_ctx: AnalyticsContext,
    ws: WebSocketUpgrade,
    mut params: QueryParams,
) -> Response {
    let span = tracing::Span::current();
    span.record("anarlog.subsystem", "stt");

    let is_anarlog_routing = should_use_anarlog_routing(params.get_first("provider"));

    if state.config.eu_residency && !is_anarlog_routing {
        return record_selection_failure(
            &span,
            super::eu_unavailable_response(super::EU_ANARLOG_ROUTING_ONLY),
        );
    }

    if is_anarlog_routing {
        if state.router.is_none() {
            tracing::warn!(parent: &span, "anarlog_routing_not_configured");
            return record_selection_failure(
                &span,
                (StatusCode::BAD_REQUEST, "anarlog routing is not configured").into_response(),
            );
        }

        params.remove_first("provider");
        let mut provider_chain =
            state.resolve_anarlog_provider_chain_for_mode(RoutingMode::Live, &params);
        if provider_chain.is_empty() {
            // Preserve live primary-language fallback when no provider supports the full
            // multi-language set (e.g., Deepgram-only deployments receiving en + ko).
            match state.selector.select(None) {
                Ok(default_provider) => provider_chain.push(default_provider),
                Err(_) => {
                    tracing::warn!(
                        parent: &span,
                        anarlog.stt.language_codes = ?params.get_languages(),
                        "anarlog_routing_failed"
                    );
                    return record_selection_failure(
                        &span,
                        (StatusCode::BAD_REQUEST, "provider unavailable").into_response(),
                    );
                }
            }
        }

        let total = provider_chain.len();
        let mut candidates = Vec::with_capacity(total);
        let mut last_session_init_failure: Option<Provider> = None;

        for (idx, selected) in provider_chain.into_iter().enumerate() {
            let provider = selected.provider();
            let remaining = total - idx - 1;
            let needs_remote_session_init =
                session::session_init_url(&state.config, &selected).is_some();

            // Defer remote session init for fallback candidates so normal sessions do not
            // open unused upstream sessions on providers we never fall back to.
            if needs_remote_session_init && !candidates.is_empty() {
                candidates.push(LiveCandidate::Deferred { selected });
                continue;
            }

            match anarlog::build_proxy(&state, &selected, &params, analytics_ctx.clone()).await {
                Ok(proxy) => {
                    candidates.push(LiveCandidate::Ready {
                        provider,
                        proxy: Box::new(proxy),
                    });
                }
                Err(ProxyBuildError::SessionInitFailed(_)) => {
                    last_session_init_failure = Some(provider);
                    if remaining > 0 {
                        tracing::warn!(
                            parent: &span,
                            error.type = "session_init_failed",
                            anarlog.stt.provider.name = ?provider,
                            anarlog.attempt.number = idx + 1,
                            anarlog.remaining_provider_count = remaining,
                            "streaming_session_init_failed_trying_next"
                        );
                    }
                }
                Err(ProxyBuildError::ProxyError(_)) => {
                    if remaining > 0 {
                        tracing::warn!(
                            parent: &span,
                            error.type = "invalid_provider_request",
                            anarlog.stt.provider.name = ?provider,
                            anarlog.attempt.number = idx + 1,
                            anarlog.remaining_provider_count = remaining,
                            "streaming_candidate_build_failed_trying_next"
                        );
                    }
                }
            }
        }

        if candidates.is_empty() {
            if let Some(provider) = last_session_init_failure {
                return record_session_init_failure(&span, provider);
            }
            span.record(
                "http.response.status_code",
                StatusCode::BAD_REQUEST.as_u16() as i64,
            );
            return (StatusCode::BAD_REQUEST, "invalid provider request").into_response();
        }

        let primary_provider = candidates[0].provider();
        record_session_observability(&span, primary_provider, true, &params);

        return handle_upgrade_with_failover(ws, permit, candidates, state, params, analytics_ctx);
    }

    let selected = match state.resolve_provider(&mut params) {
        Ok(v) => v,
        Err(resp) => return record_selection_failure(&span, resp),
    };

    record_session_observability(&span, selected.provider(), false, &params);

    let proxy = match passthrough::build_proxy(&state, &selected, &params, analytics_ctx)
        .await
        .map(StreamingProxy::single)
    {
        Ok(p) => p,
        Err(ProxyBuildError::SessionInitFailed(_e)) => {
            return record_session_init_failure(&span, selected.provider());
        }
        Err(ProxyBuildError::ProxyError(_e)) => {
            span.record(
                "http.response.status_code",
                StatusCode::BAD_REQUEST.as_u16() as i64,
            );
            return (StatusCode::BAD_REQUEST, "invalid provider request").into_response();
        }
    };

    proxy
        .handle_upgrade_with_guard(ws, permit)
        .await
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stt_sessions_with_usage_data_off_report_no_analytics() {
        let supabase = anlg_api_env::SupabaseEnv {
            supabase_url: String::new(),
            supabase_anon_key: String::new(),
            supabase_service_role_key: String::new(),
        };
        let config = crate::config::SttProxyConfig::new(&crate::Env::default(), &supabase)
            .with_analytics(Arc::new(
                anlg_analytics::AnalyticsClientBuilder::default().build(),
            ));
        let context = |opted_out| AnalyticsContext {
            user_id: Some("user-1".to_string()),
            opted_out,
        };

        assert!(build_on_close_callback(&config, Provider::Deepgram, &context(false)).is_some());
        assert!(build_on_close_callback(&config, Provider::Deepgram, &context(true)).is_none());
    }

    #[test]
    fn stt_transactions_record_only_known_models() {
        use tracing_subscriber::layer::SubscriberExt;

        let transaction_for = |model: &str| {
            let mut params = QueryParams::default();
            params.insert("model".to_string(), QueryValue::Single(model.to_string()));
            params.insert(
                "keyword".to_string(),
                QueryValue::Single("Alice Smith".to_string()),
            );
            let envelopes = sentry::test::with_captured_envelopes_options(
                || {
                    let subscriber = tracing_subscriber::registry()
                        .with(sentry::integrations::tracing::layer().enable_span_attributes());
                    tracing::subscriber::with_default(subscriber, || {
                        let transaction = sentry::start_transaction(
                            sentry::TransactionContext::new("GET /listen", "http.server"),
                        );
                        sentry::configure_scope(|scope| {
                            scope.set_span(Some(transaction.clone().into()))
                        });
                        let span = tracing::info_span!(
                            "stt.ws.upgrade",
                            anarlog.stt.provider.name = tracing::field::Empty,
                            anarlog.stt.routing_strategy = tracing::field::Empty,
                            anarlog.stt.model = tracing::field::Empty,
                            anarlog.stt.language_codes = tracing::field::Empty,
                            anarlog.audio.sample_rate_hz = tracing::field::Empty,
                            anarlog.audio.channel_count = tracing::field::Empty,
                        );
                        record_session_observability(&span, Provider::Deepgram, false, &params);
                        drop(span);
                        transaction.finish();
                    });
                },
                sentry::ClientOptions {
                    traces_sample_rate: 1.0,
                    ..Default::default()
                },
            );
            let mut serialized = Vec::new();
            for envelope in &envelopes {
                envelope.to_writer(&mut serialized).unwrap();
            }
            String::from_utf8(serialized).unwrap()
        };

        let unknown = transaction_for("Alice Smith");
        assert!(unknown.contains(r#""anarlog.stt.model":"other""#));
        assert!(!unknown.contains("Alice"));
        assert!(transaction_for("nova-3").contains(r#""anarlog.stt.model":"nova-3""#));
    }
}
