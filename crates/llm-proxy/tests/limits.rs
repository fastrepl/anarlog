#[allow(dead_code)]
mod common;

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Extension;
use axum::http::StatusCode;
use common::harness::*;
use futures_util::StreamExt;
use llm_proxy::provider::OpenRouterProvider;
use llm_proxy::{
    LlmAccount, LlmPlan, LlmProxyConfig, MAX_CONCURRENT_COMPLETIONS, MAX_OUTPUT_TOKENS,
    SpendLedger, router,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const OPUS: &str = "~anthropic/claude-opus-latest";

fn account(user_id: &str, plan: LlmPlan) -> Extension<LlmAccount> {
    Extension(LlmAccount {
        user_id: user_id.to_string(),
        plan,
    })
}

async fn upstream_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method == wiremock::http::Method::POST)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

async fn wait_for_request(server: &MockServer, rpc_path: &str) -> Request {
    for _ in 0..100 {
        if let Some(request) = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|request| request.url.path() == rpc_path)
        {
            return request;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{rpc_path} was never called");
}

async fn ledger(spent_today: ResponseTemplate, recorded: ResponseTemplate) -> MockServer {
    let ledger = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/get_llm_spend_today"))
        .respond_with(spent_today)
        .mount(&ledger)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/record_llm_spend"))
        .respond_with(recorded)
        .mount(&ledger)
        .await;
    ledger
}

fn priced_completion() -> Value {
    json!({
        "id": "gen-priced",
        "model": "openai/gpt-4.1-nano",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "cost": 0.25}
    })
}

#[tokio::test]
async fn completion_requests_forward_only_plan_models_allowlisted_fields_and_capped_output() {
    let harness = TestHarness::new().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(completion_response(
                "gen-policy",
                "openai/gpt-4.1-nano",
                "ok",
            )),
        )
        .expect(2)
        .mount(&harness.mock_server)
        .await;
    let request = |max_tokens: u32| {
        json!({
            "model": OPUS,
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": max_tokens,
            "max_completion_tokens": 1_000_000,
            "n": 8,
            "plugins": [{"id": "web"}],
            "reasoning": {"effort": "high"},
            "web_search_options": {"search_context_size": "high"},
            "transforms": ["middle-out"],
            "provider": {"order": ["anthropic"], "zdr": false},
            "models": [OPUS],
            "response_format": {"type": "json_object"},
            "top_p": 0.5
        })
    };

    for (plan, max_tokens) in [(LlmPlan::Trial, 1_000_000), (LlmPlan::Paid, 100)] {
        let response = router(harness.config())
            .layer(account("user-1", plan))
            .oneshot(build_request(request(max_tokens)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    let bodies = upstream_bodies(&harness.mock_server).await;
    for body in &bodies {
        let fields = body.as_object().unwrap();
        for dropped in [
            "max_completion_tokens",
            "n",
            "plugins",
            "reasoning",
            "web_search_options",
            "transforms",
        ] {
            assert!(!fields.contains_key(dropped), "{dropped} was forwarded");
        }
        assert_eq!(body["provider"]["zdr"], true);
        assert!(body["provider"].get("order").is_none());
        assert_eq!(body["response_format"], json!({"type": "json_object"}));
        assert_eq!(body["top_p"], 0.5);
    }
    assert_eq!(bodies[0]["models"], json!(["openai/gpt-4.1-nano"]));
    assert_eq!(bodies[0]["max_tokens"], MAX_OUTPUT_TOKENS);
    assert_eq!(bodies[1]["models"], json!([OPUS, "openai/gpt-4.1-nano"]));
    assert_eq!(bodies[1]["max_tokens"], 100);
}

#[tokio::test]
async fn daily_budget_blocks_spent_accounts_and_meters_streams_the_client_abandons() {
    let harness = TestHarness::new().await;
    let ledger = MockServer::start().await;
    for (user_id, spent) in [("spent-user", 50.0), ("user-1", 0.5)] {
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/get_llm_spend_today"))
            .and(body_partial_json(json!({ "p_user_id": user_id })))
            .respond_with(ResponseTemplate::new(200).set_body_json(spent))
            .mount(&ledger)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/rest/v1/rpc/record_llm_spend"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&ledger)
        .await;
    harness
        .mount_stream_response(&[
            r#"data: {"id":"gen-abandoned","model":"openai/gpt-4.1-nano","choices":[{"index":0,"delta":{"content":"hello"}}]}"#,
            r#"data: {"id":"gen-abandoned","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":900,"completion_tokens":40,"cost":0.0042}}"#,
            "data: [DONE]",
        ])
        .await;
    let app = |user_id: &str| {
        router(
            harness
                .config()
                .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role")),
        )
        .layer(account(user_id, LlmPlan::Paid))
    };
    let stream_request = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    });

    let rejected = app("spent-user")
        .oneshot(build_request(stream_request.clone()))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(rejected.headers().contains_key("retry-after"));

    let response = app("user-1")
        .oneshot(build_request(stream_request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    assert!(body.next().await.is_some());
    drop(body);

    let recorded = wait_for_request(&ledger, "/rest/v1/rpc/record_llm_spend").await;
    assert_eq!(
        serde_json::from_slice::<Value>(&recorded.body).unwrap(),
        json!({ "p_user_id": "user-1", "p_cost_usd": 0.0042 })
    );
}

#[tokio::test]
async fn completions_finish_only_after_their_spend_is_recorded() {
    const RECORD_DELAY: Duration = Duration::from_millis(500);
    for stream in [false, true] {
        let harness = TestHarness::new().await;
        if stream {
            harness
                .mount_stream_response(&[
                    r#"data: {"id":"gen-priced","model":"openai/gpt-4.1-nano","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1,"cost":0.25}}"#,
                    "data: [DONE]",
                ])
                .await;
        } else {
            harness.mount_json_response(priced_completion()).await;
        }
        let ledger = ledger(
            ResponseTemplate::new(200).set_body_json(0.5),
            ResponseTemplate::new(204).set_delay(RECORD_DELAY),
        )
        .await;

        let started = Instant::now();
        let response = router(
            harness
                .config()
                .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role")),
        )
        .layer(account("user-1", LlmPlan::Paid))
        .oneshot(build_request(json!({
            "messages": [{"role": "user", "content": "hi"}],
            "stream": stream
        })))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        assert!(
            started.elapsed() >= RECORD_DELAY,
            "stream={stream} finished before its spend was recorded"
        );
        let recorded = wait_for_request(&ledger, "/rest/v1/rpc/record_llm_spend").await;
        assert_eq!(
            serde_json::from_slice::<Value>(&recorded.body).unwrap(),
            json!({ "p_user_id": "user-1", "p_cost_usd": 0.25 })
        );
    }
}

#[tokio::test]
async fn stalled_spend_lookups_let_completions_through() {
    let harness = TestHarness::new().await;
    harness.mount_json_response(priced_completion()).await;
    let ledger = ledger(
        ResponseTemplate::new(200)
            .set_body_json(0.5)
            .set_delay(Duration::from_secs(60)),
        ResponseTemplate::new(204),
    )
    .await;

    let completion = router(
        harness
            .config()
            .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role")),
    )
    .layer(account("user-1", LlmPlan::Paid))
    .oneshot(build_request(json!({
        "messages": [{"role": "user", "content": "hi"}]
    })));
    let response = tokio::time::timeout(Duration::from_secs(10), completion)
        .await
        .expect("a stalled spend lookup held the completion")
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn accounts_run_a_bounded_number_of_completions_at_once() {
    let harness = TestHarness::new().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(priced_completion())
                .set_delay(Duration::from_millis(500)),
        )
        .mount(&harness.mock_server)
        .await;
    let ledger = ledger(
        ResponseTemplate::new(200).set_body_json(0.5),
        ResponseTemplate::new(204),
    )
    .await;
    let config = harness
        .config()
        .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role"));
    let send = |user_id: &str| {
        router(config.clone())
            .layer(account(user_id, LlmPlan::Paid))
            .oneshot(build_request(json!({
                "messages": [{"role": "user", "content": "hi"}]
            })))
    };

    let mut requests: Vec<_> = (0..=MAX_CONCURRENT_COMPLETIONS)
        .map(|_| send("user-1"))
        .collect();
    requests.push(send("user-2"));
    let statuses: Vec<StatusCode> = futures_util::future::join_all(requests)
        .await
        .into_iter()
        .map(|response| response.unwrap().status())
        .collect();

    let (user_1, user_2) = statuses.split_at(MAX_CONCURRENT_COMPLETIONS + 1);
    let accepted = user_1
        .iter()
        .filter(|status| **status == StatusCode::OK)
        .count();
    assert_eq!(accepted, MAX_CONCURRENT_COMPLETIONS);
    assert!(user_1.contains(&StatusCode::TOO_MANY_REQUESTS));
    assert_eq!(user_2, [StatusCode::OK]);
    assert_eq!(send("user-1").await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn stalled_upstream_streams_end_and_settle() {
    const RECORD_DELAY: Duration = Duration::from_secs(1);
    let frame = r#"data: {"id":"gen-stalled","model":"openai/gpt-4.1-nano","choices":[{"index":0,"delta":{"content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":1,"cost":0.25}}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{frame}\n\n\r\n",
        frame.len() + 2
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = socket.read(&mut [0; 64 * 1024]);
        socket.write_all(response.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    });
    let ledger = ledger(
        ResponseTemplate::new(200).set_body_json(0.5),
        ResponseTemplate::new(204).set_delay(RECORD_DELAY),
    )
    .await;
    let config = LlmProxyConfig::new("test-api-key")
        .with_provider(Arc::new(OpenRouterProvider::new(upstream)))
        .with_timeout(Duration::from_millis(500))
        .with_spend_ledger(SpendLedger::new(ledger.uri(), "service-role"));

    let started = Instant::now();
    let response = router(config)
        .layer(account("user-1", LlmPlan::Paid))
        .oneshot(build_request(json!({
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(_)) = body.next().await {}
    })
    .await
    .expect("a stalled upstream held the stream open");
    assert!(
        started.elapsed() >= RECORD_DELAY,
        "the stream failed before its spend was recorded"
    );

    let recorded = wait_for_request(&ledger, "/rest/v1/rpc/record_llm_spend").await;
    assert_eq!(
        serde_json::from_slice::<Value>(&recorded.body).unwrap(),
        json!({ "p_user_id": "user-1", "p_cost_usd": 0.25 })
    );
}
