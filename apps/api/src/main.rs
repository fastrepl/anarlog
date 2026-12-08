mod auth;
mod billing_webhook;
mod env;
mod observability;
mod openapi;
mod proxy;
mod rate_limit;
mod routes;
mod service;

use std::net::SocketAddr;
#[cfg(test)]
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use axum::{
    Json, Router, body::Body, extract::MatchedPath, http::HeaderMap, http::Request,
    http::StatusCode, http::Uri,
};
use sentry::integrations::tower::{NewSentryLayer, SentryHttpLayer};
use sentry::protocol::{Context, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceBuilder;
use tower_http::{
    classify::ServerErrorsFailureClass,
    cors::{self, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::TraceLayer,
};

#[cfg(test)]
use auth::AuthState;
use env::env;
use service::{Region, Service};

#[cfg(test)]
use routes::build_sync_routes;

use crate::env::Env;

const PAID_ENTITLEMENTS: &[&str] = &["hyprnote_pro", "hyprnote_lite"];

pub const DEVICE_FINGERPRINT_HEADER: &str = "x-device-fingerprint";
pub const REQUEST_ID_HEADER: &str = "x-request-id";

fn forwarded_header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn request_scheme(request: &Request<Body>) -> String {
    forwarded_header_value(request.headers(), "x-forwarded-proto")
        .or_else(|| request.uri().scheme_str().map(ToString::to_string))
        .unwrap_or_else(|| "http".to_string())
}

fn request_server_endpoint(request: &Request<Body>, scheme: &str) -> (Option<String>, Option<u16>) {
    let authority = forwarded_header_value(request.headers(), "x-forwarded-host")
        .or_else(|| {
            request
                .headers()
                .get("host")
                .and_then(|value| value.to_str().ok())
                .map(ToString::to_string)
        })
        .or_else(|| request.uri().host().map(ToString::to_string));
    let Some(authority) = authority else {
        return (None, None);
    };
    let authority = authority.trim();
    if authority.is_empty() {
        return (None, None);
    }
    let Ok(url) = reqwest::Url::parse(&format!("{scheme}://{authority}")) else {
        return (Some(authority.to_string()), None);
    };
    let host = url.host_str().map(ToString::to_string);
    let port = url.port_or_known_default();
    (host, port)
}

#[cfg(test)]
async fn app_with_env(env: &'static crate::env::RuntimeConfig) -> Router {
    app_with_session_gate(env, anlg_transcribe_proxy::SessionGate::new()).await
}

async fn app_with_session_gate(
    env: &'static crate::env::RuntimeConfig,
    session_gate: anlg_transcribe_proxy::SessionGate,
) -> Router {
    let service = env.anarlog_service;
    let analytics = build_analytics_client(env);
    let mut routes = Router::new();
    if service.includes(Service::Ai) {
        routes = routes.merge(proxy::route(
            routes::ai(env, session_gate.clone(), analytics.clone()),
            &env.upstreams.anarlog_ai_origin,
            &session_gate,
            &env.supabase.supabase_service_role_key,
        ));
    }
    if service.includes(Service::Sync) {
        routes = routes.merge(proxy::route(
            routes::sync(env, session_gate.clone()),
            &env.upstreams.anarlog_sync_origin,
            &session_gate,
            &env.supabase.supabase_service_role_key,
        ));
    }
    if service.includes(Service::Core) {
        routes = routes.merge(proxy::route(
            routes::core(env, analytics.clone()),
            &env.upstreams.anarlog_core_origin,
            &session_gate,
            &env.supabase.supabase_service_role_key,
        ));
    }
    if service.includes(Service::Billing) {
        routes = routes.merge(proxy::route(
            routes::billing(env, analytics),
            &env.upstreams.anarlog_billing_origin,
            &session_gate,
            &env.supabase.supabase_service_role_key,
        ));
    }
    let subsystem_health_state = SubsystemHealthState {
        service,
        region: env.anarlog_region,
        integrations_configured: env.nango.is_some(),
        billing_configured: env.subscription.is_some(),
        billing_webhooks: env.anarlog_billing_webhooks,
        sync_configured: service.includes(Service::Sync),
        transcription_configured: env
            .stt
            .as_ref()
            .is_some_and(|stt| !anlg_transcribe_proxy::ApiKeys::from(&stt.stt).0.is_empty()),
        llm_configured: env
            .llm
            .as_ref()
            .is_some_and(|llm| !llm.openrouter_api_key.is_empty()),
        session_gate: session_gate.clone(),
    };

    let subsystem_health_routes = Router::new()
        .route(
            "/health/ready/{service}",
            axum::routing::get(service_readiness),
        )
        .route("/health/sync", axum::routing::get(sync_health))
        .route(
            "/health/transcription",
            axum::routing::get(transcription_health),
        )
        .route("/health/llm", axum::routing::get(llm_health))
        .with_state(subsystem_health_state);
    let drain_routes = Router::new()
        .route("/drain", axum::routing::get(drain_status))
        .with_state(session_gate);

    let app = Router::new()
        .route("/health", axum::routing::get(version))
        .route("/openapi.json", axum::routing::get(openapi_json))
        .merge(subsystem_health_routes)
        .merge(drain_routes)
        .merge(routes)
        .layer(axum::middleware::from_fn_with_state(
            Arc::<str>::from(env.supabase.supabase_service_role_key.as_str()),
            proxy::client_ip::restore,
        ))
        .layer(
            CorsLayer::new()
                .allow_origin(cors::Any)
                .allow_methods(cors::Any)
                .allow_headers(cors::Any)
                .expose_headers([axum::http::header::HeaderName::from_static(
                    REQUEST_ID_HEADER,
                )]),
        );
    observe_requests(app, env)
}

/// Marks a 5xx response that is not a failed request of this service: an answer forwarded
/// from the service that handled (and reported) the request, or a readiness probe answer.
#[derive(Clone, Copy)]
pub(crate) struct NoFailureReport;

/// Whether a 5xx response still needs a Sentry report. Each failed request is reported once,
/// by the service that failed it: not again after its handler captured an error, and not by
/// the gateway that forwarded it. Fly replays a `fly-replay` answer on another machine, so no
/// client sees it.
fn needs_failure_report(response: &axum::http::Response<Body>) -> bool {
    response.status().is_server_error()
        && response.extensions().get::<NoFailureReport>().is_none()
        && !response.headers().contains_key("fly-replay")
        && sentry::Hub::current().last_event_id().is_none()
}

#[derive(Clone)]
struct UriHiddenFromSentry(Uri);

/// SentryHttpLayer copies the request URL and every header it doesn't consider sensitive onto
/// the transaction, which skips `before_send`. Query strings carry user data (STT keyword hints
/// hold participant names), and client headers carry the device fingerprint and the usage-data
/// opt-out. So SentryHttpLayer sees only the path and sensitive headers, and
/// `restore_request_uri` puts the full URI back before the handlers run.
async fn hide_request_from_sentry(mut request: Request<Body>) -> Request<Body> {
    for value in request.headers_mut().values_mut() {
        value.set_sensitive(true);
    }
    if request.uri().query().is_some() {
        let mut parts = request.uri().clone().into_parts();
        parts.path_and_query = request.uri().path().parse().ok();
        let without_query = Uri::from_parts(parts).unwrap_or_else(|_| Uri::from_static("/"));
        let uri = std::mem::replace(request.uri_mut(), without_query);
        request.extensions_mut().insert(UriHiddenFromSentry(uri));
    }
    request
}

async fn restore_request_uri(mut request: Request<Body>) -> Request<Body> {
    if let Some(UriHiddenFromSentry(uri)) = request.extensions_mut().remove() {
        *request.uri_mut() = uri;
    }
    request
}

fn observe_requests(router: Router, env: &'static Env) -> Router {
    router.layer(
        ServiceBuilder::new()
            .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
            .layer(PropagateRequestIdLayer::x_request_id())
            .layer(NewSentryLayer::<Request<Body>>::new_from_top())
            .layer(axum::middleware::map_request(hide_request_from_sentry))
            .layer(SentryHttpLayer::new().enable_transaction())
            .layer(axum::middleware::map_request(restore_request_uri))
            .layer(
                TraceLayer::new_for_http()
                    .make_span_with(|request: &Request<Body>| {
                        let path = request.uri().path();

                        if path == "/health" || path == "/drain" {
                            return tracing::Span::none();
                        }

                        let method = request.method();
                        let matched_path = request
                            .extensions()
                            .get::<MatchedPath>()
                            .map(MatchedPath::as_str)
                            .unwrap_or("<unmatched>");
                        let scheme = request_scheme(request);
                        let (server_address, server_port) =
                            request_server_endpoint(request, &scheme);
                        let span_op = match path {
                            p if p.starts_with("/llm") || p.starts_with("/chat/completions") => {
                                "http.server.llm"
                            }
                            p if p.starts_with("/stt") || p.starts_with("/listen") => {
                                "http.server.stt"
                            }
                            _ => "http.server",
                        };

                        let span = tracing::info_span!(
                            "http_request",
                            http.request.method = %method,
                            http.route = %matched_path,
                            url.scheme = %scheme,
                            http.response.status_code = tracing::field::Empty,
                            server.address = tracing::field::Empty,
                            server.port = tracing::field::Empty,
                            anarlog.subsystem = "edge",
                            anarlog.stt.provider.name = tracing::field::Empty,
                            anarlog.stt.routing_strategy = tracing::field::Empty,
                            anarlog.stt.model = tracing::field::Empty,
                            anarlog.stt.language_codes = tracing::field::Empty,
                            anarlog.audio.sample_rate_hz = tracing::field::Empty,
                            anarlog.audio.channel_count = tracing::field::Empty,
                            gen_ai.provider.name = tracing::field::Empty,
                            anarlog.gen_ai.request.streaming = tracing::field::Empty,
                            anarlog.gen_ai.request.message_count = tracing::field::Empty,
                            error.type = tracing::field::Empty,
                            otel.status_code = tracing::field::Empty,
                            otel.kind = "server",
                            otel.name = %format!("{} {}", method, matched_path),
                            span.op = %span_op,
                        );
                        if let Some(server_address) = server_address.as_deref() {
                            span.record("server.address", server_address);
                        }
                        if let Some(server_port) = server_port {
                            span.record("server.port", server_port as i64);
                        }
                        anlg_observability::set_remote_parent(&span, request.headers());
                        span
                    })
                    .on_request(|request: &Request<Body>, span: &tracing::Span| {
                        // Skip logging for liveness and drain checks. Subsystem readiness
                        // checks remain traced so failures have debugging context.
                        if request.uri().path() == "/health" || request.uri().path() == "/drain" {
                            return;
                        }
                        configure_sentry_trace_scope(span, env, SystemTime::now());
                        tracing::info!(
                            parent: span,
                            http.request.method = %request.method(),
                            "http_request_started"
                        );
                    })
                    .on_response(
                        |response: &axum::http::Response<axum::body::Body>,
                         latency: std::time::Duration,
                         span: &tracing::Span| {
                            if span.is_disabled() {
                                return;
                            }
                            span.record(
                                "http.response.status_code",
                                response.status().as_u16() as i64,
                            );
                            if response.status().is_server_error() {
                                anlg_observability::mark_span_as_error(
                                    span,
                                    &response.status().as_u16().to_string(),
                                );
                            }
                            tracing::info!(
                                parent: span,
                                http.response.status_code = %response.status().as_u16(),
                                anarlog.duration_ms = %latency.as_millis(),
                                "http_request_finished"
                            );
                            if needs_failure_report(response) {
                                tracing::error!(
                                    parent: span,
                                    error.type = %response.status().as_u16(),
                                    anarlog.duration_ms = %latency.as_millis(),
                                    "http_request_failed"
                                );
                            }
                        },
                    )
                    .on_failure(
                        |failure_class: ServerErrorsFailureClass,
                         latency: std::time::Duration,
                         span: &tracing::Span| {
                            // on_response already handled 5xx statuses. A body error comes from a
                            // stream whose producer reports it: an upstream LLM stream or the
                            // service behind this gateway.
                            if span.is_disabled()
                                || matches!(failure_class, ServerErrorsFailureClass::StatusCode(_))
                            {
                                return;
                            }
                            anlg_observability::mark_span_as_error(span, "http_server_failure");
                            tracing::warn!(
                                parent: span,
                                error.type = "http_server_failure",
                                anarlog.duration_ms = %latency.as_millis(),
                                "http_request_failed"
                            );
                        },
                    ),
            ),
    )
}

fn build_analytics_client(env: &Env) -> Arc<anlg_analytics::AnalyticsClient> {
    let mut builder = anlg_analytics::AnalyticsClientBuilder::default()
        .with_event_property(
            "app_version",
            option_env!("APP_VERSION").unwrap_or("unknown"),
        )
        .with_event_property("service", env.anarlog_service.name())
        .with_event_property("channel", "hosted")
        .with_event_property(
            "environment",
            if cfg!(debug_assertions) {
                "development"
            } else {
                "production"
            },
        );
    if let Some(revision) = option_env!("GH_SHA").filter(|revision| !revision.is_empty()) {
        builder = builder.with_event_property("serving_revision", revision);
    }
    if cfg!(debug_assertions) {
        tracing::info!("analytics: dev mode, printing events as tracing");
    } else {
        let key = env
            .posthog_api_key
            .as_ref()
            .expect("POSTHOG_API_KEY is required in production");
        builder = builder.with_posthog(key);
    }
    Arc::new(builder.build())
}

async fn bind_dual_stack_listener(
    port: u16,
) -> std::io::Result<(tokio::net::TcpListener, SocketAddr)> {
    let v6_addr = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
    let v6_attempt = (|| -> std::io::Result<tokio::net::TcpListener> {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV6,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        socket.set_only_v6(false)?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&v6_addr.into())?;
        socket.listen(1024)?;
        tokio::net::TcpListener::from_std(socket.into())
    })();
    match v6_attempt {
        Ok(listener) => {
            let bound = listener.local_addr().unwrap_or(v6_addr);
            Ok((listener, bound))
        }
        Err(error) => {
            tracing::warn!(%error, port, "dual-stack IPv6 bind failed; falling back to IPv4");
            let v4_addr = SocketAddr::from(([0, 0, 0, 0], port));
            let listener = tokio::net::TcpListener::bind(v4_addr).await?;
            let bound = listener.local_addr().unwrap_or(v4_addr);
            Ok((listener, bound))
        }
    }
}

fn main() -> std::io::Result<()> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    let _ = openapi::write_openapi_json();

    let env = env();

    let _guard = sentry::init(sentry::ClientOptions {
        dsn: env.sentry_dsn.as_ref().and_then(|s| s.parse().ok()),
        release: option_env!("APP_VERSION").map(|v| format!("anarlog-api@{}", v).into()),
        environment: Some(
            if cfg!(debug_assertions) {
                "development"
            } else {
                "production"
            }
            .into(),
        ),
        traces_sample_rate: 1.0,
        sample_rate: 1.0,
        send_default_pii: false,
        auto_session_tracking: true,
        session_mode: sentry::SessionMode::Request,
        attach_stacktrace: true,
        max_breadcrumbs: 100,
        before_send: Some(Arc::new(anlg_user_error::sanitize_sentry_event)),
        ..Default::default()
    });

    sentry::configure_scope(|scope| {
        scope.set_tag("service.namespace", "anarlog");
        scope.set_tag("service.name", env.anarlog_service.name());
        if let Some(revision) = option_env!("GH_SHA").filter(|revision| !revision.is_empty()) {
            scope.set_tag("serving_revision", revision);
        }
    });

    let observability = observability::init(env.anarlog_service.name(), &env.observability);

    if let Some(stt) = &env.stt {
        anlg_transcribe_proxy::ApiKeys::from(&stt.stt).log_configured_providers();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (listener, addr) = bind_dual_stack_listener(env.port).await.unwrap();
            let session_gate = anlg_transcribe_proxy::SessionGate::new();
            let shutdown_signals = OsShutdownSignals::new();
            let app = app_with_session_gate(env, session_gate.clone()).await;
            let cancellation = CancellationToken::new();
            let worker_task = env.anarlog_attachment_backup_gc_enabled.then(|| {
                let (stripe, loops) = env
                    .subscription
                    .as_ref()
                    .expect("cleanup requires Stripe and Loops configuration");
                let config =
                    anlg_api_subscription::SubscriptionConfig::new(&env.supabase, stripe, loops);
                let worker = anlg_api_subscription::CleanupWorker::new(&config);
                let worker_cancellation = cancellation.clone();
                tokio::spawn(worker.run(worker_cancellation))
            });
            tracing::info!(addr = %addr, "server_listening");

            let shutdown_cancellation = cancellation.clone();
            let shutdown_gate = session_gate.clone();
            let server_result = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    drive_shutdown(shutdown_gate, shutdown_signals, TERM_DRAIN_TIMEOUT).await;
                    shutdown_cancellation.cancel();
                })
                .await;
            cancellation.cancel();
            if let Some(mut worker_task) = worker_task
                && tokio::time::timeout(Duration::from_secs(20), &mut worker_task)
                    .await
                    .is_err()
            {
                tracing::warn!("durable_cleanup_worker_shutdown_timed_out");
                worker_task.abort();
            }
            server_result.unwrap();
        });

    if let Some(client) = sentry::Hub::current().client() {
        client.close(Some(Duration::from_secs(2)));
    }
    observability.shutdown();

    Ok(())
}

#[derive(Clone)]
struct SubsystemHealthState {
    service: Service,
    region: Region,
    integrations_configured: bool,
    billing_configured: bool,
    billing_webhooks: bool,
    sync_configured: bool,
    transcription_configured: bool,
    llm_configured: bool,
    session_gate: anlg_transcribe_proxy::SessionGate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceReadiness {
    Ready,
    WrongRole,
    NotConfigured,
    WebhookUnavailable,
    Draining,
}

impl ServiceReadiness {
    fn evaluate(
        expected_role: bool,
        configured: bool,
        webhook_ready: bool,
        phase: anlg_transcribe_proxy::DrainPhase,
    ) -> Self {
        if !expected_role {
            Self::WrongRole
        } else if !configured {
            Self::NotConfigured
        } else if !webhook_ready {
            Self::WebhookUnavailable
        } else {
            match phase {
                anlg_transcribe_proxy::DrainPhase::Accepting => Self::Ready,
                anlg_transcribe_proxy::DrainPhase::Draining => Self::Draining,
            }
        }
    }

    fn is_ready(self) -> bool {
        self == Self::Ready
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubsystemReadiness {
    Ready,
    NotConfigured,
    Draining,
}

impl SubsystemReadiness {
    fn evaluate(configured: bool, phase: anlg_transcribe_proxy::DrainPhase) -> Self {
        match phase {
            anlg_transcribe_proxy::DrainPhase::Draining => Self::Draining,
            anlg_transcribe_proxy::DrainPhase::Accepting if configured => Self::Ready,
            anlg_transcribe_proxy::DrainPhase::Accepting => Self::NotConfigured,
        }
    }

    fn is_ready(self) -> bool {
        self == Self::Ready
    }

    fn status_str(self) -> &'static str {
        match self {
            Self::Ready => "ok",
            Self::NotConfigured => "not_configured",
            Self::Draining => "unavailable",
        }
    }
}

async fn service_readiness(
    axum::extract::Path(expected): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<SubsystemHealthState>,
) -> axum::response::Response {
    let configured = match state.service {
        Service::Ai => state.transcription_configured && state.llm_configured,
        Service::Sync => state.sync_configured,
        Service::Core => state.integrations_configured && state.billing_configured,
        Service::Billing => state.billing_configured,
        Service::All => {
            state.transcription_configured
                && state.llm_configured
                && state.sync_configured
                && state.integrations_configured
                && state.billing_configured
        }
    };
    let webhook_ready = !state.billing_webhooks || billing_webhook::ready().await;
    let expected_role = expected == state.service.name()
        || (expected == "billing-unified"
            && state.service == Service::Billing
            && state.billing_webhooks)
        || (expected == "eu-ai" && state.service == Service::Ai && state.region == Region::Eu);
    let phase = state.session_gate.phase();
    let readiness = ServiceReadiness::evaluate(expected_role, configured, webhook_ready, phase);
    let ready = readiness.is_ready();
    let draining = phase == anlg_transcribe_proxy::DrainPhase::Draining;
    subsystem_health_response(
        ready,
        serde_json::json!({
            "ready": ready,
            "service": state.service,
            "version": option_env!("APP_VERSION").unwrap_or("unknown"),
            "configured": configured,
            "webhook_ready": webhook_ready,
            "draining": draining,
        }),
    )
}

fn subsystem_health_response(ok: bool, body: serde_json::Value) -> axum::response::Response {
    use axum::response::IntoResponse;

    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    // A 503 here takes the machine out of Fly's rotation; no client request failed.
    (status, axum::Extension(NoFailureReport), Json(body)).into_response()
}

fn subsystem_readiness_response(
    configured: bool,
    phase: anlg_transcribe_proxy::DrainPhase,
) -> axum::response::Response {
    let readiness = SubsystemReadiness::evaluate(configured, phase);
    let draining = phase == anlg_transcribe_proxy::DrainPhase::Draining;
    subsystem_health_response(
        readiness.is_ready(),
        serde_json::json!({
            "status": readiness.status_str(),
            "configured": configured,
            "draining": draining,
        }),
    )
}

async fn sync_health(
    axum::extract::State(state): axum::extract::State<SubsystemHealthState>,
) -> axum::response::Response {
    subsystem_readiness_response(state.sync_configured, state.session_gate.phase())
}

async fn transcription_health(
    axum::extract::State(state): axum::extract::State<SubsystemHealthState>,
) -> axum::response::Response {
    subsystem_readiness_response(state.transcription_configured, state.session_gate.phase())
}

async fn llm_health(
    axum::extract::State(state): axum::extract::State<SubsystemHealthState>,
) -> axum::response::Response {
    subsystem_readiness_response(state.llm_configured, state.session_gate.phase())
}

const TERM_DRAIN_TIMEOUT: Duration = Duration::from_secs(270);

async fn drain_status(
    axum::extract::State(gate): axum::extract::State<anlg_transcribe_proxy::SessionGate>,
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "draining": gate.is_draining(),
        "active_streams": gate.active(),
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownSignal {
    Drain,
    ForceStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownState {
    Running,
    Draining,
    ForceStopping { deadline: tokio::time::Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownOutcome {
    Drained,
    TimedOut,
}

trait ShutdownSignalSource {
    async fn recv(&mut self) -> Option<ShutdownSignal>;
}

#[cfg(unix)]
struct OsShutdownSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    drain: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl OsShutdownSignals {
    fn new() -> Self {
        Self {
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM signal handler"),
            interrupt: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("failed to install SIGINT signal handler"),
            drain: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                .expect("failed to install SIGUSR1 signal handler"),
        }
    }
}

#[cfg(unix)]
impl ShutdownSignalSource for OsShutdownSignals {
    async fn recv(&mut self) -> Option<ShutdownSignal> {
        // Biased toward force-stop so a simultaneous SIGTERM/SIGINT is never
        // masked by SIGUSR1. Keeping one persistent set of signal streams across
        // all state transitions eliminates the SIGUSR1 -> SIGTERM handover window.
        tokio::select! {
            biased;
            res = self.terminate.recv() => res.map(|()| ShutdownSignal::ForceStop),
            res = self.interrupt.recv() => res.map(|()| ShutdownSignal::ForceStop),
            res = self.drain.recv() => res.map(|()| ShutdownSignal::Drain),
        }
    }
}

#[cfg(not(unix))]
struct OsShutdownSignals {
    stopped: bool,
}

#[cfg(not(unix))]
impl OsShutdownSignals {
    fn new() -> Self {
        Self { stopped: false }
    }
}

#[cfg(not(unix))]
impl ShutdownSignalSource for OsShutdownSignals {
    async fn recv(&mut self) -> Option<ShutdownSignal> {
        if self.stopped {
            return None;
        }
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install CTRL+C signal handler");
        self.stopped = true;
        Some(ShutdownSignal::ForceStop)
    }
}

async fn drive_shutdown(
    gate: anlg_transcribe_proxy::SessionGate,
    mut signals: impl ShutdownSignalSource,
    force_timeout: Duration,
) -> ShutdownOutcome {
    let mut state = ShutdownState::Running;
    let idle = gate.wait_until_idle();
    tokio::pin!(idle);

    loop {
        state = match state {
            ShutdownState::Running => match signals.recv().await {
                Some(ShutdownSignal::Drain) => {
                    gate.begin_drain();
                    tracing::info!(
                        active_streams = gate.active(),
                        force_timeout_ms = Option::<u64>::None,
                        "api_drain_started"
                    );
                    ShutdownState::Draining
                }
                Some(ShutdownSignal::ForceStop) | None => {
                    gate.begin_drain();
                    tracing::info!(
                        active_streams = gate.active(),
                        force_timeout_ms = Some(force_timeout.as_millis() as u64),
                        "api_drain_started"
                    );
                    ShutdownState::ForceStopping {
                        deadline: tokio::time::Instant::now() + force_timeout,
                    }
                }
            },
            ShutdownState::Draining => {
                tokio::select! {
                    biased;
                    _ = &mut idle => return ShutdownOutcome::Drained,
                    signal = signals.recv() => match signal {
                        Some(ShutdownSignal::Drain) => ShutdownState::Draining,
                        Some(ShutdownSignal::ForceStop) => {
                            tracing::info!(
                                active_streams = gate.active(),
                                "api_drain_force_stop_received"
                            );
                            ShutdownState::ForceStopping {
                                deadline: tokio::time::Instant::now() + force_timeout,
                            }
                        }
                        None => {
                            idle.await;
                            return ShutdownOutcome::Drained;
                        }
                    }
                }
            }
            ShutdownState::ForceStopping { deadline } => {
                tokio::select! {
                    biased;
                    _ = &mut idle => return ShutdownOutcome::Drained,
                    _ = tokio::time::sleep_until(deadline) => {
                        tracing::warn!(active_streams = gate.active(), "api_drain_timeout");
                        return ShutdownOutcome::TimedOut;
                    }
                }
            }
        };
    }
}

async fn openapi_json() -> axum::Json<utoipa::openapi::OpenApi> {
    axum::Json(openapi::openapi())
}

async fn version() -> &'static str {
    option_env!("APP_VERSION").unwrap_or("unknown")
}

fn configure_sentry_trace_scope(span: &tracing::Span, env: &Env, request_started_at: SystemTime) {
    let Some(trace_identifiers) = anlg_observability::span_identifiers(span) else {
        return;
    };

    let trace_url = build_honeycomb_trace_url(env, &trace_identifiers, request_started_at);
    sentry::configure_scope(|scope| {
        scope.set_tag(
            "anarlog.honeycomb.trace_id",
            trace_identifiers.trace_id.as_str(),
        );
        scope.set_tag(
            "anarlog.honeycomb.span_id",
            trace_identifiers.span_id.as_str(),
        );
        if let Some(trace_url) = trace_url.as_deref() {
            scope.set_tag("anarlog.honeycomb.trace_url", trace_url);
        }

        let mut context = std::collections::BTreeMap::new();
        context.insert("trace_id".into(), Value::String(trace_identifiers.trace_id));
        context.insert("span_id".into(), Value::String(trace_identifiers.span_id));
        if let Some(trace_url) = trace_url {
            context.insert("trace_url".into(), Value::String(trace_url));
        }
        scope.set_context("anarlog.honeycomb", Context::Other(context));
    });
}

fn build_honeycomb_trace_url(
    env: &Env,
    trace_identifiers: &anlg_observability::TraceIdentifiers,
    request_started_at: SystemTime,
) -> Option<String> {
    let team = env.observability.honeycomb_ui_team.as_deref()?;
    let environment = env.observability.honeycomb_ui_environment.as_deref()?;
    let base_url = env
        .observability
        .honeycomb_ui_base_url
        .as_deref()
        .unwrap_or("https://ui.honeycomb.io")
        .trim_end_matches('/');
    let trace_start_ts = request_started_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs()
        .to_string();

    let mut url = url::Url::parse(&format!(
        "{base_url}/{team}/environments/{environment}/trace"
    ))
    .ok()?;
    url.query_pairs_mut()
        .append_pair("trace_id", trace_identifiers.trace_id.as_str())
        .append_pair("span", trace_identifiers.span_id.as_str())
        .append_pair("trace_start_ts", trace_start_ts.as_str());

    Some(url.into())
}

#[cfg(test)]
mod tests;
