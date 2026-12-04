use std::collections::BTreeMap;
use std::time::Instant;

use async_stream::stream;
use axum::{body::Body, response::Response};
use futures_util::StreamExt;
use tracing::Instrument;

use crate::analytics::GenerationEvent;
use crate::limits::MeteredCompletion;

use super::{AnalyticsContext, AppState, settle};

const CLIENT_BUFFER_CHUNKS: usize = 32;

pub(super) async fn handle_stream_response(
    state: AppState,
    response: reqwest::Response,
    start_time: Instant,
    analytics_ctx: AnalyticsContext,
    spender: Option<MeteredCompletion>,
) -> Response {
    let status = response.status();
    let http_status = status.as_u16();
    let latency_ms = start_time.elapsed().as_millis();
    let span = tracing::Span::current();

    span.record("http.response.status_code", http_status as i64);
    if status.is_server_error() {
        anlg_observability::mark_span_as_error(&span, &http_status.to_string());
    }

    tracing::info!(
        http.response.status_code = %http_status,
        anarlog.gen_ai.request.streaming = true,
        anarlog.duration_ms = %latency_ms,
        "llm_completion_stream_started"
    );

    sentry::configure_scope(|scope| {
        scope.set_tag("http.response.status_code", http_status.to_string());

        let mut ctx = BTreeMap::new();
        ctx.insert("http.response.status_code".into(), http_status.into());
        ctx.insert("anarlog.duration_ms".into(), (latency_ms as u64).into());
        scope.set_context("gen_ai.response", sentry::protocol::Context::Other(ctx));
    });

    let upstream = response.bytes_stream();
    let stream_span = span.clone();
    let (client, mut client_chunks) = tokio::sync::mpsc::channel(CLIENT_BUFFER_CHUNKS);

    // The upstream is read to the end even after the client goes away, so the final usage
    // frame is always seen and metered. The client's stream ends, with or without an
    // error, only once the spend is recorded, so a follow-up request is checked against it.
    let pump = async move {
        let provider = state.config.provider.clone();
        let mut accumulator = crate::provider::StreamAccumulator::new();
        let mut client_connected = true;
        let mut upstream_failed = false;

        futures_util::pin_mut!(upstream);

        while let Some(chunk_result) = upstream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    provider.parse_stream_chunk(&chunk, &mut accumulator);
                    if client_connected && client.send(Ok(chunk)).await.is_err() {
                        client_connected = false;
                    }
                }
                Err(_e) => {
                    anlg_observability::mark_span_as_error(&stream_span, "upstream_stream_failed");
                    tracing::error!(
                        error.type = "upstream_stream_failed",
                        "llm_completion_stream_failed"
                    );
                    upstream_failed = true;
                    break;
                }
            }
        }

        provider.finish_stream(&mut accumulator);

        if let Some(generation_id) = accumulator.generation_id {
            if let Some(model) = accumulator.model.as_deref() {
                stream_span.record("gen_ai.response.model", model);
            }
            stream_span.record("gen_ai.usage.input_tokens", accumulator.input_tokens as i64);
            stream_span.record(
                "gen_ai.usage.output_tokens",
                accumulator.output_tokens as i64,
            );
            let event = GenerationEvent {
                fingerprint: analytics_ctx.fingerprint,
                user_id: analytics_ctx.user_id,
                generation_id,
                model: accumulator.model.unwrap_or_default(),
                input_tokens: accumulator.input_tokens,
                output_tokens: accumulator.output_tokens,
                latency: start_time.elapsed().as_secs_f64(),
                http_status,
                total_cost: accumulator.cost,
                provider_name: provider.name().to_string(),
                base_url: provider.base_url().to_string(),
            };
            settle(&state, spender.as_ref(), event).await;
        }
        drop(spender);
        if upstream_failed {
            let _ = client
                .send(Err(std::io::Error::other("upstream stream failed")))
                .await;
        }
        drop(client);
    };
    tokio::spawn(pump.instrument(span));

    let output_stream = stream! {
        while let Some(chunk) = client_chunks.recv().await {
            yield chunk;
        }
    };

    let body = Body::from_stream(output_stream);
    Response::builder()
        .status(status)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap()
}
