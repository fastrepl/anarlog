use std::time::Duration;

use anlg_ws_client::client::{IntoClientRequest, Message, WebSocketIO};
use bytes::Bytes;

use super::{
    ListenClientDualIO, ListenClientDualInput, ListenClientIO, TransformedInput,
    forward_dual_to_single, mic_stream_params,
};
use crate::test_utils::{run_dual_test, run_single_test};
use crate::{
    AssemblyAIAdapter, DeepgramAdapter, GoogleGenerativeAiAdapter, ListenClient,
    RealtimeSttAdapter, SonioxAdapter,
};

#[derive(Clone, Default)]
struct TestAdapter;

impl RealtimeSttAdapter for TestAdapter {
    fn provider_name(&self) -> &'static str {
        "test"
    }

    fn is_supported_languages(
        &self,
        _languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        true
    }

    fn supports_native_multichannel(&self) -> bool {
        false
    }

    fn build_ws_url(
        &self,
        api_base: &str,
        _params: &owhisper_interface::ListenParams,
        _channels: u8,
    ) -> url::Url {
        api_base.parse().expect("invalid test url")
    }

    fn build_auth_header(&self, _api_key: Option<&str>) -> Option<(&'static str, String)> {
        None
    }

    fn keep_alive_message(&self) -> Option<Message> {
        None
    }

    fn finalize_message(&self) -> Message {
        Message::Text("finalize".into())
    }

    fn parse_response(&self, _raw: &str) -> Vec<owhisper_interface::stream::StreamResponse> {
        Vec::new()
    }
}

fn proxy_base() -> String {
    std::env::var("PROXY_URL").unwrap_or_else(|_| "localhost:3001".to_string())
}

#[tokio::test]
async fn malformed_custom_endpoint_returns_provider_configuration_error() {
    let api_base = format!("{}://custom.example/listen", "a".repeat(65));
    let error = ListenClient::builder()
        .adapter::<TestAdapter>()
        .api_base(api_base)
        .build_single()
        .await
        .err()
        .expect("an oversized URI scheme should be rejected");

    assert!(matches!(
        error,
        crate::Error::ProviderConfiguration { provider, .. } if provider == "test"
    ));
}

#[tokio::test]
async fn malformed_direct_endpoint_returns_provider_configuration_error() {
    let api_base = format!("https://api.deepgram.com/{}", "a".repeat(70 * 1024));
    let error = ListenClient::builder()
        .adapter::<DeepgramAdapter>()
        .api_base(api_base)
        .build_single()
        .await
        .err()
        .expect("an oversized direct endpoint should be rejected");

    assert!(matches!(
        error,
        crate::Error::ProviderConfiguration { provider, .. } if provider == "deepgram"
    ));
}

#[tokio::test]
async fn valid_proxy_and_direct_endpoints_still_build() {
    for api_base in [
        "https://api.deepgram.com/v1",
        "https://api.anarlog.so/stt?provider=deepgram",
    ] {
        ListenClient::builder()
            .adapter::<DeepgramAdapter>()
            .api_base(api_base)
            .build_single()
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn split_dual_builds_mic_request_from_mic_speaker_params() {
    let client = ListenClient::builder()
        .adapter::<AssemblyAIAdapter>()
        .api_base("wss://api.assemblyai.com/v2/realtime/ws")
        .api_key("test-key")
        .params(owhisper_interface::ListenParams {
            mic_num_speakers: Some(1),
            ..Default::default()
        })
        .build_dual()
        .await
        .unwrap();

    let mic_uri = client
        .mic_request
        .as_ref()
        .expect("split sessions should build a dedicated mic request")
        .clone()
        .into_client_request()
        .unwrap()
        .uri()
        .to_string();
    assert!(mic_uri.contains("max_speakers=1"), "mic URI: {mic_uri}");
    let spk_uri = client
        .request
        .clone()
        .into_client_request()
        .unwrap()
        .uri()
        .to_string();
    assert!(!spk_uri.contains("max_speakers"), "spk URI: {spk_uri}");
}

#[tokio::test]
async fn native_multichannel_dual_does_not_build_mic_request() {
    let client = ListenClient::builder()
        .adapter::<DeepgramAdapter>()
        .api_base("https://api.deepgram.com/v1")
        .api_key("test-key")
        .params(owhisper_interface::ListenParams {
            mic_num_speakers: Some(1),
            ..Default::default()
        })
        .build_dual()
        .await
        .unwrap();

    assert!(client.mic_request.is_none());
}

#[tokio::test]
async fn forward_dual_to_single_forwards_all_audio_without_dropping() {
    let stream = futures_util::stream::iter(vec![
        ListenClientDualInput::Audio((Bytes::from_static(b"mic-1"), Bytes::from_static(b"spk-1"))),
        ListenClientDualInput::Audio((Bytes::from_static(b"mic-2"), Bytes::from_static(b"spk-2"))),
    ]);
    let (mic_tx, mut mic_rx) = tokio::sync::mpsc::channel(1);
    let (spk_tx, mut spk_rx) = tokio::sync::mpsc::channel(1);
    let (_, finalize_rx) = tokio::sync::mpsc::channel(1);

    let task = tokio::spawn(forward_dual_to_single(
        stream,
        finalize_rx,
        mic_tx,
        spk_tx,
        TestAdapter,
        TestAdapter,
    ));

    let Some(TransformedInput::Audio(Message::Binary(first_mic))) = mic_rx.recv().await else {
        panic!("missing first mic frame");
    };
    let Some(TransformedInput::Audio(Message::Binary(first_spk))) = spk_rx.recv().await else {
        panic!("missing first speaker frame");
    };
    let Some(TransformedInput::Audio(Message::Binary(second_mic))) =
        tokio::time::timeout(Duration::from_secs(1), mic_rx.recv())
            .await
            .expect("timed out waiting for second mic frame")
    else {
        panic!("missing second mic frame");
    };
    let Some(TransformedInput::Audio(Message::Binary(second_spk))) =
        tokio::time::timeout(Duration::from_secs(1), spk_rx.recv())
            .await
            .expect("timed out waiting for second speaker frame")
    else {
        panic!("missing second speaker frame");
    };

    assert_eq!(first_mic.as_ref(), b"mic-1");
    assert_eq!(first_spk.as_ref(), b"spk-1");
    assert_eq!(second_mic.as_ref(), b"mic-2");
    assert_eq!(second_spk.as_ref(), b"spk-2");

    task.await.expect("forward task panicked");
}

#[tokio::test]
async fn split_stop_still_finalizes_the_socket_left_after_one_closes() {
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(1);
    let (mic_tx, mic_rx) = tokio::sync::mpsc::channel(1);
    let (spk_tx, _spk_rx) = tokio::sync::mpsc::channel(1);
    let (finalize_tx, finalize_rx) = tokio::sync::mpsc::channel(1);
    drop(mic_rx);

    let task = tokio::spawn(forward_dual_to_single(
        tokio_stream::wrappers::ReceiverStream::new(input_rx),
        finalize_rx,
        mic_tx,
        spk_tx,
        TestAdapter,
        TestAdapter,
    ));
    input_tx
        .send(ListenClientDualInput::Audio((
            Bytes::from_static(b"mic"),
            Bytes::from_static(b"spk"),
        )))
        .await
        .unwrap();
    input_tx.closed().await;
    let _ = finalize_tx.send(()).await;

    assert!(
        task.await.expect("forward task panicked"),
        "Stop should still finalize the speaker socket"
    );
}

async fn frames_until_finalize(
    listener: tokio::net::TcpListener,
    connections: usize,
) -> Vec<Vec<String>> {
    use futures_util::StreamExt;

    let mut tasks = Vec::new();
    for _ in 0..connections {
        let (socket, _) = listener.accept().await.unwrap();
        tasks.push(tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut frames = Vec::new();
            while let Some(Ok(message)) = ws.next().await {
                match message {
                    Message::Binary(audio) => {
                        frames.push(String::from_utf8(audio.to_vec()).unwrap());
                    }
                    Message::Text(text) if text.as_str() == "finalize" => {
                        frames.push("finalize".to_string());
                        break;
                    }
                    _ => {}
                }
            }
            frames
        }));
    }

    let mut frames = Vec::new();
    for task in tasks {
        frames.push(task.await.unwrap());
    }
    frames.sort();
    frames
}

fn audio_then_finalize(channel: &str, chunks: usize) -> Vec<String> {
    (0..chunks)
        .map(|chunk| format!("{channel}-{chunk}"))
        .chain(["finalize".to_string()])
        .collect()
}

#[tokio::test]
async fn stop_sends_audio_queued_before_it_ahead_of_finalize() {
    use crate::FinalizeHandle;
    use owhisper_interface::MixedMessage;

    const CHUNKS: usize = 40;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}/listen", listener.local_addr().unwrap());
    let server = tokio::spawn(frames_until_finalize(listener, 2));
    let client = ListenClient::builder()
        .adapter::<TestAdapter>()
        .api_base(&base)
        .build_dual()
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(CHUNKS);
    let (_responses, handle) = client
        .from_realtime_audio(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    for chunk in 0..CHUNKS {
        tx.try_send(MixedMessage::Audio((
            Bytes::from(format!("mic-{chunk}")),
            Bytes::from(format!("spk-{chunk}")),
        )))
        .unwrap();
    }
    handle.finalize().await;
    let split = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("both split streams should finalize")
        .unwrap();
    assert_eq!(
        split,
        [
            audio_then_finalize("mic", CHUNKS),
            audio_then_finalize("spk", CHUNKS)
        ]
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}/listen", listener.local_addr().unwrap());
    let server = tokio::spawn(frames_until_finalize(listener, 1));
    let client = ListenClient::builder()
        .adapter::<TestAdapter>()
        .api_base(&base)
        .build_single()
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(CHUNKS);
    let (_responses, handle) = client
        .from_realtime_audio(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    for chunk in 0..CHUNKS {
        tx.try_send(MixedMessage::Audio(Bytes::from(format!("mic-{chunk}"))))
            .unwrap();
    }
    handle.finalize().await;
    let single = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the stream should finalize")
        .unwrap();
    assert_eq!(single, [audio_then_finalize("mic", CHUNKS)]);
}

#[test]
fn mic_stream_params_overrides_speaker_counts_for_the_mic_stream() {
    let params = owhisper_interface::ListenParams {
        mic_num_speakers: Some(1),
        ..Default::default()
    };

    let mic_params = mic_stream_params(&params);

    assert_eq!(mic_params.num_speakers, Some(1));
    assert_eq!(mic_params.max_speakers, Some(1));
    assert_eq!(params.num_speakers, None, "shared params stay untouched");
}

#[test]
fn mic_stream_params_clamps_min_speakers_below_the_mic_count() {
    let params = owhisper_interface::ListenParams {
        mic_num_speakers: Some(1),
        min_speakers: Some(3),
        ..Default::default()
    };

    let mic_params = mic_stream_params(&params);

    assert_eq!(mic_params.num_speakers, Some(1));
    assert_eq!(mic_params.max_speakers, Some(1));
    assert_eq!(mic_params.min_speakers, Some(1));
}

#[test]
fn mic_stream_params_without_mic_count_keeps_shared_expectation() {
    let params = owhisper_interface::ListenParams {
        num_speakers: Some(4),
        ..Default::default()
    };

    let mic_params = mic_stream_params(&params);

    assert_eq!(mic_params.num_speakers, Some(4));
    assert_eq!(mic_params.mic_num_speakers, None);
}

#[test]
fn binary_provider_frames_reach_the_adapter_parser() {
    let frame = br#"{"serverContent":{"interimInputTranscription":{"text":"Ahi esta"}}}"#;

    for payload in [
        ListenClientIO::from_message(Message::Binary(Bytes::from_static(frame))),
        ListenClientDualIO::from_message(Message::Binary(Bytes::from_static(frame))),
    ] {
        let payload = payload.unwrap().expect("binary frame was dropped");
        let responses = GoogleGenerativeAiAdapter.parse_response(&payload);
        assert_eq!(
            responses.first().and_then(|response| response.text()),
            Some("Ahi esta"),
            "unexpected responses: {responses:?}"
        );
    }
}

#[tokio::test]
async fn build_single_normalizes_languages_before_initial_message() {
    let client = ListenClient::builder()
        .adapter::<SonioxAdapter>()
        .api_base("https://api.soniox.com")
        .params(owhisper_interface::ListenParams {
            languages: vec![
                "en-US".parse().unwrap(),
                "en-GB".parse().unwrap(),
                anlg_language::ISO639::En.into(),
                "ko-KR".parse().unwrap(),
            ],
            ..Default::default()
        })
        .build_single()
        .await
        .unwrap();

    let msg = client.initial_message.expect("missing initial message");
    let Message::Text(text) = msg else {
        panic!("expected text message");
    };
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let hints = json["language_hints"].as_array().unwrap();

    assert_eq!(hints.len(), 2);
    assert_eq!(hints[0].as_str().unwrap(), "en");
    assert_eq!(hints[1].as_str().unwrap(), "ko");
}

#[tokio::test]
async fn soniox_sends_the_key_with_the_connection_and_not_in_the_start_message() {
    for (api_base, host) in [
        ("https://api.soniox.com", "stt-rt.soniox.com"),
        ("https://api.eu.soniox.com", "stt-rt.eu.soniox.com"),
        ("https://api.anarlog.so/stt", "api.anarlog.so"),
    ] {
        let client = ListenClient::builder()
            .adapter::<SonioxAdapter>()
            .api_base(api_base)
            .api_key("test-key")
            .build_dual()
            .await
            .unwrap();

        for request in [Some(client.request), client.mic_request] {
            let request = request.unwrap().into_client_request().unwrap();
            assert_eq!(request.uri().host(), Some(host));
            assert_eq!(request.headers()["authorization"], "Bearer test-key");
        }
        let Some(Message::Text(start)) = client.initial_message else {
            panic!("expected a start message");
        };
        assert!(!start.contains("api_key"), "{api_base}");
        assert!(!start.contains("test-key"), "{api_base}");
    }
}

#[tokio::test]
#[ignore]
async fn test_proxy_deepgram_single() {
    let client = ListenClient::builder()
        .adapter::<DeepgramAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("nova-3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_single()
        .await
        .unwrap();

    run_single_test(client, "proxy-deepgram").await;
}

#[tokio::test]
#[ignore]
async fn test_proxy_deepgram_dual() {
    let client = ListenClient::builder()
        .adapter::<DeepgramAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("nova-3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_dual()
        .await
        .unwrap();

    run_dual_test(client, "proxy-deepgram").await;
}

#[tokio::test]
#[ignore]
async fn test_proxy_soniox_single() {
    let client = ListenClient::builder()
        .adapter::<SonioxAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("stt-v3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_single()
        .await
        .unwrap();

    run_single_test(client, "proxy-soniox").await;
}

#[tokio::test]
#[ignore]
async fn test_proxy_soniox_dual() {
    let client = ListenClient::builder()
        .adapter::<SonioxAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("stt-v3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_dual()
        .await
        .unwrap();

    run_dual_test(client, "proxy-soniox").await;
}

#[tokio::test]
#[ignore]
async fn test_proxy_assemblyai_single() {
    let client = ListenClient::builder()
        .adapter::<AssemblyAIAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("u3-rt-pro".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_single()
        .await
        .unwrap();

    run_single_test(client, "proxy-assemblyai").await;
}

#[tokio::test]
#[ignore]
async fn test_proxy_assemblyai_dual() {
    let client = ListenClient::builder()
        .adapter::<AssemblyAIAdapter>()
        .api_base(&format!("http://{}", proxy_base()))
        .params(owhisper_interface::ListenParams {
            model: Some("u3-rt-pro".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        })
        .build_dual()
        .await
        .unwrap();

    run_dual_test(client, "proxy-assemblyai").await;
}

#[tokio::test]
async fn nari_rejects_audio_at_an_unsupported_sample_rate() {
    let error = ListenClient::builder()
        .adapter::<crate::NariAdapter>()
        .api_base("https://api.narilabs.com")
        .params(owhisper_interface::ListenParams {
            sample_rate: 48_000,
            ..Default::default()
        })
        .build_single()
        .await
        .err()
        .expect("Nari only accepts 16 kHz PCM");
    assert!(
        matches!(error, crate::Error::ProviderConfiguration {provider,..} if provider == "nari")
    );
}

#[tokio::test]
async fn nvidia_dual_capture_authenticates_each_stream_with_its_own_token() {
    use std::collections::BTreeSet;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let minted = Arc::new(AtomicUsize::new(0));
    let tokens = Arc::new(Mutex::new(BTreeSet::new()));
    let seen = tokens.clone();
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let minted = minted.clone();
            let seen = seen.clone();
            tasks.push(tokio::spawn(async move {
                let mut peek = [0; 4096];
                let n = socket.peek(&mut peek).await.unwrap();
                if peek[..n].starts_with(b"POST ") {
                    let mut request = Vec::new();
                    loop {
                        let byte = socket.read_u8().await.unwrap();
                        request.push(byte);
                        if request.ends_with(b"\r\n\r\n") { break; }
                    }
                    assert!(String::from_utf8_lossy(&request).starts_with("POST /v1/realtime/transcription_sessions "));
                    let number = minted.fetch_add(1, Ordering::SeqCst) + 1;
                    let body = format!(r#"{{"client_secret":{{"value":"token-{number}"}}}}"#);
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
                } else {
                    let mut ws = tokio_tungstenite::accept_hdr_async(socket, |request: &Request, mut response: Response| {
                        let protocols = request.headers().get("sec-websocket-protocol").unwrap().to_str().unwrap();
                        let token = protocols.split(", ").find_map(|p| p.strip_prefix("realtime-token.")).unwrap();
                        assert!(matches!(token, "token-1" | "token-2"));
                        assert!(seen.lock().unwrap().insert(token.to_owned()), "each handshake needs a distinct token");
                        response.headers_mut().insert("sec-websocket-protocol", "realtime".parse().unwrap());
                        Ok(response)
                    }).await.unwrap();
                    use futures_util::StreamExt;
                    assert!(ws.next().await.unwrap().is_ok());
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    });
    let client = ListenClient::builder()
        .adapter::<crate::NvidiaAdapter>()
        .api_base(base)
        .api_key("mint-key")
        .build_dual()
        .await
        .unwrap();
    let (_output, _handle) = client
        .from_realtime_audio(futures_util::stream::pending())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokens.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn keyless_deepgram_live_handshake_omits_authorization_header() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_hdr_async(
                socket,
                |request: &Request, response: Response| {
                    if request.headers().contains_key("authorization") {
                        return Err(ErrorResponse::new(Some(
                            "unexpected authorization header".to_string(),
                        )));
                    }
                    if request
                        .headers()
                        .get("user-agent")
                        .and_then(|value| value.to_str().ok())
                        != Some("Anarlog")
                    {
                        return Err(ErrorResponse::new(Some(
                            "missing or unexpected user-agent header".to_string(),
                        )));
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
        }
    });

    for blank_key in ["", "   "] {
        let client = ListenClient::builder()
            .adapter::<DeepgramAdapter>()
            .api_base(&base)
            .api_key(blank_key)
            .build_single()
            .await
            .unwrap();
        let headers = client
            .request
            .clone()
            .into_client_request()
            .unwrap()
            .headers()
            .clone();
        assert!(
            !headers.contains_key("authorization"),
            "blank key {blank_key:?} must not set Authorization header"
        );
        let (_output, _handle) = client
            .from_realtime_audio(futures_util::stream::pending())
            .await
            .unwrap();
    }

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();

    let keyed = ListenClient::builder()
        .adapter::<DeepgramAdapter>()
        .api_base(&base)
        .api_key("dg-secret")
        .build_single()
        .await
        .unwrap();
    let req = keyed.request.clone().into_client_request().unwrap();
    assert_eq!(
        req.headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Token dg-secret")
    );
}

#[tokio::test]
async fn request_headers_follow_consent_revoked_before_a_handshake_retry() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::StatusCode;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}/listen", listener.local_addr().unwrap());
    let shared = Arc::new(AtomicBool::new(true));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn({
        let shared = shared.clone();
        let seen = seen.clone();
        async move {
            for attempt in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let shared = shared.clone();
                let seen = seen.clone();
                let accepted = tokio_tungstenite::accept_hdr_async(
                    socket,
                    move |request: &Request, response: Response| {
                        seen.lock().unwrap().push(
                            request
                                .headers()
                                .get("x-anarlog-usage-data")
                                .map(|value| value.to_str().unwrap().to_owned()),
                        );
                        if attempt == 0 {
                            shared.store(false, Ordering::SeqCst);
                            let mut busy = ErrorResponse::new(None);
                            *busy.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                            return Err(busy);
                        }
                        Ok(response)
                    },
                )
                .await;
                assert_eq!(accepted.is_ok(), attempt == 1);
            }
        }
    });

    let consent = shared.clone();
    let client = ListenClient::builder()
        .adapter::<TestAdapter>()
        .api_base(base)
        .connect_policy(anlg_ws_client::client::WebSocketConnectPolicy {
            connect_timeout: Duration::from_secs(1),
            max_attempts: 2,
            retry_delay: Duration::from_millis(10),
        })
        .request_headers(move |_| {
            if consent.load(Ordering::SeqCst) {
                return Some(Vec::new());
            }
            Some(vec![("x-anarlog-usage-data".into(), "off".into())])
        })
        .build_single()
        .await
        .unwrap();
    let (_output, _handle) = client
        .from_realtime_audio(futures_util::stream::pending())
        .await
        .unwrap();
    server.await.unwrap();

    assert_eq!(*seen.lock().unwrap(), [None, Some("off".to_string())]);
}

#[tokio::test]
async fn split_mistral_sockets_number_words_independently() {
    use futures_util::{SinkExt, StreamExt};
    use owhisper_interface::stream::StreamResponse;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(ws.next().await.unwrap().is_ok());
            sockets.push(ws);
        }
        for ws in &mut sockets {
            ws.send(r#"{"type":"transcription.text.delta","text":"one two"}"#.into())
                .await
                .unwrap();
        }
        futures_util::future::pending::<()>().await;
    });

    let client = ListenClient::builder()
        .adapter::<crate::MistralAdapter>()
        .api_base(base)
        .api_key("test-key")
        .build_dual()
        .await
        .unwrap();
    let (output, _handle) = client
        .from_realtime_audio(futures_util::stream::pending())
        .await
        .unwrap();
    let starts: Vec<f64> = tokio::time::timeout(
        Duration::from_secs(5),
        output
            .filter_map(|response| async move {
                match response.ok()? {
                    StreamResponse::TranscriptResponse { start, .. } => Some(start),
                    _ => None,
                }
            })
            .take(2)
            .collect(),
    )
    .await
    .unwrap();
    server.abort();

    assert_eq!(starts, vec![0.0, 0.0]);
}
