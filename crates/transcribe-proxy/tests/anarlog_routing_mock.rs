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

    for mode in [SessionInitMockMode::Http503, SessionInitMockMode::StallBody] {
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
            .with_upstream_url(Provider::Gladia, gladia_init_url)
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
