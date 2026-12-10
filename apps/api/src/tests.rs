use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    routing::get,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, method, path},
};

use super::*;

const TEST_KEY_ID: &str = "sync-composition-test";

#[tokio::test]
async fn standalone_services_build_without_other_services_credentials() {
    for role in ["ai", "sync", "core", "billing"] {
        let mut values = vec![
            ("ANARLOG_SERVICE", role),
            ("SUPABASE_URL", "http://127.0.0.1:54321"),
            ("SUPABASE_ANON_KEY", "anon"),
            ("SUPABASE_SERVICE_ROLE_KEY", "service"),
        ];
        match role {
            "ai" => values.extend([
                ("OPENROUTER_API_KEY", "key"),
                ("API_BASE_URL", "http://127.0.0.1:3001"),
            ]),
            "sync" => values.extend([
                ("RESEND_API_KEY", "key"),
                ("RESEND_FROM_EMAIL", "test@example.com"),
            ]),
            "core" | "billing" => values.extend([
                ("STRIPE_SECRET_KEY", "sk_test_role"),
                ("STRIPE_MONTHLY_PRICE_ID", "price_monthly"),
                ("STRIPE_YEARLY_PRICE_ID", "price_yearly"),
                ("LOOPS_KEY", "loops"),
            ]),
            _ => unreachable!(),
        }
        let raw = envy::from_iter(
            values
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string())),
        )
        .unwrap();
        let config = crate::env::RuntimeConfig::resolve(raw).unwrap();
        let app = app_with_env(Box::leak(Box::new(config))).await;
        assert_eq!(
            request_status(&app, Method::GET, "/health").await,
            StatusCode::OK,
            "{role}"
        );
    }
}

#[tokio::test]
async fn service_roles_only_expose_owned_routes() {
    for role in ["all", "ai", "sync", "core", "billing"] {
        let config = crate::env::RuntimeConfig::resolve(deserialize_api_env([
            ("ANARLOG_SERVICE", role),
            ("NANGO_API_KEY", "nango-key"),
            ("NANGO_WEBHOOK_SIGNING_KEY", "signing-key"),
            ("STRIPE_SECRET_KEY", "sk_test_role"),
            ("STRIPE_MONTHLY_PRICE_ID", "price_monthly"),
            ("STRIPE_YEARLY_PRICE_ID", "price_yearly"),
            ("LOOPS_KEY", "loops-key"),
        ]))
        .unwrap();
        let app = app_with_env(Box::leak(Box::new(config))).await;
        for (owner, method, path) in [
            ("ai", Method::POST, "/llm/chat/completions"),
            ("ai", Method::GET, "/llm/models"),
            ("ai", Method::GET, "/listen"),
            ("sync", Method::GET, "/v1/cloud-api/settings"),
            ("sync", Method::PUT, "/v1/sync-snapshots/session"),
            ("core", Method::GET, "/nango/connections"),
            ("core", Method::DELETE, "/subscription/delete-account"),
            ("core", Method::DELETE, "/rpc/delete-account"),
            ("core", Method::DELETE, "/billing/delete-account"),
            ("billing", Method::POST, "/subscription/start-trial"),
            ("billing", Method::GET, "/rpc/can-start-trial"),
            ("billing", Method::POST, "/billing/start-trial"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let expected = if role == "all" || role == owner {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(response.status(), expected, "{role}: {path}");
        }
    }
}
const TEST_PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgWTFfCGljY6aw3Hrt\n\
kHmPRiazukxPLb6ilpRAewjW8nihRANCAATDskChT+Altkm9X7MI69T3IUmrQU0L\n\
950IxEzvw/x5BMEINRMrXLBJhqzO9Bm+d6JbqA21YQmd1Kt4RzLJR1W+\n\
-----END PRIVATE KEY-----";

fn token_with_entitlements(entitlements: &[&str]) -> String {
    token_with_billing(json!({ "entitlements": entitlements }))
}

fn token_with_billing(billing: serde_json::Value) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(TEST_KEY_ID.to_string());
    let expires_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3_600;

    let mut claims = json!({
        "sub": "editor-user",
        "aud": "authenticated",
        "exp": expires_at,
    });
    claims
        .as_object_mut()
        .unwrap()
        .extend(billing.as_object().unwrap().clone());
    encode(
        &header,
        &claims,
        &EncodingKey::from_ec_pem(TEST_PRIVATE_KEY.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn non_pro_token() -> String {
    token_with_entitlements(&[])
}

fn test_sync_rate_limit(burst: u32) -> rate_limit::RateLimitState {
    let quota = || {
        governor::Quota::with_period(Duration::from_secs(1))
            .unwrap()
            .allow_burst(NonZeroU32::new(burst).unwrap())
    };
    rate_limit::RateLimitState::builder()
        .pro(quota())
        .free(quota())
        .enforce_in_debug()
        .build()
}

fn test_sync_state(server: &MockServer) -> anlg_api_sync::AppState {
    let config =
        anlg_api_sync::SyncConfig::new(server.uri(), "anon-key", "service-role-key").unwrap();
    anlg_api_sync::AppState::new(config)
}

async fn response_bytes(response: axum::response::Response) -> Vec<u8> {
    to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap()
        .to_vec()
}

fn deserialize_api_env(
    additional_values: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Env {
    let mut values = vec![
        ("SUPABASE_URL", "http://127.0.0.1:54321"),
        ("SUPABASE_ANON_KEY", "anon-key"),
        ("SUPABASE_SERVICE_ROLE_KEY", "service-role-key"),
        ("OPENROUTER_API_KEY", "openrouter-key"),
        ("API_BASE_URL", "http://127.0.0.1:3001"),
        ("RESEND_API_KEY", "resend-key"),
        ("RESEND_FROM_EMAIL", "test@example.com"),
    ];
    values.extend(additional_values);

    envy::from_iter(
        values
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    )
    .unwrap()
}

fn api_env(with_hosted_integrations: bool) -> &'static crate::env::RuntimeConfig {
    let mut integration_values = Vec::new();
    if with_hosted_integrations {
        integration_values.extend([
            ("NANGO_API_KEY", "nango-key"),
            ("NANGO_WEBHOOK_SIGNING_KEY", "nango-signing-key"),
            ("STRIPE_SECRET_KEY", "sk_test_hosted"),
            ("STRIPE_MONTHLY_PRICE_ID", "price_monthly"),
            ("STRIPE_YEARLY_PRICE_ID", "price_yearly"),
            ("LOOPS_KEY", "loops-key"),
            ("PYANNOTE_API_KEY", "pyannote-key"),
            ("EXA_API_KEY", "exa-key"),
            ("JINA_API_KEY", "jina-key"),
        ]);
    }

    let env = deserialize_api_env(integration_values);
    let config = crate::env::RuntimeConfig::resolve(env)
        .unwrap_or_else(|error| panic!("environment should validate: {error}"));
    Box::leak(Box::new(config))
}

fn api_env_with_subsystems() -> &'static crate::env::RuntimeConfig {
    let env = deserialize_api_env([("DEEPGRAM_API_KEY", "deepgram-key")]);
    let config = crate::env::RuntimeConfig::resolve(env)
        .unwrap_or_else(|error| panic!("environment should validate: {error}"));
    Box::leak(Box::new(config))
}

async fn request_status(app: &Router, method: Method, path: &str) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

async fn request_json(app: &Router, path: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = serde_json::from_slice(&response_bytes(response).await).unwrap();
    (status, body)
}

fn subsystem_health_app(
    sync_configured: bool,
    transcription_configured: bool,
    llm_configured: bool,
    session_gate: anlg_transcribe_proxy::SessionGate,
) -> Router {
    Router::new()
        .route("/health/sync", get(sync_health))
        .route("/health/transcription", get(transcription_health))
        .route("/health/llm", get(llm_health))
        .with_state(SubsystemHealthState {
            service: Service::All,
            region: Region::Us,
            integrations_configured: false,
            billing_configured: false,
            billing_webhooks: false,
            sync_configured,
            transcription_configured,
            llm_configured,
            session_gate,
        })
}

#[tokio::test]
async fn boots_with_minimal_self_hosted_configuration() {
    let app = app_with_env(api_env(false)).await;

    assert_eq!(
        request_status(&app, Method::GET, "/health").await,
        StatusCode::OK
    );
    for (method, path) in [
        (Method::POST, "/sync/replica/credentials"),
        (Method::PUT, "/sync/e2ee/identity"),
        (
            Method::GET,
            "/sync/e2ee/witness/11111111-1111-4111-8111-111111111111",
        ),
    ] {
        assert_eq!(
            request_status(&app, method, path).await,
            StatusCode::UNAUTHORIZED,
            "core encrypted replica route should be mounted: {path}"
        );
    }
    for (method, path) in [
        (Method::POST, "/sync/token"),
        (Method::POST, "/sync/attachment-backups/reserve"),
        (
            Method::PUT,
            "/sync/shares/11111111-1111-4111-8111-111111111111/snapshot",
        ),
        (
            Method::POST,
            "/sync/shares/11111111-1111-4111-8111-111111111111/live/ticket",
        ),
    ] {
        assert_eq!(
            request_status(&app, method, path).await,
            StatusCode::UNAUTHORIZED,
            "sync route should not depend on SQLite Cloud: {path}"
        );
    }
    let (sync_status, sync_body) = request_json(&app, "/health/sync").await;
    assert_eq!(sync_status, StatusCode::OK);
    assert_eq!(
        sync_body,
        json!({"status": "ok", "configured": true, "draining": false})
    );
    for (method, path) in [
        (Method::POST, "/research/search"),
        (Method::POST, "/pyannote/v1/diarize"),
        (Method::POST, "/nango/session"),
        (Method::POST, "/nango/webhook"),
        (Method::POST, "/calendar/google/list-calendars"),
        (Method::GET, "/subscription/can-start-trial"),
    ] {
        assert_eq!(
            request_status(&app, method, path).await,
            StatusCode::NOT_FOUND,
            "optional route should not be mounted: {path}"
        );
    }
}

#[tokio::test]
async fn subsystem_health_routes_are_mounted_unauthenticated_and_secret_free() {
    let app = app_with_env(api_env_with_subsystems()).await;

    let (sync_status, sync_body) = request_json(&app, "/health/sync").await;
    assert_eq!(sync_status, StatusCode::OK);
    assert_eq!(
        sync_body,
        json!({"status": "ok", "configured": true, "draining": false})
    );

    let (transcription_status, transcription_body) =
        request_json(&app, "/health/transcription").await;
    assert_eq!(transcription_status, StatusCode::OK);
    assert_eq!(
        transcription_body,
        json!({"status": "ok", "configured": true, "draining": false})
    );

    let (llm_status, llm_body) = request_json(&app, "/health/llm").await;
    assert_eq!(llm_status, StatusCode::OK);
    assert_eq!(
        llm_body,
        json!({"status": "ok", "configured": true, "draining": false})
    );

    let bodies = format!("{sync_body}{transcription_body}{llm_body}");
    for secret in [
        "deepgram-key",
        "openrouter-key",
        "anon-key",
        "service-role-key",
    ] {
        assert!(!bodies.contains(secret), "health response leaked {secret}");
    }
}

#[tokio::test]
async fn subsystem_health_handlers_report_unavailable_states() {
    let app = subsystem_health_app(
        false,
        false,
        false,
        anlg_transcribe_proxy::SessionGate::new(),
    );

    let (sync_status, sync_body) = request_json(&app, "/health/sync").await;
    assert_eq!(sync_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        sync_body,
        json!({"status": "not_configured", "configured": false, "draining": false})
    );

    let (transcription_status, transcription_body) =
        request_json(&app, "/health/transcription").await;
    assert_eq!(transcription_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        transcription_body,
        json!({"status": "not_configured", "configured": false, "draining": false})
    );

    let (llm_status, llm_body) = request_json(&app, "/health/llm").await;
    assert_eq!(llm_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        llm_body,
        json!({"status": "not_configured", "configured": false, "draining": false})
    );
}

#[tokio::test]
async fn subsystem_health_routes_reflect_drain_state_while_liveness_stays_ok() {
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let app = subsystem_health_app(true, true, true, gate.clone()).route("/health", get(version));

    for path in ["/health/sync", "/health/transcription", "/health/llm"] {
        let (status, body) = request_json(&app, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            body,
            json!({"status": "ok", "configured": true, "draining": false}),
            "{path}"
        );
    }

    gate.begin_drain();
    assert_eq!(
        request_status(&app, Method::GET, "/health").await,
        StatusCode::OK
    );
    for path in ["/health/sync", "/health/transcription", "/health/llm"] {
        let (status, body) = request_json(&app, path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(
            body,
            json!({"status": "unavailable", "configured": true, "draining": true}),
            "{path}"
        );
    }
}

#[tokio::test]
async fn drain_status_reports_live_streams_without_failing_health() {
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let permit = gate.try_acquire().unwrap();
    let app = app_with_session_gate(api_env(false), gate.clone()).await;

    assert_eq!(
        request_status(&app, Method::GET, "/health").await,
        StatusCode::OK
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/drain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(body["draining"], false);
    assert_eq!(body["active_streams"], 1);

    gate.begin_drain();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/drain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(body["draining"], true);
    assert_eq!(body["active_streams"], 1);
    drop(permit);
}

#[tokio::test]
async fn hosted_configuration_keeps_optional_routes_mounted() {
    let app = app_with_env(api_env(true)).await;

    for (method, path) in [
        (Method::POST, "/research/search"),
        (Method::POST, "/pyannote/v1/diarize"),
        (Method::POST, "/nango/session"),
        (Method::POST, "/calendar/google/list-calendars"),
        (Method::GET, "/subscription/can-start-trial"),
    ] {
        assert_eq!(
            request_status(&app, method, path).await,
            StatusCode::UNAUTHORIZED,
            "hosted route should remain mounted: {path}"
        );
    }
    assert_ne!(
        request_status(&app, Method::POST, "/nango/webhook").await,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn partial_optional_integration_configuration_fails_closed() {
    for (values, expected) in [
        (
            vec![("NANGO_API_KEY", "nango-key")],
            "NANGO_WEBHOOK_SIGNING_KEY is required when Nango is configured",
        ),
        (
            vec![("NANGO_WEBHOOK_SIGNING_KEY", "nango-signing-key")],
            "NANGO_API_KEY is required when Nango is configured",
        ),
        (
            vec![("NANGO_API_BASE", "https://nango.example.com")],
            "NANGO_API_KEY is required when Nango is configured",
        ),
        (
            vec![("STRIPE_SECRET_KEY", "sk_test_partial")],
            "STRIPE_MONTHLY_PRICE_ID is required when subscriptions are configured",
        ),
        (
            vec![("STRIPE_MONTHLY_PRICE_ID", "price_monthly")],
            "STRIPE_SECRET_KEY is required when subscriptions are configured",
        ),
        (
            vec![("LOOPS_KEY", "loops-key")],
            "Stripe configuration is required when subscriptions are configured",
        ),
        (
            vec![
                ("STRIPE_SECRET_KEY", "sk_test_partial"),
                ("STRIPE_MONTHLY_PRICE_ID", "price_monthly"),
                ("STRIPE_YEARLY_PRICE_ID", "price_yearly"),
            ],
            "LOOPS_KEY is required when subscriptions are configured",
        ),
        (
            vec![("PYANNOTE_API_BASE", "https://pyannote.example.com")],
            "PYANNOTE_API_KEY is required when pyannote is configured",
        ),
        (
            vec![("EXA_API_KEY", "exa-key")],
            "JINA_API_KEY is required when research is configured",
        ),
        (
            vec![("JINA_API_KEY", "jina-key")],
            "EXA_API_KEY is required when research is configured",
        ),
    ] {
        let env = deserialize_api_env(values);

        assert_eq!(
            crate::env::RuntimeConfig::resolve(env).err(),
            Some(expected.to_string())
        );
    }
}

#[tokio::test]
async fn sync_composition_allows_non_pro_web_edits_but_keeps_other_routes_pro_only() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/edit_session_share_snapshot_cas"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "code": "42501",
            "message": "editor access required"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let sync_state = test_sync_state(&server);
    let app = Router::new().nest(
        "/sync",
        build_sync_routes(
            sync_state,
            test_sync_rate_limit(10),
            test_sync_rate_limit(10),
            test_sync_rate_limit(10),
            test_sync_rate_limit(10),
            AuthState::new(&server.uri()),
        ),
    );
    let token = non_pro_token();
    for (method, path) in [
        (Method::GET, "/sync/devices"),
        (Method::POST, "/sync/e2ee/device-enrollments"),
        (
            Method::POST,
            "/sync/e2ee/device-enrollments/11111111-1111-4111-8111-111111111111/approval",
        ),
        (
            Method::POST,
            "/sync/e2ee/device-enrollments/11111111-1111-4111-8111-111111111111/reveal",
        ),
        (
            Method::POST,
            "/sync/e2ee/device-enrollments/11111111-1111-4111-8111-111111111111/deny",
        ),
        (
            Method::POST,
            "/sync/e2ee/device-enrollments/11111111-1111-4111-8111-111111111111/seal",
        ),
        (
            Method::POST,
            "/sync/e2ee/device-enrollments/11111111-1111-4111-8111-111111111111/consume",
        ),
    ] {
        let request = |authenticated| {
            let mut builder = Request::builder().method(method.clone()).uri(path);
            if authenticated {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            builder.body(Body::empty()).unwrap()
        };
        assert_eq!(
            app.clone().oneshot(request(false)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
        );
        assert_eq!(
            app.clone().oneshot(request(true)).await.unwrap().status(),
            StatusCode::FORBIDDEN,
        );
    }
    let web_edit_response = app
        .clone()
        .oneshot(
            Request::put("/sync/shares/11111111-1111-4111-8111-111111111111/web-edit")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "baseRevision": 1,
                        "mutationId": "22222222-2222-4222-8222-222222222222",
                        "title": "Title",
                        "body": {
                            "type": "doc",
                            "content": [{ "type": "paragraph" }]
                        },
                        "attachmentIds": []
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(web_edit_response.status(), StatusCode::FORBIDDEN);
    let web_edit_body: Value =
        serde_json::from_slice(&response_bytes(web_edit_response).await).unwrap();
    assert_eq!(
        web_edit_body["error"]["code"],
        "shared_note_publication_forbidden"
    );

    let token_response = app
        .clone()
        .oneshot(
            Request::post("/sync/token")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(token_response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response_bytes(token_response).await,
        b"subscription_required"
    );

    let witness_response = app
        .oneshot(
            Request::get("/sync/e2ee/witness/editor-user")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(witness_response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response_bytes(witness_response).await,
        b"subscription_required"
    );
    server.verify().await;
}

#[tokio::test]
async fn sync_composition_keeps_devices_and_sharing_available_when_credentials_are_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/publish_session_share_snapshot_cas"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "code": "42501",
            "message": "share manager access required"
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_sync_device_limit"))
        .and(body_json(json!({ "p_actor_user_id": "editor-user" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(3)))
        .expect(1)
        .mount(&server)
        .await;

    let sync_state = test_sync_state(&server);
    for route in [
        "/rest/v1/sync_devices",
        "/rest/v1/e2ee_device_enrollment_requests",
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
    }
    let app = Router::new().nest(
        "/sync",
        build_sync_routes(
            sync_state,
            test_sync_rate_limit(1),
            test_sync_rate_limit(1),
            test_sync_rate_limit(1),
            test_sync_rate_limit(1),
            AuthState::new(&server.uri()),
        ),
    );
    let token = token_with_entitlements(&["hyprnote_pro"]);
    let cloudsync_request = || {
        Request::post("/sync/token")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };

    let first_cloudsync_response = app.clone().oneshot(cloudsync_request()).await.unwrap();
    assert_eq!(
        first_cloudsync_response.status(),
        StatusCode::UPGRADE_REQUIRED
    );
    let second_cloudsync_response = app.clone().oneshot(cloudsync_request()).await.unwrap();
    assert_eq!(
        second_cloudsync_response.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let devices_request = || {
        Request::get("/sync/devices")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-anarlog-device-approval", "explicit-v1")
            .body(Body::empty())
            .unwrap()
    };
    let devices_response = app.clone().oneshot(devices_request()).await.unwrap();
    assert_eq!(devices_response.status(), StatusCode::OK);
    let limited_devices_response = app.clone().oneshot(devices_request()).await.unwrap();
    assert_eq!(
        limited_devices_response.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let share_response = app
        .oneshot(
            Request::put("/sync/shares/11111111-1111-4111-8111-111111111111/snapshot")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "baseRevision": 0,
                        "mutationId": "22222222-2222-4222-8222-222222222222",
                        "title": "Title",
                        "body": {
                            "type": "doc",
                            "content": [{ "type": "paragraph" }]
                        },
                        "attachmentIds": []
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(share_response.status(), StatusCode::FORBIDDEN);
    let share_body: Value = serde_json::from_slice(&response_bytes(share_response).await).unwrap();
    assert_eq!(
        share_body["error"]["code"],
        "shared_note_publication_forbidden"
    );
    server.verify().await;
}

#[tokio::test]
async fn llm_models_bypasses_completion_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .mount(&server)
        .await;

    let mut env = deserialize_api_env([("ANARLOG_SERVICE", "ai")]);
    env.supabase.supabase_url = server.uri();
    let config = crate::env::RuntimeConfig::resolve(env).unwrap();
    let app = routes::build_ai_routes(
        &config,
        anlg_transcribe_proxy::SessionGate::new(),
        build_analytics_client(&config),
        routes::llm_rate_limit_builder().enforce_in_debug().build(),
    );

    let free_token = token_with_entitlements(&[]);
    for expected in [
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let completion = app
            .clone()
            .oneshot(
                Request::post("/llm/chat/completions")
                    .header(header::AUTHORIZATION, format!("Bearer {free_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(completion.status(), expected);
    }

    let models_response = app
        .oneshot(
            Request::get("/llm/models")
                .header(header::AUTHORIZATION, format!("Bearer {free_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(models_response.status(), StatusCode::OK);
}

#[tokio::test]
async fn eu_region_verifies_us_tokens_and_serves_only_eu_routes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_llm_spend_today"))
        .respond_with(ResponseTemplate::new(200).set_body_json(1_000.0))
        .mount(&server)
        .await;

    let mut env = deserialize_api_env([
        ("ANARLOG_SERVICE", "ai"),
        ("ANARLOG_REGION", "eu"),
        ("DEEPGRAM_API_KEY", "deepgram-key"),
        ("EXA_API_KEY", "exa-key"),
        ("JINA_API_KEY", "jina-key"),
    ]);
    env.supabase.supabase_url = server.uri();
    let config = crate::env::RuntimeConfig::resolve(env).unwrap();
    let app = routes::build_ai_routes(
        &config,
        anlg_transcribe_proxy::SessionGate::new(),
        build_analytics_client(&config),
        routes::llm_rate_limit_builder().build(),
    );
    let token = token_with_entitlements(&["hyprnote_pro"]);
    let request = |method: Method, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };

    let models = app
        .clone()
        .oneshot(request(Method::GET, "/llm/models"))
        .await
        .unwrap();
    assert_eq!(models.status(), StatusCode::OK);
    let models: Value = serde_json::from_slice(&response_bytes(models).await).unwrap();
    let ids: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"~anthropic/claude-sonnet-latest"));
    assert!(!ids.contains(&"~x-ai/grok-latest"));

    let trial = token_with_billing(json!({
        "entitlements": ["hyprnote_pro"],
        "subscription_status": "trialing",
        "trial_end": SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 86_400,
    }));
    let trial_models = app
        .clone()
        .oneshot(
            Request::get("/llm/models")
                .header(header::AUTHORIZATION, format!("Bearer {trial}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let trial_models: Value = serde_json::from_slice(&response_bytes(trial_models).await).unwrap();
    let trial_ids: Vec<_> = trial_models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert!(trial_ids.contains(&"google/gemini-4-hydrogen"));
    assert!(!trial_ids.contains(&"google/gemini-4-neon"));
    assert!(!trial_ids.contains(&"~anthropic/claude-opus-latest"));

    let exhausted = app
        .clone()
        .oneshot(
            Request::post("/llm/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);

    for (method, uri, expected) in [
        (
            Method::POST,
            "/listen?provider=deepgram",
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::POST,
            "/listen?provider=hyprnote&callback=https://example.com",
            StatusCode::BAD_REQUEST,
        ),
        (Method::GET, "/stt/status/pipeline", StatusCode::NOT_FOUND),
        (
            Method::POST,
            "/stt/callback/deepgram/job",
            StatusCode::NOT_FOUND,
        ),
        (Method::POST, "/search", StatusCode::NOT_FOUND),
    ] {
        let response = app.clone().oneshot(request(method, uri)).await.unwrap();
        assert_eq!(response.status(), expected, "{uri}");
        if expected == StatusCode::BAD_REQUEST {
            let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
            assert_eq!(body["error"], "unavailable_in_eu_region", "{uri}");
        }
    }
}

#[tokio::test]
async fn llm_routes_apply_the_callers_plan_and_shared_daily_budget() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_llm_spend_today"))
        .respond_with(ResponseTemplate::new(200).set_body_json(1_000.0))
        .mount(&server)
        .await;

    let mut env = deserialize_api_env([("ANARLOG_SERVICE", "ai")]);
    env.supabase.supabase_url = server.uri();
    let config = crate::env::RuntimeConfig::resolve(env).unwrap();
    let app = routes::build_ai_routes(
        &config,
        anlg_transcribe_proxy::SessionGate::new(),
        build_analytics_client(&config),
        routes::llm_rate_limit_builder().build(),
    );
    let trial_end = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86_400;
    let free = token_with_entitlements(&[]);
    let trial = token_with_billing(json!({
        "entitlements": ["hyprnote_pro"],
        "subscription_status": "trialing",
        "trial_end": trial_end,
    }));
    let paid = token_with_billing(json!({
        "entitlements": ["hyprnote_pro"],
        "subscription_status": "active",
    }));

    for (token, offers_sonnet, offers_opus) in [
        (&free, false, false),
        (&trial, true, false),
        (&paid, true, true),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/llm/models")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let ids: Vec<_> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids[0], "Auto");
        assert_eq!(
            ids.contains(&"~anthropic/claude-sonnet-latest"),
            offers_sonnet
        );
        assert_eq!(ids.contains(&"~anthropic/claude-opus-latest"), offers_opus);
    }

    let exhausted = app
        .oneshot(
            Request::post("/llm/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {paid}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn readiness_requires_the_expected_role_configuration_and_accepting_state() {
    for service in [
        Service::Ai,
        Service::Sync,
        Service::Core,
        Service::Billing,
        Service::All,
    ] {
        let gate = anlg_transcribe_proxy::SessionGate::new();
        let state = SubsystemHealthState {
            service,
            region: Region::Us,
            integrations_configured: true,
            billing_configured: true,
            billing_webhooks: false,
            sync_configured: true,
            transcription_configured: true,
            llm_configured: true,
            session_gate: gate.clone(),
        };
        let router = |state| {
            Router::new()
                .route("/health/ready/{service}", get(service_readiness))
                .with_state(state)
        };
        let app = router(state.clone());
        let path = format!("/health/ready/{}", service.name());
        assert_eq!(
            request_status(&app, Method::GET, &path).await,
            StatusCode::OK
        );
        assert_eq!(
            request_status(&app, Method::GET, "/health/ready/wrong").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            request_status(&app, Method::GET, "/health/ready/billing-unified").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            request_status(&app, Method::GET, "/health/ready/eu-ai").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        if service == Service::Ai {
            let eu = router(SubsystemHealthState {
                region: Region::Eu,
                ..state.clone()
            });
            assert_eq!(
                request_status(&eu, Method::GET, "/health/ready/eu-ai").await,
                StatusCode::OK
            );
        }
        let mut incomplete = state;
        match service {
            Service::Ai | Service::All => incomplete.transcription_configured = false,
            Service::Sync => incomplete.sync_configured = false,
            Service::Core => incomplete.integrations_configured = false,
            Service::Billing => incomplete.billing_configured = false,
        }
        assert_eq!(
            request_status(&router(incomplete), Method::GET, &path).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        gate.begin_drain();
        assert_eq!(
            request_status(&app, Method::GET, &path).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

struct ChannelShutdownSignals {
    rx: tokio::sync::mpsc::UnboundedReceiver<ShutdownSignal>,
}

impl ShutdownSignalSource for ChannelShutdownSignals {
    async fn recv(&mut self) -> Option<ShutdownSignal> {
        self.rx.recv().await
    }
}

#[tokio::test]
async fn shutdown_state_machine_preserves_sigterm_across_sigusr1_handover() {
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let permit = gate.try_acquire().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    // Queue SIGUSR1 (plus a duplicate SIGUSR1) immediately followed by SIGTERM
    // before the shutdown loop starts so any drop/re-register handover window
    // would lose the ForceStop and hang indefinitely.
    tx.send(ShutdownSignal::Drain).unwrap();
    tx.send(ShutdownSignal::Drain).unwrap();
    tx.send(ShutdownSignal::ForceStop).unwrap();

    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        drive_shutdown(
            gate.clone(),
            ChannelShutdownSignals { rx },
            Duration::from_millis(40),
        ),
    )
    .await
    .expect("ForceStop must bound draining even when queued right behind Drain");
    assert_eq!(outcome, ShutdownOutcome::TimedOut);
    assert!(gate.is_draining());
    drop(permit);

    // Verify ForceStop exits early as soon as active sessions drain before timeout.
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let permit = gate.try_acquire().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::spawn(drive_shutdown(
        gate.clone(),
        ChannelShutdownSignals { rx },
        Duration::from_secs(10),
    ));
    tx.send(ShutdownSignal::Drain).unwrap();
    tx.send(ShutdownSignal::ForceStop).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(gate.is_draining());
    drop(permit);
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("shutdown completes once the last session drops")
        .unwrap();
    assert_eq!(outcome, ShutdownOutcome::Drained);

    #[cfg(unix)]
    {
        let _os_signals = OsShutdownSignals::new();
    }
}

#[tokio::test]
async fn direct_llm_event_stream_tracks_session_gate_and_replays_when_draining() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth/v1/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "crv": "P-256",
                "kid": TEST_KEY_ID,
                "x": "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ",
                "y": "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4",
                "alg": "ES256"
            }]
        })))
        .mount(&server)
        .await;

    let mut env = deserialize_api_env([("ANARLOG_SERVICE", "ai")]);
    env.supabase.supabase_url = server.uri();
    let config = crate::env::RuntimeConfig::resolve(env).unwrap();
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let app = routes::build_ai_routes(
        &config,
        gate.clone(),
        build_analytics_client(&config),
        routes::llm_rate_limit_builder().build(),
    );

    let token = token_with_entitlements(&[]);
    gate.begin_drain();

    // New SSE completion requests are rejected with 503 + fly-replay during drain,
    // whether signaled by Accept: text/event-stream or JSON `"stream": true`.
    let sse_rejected = app
        .clone()
        .oneshot(
            Request::post("/llm/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::ACCEPT, "text/event-stream")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(sse_rejected.headers()["fly-replay"], "elsewhere=true");
    assert_eq!(sse_rejected.headers()[header::RETRY_AFTER], "2");
    assert_eq!(gate.active(), 0);

    let stream_flag_rejected = app
        .clone()
        .oneshot(
            Request::post("/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-char-task", "chat")
                .body(Body::from(
                    r#"{"model":"auto","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        stream_flag_rejected.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        stream_flag_rejected.headers()["fly-replay"],
        "elsewhere=true"
    );
    assert_eq!(stream_flag_rejected.headers()[header::RETRY_AFTER], "2");
    assert_eq!(gate.active(), 0);

    // Residual plain non-streaming HTTP requests are not rejected by the SSE
    // drain guard so plain HTTP continuity during drain still passes.
    let plain_response = app
        .oneshot(
            Request::post("/llm/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"stream":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plain_response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(gate.active(), 0);

    // An active streaming completion opened with JSON `"stream": true` (without
    // an SSE Accept header) before drain holds its SessionGate permit until
    // the final chunk is consumed and forwards the full request body intact.
    let active_gate = anlg_transcribe_proxy::SessionGate::new();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<&'static str, std::io::Error>>(2);
    let rx = Arc::new(std::sync::Mutex::new(Some(rx)));
    let expected_body =
        r#"{"model":"auto","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let stream_app = Router::new()
        .route(
            "/chat/completions",
            axum::routing::post(move |request: Request<Body>| {
                let rx = rx.lock().unwrap().take().unwrap();
                async move {
                    let received = to_bytes(request.into_body(), 16 * 1024).await.unwrap();
                    assert_eq!(received.as_ref(), expected_body.as_bytes());
                    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async {
                        rx.recv().await.map(|item| (item, rx))
                    }))
                }
            }),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            active_gate.clone(),
            routes::track_event_stream_session,
        ));
    tx.send(Ok("data: first\n\n")).await.unwrap();
    let response = stream_app
        .oneshot(
            Request::post("/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(expected_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    active_gate.begin_drain();
    assert_eq!(active_gate.active(), 1);
    tx.send(Ok("data: [DONE]\n\n")).await.unwrap();
    drop(tx);
    let body = response_bytes(response).await;
    assert_eq!(body, b"data: first\n\ndata: [DONE]\n\n");
    tokio::time::timeout(Duration::from_secs(2), active_gate.wait_until_idle())
        .await
        .unwrap();
}

#[tokio::test]
async fn sync_live_session_gate_adapter_shares_api_session_gate() {
    let gate = anlg_transcribe_proxy::SessionGate::new();
    let adapter = routes::SyncLiveSessionGate(gate.clone());
    let permit = anlg_api_sync::LiveSessionGate::try_acquire(&adapter).unwrap();
    assert_eq!(gate.active(), 1);

    gate.begin_drain();
    assert!(anlg_api_sync::LiveSessionGate::try_acquire(&adapter).is_err());
    assert_eq!(gate.active(), 1);

    drop(permit);
    tokio::time::timeout(Duration::from_secs(1), gate.wait_until_idle())
        .await
        .unwrap();
}

// tracing-core caches each callsite's interest process-wide, and while only one
// dispatcher is registered it takes that interest from whichever thread registers
// the callsite first. A parallel test without a subscriber can then switch off the
// shared request span and events this capture needs (tokio-rs/tracing#3611).
// Keeping a second dispatcher registered makes tracing-core combine every
// registered dispatcher instead; the rebuild covers a callsite registered while
// the second one was arriving.
fn with_sentry_tracing<R>(f: impl FnOnce() -> R) -> R {
    use tracing_subscriber::prelude::*;

    static SECOND_DISPATCHER: std::sync::LazyLock<tracing::Dispatch> =
        std::sync::LazyLock::new(|| {
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
        });
    std::sync::LazyLock::force(&SECOND_DISPATCHER);

    let subscriber = tracing_subscriber::registry().with(observability::sentry_layer());
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        f()
    })
}

async fn serve_observed(router: Router, env: &'static Env) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = observe_requests(router, env);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

#[test]
fn each_failed_request_is_reported_once_by_the_service_that_failed_it() {
    let env: &'static Env = Box::leak(Box::new(deserialize_api_env([])));
    let events = sentry::test::with_captured_events_options(
        || {
            with_sentry_tracing(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let origin = Router::new()
                            .route(
                                "/reported",
                                get(|| async {
                                    anlg_api_error::error_response(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "test_failure",
                                        "failed",
                                    )
                                }),
                            )
                            .route("/unreported", get(|| async { StatusCode::BAD_GATEWAY }))
                            .route(
                                "/replayed",
                                get(|| async { proxy::draining_replay_response() }),
                            )
                            .merge(subsystem_health_app(
                                false,
                                true,
                                true,
                                anlg_transcribe_proxy::SessionGate::new(),
                            ));
                        let origin = serve_observed(origin, env).await;
                        let gateway = proxy::route(
                            Router::new()
                                .route("/{*path}", get(|| async { StatusCode::IM_A_TEAPOT })),
                            &Some(origin),
                            &anlg_transcribe_proxy::SessionGate::new(),
                            "test-signing-key",
                        );
                        let gateway = serve_observed(gateway, env).await;

                        for (path, status) in [
                            ("/reported", StatusCode::INTERNAL_SERVER_ERROR),
                            ("/unreported", StatusCode::BAD_GATEWAY),
                            ("/replayed", StatusCode::SERVICE_UNAVAILABLE),
                            ("/health/sync", StatusCode::SERVICE_UNAVAILABLE),
                        ] {
                            let response = reqwest::get(format!("{gateway}{path}")).await.unwrap();
                            assert_eq!(response.status(), status, "{path}");
                            response.bytes().await.unwrap();
                        }
                    });
            });
        },
        sentry::ClientOptions {
            traces_sample_rate: 1.0,
            before_send: Some(Arc::new(anlg_user_error::sanitize_sentry_event)),
            ..Default::default()
        },
    );

    let reports = events
        .iter()
        .map(|event| {
            (
                event.message.as_deref().unwrap_or_default(),
                event.tags.get("error.type").map(String::as_str),
                event.tags.get("http.route").map(String::as_str),
                event
                    .tags
                    .get("http.response.status_code")
                    .map(String::as_str),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reports,
        vec![
            (
                "api_error_response",
                Some("test_failure"),
                Some("/reported"),
                Some("500"),
            ),
            (
                "http_request_failed",
                Some("502"),
                Some("/unreported"),
                Some("502"),
            ),
        ]
    );
}

#[test]
fn only_error_events_carry_the_signed_in_account_id() {
    let account = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";
    let not_an_account = "synthetic@example.invalid";
    let env: &'static Env = Box::leak(Box::new(deserialize_api_env([])));
    let envelopes = sentry::test::with_captured_envelopes_options(
        || {
            with_sentry_tracing(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let app = observe_requests(
                            Router::new()
                                .route(
                                    "/failed",
                                    get(|| async {
                                        anlg_api_error::error_response(
                                            StatusCode::INTERNAL_SERVER_ERROR,
                                            "test_failure",
                                            "failed",
                                        )
                                    }),
                                )
                                .route_layer(axum::middleware::from_fn(auth::sentry_and_analytics)),
                            env,
                        );

                        for sub in [Some(account), Some(not_an_account), None] {
                            let mut request = Request::get("/failed");
                            if let Some(sub) = sub {
                                request = request.extension(anlg_api_auth::AuthContext {
                                    token: "token".to_string(),
                                    claims: anlg_api_auth::Claims {
                                        sub: sub.to_string(),
                                        email: Some("person@example.com".to_string()),
                                        entitlements: Vec::new(),
                                        subscription_status: None,
                                        trial_end: None,
                                        has_payment_method: None,
                                        referral_extension: None,
                                    },
                                });
                            }
                            let response = app
                                .clone()
                                .oneshot(request.body(Body::empty()).unwrap())
                                .await
                                .unwrap();
                            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                        }
                    });
            });
        },
        sentry::ClientOptions {
            traces_sample_rate: 1.0,
            before_send: Some(Arc::new(anlg_user_error::sanitize_sentry_event)),
            ..Default::default()
        },
    );

    let error_users = envelopes
        .iter()
        .filter_map(|envelope| envelope.event())
        .map(|event| event.user.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        error_users,
        [
            Some(sentry::User {
                id: Some(account.to_string()),
                ..Default::default()
            }),
            None,
            None,
        ]
    );

    let transactions = envelopes
        .iter()
        .flat_map(|envelope| envelope.items())
        .filter_map(|item| match item {
            sentry::protocol::EnvelopeItem::Transaction(transaction) => Some(transaction),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        transactions
            .iter()
            .filter(|transaction| transaction.name.as_deref() == Some("GET /failed"))
            .count(),
        3
    );
    assert!(
        transactions
            .iter()
            .all(|transaction| transaction.user.is_none())
    );
    for envelope in envelopes
        .iter()
        .filter(|envelope| envelope.event().is_none())
    {
        let mut serialized = Vec::new();
        envelope.to_writer(&mut serialized).unwrap();
        let serialized = String::from_utf8(serialized).unwrap();
        assert!(!serialized.contains(account));
        assert!(!serialized.contains(not_an_account));
    }
}

fn observe_one_request(
    router: Router,
    request: Request<Body>,
) -> (axum::body::Bytes, Vec<sentry::Envelope>) {
    let env: &'static Env = Box::leak(Box::new(deserialize_api_env([])));
    let mut body = None;
    let envelopes = sentry::test::with_captured_envelopes_options(
        || {
            body = Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let response = observe_requests(router, env)
                            .oneshot(request)
                            .await
                            .unwrap();
                        to_bytes(response.into_body(), usize::MAX).await.unwrap()
                    }),
            );
        },
        sentry::ClientOptions {
            traces_sample_rate: 1.0,
            ..Default::default()
        },
    );
    (body.unwrap(), envelopes)
}

fn transactions(envelopes: &[sentry::Envelope]) -> Vec<&sentry::protocol::Transaction<'static>> {
    envelopes
        .iter()
        .flat_map(|envelope| envelope.items())
        .filter_map(|item| match item {
            sentry::protocol::EnvelopeItem::Transaction(transaction) => Some(transaction),
            _ => None,
        })
        .collect()
}

fn serialized(envelopes: &[sentry::Envelope]) -> String {
    let mut serialized = Vec::new();
    for envelope in envelopes {
        envelope.to_writer(&mut serialized).unwrap();
    }
    String::from_utf8(serialized).unwrap()
}

#[test]
fn transactions_carry_no_client_request_headers() {
    let (body, envelopes) = observe_one_request(
        Router::new().route(
            "/usage",
            get(|headers: axum::http::HeaderMap| async move {
                headers
                    .get(anlg_analytics::USAGE_DATA_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            }),
        ),
        Request::get("/usage")
            .header(anlg_analytics::USAGE_DATA_HEADER, "off")
            .header("x-device-fingerprint", "synthetic-device-fingerprint")
            .header(header::USER_AGENT, "synthetic-agent")
            .body(Body::empty())
            .unwrap(),
    );

    assert_eq!(&body[..], b"off");
    assert_eq!(transactions(&envelopes).len(), 1);
    let serialized = serialized(&envelopes);
    assert!(!serialized.contains(anlg_analytics::USAGE_DATA_HEADER));
    assert!(!serialized.contains("synthetic-device-fingerprint"));
    assert!(!serialized.contains("synthetic-agent"));
}

#[test]
fn transactions_carry_no_request_query() {
    let (body, envelopes) = observe_one_request(
        Router::new().route(
            "/listen",
            get(|uri: Uri| async move { uri.query().unwrap_or_default().to_string() }),
        ),
        Request::get("/listen?keyword=Alice&language=en")
            .header(header::HOST, "api.anarlog.test")
            .body(Body::empty())
            .unwrap(),
    );

    assert_eq!(&body[..], b"keyword=Alice&language=en");
    let captured = transactions(&envelopes);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].name.as_deref(), Some("GET /listen"));
    let request = captured[0].request.as_ref().unwrap();
    assert_eq!(
        request.url.as_ref().map(|url| url.as_str()),
        Some("http://api.anarlog.test/listen")
    );
    let payload = serialized(&envelopes);
    assert!(!payload.contains("Alice"));
    assert!(!payload.contains("keyword"));

    let (body, envelopes) = observe_one_request(
        Router::new().route("/listen", get(|uri: Uri| async move { uri.to_string() })),
        Request::get("https://api.anarlog.test/listen?keyword=Alice")
            .body(Body::empty())
            .unwrap(),
    );
    assert_eq!(&body[..], b"https://api.anarlog.test/listen?keyword=Alice");
    assert_eq!(
        transactions(&envelopes)[0]
            .request
            .as_ref()
            .and_then(|request| request.url.as_ref())
            .map(|url| url.as_str()),
        Some("https://api.anarlog.test/listen")
    );
    assert!(!serialized(&envelopes).contains("Alice"));
}
