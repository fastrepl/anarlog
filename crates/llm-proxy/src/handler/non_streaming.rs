use std::collections::BTreeMap;
use std::time::Instant;

use axum::{
    body::Body,
    response::{IntoResponse, Response},
};

use crate::analytics::GenerationEvent;
use crate::limits::MeteredCompletion;

use super::{AnalyticsContext, AppState, ProxyError, settle};

pub(super) async fn handle_non_stream_response(
    state: AppState,
    response: reqwest::Response,
    start_time: Instant,
    analytics_ctx: AnalyticsContext,
    spender: Option<MeteredCompletion>,
) -> Response {
    let status = response.status();
    let http_status = status.as_u16();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| axum::http::HeaderValue::from_static("application/json"));
    let retry_after = response
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .cloned();
    let latency_ms = start_time.elapsed().as_millis();
    let span = tracing::Span::current();

    span.record("http.response.status_code", http_status as i64);
    tracing::info!(
        http.response.status_code = %http_status,
        anarlog.gen_ai.request.streaming = false,
        anarlog.duration_ms = %latency_ms,
        "llm_completion_response_received"
    );

    sentry::configure_scope(|scope| {
        scope.set_tag("http.response.status_code", http_status.to_string());
    });

    let body_bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => return ProxyError::BodyRead(e).into_response(),
    };

    let user_error = status.is_client_error()
        || anlg_user_error::is_user_error_text(&String::from_utf8_lossy(&body_bytes));
    if (status.is_client_error() || status.is_server_error()) && !user_error {
        anlg_observability::mark_span_as_error(&span, &http_status.to_string());
    }

    if let Ok(metadata) = state.config.provider.parse_response(&body_bytes) {
        if let Some(model) = metadata.model.as_deref() {
            span.record("gen_ai.response.model", model);
        }
        span.record("gen_ai.usage.input_tokens", metadata.input_tokens as i64);
        span.record("gen_ai.usage.output_tokens", metadata.output_tokens as i64);
        sentry::configure_scope(|scope| {
            let mut ctx = BTreeMap::new();
            if let Some(ref model) = metadata.model {
                ctx.insert("gen_ai.response.model".into(), model.clone().into());
            }
            ctx.insert(
                "gen_ai.usage.input_tokens".into(),
                metadata.input_tokens.into(),
            );
            ctx.insert(
                "gen_ai.usage.output_tokens".into(),
                metadata.output_tokens.into(),
            );
            ctx.insert("anarlog.duration_ms".into(), (latency_ms as u64).into());
            ctx.insert("http.response.status_code".into(), http_status.into());
            scope.set_context("gen_ai.response", sentry::protocol::Context::Other(ctx));
        });

        let event = GenerationEvent {
            user_id: analytics_ctx.user_id,
            generation_id: metadata.generation_id,
            model: metadata.model.unwrap_or_default(),
            input_tokens: metadata.input_tokens,
            output_tokens: metadata.output_tokens,
            latency: start_time.elapsed().as_secs_f64(),
            http_status,
            total_cost: metadata.cost,
            provider_name: state.config.provider.name().to_string(),
            base_url: state.config.provider.base_url().to_string(),
        };

        settle(&state, spender.as_ref(), event, analytics_ctx.opted_out).await;
    }

    let mut builder = Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, content_type);
    if let Some(retry_after) = retry_after {
        builder = builder.header(axum::http::header::RETRY_AFTER, retry_after);
    }
    builder.body(Body::from(body_bytes)).unwrap()
}
