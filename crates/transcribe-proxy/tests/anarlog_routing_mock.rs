mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anlg_language::ISO639;
use common::{
    batch_upstream_url, collect_json_messages, collect_streaming_via_client,
    collect_streaming_via_client_result, connect_to_url, english, sample_response, send_batch,
    send_streaming, split_test_audio_frame, start_mock_batch_upstream, start_mock_ws, start_proxy,
    start_server, stereo_listen_url, wait_for_first_batch_query, wait_for_first_request,
};
use futures_util::{SinkExt, StreamExt};
use owhisper_client::Provider;
use owhisper_interface::stream::StreamResponse;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{accept_async, accept_hdr_async};
use transcribe_proxy::{AnarlogRoutingConfig, SttProxyConfig};

const TIMEOUT: Duration = Duration::from_secs(2);

async fn start_soniox_initial_message_capture() -> (String, tokio::sync::oneshot::Receiver<String>)
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(text) = msg {
                    let _ = tx.send(text.to_string());
                    break;
                }
            }
            let _ = ws.close(None).await;
        }
    });

    (format!("ws://{addr}"), rx)
}

async fn start_refusing_ws_upstream() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            attempts_clone.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("ws://{addr}"), attempts)
}

#[allow(clippy::result_large_err)]
async fn start_audio_gated_deepgram_mock(
    transcript: &str,
) -> (String, tokio::sync::oneshot::Receiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let transcript = transcript.to_string();
    let (tx, rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let captured_uri = Arc::new(std::sync::Mutex::new(String::new()));
            let captured_uri_clone = captured_uri.clone();
            if let Ok(mut ws) = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                *captured_uri_clone.lock().unwrap() = req.uri().to_string();
                Ok(resp)
            })
            .await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Binary(bytes) = msg {
                        let uri = captured_uri.lock().unwrap().clone();
                        let _ = tx.send((uri, bytes.to_vec()));
                        let payload = serde_json::to_string(&sample_response(&transcript)).unwrap();
                        let _ = ws.send(Message::Text(payload.into())).await;
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "normal".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
        }
    });

    (format!("ws://{addr}"), rx)
}

async fn start_soniox_error_after_audio_mock(
    error_code: u16,
    error_message: &str,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();
    let error_payload = serde_json::json!({
        "error_code": error_code,
        "error_message": error_message,
    })
    .to_string();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let attempts = attempts_clone.clone();
            let error_payload = error_payload.clone();
            tokio::spawn(async move {
                if let Ok(mut ws) = accept_async(stream).await {
                    let mut saw_initial_config = false;
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            Message::Text(_) if !saw_initial_config => {
                                saw_initial_config = true;
                            }
                            Message::Binary(_) if saw_initial_config => {
                                attempts.fetch_add(1, Ordering::SeqCst);
                                let _ = ws.send(Message::Text(error_payload.into())).await;
                                let _ = ws
                                    .send(Message::Close(Some(CloseFrame {
                                        code: CloseCode::Error,
                                        reason: "server error".into(),
                                    })))
                                    .await;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            });
        }
    });

    (format!("ws://{addr}"), attempts)
}

#[derive(Clone, Copy)]
enum SessionInitMockMode {
    Http503,
    StallBody,
    InvalidRelativeUrl,
}

async fn start_mock_session_init_server(mode: SessionInitMockMode) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let attempts = attempts_clone.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                attempts.fetch_add(1, Ordering::SeqCst);

                match mode {
                    SessionInitMockMode::Http503 => {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                        let _ = stream.shutdown().await;
                    }
                    SessionInitMockMode::StallBody => {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
                            )
                            .await;
                        let _ = stream.flush().await;
                        futures_util::future::pending::<()>().await;
                    }
                    SessionInitMockMode::InvalidRelativeUrl => {
                        let body = r#"{"id":"s1","url":"/stream"}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                }
            });
        }
    });

    (format!("http://{addr}/v2/live"), attempts)
}

#[tokio::test]
async fn streaming_cloud_model_removed_for_soniox() {
    let mock = start_mock_ws().await;
    let proxy = start_proxy(None, Some(&mock.ws_url())).await;

    send_streaming(proxy, "model=cloud&language=ko&language=en").await;
    let req = wait_for_first_request(&mock, TIMEOUT).await;

    assert!(
        !req.contains("model=cloud"),
        "meta model should not leak upstream: {req}"
    );
    assert!(
        !req.contains("model="),
        "soniox should not receive explicit model for cloud: {req}"
    );
}

#[tokio::test]
async fn streaming_routing_prefers_soniox_when_deepgram_supports_language() {
    let dg_mock = start_mock_ws().await;
    let sox_mock = start_mock_ws().await;
    let proxy = start_proxy(Some(&dg_mock.ws_url()), Some(&sox_mock.ws_url())).await;

    send_streaming(proxy, "model=cloud&language=en").await;
    let sox_req = wait_for_first_request(&sox_mock, TIMEOUT).await;

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        dg_mock.captured_requests().is_empty(),
        "soniox should be preferred when both providers support English"
    );
    assert!(
        !sox_req.contains("model=cloud"),
        "meta model should not leak to soniox: {sox_req}"
    );
}

#[tokio::test]
async fn batch_cloud_model_resolved_for_deepgram() {
    let batch = start_mock_batch_upstream().await;
    let upstream_url = batch_upstream_url(batch.addr);
    let proxy = start_proxy(Some(&upstream_url), None).await;

    send_batch(proxy, "model=cloud&language=en").await;
    let query = wait_for_first_batch_query(&batch, TIMEOUT).await;

    assert!(
        query.contains("model=nova-3"),
        "should resolve cloud -> nova-3 for en: {query}"
    );
    assert!(
        !query.contains("model=cloud"),
        "meta model should not leak upstream: {query}"
    );
}

#[tokio::test]
async fn batch_en_pl_uses_deepgram_detection_fallback_when_soniox_unavailable() {
    let batch = start_mock_batch_upstream().await;
    let upstream_url = batch_upstream_url(batch.addr);
    let proxy = start_proxy(Some(&upstream_url), None).await;

    send_batch(proxy, "model=cloud&language=en&language=pl").await;
    let query = wait_for_first_batch_query(&batch, TIMEOUT).await;

    assert!(
        query.contains("detect_language=en"),
        "should restrict Deepgram detection to English: {query}"
    );
    assert!(
        query.contains("detect_language=pl"),
        "should restrict Deepgram detection to Polish: {query}"
    );
    assert!(
        !query.contains("detect_language=true"),
        "should not fall back to unrestricted language detection: {query}"
    );
    assert!(
        !query.contains("language=multi"),
        "Polish is not in Deepgram's multi-language model set: {query}"
    );
}

#[tokio::test]
async fn batch_gladia_preserves_explicit_solaria3_model_for_supported_language() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };

    let (init_body_tx, init_body_rx) = tokio::sync::oneshot::channel::<serde_json::Value>();
    let init_body_tx = Arc::new(std::sync::Mutex::new(Some(init_body_tx)));

    let app = Router::new()
        .route(
            "/v2/upload",
            post(|| async {
                Json(serde_json::json!({ "audio_url": "https://mock.gladia/audio.wav" }))
            }),
        )
        .route(
            "/v2/pre-recorded",
            post(move |Json(body): Json<serde_json::Value>| {
                let init_body_tx = init_body_tx.clone();
                async move {
                    if let Some(tx) = init_body_tx.lock().unwrap().take() {
                        let _ = tx.send(body);
                    }
                    Json(serde_json::json!({ "id": "gladia-tx-1" }))
                }
            }),
        )
        .route(
            "/v2/pre-recorded/gladia-tx-1",
            get(|| async {
                Json(serde_json::json!({
                    "status": "done",
                    "result": {
                        "transcription": {
                            "full_transcript": "ok",
                            "utterances": []
                        }
                    }
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gladia_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.gladia_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Gladia],
            ..Default::default()
        })
        .with_upstream_url(Provider::Gladia, format!("http://{gladia_addr}/v2"));
    let proxy = start_server(config).await;

    send_batch(proxy, "model=solaria-3&language=en").await;

    let outgoing_body = tokio::time::timeout(TIMEOUT, init_body_rx)
        .await
        .expect("timed out waiting for Gladia batch pre-recorded request")
        .expect("Gladia capture channel closed");
    assert_eq!(
        outgoing_body["model"], "solaria-3",
        "Gladia batch request should preserve explicit solaria-3 for supported language: {outgoing_body}"
    );
}

#[tokio::test]
async fn streaming_anarlog_uses_soniox_v6_and_falls_back_to_deepgram_nova3() {
    // 1. Primary path: Soniox receives stt-rt-v6 in its initial config.
    let dg_mock = start_mock_ws().await;
    let (sox_url, sox_initial_rx) = start_soniox_initial_message_capture().await;
    let proxy = start_proxy(Some(&dg_mock.ws_url()), Some(&sox_url)).await;

    send_streaming(proxy, "model=cloud&language=en").await;
    let initial_text = tokio::time::timeout(TIMEOUT, sox_initial_rx)
        .await
        .expect("timed out waiting for Soniox initial config")
        .expect("Soniox capture channel closed");
    let initial: serde_json::Value = serde_json::from_str(&initial_text).unwrap();
    assert_eq!(initial["model"], "stt-rt-v6", "{initial_text}");
    assert!(
        dg_mock.captured_requests().is_empty(),
        "deepgram should not be used when Soniox succeeds"
    );

    // 2. Mono failover: refusing Soniox upstream falls back seamlessly to Deepgram nova-3
    // and delivers the client's queued audio frame before replying.
    let (failing_sox_url, sox_attempts) = start_refusing_ws_upstream().await;
    let (dg_fallback_url, dg_fallback_rx) =
        start_audio_gated_deepgram_mock("hello from deepgram fallback").await;
    let proxy = start_proxy(Some(&dg_fallback_url), Some(&failing_sox_url)).await;

    let responses = collect_streaming_via_client(proxy, "cloud", english(), TIMEOUT).await;
    assert!(
        sox_attempts.load(Ordering::SeqCst) >= 1,
        "proxy should try Soniox before failing over to Deepgram"
    );
    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_fallback_rx)
        .await
        .expect("timed out waiting for Deepgram fallback audio")
        .expect("Deepgram fallback capture channel closed");
    assert_eq!(
        dg_audio,
        vec![0u8, 1, 2, 3],
        "fallback Deepgram upstream must receive the client's queued mono audio frame"
    );
    assert!(
        dg_req.contains("model=nova-3"),
        "fallback should resolve to Deepgram nova-3: {dg_req}"
    );
    assert!(
        !dg_req.contains("model=cloud"),
        "meta model should not leak upstream: {dg_req}"
    );
    assert_eq!(responses.len(), 1);
    match &responses[0] {
        StreamResponse::TranscriptResponse { channel, .. } => {
            assert_eq!(
                channel.alternatives[0].transcript,
                "hello from deepgram fallback"
            );
        }
        other => panic!("expected transcript response, got {other:?}"),
    }

    // 3. Stereo failover: Soniox ChannelSplit fails over cleanly to Deepgram native multichannel
    // and delivers the client's queued stereo frame.
    let (failing_sox_url, sox_stereo_attempts) = start_refusing_ws_upstream().await;
    let (dg_stereo_url, dg_stereo_rx) =
        start_audio_gated_deepgram_mock("stereo deepgram fallback").await;
    let proxy = start_proxy(Some(&dg_stereo_url), Some(&failing_sox_url)).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, _) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        sox_stereo_attempts.load(Ordering::SeqCst) >= 1,
        "stereo proxy should try Soniox ChannelSplit before failing over to Deepgram"
    );
    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_stereo_rx)
        .await
        .expect("timed out waiting for stereo Deepgram fallback audio")
        .expect("stereo Deepgram fallback capture channel closed");
    assert_eq!(
        dg_audio,
        split_test_audio_frame(),
        "fallback stereo Deepgram upstream must receive the client's queued stereo audio frame"
    );
    assert!(
        dg_req.contains("model=nova-3"),
        "stereo fallback should resolve to Deepgram nova-3: {dg_req}"
    );
    assert!(
        dg_req.contains("channels=2") && dg_req.contains("multichannel=true"),
        "stereo fallback should use Deepgram native multichannel: {dg_req}"
    );
    assert!(
        messages.iter().any(
            |msg| msg["channel"]["alternatives"][0]["transcript"] == "stereo deepgram fallback"
        ),
        "expected stereo fallback transcript in {messages:?}"
    );
}

#[tokio::test]
async fn streaming_live_falls_back_to_primary_language_when_only_deepgram_configured() {
    let (dg_url, dg_rx) = start_audio_gated_deepgram_mock("english primary fallback").await;
    let proxy = start_proxy(Some(&dg_url), None).await;

    let responses = collect_streaming_via_client(
        proxy,
        "cloud",
        vec![ISO639::En.into(), ISO639::Ko.into()],
        TIMEOUT,
    )
    .await;

    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_rx)
        .await
        .expect("timed out waiting for Deepgram primary-language request")
        .expect("Deepgram capture channel closed");
    assert!(
        dg_req.contains("language=en"),
        "Deepgram live fallback should transcribe the primary language: {dg_req}"
    );
    assert!(
        !dg_req.contains("language=multi"),
        "Deepgram cannot run multi for en+ko: {dg_req}"
    );
    assert_eq!(dg_audio, vec![0u8, 1, 2, 3]);
    assert_eq!(responses.len(), 1);
    match &responses[0] {
        StreamResponse::TranscriptResponse { channel, .. } => {
            assert_eq!(
                channel.alternatives[0].transcript,
                "english primary fallback"
            );
        }
        other => panic!("expected transcript response, got {other:?}"),
    }
}

#[tokio::test]
async fn streaming_failover_recovers_from_deferred_session_init_failure_and_timeout() {
    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };

    for mode in [
        SessionInitMockMode::Http503,
        SessionInitMockMode::StallBody,
        SessionInitMockMode::InvalidRelativeUrl,
    ] {
        let (failing_sox_url, sox_attempts) = start_refusing_ws_upstream().await;
        let (gladia_init_url, gladia_init_attempts) = start_mock_session_init_server(mode).await;
        let (dg_url, dg_rx) =
            start_audio_gated_deepgram_mock("deepgram after gladia init failure").await;

        let mut env = transcribe_proxy::Env::default();
        env.stt.soniox_api_key = Some("test-key".to_string());
        env.stt.gladia_api_key = Some("test-key".to_string());
        env.stt.deepgram_api_key = Some("test-key".to_string());

        let config = SttProxyConfig::new(&env, &supabase_env)
            .with_connect_timeout(Duration::from_millis(200))
            .with_anarlog_routing(AnarlogRoutingConfig {
                priorities: vec![Provider::Soniox, Provider::Gladia, Provider::Deepgram],
                ..Default::default()
            })
            .with_upstream_url(Provider::Soniox, failing_sox_url)
            .with_session_init_url(Provider::Gladia, gladia_init_url)
            .with_upstream_url(Provider::Deepgram, dg_url);
        let proxy = start_server(config).await;

        let responses =
            collect_streaming_via_client(proxy, "cloud", vec![ISO639::Zh.into()], TIMEOUT).await;

        assert!(
            sox_attempts.load(Ordering::SeqCst) >= 1,
            "proxy should attempt Soniox before deferred Gladia session init"
        );
        assert_eq!(
            gladia_init_attempts.load(Ordering::SeqCst),
            1,
            "proxy should execute deferred Gladia session init after Soniox connect fails"
        );
        let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_rx)
            .await
            .expect("timed out waiting for Deepgram fallback after Gladia session init failure")
            .expect("Deepgram capture channel closed");
        assert!(
            dg_req.contains("model=nova-3"),
            "fallback should resolve to Deepgram nova-3: {dg_req}"
        );
        assert_eq!(dg_audio, vec![0u8, 1, 2, 3]);
        assert_eq!(responses.len(), 1);
        match &responses[0] {
            StreamResponse::TranscriptResponse { channel, .. } => {
                assert_eq!(
                    channel.alternatives[0].transcript,
                    "deepgram after gladia init failure"
                );
            }
            other => panic!("expected transcript response, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn streaming_failover_recovers_from_retryable_soniox_startup_error_and_replays_audio() {
    // 1. Mono: Soniox accepts WS + initial config + audio, then returns retryable 503.
    let (sox_503_url, sox_attempts) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;
    let (dg_url, dg_rx) = start_audio_gated_deepgram_mock("deepgram after soniox 503").await;
    let proxy = start_proxy(Some(&dg_url), Some(&sox_503_url)).await;

    let responses = collect_streaming_via_client(proxy, "cloud", english(), TIMEOUT).await;
    assert_eq!(
        sox_attempts.load(Ordering::SeqCst),
        1,
        "Soniox should have received initial config and audio before failing over"
    );
    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_rx)
        .await
        .expect("timed out waiting for replayed audio on Deepgram")
        .expect("Deepgram capture channel closed");
    assert_eq!(
        dg_audio,
        vec![0u8, 1, 2, 3],
        "proxy must replay mono audio already sent to Soniox onto Deepgram"
    );
    assert!(dg_req.contains("model=nova-3"), "{dg_req}");
    assert_eq!(responses.len(), 1);
    match &responses[0] {
        StreamResponse::TranscriptResponse { channel, .. } => {
            assert_eq!(
                channel.alternatives[0].transcript,
                "deepgram after soniox 503"
            );
        }
        other => panic!("expected transcript response, got {other:?}"),
    }

    // 2. Stereo: Soniox ChannelSplit returns retryable 503 after initial config + audio.
    let (sox_stereo_503_url, sox_stereo_attempts) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;
    let (dg_stereo_url, dg_stereo_rx) =
        start_audio_gated_deepgram_mock("stereo deepgram after soniox 503").await;
    let proxy = start_proxy(Some(&dg_stereo_url), Some(&sox_stereo_503_url)).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, _) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        sox_stereo_attempts.load(Ordering::SeqCst) >= 1,
        "Soniox ChannelSplit should have received config and audio before failing over"
    );
    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_stereo_rx)
        .await
        .expect("timed out waiting for replayed stereo audio on Deepgram")
        .expect("Deepgram stereo capture channel closed");
    assert_eq!(
        dg_audio,
        split_test_audio_frame(),
        "proxy must replay stereo audio onto Deepgram native multichannel"
    );
    assert!(
        dg_req.contains("channels=2") && dg_req.contains("multichannel=true"),
        "{dg_req}"
    );
    assert!(
        messages.iter().any(|msg| {
            msg["channel"]["alternatives"][0]["transcript"] == "stereo deepgram after soniox 503"
        }),
        "expected stereo fallback transcript in {messages:?}"
    );

    // 3. Non-retryable 400 error from Soniox should surface to the client without failing over.
    let (sox_400_url, _) = start_soniox_error_after_audio_mock(400, "Invalid audio format.").await;
    let dg_unused = start_mock_ws().await;
    let proxy = start_proxy(Some(&dg_unused.ws_url()), Some(&sox_400_url)).await;

    let result = collect_streaming_via_client_result(proxy, "cloud", english(), TIMEOUT).await;
    assert!(
        dg_unused.captured_requests().is_empty(),
        "non-retryable Soniox 400 error should not fail over to Deepgram"
    );
    assert!(
        matches!(
            result.responses.as_slice(),
            [StreamResponse::ErrorResponse {
                error_code: Some(400),
                provider,
                ..
            }] if provider == "soniox"
        ),
        "expected Soniox 400 error response, got {:?}",
        result.responses
    );
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn streaming_gladia_http_upstream_url_routes_directly_to_websocket_gateway() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let captured_uri = Arc::new(std::sync::Mutex::new(String::new()));
            let captured_uri_clone = captured_uri.clone();
            if let Ok(mut ws) = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                *captured_uri_clone.lock().unwrap() = req.uri().to_string();
                Ok(resp)
            })
            .await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Binary(bytes) = msg {
                        let uri = captured_uri.lock().unwrap().clone();
                        let _ = tx.send((uri, bytes.to_vec()));
                        let payload = serde_json::json!({
                            "type": "transcript",
                            "session_id": "gladia-direct-ws",
                            "data": {
                                "id": "u1",
                                "is_final": true,
                                "utterance": {
                                    "text": "hello from gladia direct gateway",
                                    "start": 0.0,
                                    "end": 0.5,
                                    "channel": 0,
                                    "words": []
                                }
                            }
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(payload.into())).await;
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "normal".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
        }
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.gladia_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Gladia],
            ..Default::default()
        })
        .with_upstream_url(Provider::Gladia, format!("http://{addr}"));
    let proxy = start_server(config).await;

    let responses = collect_streaming_via_client(proxy, "cloud", english(), TIMEOUT).await;
    let (uri, audio) = tokio::time::timeout(TIMEOUT, rx)
        .await
        .expect("timed out waiting for direct Gladia WS gateway upgrade")
        .expect("Gladia capture channel closed");
    assert_eq!(uri, "/listen");
    assert_eq!(audio, vec![0u8, 1, 2, 3]);
    assert_eq!(responses.len(), 1);
    match &responses[0] {
        StreamResponse::TranscriptResponse { channel, .. } => {
            assert_eq!(
                channel.alternatives[0].transcript,
                "hello from gladia direct gateway"
            );
        }
        other => panic!("expected transcript response, got {other:?}"),
    }
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn streaming_channel_split_failover_interrupts_backpressured_upstream_write() {
    use std::sync::atomic::AtomicBool;

    const CHUNK_BYTES: usize = 8;
    const MAX_CHUNKS: usize = 48_000; // 384 KiB < 512 KiB MAX_STARTUP_REPLAY_BYTES; >3.3 MiB on wire via ElevenLabs JSON wrapping

    let first_audio = split_test_audio_frame();
    let chunk_audio = vec![0xAAu8, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44];
    let tail_sentinel = vec![0xDEu8, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];

    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    let _ = socket.set_recv_buffer_size(4096);
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let primary_listener = socket.listen(16).unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();

    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel::<()>(2);
    let failover_triggered = Arc::new(AtomicBool::new(false));
    let failover_triggered_for_server = failover_triggered.clone();
    let stalled_during_write = Arc::new(AtomicBool::new(false));
    let stalled_during_write_for_server = stalled_during_write.clone();
    let frames_seen_before_error = Arc::new(AtomicUsize::new(0));
    let frames_seen_for_server = frames_seen_before_error.clone();

    tokio::spawn(async move {
        let mut conn_idx = 0usize;
        while let Ok((stream, _)) = primary_listener.accept().await {
            let is_stalled_channel = conn_idx == 0;
            conn_idx += 1;
            let ready_tx = ready_tx.clone();
            let failover_triggered = failover_triggered_for_server.clone();
            let stalled_during_write = stalled_during_write_for_server.clone();
            let frames_seen = frames_seen_for_server.clone();

            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(stream).await else {
                    return;
                };
                let _ = ready_tx.send(()).await;

                if is_stalled_channel {
                    // Never drain frames on this channel so its TCP window fills and blocks writes.
                    futures_util::future::pending::<()>().await;
                } else {
                    let mut count = 0usize;
                    let mut stalled = false;
                    while count < MAX_CHUNKS + 2 {
                        let next = if count == 0 {
                            tokio::time::timeout(TIMEOUT, ws.next()).await
                        } else {
                            tokio::time::timeout(Duration::from_millis(150), ws.next()).await
                        };
                        match next {
                            Ok(Some(Ok(Message::Text(_) | Message::Binary(_)))) => {
                                count += 1;
                            }
                            Ok(Some(Ok(_))) => {}
                            Err(_) => {
                                stalled = true;
                                break;
                            }
                            Ok(None) | Ok(Some(Err(_))) => break,
                        }
                    }
                    frames_seen.store(count, Ordering::SeqCst);
                    stalled_during_write.store(stalled, Ordering::Release);
                    failover_triggered.store(true, Ordering::Release);
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Error,
                            reason: "server error".into(),
                        })))
                        .await;
                }
            });
        }
    });

    // Deepgram fallback mock reads all stereo audio through tail_sentinel, emits transcript,
    // and stays open until the client finishes reading and closes.
    let dg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dg_addr = dg_listener.local_addr().unwrap();
    let sentinel_for_dg = tail_sentinel.clone();
    let (dg_tx, dg_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = dg_listener.accept().await {
            let captured_uri = Arc::new(std::sync::Mutex::new(String::new()));
            let captured_uri_clone = captured_uri.clone();
            if let Ok(mut ws) = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                *captured_uri_clone.lock().unwrap() = req.uri().to_string();
                Ok(resp)
            })
            .await
            {
                let mut received = Vec::new();
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Binary(bytes) = msg {
                        received.extend_from_slice(&bytes);
                        if received.ends_with(&sentinel_for_dg) {
                            let uri = captured_uri.lock().unwrap().clone();
                            let _ = dg_tx.send((uri, received));
                            let payload = serde_json::to_string(&sample_response(
                                "stereo deepgram after backpressured channel split",
                            ))
                            .unwrap();
                            let _ = ws.send(Message::Text(payload.into())).await;
                            // Keep socket open until the client closes after reading the transcript.
                            let _ = tokio::time::timeout(TIMEOUT, async {
                                while let Some(Ok(msg)) = ws.next().await {
                                    if matches!(msg, Message::Close(_)) {
                                        break;
                                    }
                                }
                            })
                            .await;
                            break;
                        }
                    }
                }
            }
        }
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.elevenlabs_api_key = Some("test-key".to_string());
    env.stt.deepgram_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::ElevenLabs, Provider::Deepgram],
            ..Default::default()
        })
        .with_upstream_url(Provider::ElevenLabs, format!("ws://{primary_addr}"))
        .with_upstream_url(Provider::Deepgram, format!("ws://{dg_addr}"));
    let proxy = start_server(config).await;

    let ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    for _ in 0..2 {
        tokio::time::timeout(TIMEOUT, ready_rx.recv())
            .await
            .expect("timed out waiting for split upstream channels to connect")
            .expect("ready channel closed");
    }

    let (mut client_tx, mut client_rx) = ws.split();
    let failover_triggered_for_sender = failover_triggered.clone();

    let send_task = tokio::spawn(async move {
        let mut expected_audio = Vec::with_capacity(CHUNK_BYTES * 8192);
        client_tx
            .send(Message::Binary(first_audio.clone().into()))
            .await
            .expect("client first stereo frame send failed");
        expected_audio.extend_from_slice(&first_audio);

        for i in 0..MAX_CHUNKS {
            if failover_triggered_for_sender.load(Ordering::Acquire) {
                break;
            }
            client_tx
                .send(Message::Binary(chunk_audio.clone().into()))
                .await
                .expect("client stereo chunk send failed");
            expected_audio.extend_from_slice(&chunk_audio);
            if i % 256 == 255 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        client_tx
            .send(Message::Binary(tail_sentinel.clone().into()))
            .await
            .expect("client tail stereo frame send failed");
        expected_audio.extend_from_slice(&tail_sentinel);
        (client_tx, expected_audio)
    });

    let transcript = tokio::time::timeout(TIMEOUT, async {
        while let Some(Ok(msg)) = client_rx.next().await {
            if let Message::Text(text) = msg
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
                && let Some(t) = parsed["channel"]["alternatives"][0]["transcript"].as_str()
                && !t.is_empty()
            {
                return t.to_string();
            }
        }
        panic!("client stream ended before receiving fallback transcript");
    })
    .await
    .expect("timed out waiting for stereo fallback transcript after backpressured write");

    let (mut client_tx, expected_audio) = tokio::time::timeout(TIMEOUT, send_task)
        .await
        .expect("timed out waiting for client frame sender")
        .expect("client frame sender panicked");
    let _ = client_tx.send(Message::Close(None)).await;

    assert_eq!(
        transcript,
        "stereo deepgram after backpressured channel split"
    );
    assert!(
        stalled_during_write.load(Ordering::Acquire),
        "expected backpressured split channel to stall writes before failover"
    );
    assert!(
        frames_seen_before_error.load(Ordering::SeqCst) >= 1,
        "non-stalled split channel should have received audio before triggering failover"
    );

    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_rx)
        .await
        .expect("timed out waiting for replayed stereo audio on Deepgram")
        .expect("Deepgram capture channel closed");
    assert!(
        dg_req.contains("channels=2") && dg_req.contains("multichannel=true"),
        "{dg_req}"
    );
    assert_eq!(
        dg_audio, expected_audio,
        "Deepgram fallback must receive every byte of buffered and in-flight stereo audio"
    );
}

#[tokio::test]
async fn streaming_failover_recovers_after_empty_startup_results_and_retryable_close() {
    let dg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dg_addr = dg_listener.local_addr().unwrap();
    let dg_attempts = Arc::new(AtomicUsize::new(0));
    let dg_attempts_clone = dg_attempts.clone();

    tokio::spawn(async move {
        if let Ok((stream, _)) = dg_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Binary(_)) {
                    dg_attempts_clone.fetch_add(1, Ordering::SeqCst);
                    let empty_initial = serde_json::to_string(&sample_response("")).unwrap();
                    let _ = ws.send(Message::Text(empty_initial.into())).await;
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Error,
                            reason: "upstream startup failure".into(),
                        })))
                        .await;
                    break;
                }
            }
        }
    });

    let sox_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sox_addr = sox_listener.local_addr().unwrap();
    let (sox_tx, sox_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = sox_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            let mut saw_config = false;
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Text(_) if !saw_config => {
                        saw_config = true;
                    }
                    Message::Binary(bytes) if saw_config => {
                        let _ = sox_tx.send(bytes.to_vec());
                        let payload = serde_json::json!({
                            "tokens": [
                                {
                                    "text": "recovered after empty deepgram result",
                                    "start_ms": 0,
                                    "end_ms": 100,
                                    "confidence": 1.0,
                                    "is_final": true
                                }
                            ],
                            "finished": true
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(payload.into())).await;
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "normal".into(),
                            })))
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.deepgram_api_key = Some("test-key".to_string());
    env.stt.soniox_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Deepgram, Provider::Soniox],
            ..Default::default()
        })
        .with_upstream_url(Provider::Deepgram, format!("ws://{dg_addr}"))
        .with_upstream_url(Provider::Soniox, format!("ws://{sox_addr}"));
    let proxy = start_server(config).await;

    let responses = collect_streaming_via_client(proxy, "cloud", english(), TIMEOUT).await;
    assert_eq!(
        dg_attempts.load(Ordering::SeqCst),
        1,
        "Deepgram should have received audio and sent empty startup result before 1011 close"
    );

    let replayed_audio = tokio::time::timeout(TIMEOUT, sox_rx)
        .await
        .expect("timed out waiting for replayed audio on Soniox backup")
        .expect("Soniox capture channel closed");
    assert_eq!(replayed_audio, vec![0u8, 1, 2, 3]);
    assert!(
        responses.iter().any(|response| matches!(
            response,
            StreamResponse::TranscriptResponse { channel, .. }
                if channel
                    .alternatives
                    .first()
                    .is_some_and(|alt| alt.transcript == "recovered after empty deepgram result")
        )),
        "expected fallback transcript after empty startup result, got {responses:?}"
    );
}

#[tokio::test]
async fn streaming_failover_does_not_replay_after_deliverable_transcript() {
    let start_soniox_transcript_then_503 = || async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut ws) = accept_async(stream).await {
                        let mut saw_config = false;
                        while let Some(Ok(msg)) = ws.next().await {
                            match msg {
                                Message::Text(_) if !saw_config => {
                                    saw_config = true;
                                }
                                Message::Binary(_) if saw_config => {
                                    let transcript = serde_json::json!({
                                        "tokens": [
                                            {
                                                "text": "delivered words",
                                                "start_ms": 0,
                                                "end_ms": 100,
                                                "confidence": 1.0,
                                                "is_final": true
                                            }
                                        ],
                                        "finished": false
                                    })
                                    .to_string();
                                    let error_payload = serde_json::json!({
                                        "error_code": 503,
                                        "error_message": "Cannot continue request (code 1).",
                                    })
                                    .to_string();
                                    let _ = ws.send(Message::Text(transcript.into())).await;
                                    let _ = ws.send(Message::Text(error_payload.into())).await;
                                    let _ = ws
                                        .send(Message::Close(Some(CloseFrame {
                                            code: CloseCode::Error,
                                            reason: "server error".into(),
                                        })))
                                        .await;
                                    // Dropping the socket with the proxy's finalize still unread
                                    // resets the connection, which discards the frames above
                                    // before the proxy reads them. Wait for its close reply.
                                    while let Some(Ok(_)) = ws.next().await {}
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                });
            }
        });

        format!("ws://{addr}")
    };

    // 1. Mono: retryable 503 after deliverable transcript must NOT fail over to Deepgram.
    let sox_url = start_soniox_transcript_then_503().await;
    let dg_unused = start_mock_ws().await;
    let proxy = start_proxy(Some(&dg_unused.ws_url()), Some(&sox_url)).await;

    let result = collect_streaming_via_client_result(proxy, "cloud", english(), TIMEOUT).await;
    assert!(
        dg_unused.captured_requests().is_empty(),
        "retryable 503 after deliverable transcript must leave backup unused"
    );
    assert!(
        result.responses.iter().any(|response| matches!(
            response,
            StreamResponse::TranscriptResponse { channel, .. }
                if channel
                    .alternatives
                    .first()
                    .is_some_and(|alt| alt.transcript == "delivered words")
        )),
        "expected initial deliverable transcript before error, got {:?}",
        result.responses
    );
    assert!(
        result.responses.iter().any(|response| matches!(
            response,
            StreamResponse::ErrorResponse {
                error_code: Some(503),
                provider,
                ..
            } if provider == "soniox"
        )),
        "expected Soniox 503 error response after transcript, got {:?}",
        result.responses
    );

    // 2. Stereo ChannelSplit: retryable 503 after deliverable transcript must NOT fail over.
    let sox_stereo_url = start_soniox_transcript_then_503().await;
    let dg_stereo_unused = start_mock_ws().await;
    let proxy = start_proxy(Some(&dg_stereo_unused.ws_url()), Some(&sox_stereo_url)).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, _) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        dg_stereo_unused.captured_requests().is_empty(),
        "stereo retryable 503 after deliverable transcript must leave backup unused"
    );
    assert!(
        messages.iter().any(|msg| {
            msg["type"] == "Results"
                && msg["channel"]["alternatives"][0]["transcript"] == "delivered words"
        }),
        "expected stereo deliverable transcript in {messages:?}"
    );
}

#[tokio::test]
async fn streaming_failover_exhaustion_sends_structured_terminal_error() {
    // 1. Soniox returns retryable 503 after audio and final Deepgram backup refuses handshake.
    let (sox_503_url, _) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;
    let (failing_dg_url, dg_attempts) = start_refusing_ws_upstream().await;
    let proxy = start_proxy(Some(&failing_dg_url), Some(&sox_503_url)).await;

    let result = collect_streaming_via_client_result(proxy, "cloud", english(), TIMEOUT).await;
    assert!(
        dg_attempts.load(Ordering::SeqCst) >= 1,
        "Deepgram backup should be attempted before failover is exhausted"
    );
    assert!(
        matches!(
            result.responses.as_slice(),
            [StreamResponse::ErrorResponse {
                error_code: Some(503),
                error_message,
                provider,
            }] if provider == "soniox" && error_message.contains("Cannot continue request")
        ),
        "expected structured Soniox 503 error response, got {:?}",
        result.responses
    );
    assert!(
        result
            .terminal_error
            .as_deref()
            .is_some_and(|err| err.contains("4500") && err.contains("provider error")),
        "expected structured 4500 provider error close frame, got {:?}",
        result.terminal_error
    );

    // 2. Soniox returns retryable 503 after audio and final deferred Gladia candidate fails session init.
    let (sox_503_url, _) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;
    let (gladia_init_url, gladia_init_attempts) =
        start_mock_session_init_server(SessionInitMockMode::Http503).await;

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.soniox_api_key = Some("test-key".to_string());
    env.stt.gladia_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_connect_timeout(Duration::from_millis(200))
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Soniox, Provider::Gladia],
            ..Default::default()
        })
        .with_upstream_url(Provider::Soniox, sox_503_url)
        .with_session_init_url(Provider::Gladia, gladia_init_url);
    let proxy = start_server(config).await;

    let url = format!(
        "ws://{proxy}/listen?provider=anarlog&model=cloud&language=en&encoding=linear16&sample_rate=16000&channels=1"
    );
    let mut ws = connect_to_url(&url).await;
    ws.send(Message::Binary(vec![0u8, 1, 2, 3].into()))
        .await
        .expect("failed to send audio frame");
    let (messages, close_info) = collect_json_messages(ws, TIMEOUT).await;

    assert_eq!(
        gladia_init_attempts.load(Ordering::SeqCst),
        1,
        "deferred Gladia candidate should be attempted before failover is exhausted"
    );
    assert_eq!(
        messages.len(),
        1,
        "expected one structured terminal error payload, got {messages:?}"
    );
    assert_eq!(messages[0]["type"], "Error");
    assert_eq!(messages[0]["error_code"], 503);
    assert_eq!(messages[0]["provider"], "soniox");
    assert_eq!(close_info, Some((4500, "provider error".to_string())));

    // 3. Soniox returns retryable 503 after audio and final Deepgram backup accepts handshake
    // then closes with 1011 before emitting any deliverable transcript.
    let (sox_503_url, _) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;
    let dg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dg_addr = dg_listener.local_addr().unwrap();
    let (dg_audio_tx, dg_audio_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if let Ok((stream, _)) = dg_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(bytes) = msg {
                    let _ = dg_audio_tx.send(bytes.to_vec());
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Error,
                            reason: "upstream failed".into(),
                        })))
                        .await;
                    break;
                }
            }
        }
    });
    let proxy = start_proxy(Some(&format!("ws://{dg_addr}")), Some(&sox_503_url)).await;

    let result = collect_streaming_via_client_result(proxy, "cloud", english(), TIMEOUT).await;
    let dg_audio = tokio::time::timeout(TIMEOUT, dg_audio_rx)
        .await
        .expect("timed out waiting for Deepgram backup to receive replayed audio")
        .expect("Deepgram backup audio channel closed");
    assert_eq!(dg_audio, vec![0u8, 1, 2, 3]);
    assert!(
        matches!(
            result.responses.as_slice(),
            [StreamResponse::ErrorResponse {
                error_code: Some(503),
                error_message,
                provider,
            }] if provider == "soniox" && error_message.contains("Cannot continue request")
        ),
        "expected saved Soniox 503 error response when final backup closes 1011 pre-commit, got {:?}",
        result.responses
    );
    assert!(
        result
            .terminal_error
            .as_deref()
            .is_some_and(|err| err.contains("4500") && err.contains("provider error")),
        "expected structured 4500 provider error close frame, got {:?}",
        result.terminal_error
    );
}

#[tokio::test]
async fn streaming_failover_resolves_backup_model_for_backup_provider() {
    let sox_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sox_addr = sox_listener.local_addr().unwrap();
    let (sox_initial_tx, sox_initial_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        if let Ok((stream, _)) = sox_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            let mut saw_config = false;
            let mut sox_initial_tx = Some(sox_initial_tx);
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Text(text) if !saw_config => {
                        saw_config = true;
                        if let Some(tx) = sox_initial_tx.take() {
                            let _ = tx.send(text.to_string());
                        }
                    }
                    Message::Binary(_) if saw_config => {
                        let error_payload = serde_json::json!({
                            "error_code": 503,
                            "error_message": "Cannot continue request (code 1).",
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(error_payload.into())).await;
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Error,
                                reason: "server error".into(),
                            })))
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    });

    let (dg_url, dg_rx) = start_audio_gated_deepgram_mock("deepgram nova-3 backup").await;
    let proxy = start_proxy(Some(&dg_url), Some(&format!("ws://{sox_addr}"))).await;

    let responses = collect_streaming_via_client(proxy, "stt-rt-v5", english(), TIMEOUT).await;

    let sox_initial_text = tokio::time::timeout(TIMEOUT, sox_initial_rx)
        .await
        .expect("timed out waiting for Soniox initial config")
        .expect("Soniox capture channel closed");
    let sox_initial: serde_json::Value = serde_json::from_str(&sox_initial_text).unwrap();
    assert_eq!(
        sox_initial["model"], "stt-rt-v6",
        "Soniox should map legacy alias stt-rt-v5 to stt-rt-v6: {sox_initial_text}"
    );

    let (dg_req, dg_audio) = tokio::time::timeout(TIMEOUT, dg_rx)
        .await
        .expect("timed out waiting for Deepgram backup request")
        .expect("Deepgram capture channel closed");
    assert!(
        dg_req.contains("model=nova-3"),
        "Deepgram backup should resolve to nova-3 for English: {dg_req}"
    );
    assert!(
        !dg_req.contains("stt-rt-v5"),
        "Soniox model alias must not leak to Deepgram backup: {dg_req}"
    );
    assert_eq!(dg_audio, vec![0u8, 1, 2, 3]);
    assert_eq!(responses.len(), 1);
    match &responses[0] {
        StreamResponse::TranscriptResponse { channel, .. } => {
            assert_eq!(channel.alternatives[0].transcript, "deepgram nova-3 backup");
        }
        other => panic!("expected transcript response, got {other:?}"),
    }
}

#[tokio::test]
async fn streaming_channel_split_immediate_replay_write_failure_returns_terminal_error_with_open_sibling()
 {
    let (sox_503_url, sox_attempts) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;

    let el_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let el_addr = el_listener.local_addr().unwrap();
    let first_reset = Arc::new(tokio::sync::Notify::new());
    let first_reset_for_server = first_reset.clone();

    tokio::spawn(async move {
        let mut conn_idx = 0usize;
        while let Ok((stream, _)) = el_listener.accept().await {
            let is_reset_channel = conn_idx == 0;
            conn_idx += 1;
            let first_reset = first_reset_for_server.clone();
            tokio::spawn(async move {
                if is_reset_channel {
                    if let Ok(ws) = accept_async(stream).await {
                        // Send TCP RST right after handshake so the proxy's first replay write
                        // fails before either upstream reader is polled.
                        let raw_stream = ws.into_inner();
                        let _ = raw_stream.set_zero_linger();
                        drop(raw_stream);
                        first_reset.notify_one();
                    }
                } else {
                    first_reset.notified().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if let Ok(_ws) = accept_async(stream).await {
                        futures_util::future::pending::<()>().await;
                    }
                }
            });
        }
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.soniox_api_key = Some("test-key".to_string());
    env.stt.elevenlabs_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Soniox, Provider::ElevenLabs],
            ..Default::default()
        })
        .with_upstream_url(Provider::Soniox, sox_503_url)
        .with_upstream_url(Provider::ElevenLabs, format!("ws://{el_addr}"));
    let proxy = start_server(config).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, close_info) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        sox_attempts.load(Ordering::SeqCst) >= 1,
        "Soniox should have received audio before failing over to ElevenLabs"
    );
    assert_eq!(
        messages.len(),
        1,
        "expected withheld Soniox 503 terminal error payload, got {messages:?}"
    );
    assert_eq!(messages[0]["type"], "Error");
    assert_eq!(messages[0]["error_code"], 503);
    assert_eq!(messages[0]["provider"], "soniox");
    assert_eq!(close_info, Some((4500, "provider error".to_string())));
}

#[tokio::test]
async fn streaming_channel_split_final_fallback_flushes_buffered_finalize_transcript_on_sibling_1011()
 {
    let start_deepgram_1011_after_audio = || async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Binary(_)) {
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Error,
                                reason: "deepgram failed".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
        });
        format!("ws://{addr}")
    };

    let start_soniox_buffered_finalize_then_sibling_1011 = |finalize_payload: String| async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let finalize_sent = Arc::new(tokio::sync::Notify::new());
        let finalize_sent_for_server = finalize_sent.clone();

        tokio::spawn(async move {
            let mut conn_idx = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                let is_finalize_channel = conn_idx == 0;
                conn_idx += 1;
                let finalize_payload = finalize_payload.clone();
                let finalize_sent = finalize_sent_for_server.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_async(stream).await else {
                        return;
                    };
                    let mut saw_config = false;
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            Message::Text(_) if !saw_config => {
                                saw_config = true;
                            }
                            Message::Binary(_) if saw_config => {
                                if is_finalize_channel {
                                    let _ = ws.send(Message::Text(finalize_payload.into())).await;
                                    finalize_sent.notify_one();
                                    let _ = tokio::time::timeout(TIMEOUT, async {
                                        while let Some(Ok(msg)) = ws.next().await {
                                            if matches!(msg, Message::Close(_)) {
                                                break;
                                            }
                                        }
                                    })
                                    .await;
                                } else {
                                    finalize_sent.notified().await;
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                    let _ = ws
                                        .send(Message::Close(Some(CloseFrame {
                                            code: CloseCode::Error,
                                            reason: "speaker_failed".into(),
                                        })))
                                        .await;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        format!("ws://{addr}")
    };

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.deepgram_api_key = Some("test-key".to_string());
    env.stt.soniox_api_key = Some("test-key".to_string());

    // 1. Nonempty buffered finalize transcript on final stereo fallback must be flushed before close.
    let dg_url = start_deepgram_1011_after_audio().await;
    let nonempty_finalize = serde_json::json!({
        "tokens": [
            {
                "text": "Mic final words",
                "start_ms": 0,
                "end_ms": 100,
                "confidence": 1.0,
                "is_final": true
            },
            {
                "text": "<fin>",
                "is_final": true
            }
        ],
        "finished": false
    })
    .to_string();
    let sox_url = start_soniox_buffered_finalize_then_sibling_1011(nonempty_finalize).await;

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Deepgram, Provider::Soniox],
            ..Default::default()
        })
        .with_upstream_url(Provider::Deepgram, dg_url)
        .with_upstream_url(Provider::Soniox, sox_url);
    let proxy = start_server(config).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, close_info) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        messages.iter().any(|msg| {
            msg["type"] == "Results"
                && msg["channel"]["alternatives"][0]["transcript"] == "Mic final words"
                && msg["from_finalize"] == false
        }),
        "buffered nonempty finalize transcript must be delivered before 1011 close, got {messages:?}"
    );
    assert_eq!(close_info, Some((1011, "speaker_failed".to_string())));

    // 2. Empty finalize marker stays non-committing so sibling 1011 still reports terminal error.
    let dg_url = start_deepgram_1011_after_audio().await;
    let empty_finalize = serde_json::json!({
        "tokens": [
            {
                "text": "<fin>",
                "is_final": true
            }
        ],
        "finished": false
    })
    .to_string();
    let sox_url = start_soniox_buffered_finalize_then_sibling_1011(empty_finalize).await;

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Deepgram, Provider::Soniox],
            ..Default::default()
        })
        .with_upstream_url(Provider::Deepgram, dg_url)
        .with_upstream_url(Provider::Soniox, sox_url);
    let proxy = start_server(config).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, close_info) = collect_json_messages(ws, TIMEOUT).await;

    assert_eq!(
        messages.len(),
        1,
        "empty finalize marker should stay non-committing and report terminal error, got {messages:?}"
    );
    assert_eq!(messages[0]["type"], "Error");
    assert_eq!(messages[0]["error_code"], 503);
    assert_eq!(close_info, Some((4500, "provider error".to_string())));
}

#[tokio::test]
async fn streaming_final_fallback_disarms_after_startup_audio_budget_and_records_on_close() {
    use std::sync::Mutex;
    use transcribe_proxy::{SttAnalyticsReporter, SttEvent};

    struct RecordingAnalytics {
        events: Mutex<Vec<SttEvent>>,
    }

    impl SttAnalyticsReporter for RecordingAnalytics {
        fn report_stt(
            &self,
            event: SttEvent,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            self.events.lock().unwrap().push(event);
            Box::pin(async {})
        }
    }

    // Candidate 1 (Soniox) returns retryable 503 after first audio chunk so failover populates
    // a withheld error and enters ReportPreCommitFailure on Candidate 2 (Deepgram).
    let (sox_503_url, _) =
        start_soniox_error_after_audio_mock(503, "Cannot continue request (code 1).").await;

    // Candidate 2 (Deepgram) accepts replayed audio + >512 KiB of silent audio without committing
    // any transcript, then closes with 1011.
    const STARTUP_BUDGET_BYTES: usize = 512 * 1024;
    let dg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dg_addr = dg_listener.local_addr().unwrap();
    let (dg_connected_tx, dg_connected_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if let Ok((stream, _)) = dg_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            let _ = dg_connected_tx.send(());
            let mut total_bytes = 0usize;
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(bytes) = msg {
                    total_bytes += bytes.len();
                    if total_bytes > STARTUP_BUDGET_BYTES {
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Error,
                                reason: "late upstream disconnect".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
        }
    });

    let analytics = Arc::new(RecordingAnalytics {
        events: Mutex::new(Vec::new()),
    });

    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.soniox_api_key = Some("test-key".to_string());
    env.stt.deepgram_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_analytics(analytics.clone())
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::Soniox, Provider::Deepgram],
            ..Default::default()
        })
        .with_upstream_url(Provider::Soniox, sox_503_url)
        .with_upstream_url(Provider::Deepgram, format!("ws://{dg_addr}"));
    let proxy = start_server(config).await;

    let url = format!(
        "ws://{proxy}/listen?provider=anarlog&model=cloud&language=en&encoding=linear16&sample_rate=16000&channels=1"
    );
    let mut ws = connect_to_url(&url).await;
    // First small chunk triggers Soniox 503 failover to Deepgram (ReportPreCommitFailure).
    ws.send(Message::Binary(vec![0u8; 4].into()))
        .await
        .expect("failed to send initial chunk");
    tokio::time::timeout(TIMEOUT, dg_connected_rx)
        .await
        .expect("timed out waiting for failover to Deepgram")
        .expect("Deepgram signal dropped");

    // Stream past the 512 KiB startup audio budget in 32 KiB chunks on the final candidate.
    let chunk = vec![0u8; 32 * 1024];
    for _ in 0..17 {
        if ws
            .send(Message::Binary(chunk.clone().into()))
            .await
            .is_err()
        {
            break;
        }
    }

    let (messages, _close_info) = collect_json_messages(ws, TIMEOUT).await;
    assert!(
        messages.is_empty(),
        "late disconnect on disarmed final fallback must not replay Candidate 1's stale withheld error: {messages:?}"
    );

    let recorded = common::wait_for(TIMEOUT, || {
        let events = analytics.events.lock().unwrap();
        (!events.is_empty()).then(|| events.clone())
    })
    .await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].provider, "deepgram");
}

#[tokio::test]
async fn streaming_unmapped_non_retryable_upstream_error_closes_without_hanging() {
    let dg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dg_addr = dg_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = dg_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
        {
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Binary(_)) {
                    // Deepgram auth error detected by Provider::detect_any_error (401 non-retryable),
                    // unmapped by DeepgramAdapter::parse_response, while upstream keeps socket open.
                    let _ = ws
                        .send(Message::Text(
                            r#"{"err_code":"INVALID_AUTH","err_msg":"Invalid credentials.","request_id":"req-1"}"#
                                .into(),
                        ))
                        .await;
                    futures_util::future::pending::<()>().await;
                }
            }
        }
    });

    let proxy = start_proxy(Some(&format!("ws://{dg_addr}")), None).await;
    let url = format!(
        "ws://{proxy}/listen?provider=anarlog&model=cloud&language=en&encoding=linear16&sample_rate=16000&channels=1"
    );
    let mut ws = connect_to_url(&url).await;
    ws.send(Message::Binary(vec![0u8, 1, 2, 3].into()))
        .await
        .expect("failed to send audio");

    let (messages, close_info) = collect_json_messages(ws, TIMEOUT).await;
    assert_eq!(
        messages.len(),
        1,
        "unmapped non-retryable upstream error should emit a synthesized ErrorResponse: {messages:?}"
    );
    assert_eq!(messages[0]["type"], "Error");
    assert_eq!(messages[0]["error_code"], 401);
    assert_eq!(messages[0]["error_message"], "Invalid credentials.");
    assert_eq!(messages[0]["provider"], "deepgram");
    assert_eq!(close_info, Some((4401, "provider error".to_string())));
}

#[tokio::test]
async fn streaming_channel_split_structured_shutdown_bounds_backpressured_upstream_close() {
    use std::sync::atomic::AtomicBool;

    const MAX_CHUNKS: usize = 8_000;

    let first_audio = split_test_audio_frame();
    let chunk_audio = vec![0xAAu8; 4096];

    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    let _ = socket.set_recv_buffer_size(4096);
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(16).unwrap();
    let addr = listener.local_addr().unwrap();

    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel::<()>(2);
    let (spk_close_tx, spk_close_rx) = tokio::sync::oneshot::channel::<u16>();
    let spk_close_tx = Arc::new(std::sync::Mutex::new(Some(spk_close_tx)));
    let error_triggered = Arc::new(AtomicBool::new(false));
    let error_triggered_for_server = error_triggered.clone();
    let sent_chunks = Arc::new(AtomicUsize::new(0));
    let sent_chunks_for_server = sent_chunks.clone();
    let sender_exhausted = Arc::new(AtomicBool::new(false));
    let sender_exhausted_for_server = sender_exhausted.clone();
    let stalled_during_write = Arc::new(AtomicBool::new(false));
    let stalled_during_write_for_server = stalled_during_write.clone();

    tokio::spawn(async move {
        let mut conn_idx = 0usize;
        while let Ok((stream, _)) = listener.accept().await {
            let is_stalled_channel = conn_idx == 0;
            conn_idx += 1;
            let ready_tx = ready_tx.clone();
            let spk_close_tx = spk_close_tx.clone();
            let error_triggered = error_triggered_for_server.clone();
            let sent_chunks = sent_chunks_for_server.clone();
            let sender_exhausted = sender_exhausted_for_server.clone();
            let stalled_during_write = stalled_during_write_for_server.clone();

            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(stream).await else {
                    return;
                };
                let _ = ready_tx.send(()).await;

                if is_stalled_channel {
                    // Never drain frames so the TCP send window fills and blocks audio + close writes.
                    futures_util::future::pending::<()>().await;
                } else {
                    let mut count = 0usize;
                    let mut stalled = false;
                    while count < MAX_CHUNKS + 1 {
                        let next = if count == 0 {
                            tokio::time::timeout(TIMEOUT, ws.next()).await
                        } else {
                            tokio::time::timeout(Duration::from_millis(150), ws.next()).await
                        };
                        match next {
                            Ok(Some(Ok(Message::Text(_) | Message::Binary(_)))) => {
                                count += 1;
                            }
                            Ok(Some(Ok(_))) => {}
                            Err(_) => {
                                stalled = count > 0
                                    && sent_chunks.load(Ordering::Acquire) > count
                                    && !sender_exhausted.load(Ordering::Acquire);
                                break;
                            }
                            Ok(None) | Ok(Some(Err(_))) => break,
                        }
                    }

                    stalled_during_write.store(stalled, Ordering::Release);
                    error_triggered.store(true, Ordering::Release);
                    let _ = ws
                        .send(Message::Text(
                            r#"{"message_type":"auth_error","error":"Unauthorized: invalid API key."}"#
                                .into(),
                        ))
                        .await;

                    let close_code = tokio::time::timeout(TIMEOUT, async {
                        while let Some(Ok(msg)) = ws.next().await {
                            if let Message::Close(Some(frame)) = msg {
                                return Some(u16::from(frame.code));
                            }
                        }
                        None
                    })
                    .await
                    .ok()
                    .flatten();

                    if let Some(code) = close_code
                        && let Some(tx) = spk_close_tx.lock().unwrap().take()
                    {
                        let _ = tx.send(code);
                    }
                }
            });
        }
    });

    let analytics = Arc::new(common::MockAnalytics::default());
    let supabase_env = anlg_api_env::SupabaseEnv {
        supabase_url: String::new(),
        supabase_anon_key: String::new(),
        supabase_service_role_key: String::new(),
    };
    let mut env = transcribe_proxy::Env::default();
    env.stt.elevenlabs_api_key = Some("test-key".to_string());

    let config = SttProxyConfig::new(&env, &supabase_env)
        .with_analytics(analytics.clone())
        .with_anarlog_routing(AnarlogRoutingConfig {
            priorities: vec![Provider::ElevenLabs],
            ..Default::default()
        })
        .with_upstream_url(Provider::ElevenLabs, format!("ws://{addr}"));
    let proxy = start_server(config).await;

    let ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    for _ in 0..2 {
        tokio::time::timeout(TIMEOUT, ready_rx.recv())
            .await
            .expect("timed out waiting for split upstream channels to connect")
            .expect("ready channel closed");
    }

    let (mut client_tx, mut client_rx) = ws.split();
    let error_triggered_for_sender = error_triggered.clone();
    let sent_chunks_for_sender = sent_chunks.clone();
    let sender_exhausted_for_sender = sender_exhausted.clone();

    let mut send_task = tokio::spawn(async move {
        if client_tx
            .send(Message::Binary(first_audio.into()))
            .await
            .is_err()
        {
            return;
        }
        sent_chunks_for_sender.fetch_add(1, Ordering::Release);

        let mut exhausted = true;
        for i in 0..MAX_CHUNKS {
            if error_triggered_for_sender.load(Ordering::Acquire) {
                exhausted = false;
                break;
            }
            if client_tx
                .send(Message::Binary(chunk_audio.clone().into()))
                .await
                .is_err()
            {
                exhausted = false;
                break;
            }
            sent_chunks_for_sender.fetch_add(1, Ordering::Release);
            if i % 64 == 63 {
                tokio::task::yield_now().await;
            }
        }
        if exhausted {
            sender_exhausted_for_sender.store(true, Ordering::Release);
        }
    });

    let mut messages = Vec::new();
    let mut close_info = None;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let collect_result = tokio::time::timeout_at(deadline, async {
        while let Some(msg) = client_rx.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    messages.push(serde_json::from_str::<serde_json::Value>(&text).unwrap());
                }
                Ok(Message::Close(frame)) => {
                    close_info = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
    .await;
    assert!(
        collect_result.is_ok(),
        "client should receive structured error and close promptly"
    );
    let send_result = tokio::time::timeout_at(deadline, &mut send_task).await;
    if send_result.is_err() {
        send_task.abort();
    }
    send_result
        .expect("client audio sender should unblock and finish promptly after shutdown")
        .expect("client sender task panicked");

    assert!(
        stalled_during_write.load(Ordering::Acquire),
        "test should exercise an actually backpressured upstream write before shutdown"
    );
    assert!(
        !sender_exhausted.load(Ordering::Acquire),
        "sender should block on backpressure rather than exhausting all chunks"
    );
    assert_eq!(
        messages.len(),
        1,
        "expected error payload, got {messages:?}"
    );
    assert_eq!(messages[0]["type"], "Error");
    assert_eq!(messages[0]["error_code"], 401);
    assert_eq!(messages[0]["provider"], "elevenlabs");
    assert_eq!(
        close_info,
        Some((4401, "Unauthorized: invalid API key.".to_string()))
    );

    let spk_close_code = tokio::time::timeout(TIMEOUT, spk_close_rx)
        .await
        .expect(
            "healthy sibling upstream should receive Close without being blocked by stalled mic",
        )
        .expect("speaker close channel dropped");
    assert_eq!(spk_close_code, 4401);

    let recorded = common::wait_for(TIMEOUT, || {
        let events = analytics.events.lock().unwrap();
        (!events.is_empty()).then(|| events.clone())
    })
    .await;
    assert_eq!(
        recorded.len(),
        1,
        "split relay join should finish promptly and run on_close despite backpressured upstream"
    );
    assert_eq!(recorded[0].provider, "elevenlabs");
}
