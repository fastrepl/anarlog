mod common;

use common::{
    TestIO, collect_messages, echo_server, message_stream, start_test_client, test_client,
};
use hyper_util::client::proxy::matcher::Matcher;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::ClientRequestBuilder;
use ws_client::client::{WebSocketClient, WebSocketConnectPolicy};

async fn connect_proxy(
    status_line: &'static str,
    upstream: SocketAddr,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_for_task = requests.clone();

    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let requests = requests_for_task.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(client.read_u8().await.unwrap());
                }
                requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(head).unwrap());
                client
                    .write_all(format!("HTTP/1.1 {status_line}\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                if status_line.starts_with('2') {
                    let mut upstream = TcpStream::connect(upstream).await.unwrap();
                    let _ = copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });

    (addr, requests)
}

fn remote_client(url: &str, proxy: Matcher, max_attempts: usize) -> WebSocketClient {
    WebSocketClient::new(ClientRequestBuilder::new(url.parse().unwrap()))
        .with_proxy(proxy)
        .with_connect_policy(WebSocketConnectPolicy {
            connect_timeout: Duration::from_secs(1),
            max_attempts,
            retry_delay: Duration::from_millis(10),
        })
}

#[tokio::test]
async fn live_socket_tunnels_through_the_configured_proxy_with_its_credentials() {
    let speech = echo_server().await;
    let (proxy, requests) = connect_proxy("200 Connection Established", speech).await;
    let client = remote_client(
        "ws://stt.example.test/listen",
        Matcher::builder()
            .http(format!("http://user:secret@{proxy}"))
            .build(),
        1,
    );

    let (output, _handle) = start_test_client(client, message_stream("through the proxy"))
        .await
        .unwrap();
    let received = collect_messages::<TestIO>(output, 1).await;

    assert_eq!(received[0].text, "through the proxy");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("CONNECT stt.example.test:80 HTTP/1.1\r\n"));
    assert!(requests[0].contains("\r\nProxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
}

#[tokio::test]
async fn secure_socket_uses_the_https_proxy_and_port_443() {
    let speech = echo_server().await;
    let (proxy, requests) = connect_proxy("200 Connection Established", speech).await;
    let client = remote_client(
        "wss://stt.example.test/listen",
        Matcher::builder().https(format!("http://{proxy}")).build(),
        1,
    );

    let result = start_test_client(client, message_stream("tls")).await;

    assert!(
        result.is_err(),
        "the plain test server cannot finish a TLS handshake"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("CONNECT stt.example.test:443 HTTP/1.1\r\n"));
}

#[tokio::test]
async fn local_speech_server_connects_directly_despite_a_proxy() {
    let speech = echo_server().await;
    let (proxy, requests) = connect_proxy("200 Connection Established", speech).await;
    let client =
        test_client(speech).with_proxy(Matcher::builder().all(format!("http://{proxy}")).build());

    let (output, _handle) = start_test_client(client, message_stream("direct"))
        .await
        .unwrap();
    let received = collect_messages::<TestIO>(output, 1).await;

    assert_eq!(received[0].text, "direct");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refused_connect_fails_fast_without_reporting_an_stt_auth_error() {
    for status_line in ["407 Proxy Authentication Required", "403 Forbidden"] {
        let (proxy, requests) = connect_proxy(status_line, "127.0.0.1:9".parse().unwrap()).await;
        let client = remote_client(
            "ws://stt.example.test/listen",
            Matcher::builder().http(format!("http://{proxy}")).build(),
            3,
        );

        let Err(error) = start_test_client(client, message_stream("refused")).await else {
            panic!("{status_line} from the proxy should fail the connection");
        };

        assert!(
            matches!(
                error,
                ws_client::Error::ConnectFailed {
                    attempt: 1,
                    is_auth: false,
                    retryable: false,
                    ..
                }
            ),
            "{status_line}: {error:?}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1, "{status_line}");
    }
}

#[tokio::test]
async fn proxy_gateway_error_is_retried() {
    let (proxy, requests) = connect_proxy("502 Bad Gateway", "127.0.0.1:9".parse().unwrap()).await;
    let client = remote_client(
        "ws://stt.example.test/listen",
        Matcher::builder().http(format!("http://{proxy}")).build(),
        3,
    );

    let Err(error) = start_test_client(client, message_stream("retry")).await else {
        panic!("502 from the proxy should fail the connection");
    };

    assert!(
        matches!(
            error,
            ws_client::Error::ConnectRetriesExhausted { attempts: 3, .. }
        ),
        "{error:?}"
    );
    assert_eq!(requests.lock().unwrap().len(), 3);
}
