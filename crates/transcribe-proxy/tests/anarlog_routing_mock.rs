mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{
    MockUpstreamConfig, batch_upstream_url, collect_json_messages, collect_streaming_via_client,
    connect_to_url, english, sample_response, send_batch, send_streaming,
    single_response_recording, split_test_audio_frame, start_mock_batch_upstream,
    start_mock_server_with_config, start_mock_ws, start_proxy, stereo_listen_url,
    wait_for_first_batch_query, wait_for_first_request,
};
use futures_util::{SinkExt, StreamExt};
use owhisper_interface::stream::StreamResponse;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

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

    // 2. Mono failover: refusing Soniox upstream falls back seamlessly to Deepgram nova-3.
    let (failing_sox_url, sox_attempts) = start_refusing_ws_upstream().await;
    let dg_fallback = start_mock_server_with_config(
        single_response_recording(&sample_response("hello from deepgram fallback")),
        MockUpstreamConfig::default(),
    )
    .await
    .expect("failed to start mock deepgram server");
    let proxy = start_proxy(Some(&dg_fallback.ws_url()), Some(&failing_sox_url)).await;

    let responses = collect_streaming_via_client(proxy, "cloud", english(), TIMEOUT).await;
    assert!(
        sox_attempts.load(Ordering::SeqCst) >= 1,
        "proxy should try Soniox before failing over to Deepgram"
    );
    let dg_req = wait_for_first_request(&dg_fallback, TIMEOUT).await;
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

    // 3. Stereo failover: Soniox ChannelSplit fails over cleanly to Deepgram native multichannel.
    let (failing_sox_url, sox_stereo_attempts) = start_refusing_ws_upstream().await;
    let dg_stereo = start_mock_server_with_config(
        single_response_recording(&sample_response("stereo deepgram fallback")),
        MockUpstreamConfig::default(),
    )
    .await
    .expect("failed to start mock stereo deepgram server");
    let proxy = start_proxy(Some(&dg_stereo.ws_url()), Some(&failing_sox_url)).await;

    let mut ws = connect_to_url(&stereo_listen_url(proxy, "model=cloud&language=en")).await;
    ws.send(Message::Binary(split_test_audio_frame().into()))
        .await
        .expect("failed to send stereo frame");
    let (messages, _) = collect_json_messages(ws, TIMEOUT).await;

    assert!(
        sox_stereo_attempts.load(Ordering::SeqCst) >= 1,
        "stereo proxy should try Soniox ChannelSplit before failing over to Deepgram"
    );
    let dg_req = wait_for_first_request(&dg_stereo, TIMEOUT).await;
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
