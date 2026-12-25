mod non_streaming;
mod streaming;

use non_streaming::*;
use streaming::*;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anlg_http::ANARLOG_USER_AGENT;
use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use backon::{ExponentialBuilder, Retryable};
use reqwest::Client;
use sentry::SentryFutureExt;
use serde::Serialize;
use tracing::Instrument;
use utoipa::ToSchema;

use crate::analytics::GenerationEvent;
use crate::config::LlmProxyConfig;
use crate::limits::{
    LlmAccount, LlmPlan, MeteredCompletion, fallback_cost_usd, restrict_request,
    seconds_until_budget_reset,
};
use crate::model::{CharTask, ModelContext, SelectableModel};
use crate::types::{ChatCompletionRequest, ToolChoice, has_audio_content};

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelsResponse {
    pub object: &'static str,
    pub data: Vec<SelectableModel>,
}

async fn models_handler(
    State(state): State<AppState>,
    account: Option<Extension<LlmAccount>>,
) -> Json<ModelsResponse> {
    let plan = account.map_or(LlmPlan::Free, |Extension(account)| account.plan);
    Json(ModelsResponse {
        object: "list",
        data: state
            .config
            .models
            .iter()
            .filter(|model| model.id == "Auto" || plan.allows_model(model.id))
            .copied()
            .collect(),
    })
}

fn provider_endpoint(base_url: &str) -> (Option<String>, Option<u16>) {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return (None, None);
    };
    let host = url.host_str().map(ToString::to_string);
    let port = url.port_or_known_default();
    (host, port)
}

const COST_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

async fn settle(
    state: &AppState,
    spender: Option<&MeteredCompletion>,
    mut event: GenerationEvent,
    analytics_opted_out: bool,
) {
    let ledger = state.config.spend_ledger.as_ref().zip(spender);
    let analytics = state
        .config
        .analytics
        .clone()
        .filter(|_| !analytics_opted_out);
    if ledger.is_none() && analytics.is_none() {
        return;
    }
    if event.total_cost.is_none() {
        let lookup = state.config.provider.fetch_cost(
            &state.client,
            &state.config.api_key,
            &event.generation_id,
        );
        event.total_cost = tokio::time::timeout(COST_LOOKUP_TIMEOUT, lookup)
            .await
            .ok()
            .flatten();
    }
    if let Some((ledger, spender)) = ledger {
        let cost = event
            .total_cost
            .unwrap_or_else(|| fallback_cost_usd(event.input_tokens, event.output_tokens));
        if let Err(error) = ledger.record(&spender.user_id, cost).await {
            tracing::warn!(
                error.type = "llm_spend_record_failed",
                http.response.status_code = ?error.status().map(|status| status.as_u16()),
                "llm_spend_record_failed"
            );
        }
    }
    if let Some(analytics) = analytics {
        tokio::spawn(async move { analytics.report_generation(event).await }.in_current_span());
    }
}

async fn admit(
    state: &AppState,
    account: &LlmAccount,
) -> Result<Option<MeteredCompletion>, Response> {
    let Some(ledger) = state.config.spend_ledger.as_ref() else {
        return Ok(None);
    };
    let Some(completion) = ledger.start(&account.user_id) else {
        tracing::info!(
            error.type = "llm_concurrency_limited",
            "llm_concurrency_limited"
        );
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1")],
            "too many concurrent AI requests",
        )
            .into_response());
    };
    let spent = match ledger.spent_today_usd(&account.user_id).await {
        Ok(spent) => spent,
        Err(error) => {
            tracing::warn!(
                error.type = "llm_spend_lookup_failed",
                http.response.status_code = ?error.status().map(|status| status.as_u16()),
                "llm_spend_lookup_failed"
            );
            return Ok(Some(completion));
        }
    };
    if spent < account.plan.daily_budget_usd() {
        return Ok(Some(completion));
    }
    tracing::info!(error.type = "llm_daily_budget_exhausted", "llm_daily_budget_exhausted");
    Err((
        StatusCode::TOO_MANY_REQUESTS,
        [("retry-after", seconds_until_budget_reset().to_string())],
        "daily AI usage limit reached",
    )
        .into_response())
}

fn is_retryable_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect()
}

enum ProxyError {
    UpstreamRequest(reqwest::Error),
    Timeout,
    BodyRead(reqwest::Error),
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::UpstreamRequest(e) => {
                let status_code = e.status().map(|s| s.as_u16());
                let is_timeout = e.is_timeout();
                let is_connect = e.is_connect();
                let error_type = status_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "llm_upstream_request_failed".to_string());
                anlg_observability::mark_current_span_as_error(&error_type);
                if let Some(code) = status_code {
                    tracing::Span::current().record("http.response.status_code", code as i64);
                }
                tracing::error!(
                    error.type = %error_type,
                    anarlog.upstream.status_code = ?status_code,
                    anarlog.error.is_timeout = %is_timeout,
                    anarlog.error.is_connect = %is_connect,
                    "upstream_request_failed"
                );
                sentry::configure_scope(|scope| {
                    if let Some(code) = status_code {
                        scope.set_tag("http.response.status_code", code.to_string());
                    }
                });
                (
                    StatusCode::BAD_GATEWAY,
                    "Upstream request failed".to_string(),
                )
            }
            Self::Timeout => {
                anlg_observability::mark_current_span_as_error("llm_upstream_timeout");
                tracing::error!("upstream_request_timeout");
                sentry::configure_scope(|scope| {
                    scope.set_tag("error.type", "llm_upstream_timeout");
                });
                (StatusCode::GATEWAY_TIMEOUT, "Request timeout".to_string())
            }
            Self::BodyRead(e) => {
                let is_timeout = e.is_timeout();
                let is_decode = e.is_decode();
                anlg_observability::mark_current_span_as_error("response_body_read_failed");
                tracing::error!(
                    error.type = "response_body_read_failed",
                    anarlog.error.is_timeout = %is_timeout,
                    anarlog.error.is_decode = %is_decode,
                    "response_body_read_failed"
                );
                sentry::configure_scope(|scope| {
                    scope.set_tag("error.type", "response_body_read_failed");
                });
                (
                    StatusCode::BAD_GATEWAY,
                    "Failed to read response".to_string(),
                )
            }
        };
        (status, message).into_response()
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) config: LlmProxyConfig,
    pub(crate) client: Client,
}

fn make_state(config: LlmProxyConfig) -> AppState {
    let client = Client::builder()
        .user_agent(ANARLOG_USER_AGENT)
        .read_timeout(config.timeout)
        .build()
        .expect("valid Anarlog user agent");
    AppState { config, client }
}

pub fn router(config: LlmProxyConfig) -> Router {
    Router::new()
        .route("/", post(completions_handler))
        .route("/chat/completions", post(completions_handler))
        .route("/models", get(models_handler))
        .with_state(make_state(config))
}

pub fn completions_router(config: LlmProxyConfig) -> Router {
    Router::new()
        .route("/", post(completions_handler))
        .route("/chat/completions", post(completions_handler))
        .with_state(make_state(config))
}

pub fn models_router(config: LlmProxyConfig) -> Router {
    Router::new()
        .route("/models", get(models_handler))
        .with_state(make_state(config))
}

pub fn chat_completions_router(config: LlmProxyConfig) -> Router {
    Router::new()
        .route("/chat/completions", post(completions_handler))
        .with_state(make_state(config))
}

use anlg_analytics::{AnalyticsOptOut, AuthenticatedUserId};

pub struct AnalyticsContext {
    pub user_id: Option<String>,
    pub opted_out: bool,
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

async fn completions_handler(
    State(state): State<AppState>,
    account: Option<Extension<LlmAccount>>,
    analytics_ctx: AnalyticsContext,
    headers: axum::http::HeaderMap,
    Json(mut request): Json<ChatCompletionRequest>,
) -> Response {
    let account = account.map(|Extension(account)| account);
    restrict_request(
        &mut request,
        account
            .as_ref()
            .map_or(LlmPlan::Free, |account| account.plan),
    );
    let spender = match &account {
        Some(account) => match admit(&state, account).await {
            Ok(spender) => spender,
            Err(rejection) => return rejection,
        },
        None => None,
    };

    let completion =
        complete(state, spender, analytics_ctx, headers, request).bind_hub(sentry::Hub::current());
    tokio::spawn(completion)
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[tracing::instrument(
    name = "llm.completions",
    skip(state, spender, analytics_ctx, headers, request),
    fields(
        anarlog.subsystem = "llm",
        http.request.method = "POST",
        http.response.status_code = tracing::field::Empty,
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = tracing::field::Empty,
        gen_ai.request.model = tracing::field::Empty,
        gen_ai.response.model = tracing::field::Empty,
        gen_ai.usage.input_tokens = tracing::field::Empty,
        gen_ai.usage.output_tokens = tracing::field::Empty,
        server.address = tracing::field::Empty,
        server.port = tracing::field::Empty,
        anarlog.gen_ai.request.streaming = tracing::field::Empty,
        anarlog.gen_ai.request.message_count = tracing::field::Empty,
        anarlog.task.name = tracing::field::Empty,
        error.type = tracing::field::Empty,
        otel.kind = "client",
        otel.name = tracing::field::Empty,
        otel.status_code = tracing::field::Empty
    )
)]
async fn complete(
    state: AppState,
    spender: Option<MeteredCompletion>,
    analytics_ctx: AnalyticsContext,
    headers: axum::http::HeaderMap,
    request: ChatCompletionRequest,
) -> Response {
    let start_time = Instant::now();
    let span = tracing::Span::current();
    span.record("anarlog.subsystem", "llm");

    let task = headers
        .get(crate::CHAR_TASK_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<CharTask>().ok());

    let needs_tool_calling = request.tools.as_ref().is_some_and(|t| !t.is_empty())
        && !matches!(&request.tool_choice, Some(ToolChoice::String(s)) if s == "none");
    let has_audio = has_audio_content(&request.messages);

    let ctx = ModelContext {
        task,
        requested_model: request.model.clone(),
        needs_tool_calling,
        has_audio,
    };
    let models = state.config.resolve(&ctx);
    let task_name = task.as_ref().map(|value| value.to_string());

    let stream = request.stream.unwrap_or(false);
    let provider_name = state.config.provider.name();
    let provider_base_url = state.config.provider.base_url();
    let (server_address, server_port) = provider_endpoint(provider_base_url);

    span.record("gen_ai.provider.name", provider_name);
    span.record("anarlog.gen_ai.request.streaming", stream);
    span.record(
        "anarlog.gen_ai.request.message_count",
        request.messages.len() as i64,
    );
    if let Some(model) = models.first() {
        span.record("gen_ai.request.model", model.as_str());
        span.record("otel.name", format!("chat {model}").as_str());
    } else {
        span.record("otel.name", "chat");
    }
    if let Some(task_name) = task_name.as_deref() {
        span.record("anarlog.task.name", task_name);
    }
    if let Some(server_address) = server_address.as_deref() {
        span.record("server.address", server_address);
    }
    if let Some(server_port) = server_port {
        span.record("server.port", server_port as i64);
    }

    tracing::info!(
        anarlog.gen_ai.request.streaming = %stream,
        anarlog.gen_ai.request.tool_calling = %needs_tool_calling,
        anarlog.task.name = %task_name.as_deref().unwrap_or("none"),
        anarlog.gen_ai.request.message_count = %request.messages.len(),
        anarlog.gen_ai.request.model_candidate_count = %models.len(),
        gen_ai.provider.name = %provider_name,
        "llm_completion_request_received"
    );

    let provider = &state.config.provider;

    sentry::configure_scope(|scope| {
        scope.set_tag("gen_ai.provider.name", provider.name());
        if let Some(model) = models.first() {
            scope.set_tag("gen_ai.request.model", model);
        }
        scope.set_tag("anarlog.gen_ai.request.streaming", stream.to_string());
        scope.set_tag(
            "anarlog.gen_ai.request.tool_calling",
            needs_tool_calling.to_string(),
        );
        if let Some(task_name) = task_name.as_deref() {
            scope.set_tag("anarlog.task.name", task_name);
        }

        let mut ctx = BTreeMap::new();
        ctx.insert(
            "anarlog.gen_ai.request.model_candidate_count".into(),
            models.len().into(),
        );
        ctx.insert(
            "anarlog.gen_ai.request.message_count".into(),
            request.messages.len().into(),
        );
        ctx.insert(
            "anarlog.gen_ai.request.tool_calling".into(),
            needs_tool_calling.into(),
        );
        if let Some(task_name) = task_name.as_deref() {
            ctx.insert(
                "anarlog.task.name".into(),
                serde_json::Value::String(task_name.to_string()),
            );
        }
        scope.set_context("gen_ai.request", sentry::protocol::Context::Other(ctx));
    });

    let provider_request = match provider.build_request(&request, models, stream) {
        Ok(req) => req,
        Err(_e) => {
            return (StatusCode::BAD_REQUEST, "Invalid request").into_response();
        }
    };

    let retry_config = &state.config.retry_config;
    let backoff = ExponentialBuilder::default()
        .with_jitter()
        .with_max_delay(Duration::from_secs(retry_config.max_delay_secs))
        .with_max_times(retry_config.num_retries);

    let result = tokio::time::timeout(state.config.timeout, async {
        let upstream_request_started_at = Instant::now();
        tracing::info!(
            service.peer.name = %provider_name,
            gen_ai.provider.name = %provider_name,
            "llm_upstream_request_started"
        );
        (|| async {
            let mut req_builder = state
                .client
                .post(provider.base_url())
                .header("Content-Type", "application/json")
                .header(
                    "Authorization",
                    provider.build_auth_header(&state.config.api_key),
                );

            for (key, value) in provider.additional_headers() {
                req_builder = req_builder.header(key, value);
            }

            anlg_observability::with_current_trace_context(req_builder)
                .json(&provider_request)
                .send()
                .await
        })
        .retry(backoff)
        .notify(|_err, dur: Duration| {
            tracing::warn!(
                error.type = "llm_upstream_retryable",
                anarlog.retry.delay_ms = dur.as_millis(),
                gen_ai.provider.name = %provider.name(),
                "retrying_llm_request"
            );
        })
        .when(is_retryable_error)
        .await
        .inspect(|_| {
            tracing::info!(
                service.peer.name = %provider_name,
                gen_ai.provider.name = %provider_name,
                anarlog.duration_ms = upstream_request_started_at.elapsed().as_millis() as u64,
                "llm_upstream_request_finished"
            );
        })
    })
    .await;

    let response = match result {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            let error_type = e
                .status()
                .map(|status| status.as_u16().to_string())
                .unwrap_or_else(|| "llm_upstream_request_failed".to_string());
            anlg_observability::mark_current_span_as_error(&error_type);
            tracing::error!(
                error.type = %error_type,
                service.peer.name = %provider_name,
                "llm_upstream_request_failed"
            );
            return ProxyError::UpstreamRequest(e).into_response();
        }
        Err(_) => {
            anlg_observability::mark_current_span_as_error("llm_upstream_timeout");
            tracing::error!(
                error.type = "llm_upstream_timeout",
                service.peer.name = %provider_name,
                anarlog.timeout_ms = state.config.timeout.as_millis() as u64,
                "llm_upstream_timeout"
            );
            return ProxyError::Timeout.into_response();
        }
    };

    tracing::info!(
        anarlog.subsystem = "llm",
        anarlog.duration_ms = start_time.elapsed().as_millis() as u64,
        "llm_completion_request_finished"
    );

    if stream && response.status().is_success() {
        handle_stream_response(state, response, start_time, analytics_ctx, spender).await
    } else {
        handle_non_stream_response(state, response, start_time, analytics_ctx, spender).await
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use std::sync::Arc;

    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::limits::fallback_cost_usd;
    use crate::provider::{
        GenerationMetadata, OpenRouterProvider, Provider, ProviderError, StreamAccumulator,
    };
    use crate::types::ChatCompletionRequest;
    use crate::{LlmAccount, LlmPlan, LlmProxyConfig, SELECTABLE_MODELS, SpendLedger};

    use super::{ModelsResponse, router};

    #[tokio::test]
    async fn models_endpoint_lists_auto_and_selectable_models() {
        let app = router(LlmProxyConfig::new("test-key")).layer(axum::Extension(LlmAccount {
            user_id: "user-1".to_string(),
            plan: LlmPlan::Paid,
        }));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["object"], "list");

        let data = payload["data"].as_array().unwrap();
        assert_eq!(data.len(), SELECTABLE_MODELS.len() + 1);
        assert_eq!(data[0]["id"], "Auto");
        assert_eq!(data[0]["label"], "Pro (Cloud)");
        assert_eq!(
            data[1..]
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            SELECTABLE_MODELS
        );
        let _typecheck: fn() -> Option<ModelsResponse> = || None;
    }

    struct StalledCostLookup(OpenRouterProvider);

    impl Provider for StalledCostLookup {
        fn name(&self) -> &str {
            self.0.name()
        }

        fn base_url(&self) -> &str {
            self.0.base_url()
        }

        fn build_request(
            &self,
            request: &ChatCompletionRequest,
            models: Vec<String>,
            stream: bool,
        ) -> Result<serde_json::Value, ProviderError> {
            self.0.build_request(request, models, stream)
        }

        fn parse_response(&self, body: &[u8]) -> Result<GenerationMetadata, ProviderError> {
            self.0.parse_response(body)
        }

        fn parse_stream_chunk(&self, chunk: &[u8], accumulator: &mut StreamAccumulator) {
            self.0.parse_stream_chunk(chunk, accumulator)
        }

        fn fetch_cost(
            &self,
            _client: &reqwest::Client,
            _api_key: &str,
            _generation_id: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<f64>> + Send + '_>> {
            Box::pin(std::future::pending())
        }

        fn additional_headers(&self) -> Vec<(String, String)> {
            self.0.additional_headers()
        }
    }

    #[tokio::test]
    async fn stalled_cost_lookups_fall_back_to_the_token_estimate() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "gen-unpriced",
                "model": "openai/gpt-4.1-nano",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1000, "completion_tokens": 100}
            })))
            .mount(&upstream)
            .await;
        let ledger = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/get_llm_spend_today"))
            .respond_with(ResponseTemplate::new(200).set_body_json(0.0))
            .mount(&ledger)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/record_llm_spend"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&ledger)
            .await;
        let config = LlmProxyConfig::new("test-key")
            .with_provider(Arc::new(StalledCostLookup(OpenRouterProvider::new(
                upstream.uri(),
            ))))
            .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role"));

        let completion = router(config)
            .layer(axum::Extension(LlmAccount {
                user_id: "user-1".to_string(),
                plan: LlmPlan::Paid,
            }))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/chat/completions")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            );
        let response = tokio::time::timeout(std::time::Duration::from_secs(10), completion)
            .await
            .expect("a stalled cost lookup held the completion")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let recorded = ledger
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|request| request.url.path() == "/rest/v1/rpc/record_llm_spend")
            .expect("spend was not recorded");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&recorded.body).unwrap(),
            serde_json::json!({
                "p_user_id": "user-1",
                "p_cost_usd": fallback_cost_usd(1000, 100)
            })
        );
    }

    #[tokio::test]
    async fn streaming_request_preserves_json_content_type_and_retry_after_on_upstream_error() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "5")
                    .set_body_json(serde_json::json!({
                        "error": { "message": "Rate limit exceeded" }
                    })),
            )
            .mount(&upstream)
            .await;

        let config = LlmProxyConfig::new("test-key")
            .with_provider(Arc::new(OpenRouterProvider::new(upstream.uri())));

        let response = router(config)
            .layer(axum::Extension(LlmAccount {
                user_id: "user-1".to_string(),
                plan: LlmPlan::Paid,
            }))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/chat/completions")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["error"]["message"], "Rate limit exceeded");
    }
}
