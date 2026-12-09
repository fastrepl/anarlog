//! A local model server while a system proxy is configured. Its own binary, so the proxy can
//! be set before any thread reads the environment.

use std::time::Duration;

use desktop_gpui::meeting::ai::{Message, Part, ProviderAdapter, ProviderEvent, Request, Role};
use desktop_gpui::meeting::config::Connection;
use desktop_gpui::meeting::provider::HttpProvider;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[test]
fn local_model_requests_skip_a_system_proxy_that_cannot_reach_this_machine() {
    // SAFETY: this is the binary's only test and runs before anything reads the variables.
    unsafe {
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9");
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"ready\"}}]}\n\ndata: [DONE]\n\n",
                )
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        });

        let provider = HttpProvider::new(Connection {
            provider: "ollama".into(),
            model: "llama3.2".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            ..Default::default()
        })
        .unwrap();
        let request = Request {
            session: desktop_runtime::SessionId("s1".into()),
            messages: vec![Message {
                id: "m1".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Reply with: ready".into(),
                }],
            }],
            tools_allowed: false,
            structured: None,
            cancellation: CancellationToken::new(),
        };
        let mut stream = tokio::time::timeout(Duration::from_secs(10), provider.stream(request))
            .await
            .expect("the request should not wait on the unreachable proxy")
            .unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(chunk) = event.unwrap() {
                text.push_str(&chunk);
            }
        }
        assert_eq!(text, "ready");
    });
}
