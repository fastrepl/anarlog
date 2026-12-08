use super::*;

const REQUEST_ID: &str = "11111111-1111-4111-8111-111111111111";
const PUBLIC_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const EPHEMERAL_PUBLIC_KEY: &str = "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";
const NONCE: &str = "NNNNNNNNNNNNNNNNNNNNNNNNNNNNNNNN";
const CIPHERTEXT: &str = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
const COMMITMENT: &str = "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK";
const PICKUP_TOKEN: &str = "TTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTT";
const APPROVER_PUBLIC_KEY: &str = "PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPP";
const REQUESTER_NONCE: &str = "RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRR";

fn register_request(replace_fingerprint: Option<&str>) -> Request<Body> {
    post_json(
        "/e2ee/device-enrollments",
        json!({
            "publicKey": PUBLIC_KEY,
            "commitment": COMMITMENT,
            "pickupToken": PICKUP_TOKEN,
            "platform": "ios",
            "replaceFingerprint": replace_fingerprint,
        }),
    )
}

fn post_json(path: &str, payload: Value) -> Request<Body> {
    Request::post(path)
        .header(http_header::CONTENT_TYPE, "application/json")
        .header(DEVICE_FINGERPRINT_HEADER, "fingerprint-1234")
        .header(DEVICE_NAME_HEADER, "Johns MacBook")
        .body(Body::from(serde_json::to_vec(&payload).unwrap()))
        .unwrap()
}

fn denied_enrollment(requires_existing_key: bool, device_count: i64) -> Value {
    json!([{
        "allowed": false,
        "requires_existing_key": requires_existing_key,
        "conflict": false,
        "request_id": null,
        "expires_at": null,
        "enrollment_status": null,
        "approver_public_key": null,
        "ephemeral_public_key": null,
        "nonce": null,
        "ciphertext": null,
        "device_count": device_count,
        "upgrade_required": false,
    }])
}

#[tokio::test]
async fn registers_an_enrollment_above_five_when_the_database_allows_purchased_slots() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/register_e2ee_device_enrollment"))
        .and(header("apikey", "service-role-key"))
        .and(header("authorization", "Bearer service-role-key"))
        .and(body_partial_json(json!({
            "p_actor_user_id": "user-123",
            "p_device_fingerprint": "fingerprint-1234",
            "p_device_name": "Johns MacBook",
            "p_platform": "ios",
            "p_recipient_public_key": PUBLIC_KEY,
            "p_commitment": COMMITMENT,
            "p_pickup_token": PICKUP_TOKEN,
            "p_replace_device_fingerprint": null,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "allowed": true,
            "requires_existing_key": false,
            "conflict": false,
            "request_id": REQUEST_ID,
            "expires_at": "2099-08-20T00:00:00Z",
            "enrollment_status": "sealed",
            "approver_public_key": APPROVER_PUBLIC_KEY,
            "ephemeral_public_key": EPHEMERAL_PUBLIC_KEY,
            "nonce": NONCE,
            "ciphertext": CIPHERTEXT,
            "device_count": 6,
            "upgrade_required": false,
        }])))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(register_request(None))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[http_header::CACHE_CONTROL], "no-store");
    let body = response_json(response).await;
    assert_eq!(body["requestId"], REQUEST_ID);
    assert_eq!(body["status"], "sealed");
    assert_eq!(body["approverPublicKey"], APPROVER_PUBLIC_KEY);
    assert_eq!(body["package"]["ephemeralPublicKey"], EPHEMERAL_PUBLIC_KEY);
    assert_eq!(body["package"]["nonce"], NONCE);
    assert_eq!(body["package"]["ciphertext"], CIPHERTEXT);
}

#[tokio::test]
async fn forwards_an_atomic_device_replacement() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/register_e2ee_device_enrollment"))
        .and(body_partial_json(json!({
            "p_replace_device_fingerprint": "fingerprint-old",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "allowed": true,
            "requires_existing_key": false,
            "conflict": false,
            "request_id": REQUEST_ID,
            "expires_at": "2099-08-20T00:00:00Z",
            "enrollment_status": "pending",
            "approver_public_key": null,
            "ephemeral_public_key": null,
            "nonce": null,
            "ciphertext": null,
            "device_count": 5,
            "upgrade_required": false,
        }])))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(register_request(Some("fingerprint-old")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await["status"], "pending");
}

#[tokio::test]
async fn distinguishes_first_device_setup_from_a_full_roster() {
    for (case, requires_existing_key, device_count, status, code) in [
        (
            "first device requires an existing E2EE key",
            true,
            0,
            StatusCode::CONFLICT,
            "e2ee_enrollment_requires_existing_key",
        ),
        (
            "device roster limit is reached",
            false,
            5,
            StatusCode::FORBIDDEN,
            "sync_device_limit_reached",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/register_e2ee_device_enrollment"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(denied_enrollment(requires_existing_key, device_count)),
            )
            .mount(&server)
            .await;

        let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
            .oneshot(register_request(None))
            .await
            .unwrap();

        assert_eq!(response.status(), status, "{case}");
        assert_eq!(
            response_json(response).await["error"]["code"],
            code,
            "{case}"
        );
    }
}

#[tokio::test]
async fn refuses_a_registration_whose_key_belongs_to_another_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/register_e2ee_device_enrollment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "allowed": false,
            "requires_existing_key": false,
            "conflict": true,
            "request_id": null,
            "expires_at": null,
            "enrollment_status": null,
            "approver_public_key": null,
            "ephemeral_public_key": null,
            "nonce": null,
            "ciphertext": null,
            "device_count": 2,
            "upgrade_required": false,
        }])))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(register_request(None))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "e2ee_enrollment_conflict");
    assert!(body.get("package").is_none());
}

#[tokio::test]
async fn lets_clients_without_explicit_approval_set_up_only_the_first_device() {
    for (case, requires_existing_key, upgrade_required, status, code) in [
        (
            "first device",
            true,
            false,
            StatusCode::CONFLICT,
            "e2ee_enrollment_requires_existing_key",
        ),
        (
            "account with a recovery key",
            false,
            true,
            StatusCode::UPGRADE_REQUIRED,
            "cloudsync_upgrade_required",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/register_e2ee_device_enrollment"))
            .and(body_partial_json(json!({
                "p_commitment": null,
                "p_pickup_token": null,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "allowed": false,
                "requires_existing_key": requires_existing_key,
                "conflict": false,
                "request_id": null,
                "expires_at": null,
                "enrollment_status": null,
                "approver_public_key": null,
                "ephemeral_public_key": null,
                "nonce": null,
                "ciphertext": null,
                "device_count": 1,
                "upgrade_required": upgrade_required,
            }])))
            .expect(1)
            .mount(&server)
            .await;

        let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
            .oneshot(post_json(
                "/e2ee/device-enrollments",
                json!({ "publicKey": PUBLIC_KEY, "replaceFingerprint": null }),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), status, "{case}");
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], code, "{case}");
        assert!(body.get("package").is_none(), "{case}");
    }
}

#[tokio::test]
async fn rejects_a_commitment_without_its_pickup_token() {
    let server = MockServer::start().await;
    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(post_json(
            "/e2ee/device-enrollments",
            json!({ "publicKey": PUBLIC_KEY, "commitment": COMMITMENT }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn forwards_approval_steps_and_maps_their_outcomes() {
    for (case, route, rpc, payload, expected_rpc_body, result, status) in [
        (
            "approver key recorded",
            "approval",
            "start_e2ee_device_enrollment_approval",
            json!({ "approverPublicKey": APPROVER_PUBLIC_KEY }),
            json!({ "p_actor_user_id": "user-123", "p_request_id": REQUEST_ID, "p_approver_public_key": APPROVER_PUBLIC_KEY }),
            "started",
            StatusCode::NO_CONTENT,
        ),
        (
            "another device is approving",
            "approval",
            "start_e2ee_device_enrollment_approval",
            json!({ "approverPublicKey": APPROVER_PUBLIC_KEY }),
            json!({ "p_request_id": REQUEST_ID }),
            "conflict",
            StatusCode::CONFLICT,
        ),
        (
            "requester nonce recorded",
            "reveal",
            "reveal_e2ee_device_enrollment_nonce",
            json!({ "pickupToken": PICKUP_TOKEN, "nonce": REQUESTER_NONCE }),
            json!({ "p_actor_user_id": "user-123", "p_request_id": REQUEST_ID, "p_pickup_token": PICKUP_TOKEN, "p_nonce": REQUESTER_NONCE }),
            "revealed",
            StatusCode::NO_CONTENT,
        ),
        (
            "wrong pickup token",
            "reveal",
            "reveal_e2ee_device_enrollment_nonce",
            json!({ "pickupToken": PICKUP_TOKEN, "nonce": REQUESTER_NONCE }),
            json!({ "p_request_id": REQUEST_ID }),
            "unavailable",
            StatusCode::NOT_FOUND,
        ),
        (
            "request denied",
            "deny",
            "deny_e2ee_device_enrollment",
            json!(null),
            json!({ "p_actor_user_id": "user-123", "p_request_id": REQUEST_ID }),
            "denied",
            StatusCode::NO_CONTENT,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/rest/v1/rpc/{rpc}")))
            .and(header("apikey", "service-role-key"))
            .and(body_partial_json(expected_rpc_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "result": result }])))
            .mount(&server)
            .await;

        let path = format!("/e2ee/device-enrollments/{REQUEST_ID}/{route}");
        let request = if payload.is_null() {
            Request::post(path).body(Body::empty()).unwrap()
        } else {
            post_json(&path, payload)
        };
        let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), status, "{case}");
    }
}

#[tokio::test]
async fn rejects_malformed_enrollment_without_contacting_supabase() {
    let server = MockServer::start().await;
    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::post("/e2ee/device-enrollments")
                .header(http_header::CONTENT_TYPE, "application/json")
                .header(DEVICE_FINGERPRINT_HEADER, "fingerprint-1234")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "publicKey": "invalid",
                        "commitment": COMMITMENT,
                        "pickupToken": PICKUP_TOKEN,
                        "platform": "ios",
                        "replaceFingerprint": null,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn seals_or_conflicts_for_an_enrollment_package() {
    for (case, result, status, error_code) in [
        ("sealed", "sealed", StatusCode::NO_CONTENT, None),
        (
            "already sealed",
            "conflict",
            StatusCode::CONFLICT,
            Some("e2ee_enrollment_conflict"),
        ),
    ] {
        let server = MockServer::start().await;
        let mut mock =
            Mock::given(method("POST")).and(path("/rest/v1/rpc/seal_e2ee_device_enrollment"));
        if result == "sealed" {
            mock = mock
                .and(header("apikey", "service-role-key"))
                .and(body_partial_json(json!({
                    "p_actor_user_id": "user-123",
                    "p_request_id": REQUEST_ID,
                    "p_ephemeral_public_key": EPHEMERAL_PUBLIC_KEY,
                    "p_nonce": NONCE,
                    "p_ciphertext": CIPHERTEXT,
                })));
        }
        mock.respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "result": result }])))
            .mount(&server)
            .await;

        let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
            .oneshot(
                Request::post(format!("/e2ee/device-enrollments/{REQUEST_ID}/seal"))
                    .header(http_header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "ephemeralPublicKey": EPHEMERAL_PUBLIC_KEY,
                            "nonce": NONCE,
                            "ciphertext": CIPHERTEXT,
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), status, "{case}");
        if let Some(error_code) = error_code {
            assert_eq!(
                response_json(response).await["error"]["code"],
                error_code,
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn acknowledges_a_consumed_enrollment_package() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/consume_e2ee_device_enrollment"))
        .and(body_partial_json(json!({
            "p_actor_user_id": "user-123",
            "p_request_id": REQUEST_ID,
            "p_device_fingerprint": "fingerprint-1234",
            "p_recipient_public_key": PUBLIC_KEY,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "consumed": true,
        }])))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::post(format!("/e2ee/device-enrollments/{REQUEST_ID}/consume"))
                .header(http_header::CONTENT_TYPE, "application/json")
                .header(DEVICE_FINGERPRINT_HEADER, "fingerprint-1234")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "publicKey": PUBLIC_KEY })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

async fn mock_device_roster(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_sync_device_limit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(255)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/sync_devices"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

#[tokio::test]
async fn hides_pending_devices_from_clients_without_explicit_approval() {
    let server = MockServer::start().await;
    mock_device_roster(&server).await;

    for approval in [None, Some("automatic")] {
        let mut request = Request::get("/devices");
        if let Some(approval) = approval {
            request = request.header(DEVICE_APPROVAL_HEADER, approval);
        }
        let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["pendingDevices"], json!([]));
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.url.path() != "/rest/v1/e2ee_device_enrollment_requests")
    );
}

#[tokio::test]
async fn lists_purchased_capacity_and_more_than_five_pending_devices_without_ciphertext() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_sync_device_limit"))
        .and(body_partial_json(json!({ "p_actor_user_id": "user-123" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(7)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/sync_devices"))
        .and(query_param("user_id", "eq.user-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "device_fingerprint": "fingerprint-active",
            "device_name": "Active Mac",
            "created_at": "2026-08-19T00:00:00Z",
            "last_seen_at": "2026-08-20T00:00:00Z",
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/e2ee_device_enrollment_requests"))
        .and(query_param("user_id", "eq.user-123"))
        .and(query_param("denied_at", "is.null"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                (0..6)
                    .map(|ordinal| {
                        json!({
                            "id": format!("11111111-1111-4111-8111-{ordinal:012}"),
                            "device_fingerprint": format!("fingerprint-pending-{ordinal}"),
                            "device_name": "Pending Mac",
                            "platform": "macos",
                            "recipient_public_key": PUBLIC_KEY,
                            "commitment": COMMITMENT,
                            "approver_public_key": APPROVER_PUBLIC_KEY,
                            "reveal_nonce": REQUESTER_NONCE,
                            "created_at": "2026-08-20T00:00:00Z",
                            "expires_at": "2099-08-21T00:00:00Z",
                            "sealed_at": null,
                            "consumed_at": null,
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
        )
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::get("/devices")
                .header(DEVICE_APPROVAL_HEADER, "explicit-v1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["maxDevices"], 7);
    assert_eq!(body["pendingDevices"].as_array().unwrap().len(), 6);
    assert_eq!(
        body["devices"][0]["deviceFingerprint"],
        "fingerprint-active"
    );
    assert_eq!(
        body["pendingDevices"][0]["deviceFingerprint"],
        "fingerprint-pending-0"
    );
    assert_eq!(body["pendingDevices"][0]["status"], "pending");
    assert_eq!(body["pendingDevices"][0]["platform"], "macos");
    assert_eq!(body["pendingDevices"][0]["commitment"], COMMITMENT);
    assert_eq!(
        body["pendingDevices"][0]["approverPublicKey"],
        APPROVER_PUBLIC_KEY
    );
    assert_eq!(body["pendingDevices"][0]["revealedNonce"], REQUESTER_NONCE);
    assert!(body["pendingDevices"][0].get("ciphertext").is_none());
}

#[tokio::test]
async fn removes_active_or_pending_devices_through_one_rpc() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/remove_sync_device"))
        .and(body_partial_json(json!({
            "p_actor_user_id": "user-123",
            "p_device_fingerprint": "fingerprint-1234",
        })))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::delete("/devices/fingerprint-1234")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn renames_a_sync_device_through_the_account_scoped_rpc() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/rename_sync_device"))
        .and(body_partial_json(json!({
            "p_actor_user_id": "user-123",
            "p_device_fingerprint": "fingerprint-1234",
            "p_device_name": "Desk Mac",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .mount(&server)
        .await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::patch("/devices/fingerprint-1234")
                .header(http_header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "deviceName": "  Desk Mac  " })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn rejects_an_empty_sync_device_name() {
    let server = MockServer::start().await;

    let response = test_router(&server, "issuer-key", &["hyprnote_pro"])
        .oneshot(
            Request::patch("/devices/fingerprint-1234")
                .header(http_header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "deviceName": "   " })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(server.received_requests().await.unwrap().is_empty());
}
