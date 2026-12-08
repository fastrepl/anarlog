use std::{sync::Arc, time::Duration};

use anlg_transcribe_proxy::{SessionGate, SessionPermit};
use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub struct Env {
    pub anarlog_ai_origin: Option<String>,
    pub anarlog_sync_origin: Option<String>,
    pub anarlog_core_origin: Option<String>,
    pub anarlog_billing_origin: Option<String>,
}

impl Env {
    pub fn validate(&self, role: crate::service::Service) -> Result<(), String> {
        for origin in [
            &self.anarlog_ai_origin,
            &self.anarlog_sync_origin,
            &self.anarlog_core_origin,
            &self.anarlog_billing_origin,
        ]
        .into_iter()
        .flatten()
        {
            if role != crate::service::Service::All {
                return Err(
                    "Upstream origins are only supported by the combined compatibility API".into(),
                );
            }
            let url = url::Url::parse(origin).map_err(|_| "Invalid upstream origin")?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err("Upstream must be an HTTP(S) origin without credentials, path, query or fragment".into());
            }
        }
        Ok(())
    }
}

struct Proxy {
    origin: String,
    client: reqwest::Client,
    gate: SessionGate,
    signing_key: Arc<str>,
}

pub fn route(
    router: Router,
    origin: &Option<String>,
    gate: &SessionGate,
    signing_key: &str,
) -> Router {
    let Some(origin) = origin else { return router };
    let state = Arc::new(Proxy {
        origin: origin.trim_end_matches('/').to_string(),
        client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .http1_only()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .expect("proxy HTTP client"),
        gate: gate.clone(),
        signing_key: signing_key.into(),
    });
    router.route_layer(middleware::from_fn_with_state(state, forward))
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let connection_headers: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(|part| part.trim().to_string()))
        .collect();
    for name in connection_headers {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyRequestKind {
    WebSocketUpgrade,
    EventStream,
    Http,
}

impl ProxyRequestKind {
    fn from_headers(headers: &HeaderMap) -> Self {
        if headers
            .get(header::UPGRADE)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        {
            Self::WebSocketUpgrade
        } else if is_event_stream_request(headers) {
            Self::EventStream
        } else {
            Self::Http
        }
    }

    fn rejects_when_draining(self) -> bool {
        matches!(self, Self::WebSocketUpgrade | Self::EventStream)
    }
}

enum ProxyAdmission {
    /// Accepted while the server is accepting traffic; the permit stays held
    /// until the proxied WebSocket closes or the response stream finishes.
    Tracked(SessionPermit),
    /// Residual plain HTTP request received after cordoning; completed without
    /// replaying writes while Axum graceful shutdown waits for in-flight bodies.
    ResidualHttp,
    /// New long-lived connection (WebSocket or SSE) rejected during drain so
    /// Fly Proxy replays it to a non-draining machine.
    RejectDraining,
}

impl ProxyAdmission {
    fn admit(gate: &SessionGate, kind: ProxyRequestKind) -> Self {
        match gate.try_acquire() {
            Ok(permit) => Self::Tracked(permit),
            Err(_) if kind.rejects_when_draining() => Self::RejectDraining,
            Err(_) => Self::ResidualHttp,
        }
    }
}

const MAX_STREAM_CLASSIFICATION_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct StreamRequestFlag {
    #[serde(default)]
    stream: Option<bool>,
}

fn is_completion_request(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path,
            "/chat/completions" | "/llm" | "/llm/" | "/llm/chat/completions"
        )
}

pub(crate) fn is_event_stream_request(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .map(|part| part.split(';').next().unwrap_or("").trim())
                .any(|media| media.eq_ignore_ascii_case("text/event-stream"))
        })
}

/// Classifies whether a request opens an SSE stream either via `Accept: text/event-stream`
/// or via a bounded inspection of JSON `"stream": true` on chat completion routes.
/// Always returns the full, unmodified request body for downstream forwarding/extraction.
pub(crate) async fn classify_event_stream_request(request: Request) -> (bool, Request) {
    if is_event_stream_request(request.headers()) {
        return (true, request);
    }
    if !is_completion_request(request.method(), request.uri().path()) {
        return (false, request);
    }
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_STREAM_CLASSIFICATION_BODY_BYTES)
    {
        return (false, request);
    }

    let (parts, body) = request.into_parts();
    let mut stream = body.into_data_stream();
    let mut buffered = Vec::new();
    while let Some(next_chunk) = stream.next().await {
        match next_chunk {
            Ok(chunk) => {
                if buffered.len().saturating_add(chunk.len()) > MAX_STREAM_CLASSIFICATION_BODY_BYTES
                {
                    let mut prefix = Vec::with_capacity(2);
                    if !buffered.is_empty() {
                        prefix.push(Ok(Bytes::from(buffered)));
                    }
                    prefix.push(Ok(chunk));
                    return (
                        false,
                        Request::from_parts(
                            parts,
                            Body::from_stream(futures_util::stream::iter(prefix).chain(stream)),
                        ),
                    );
                }
                buffered.extend_from_slice(&chunk);
            }
            Err(error) => {
                let mut prefix = Vec::with_capacity(2);
                if !buffered.is_empty() {
                    prefix.push(Ok(Bytes::from(buffered)));
                }
                prefix.push(Err(error));
                return (
                    false,
                    Request::from_parts(
                        parts,
                        Body::from_stream(futures_util::stream::iter(prefix).chain(stream)),
                    ),
                );
            }
        }
    }

    let is_stream = serde_json::from_slice::<StreamRequestFlag>(&buffered)
        .ok()
        .and_then(|flag| flag.stream)
        == Some(true);
    (is_stream, Request::from_parts(parts, Body::from(buffered)))
}

pub(crate) fn draining_replay_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::RETRY_AFTER, "2"),
            (HeaderName::from_static("fly-replay"), "elsewhere=true"),
        ],
        "Server is draining",
    )
        .into_response()
}

pub(crate) fn attach_permit_to_response(response: Response, permit: SessionPermit) -> Response {
    let (parts, body) = response.into_parts();
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), permit),
        |(mut stream, permit)| async move { stream.next().await.map(|item| (item, (stream, permit))) },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

async fn forward(State(proxy): State<Arc<Proxy>>, mut request: Request, _next: Next) -> Response {
    if request.headers().contains_key("x-anarlog-proxy-hop") {
        return (StatusCode::LOOP_DETECTED, "Upstream routing loop").into_response();
    }
    let kind = ProxyRequestKind::from_headers(request.headers());
    let permit = match ProxyAdmission::admit(&proxy.gate, kind) {
        ProxyAdmission::Tracked(permit) => Some(permit),
        ProxyAdmission::RejectDraining => return draining_replay_response(),
        ProxyAdmission::ResidualHttp => {
            let (is_stream, restored_request) = classify_event_stream_request(request).await;
            request = restored_request;
            if is_stream {
                return draining_replay_response();
            }
            None
        }
    };
    let websocket = kind == ProxyRequestKind::WebSocketUpgrade;
    let upgrade = websocket.then(|| hyper::upgrade::on(&mut request));
    let url = format!(
        "{}{}",
        proxy.origin,
        request
            .uri()
            .path_and_query()
            .map_or("/", |value| value.as_str())
    );
    let (parts, body) = request.into_parts();
    let mut headers = parts.headers;
    let host = headers.get(header::HOST).cloned();
    strip_hop_headers(&mut headers);
    headers.remove(header::HOST);
    // Instance selection belongs to this Fly app, not the destination service.
    for name in [
        "fly-force-instance-id",
        "fly-prefer-instance-id",
        "fly-force-region",
    ] {
        headers.remove(name);
    }
    client_ip::sign(&mut headers, &proxy.signing_key);
    headers.insert("x-anarlog-proxy-hop", HeaderValue::from_static("1"));
    if let Some(host) = host {
        headers.insert("x-forwarded-host", host);
    }
    if websocket {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
    let response = proxy
        .client
        .request(parts.method, url)
        .headers(headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) if request_body_failed(&error) => {
            tracing::warn!(error = %error.without_url(), "service_proxy_request_body_failed");
            return (StatusCode::BAD_REQUEST, "Request body interrupted").into_response();
        }
        Err(error) => {
            tracing::error!(error = %error.without_url(), "service_proxy_failed");
            return (StatusCode::BAD_GATEWAY, "Upstream unavailable").into_response();
        }
    };
    let status = response.status();
    let mut headers = response.headers().clone();
    strip_hop_headers(&mut headers);
    if status == StatusCode::SWITCHING_PROTOCOLS {
        let Some(downstream) = upgrade else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        tokio::spawn(async move {
            let _permit = permit;
            match tokio::try_join!(
                async {
                    downstream
                        .await
                        .map(reqwest::Upgraded::from)
                        .map_err(|e| e.to_string())
                },
                async { response.upgrade().await.map_err(|e| e.to_string()) },
            ) {
                Ok((mut downstream, mut upstream)) => {
                    if let Err(error) =
                        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
                    {
                        tracing::debug!(%error, "service_proxy_upgrade_closed");
                    }
                }
                Err(error) => tracing::warn!(%error, "service_proxy_upgrade_failed"),
            }
        });
        return (status, headers, Body::empty()).into_response();
    }
    // Keep the drain permit until the streamed response completes or the client disconnects.
    let stream = futures_util::stream::unfold(
        (response.bytes_stream(), permit),
        |(mut stream, permit)| async move { stream.next().await.map(|item| (item, (stream, permit))) },
    );
    (
        status,
        headers,
        Extension(crate::NoFailureReport),
        Body::from_stream(stream),
    )
        .into_response()
}

/// The client's request body broke off (it disconnected or sent a malformed body) before the
/// upstream service answered.
fn request_body_failed(error: &reqwest::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |cause| cause.source())
        .any(|cause| cause.is::<axum::Error>())
}

pub mod client_ip;

#[cfg(test)]
mod tests;
