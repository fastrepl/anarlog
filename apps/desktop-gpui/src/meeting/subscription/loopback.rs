use std::time::Duration;

use desktop_runtime::{CancellationToken, Result, ServiceError};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

use super::super::model::failure;

pub const CHATGPT_CALLBACK_PORT: u16 = 1455;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 16;
const MAX_CODE_BYTES: usize = 8 * 1024;

pub struct LoopbackServer {
    listeners: Vec<TcpListener>,
    port: u16,
}

impl LoopbackServer {
    pub async fn bind(port: u16) -> std::io::Result<Self> {
        let ipv4 = TcpListener::bind(("127.0.0.1", port)).await?;
        let actual_port = ipv4.local_addr()?.port();
        let mut listeners = vec![ipv4];
        if let Ok(ipv6) = TcpListener::bind(("::1", actual_port)).await {
            listeners.push(ipv6);
        }
        Ok(Self {
            listeners,
            port: actual_port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub async fn wait_for_code(
        self,
        expected_state: String,
        cancel: CancellationToken,
    ) -> Result<String> {
        self.wait_for_code_with_timeout(expected_state, cancel, CALLBACK_TIMEOUT)
            .await
    }

    pub(crate) async fn wait_for_code_with_timeout(
        self,
        expected_state: String,
        cancel: CancellationToken,
        timeout: Duration,
    ) -> Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut connections: JoinSet<Option<std::result::Result<String, String>>> = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(failure("Sign-in timed out. Try connecting again."));
                }
                Some(joined) = connections.join_next(), if !connections.is_empty() => {
                    if let Ok(Some(outcome)) = joined {
                        return outcome.map_err(failure);
                    }
                }
                accepted = accept_any(&self.listeners), if connections.len() < MAX_CONCURRENT_CONNECTIONS => {
                    match accepted {
                        Ok(stream) => {
                            let expected = expected_state.clone();
                            connections.spawn(async move {
                                handle_connection(stream, &expected).await
                            });
                        }
                        Err(error) => {
                            return Err(failure(format!(
                                "Sign-in callback listener failed: {error}"
                            )));
                        }
                    }
                }
            }
        }
    }
}

async fn accept_any(listeners: &[TcpListener]) -> std::io::Result<TcpStream> {
    if listeners.len() == 1 {
        return listeners[0].accept().await.map(|(stream, _)| stream);
    }
    let accepts = listeners
        .iter()
        .map(|listener| Box::pin(listener.accept()))
        .collect::<Vec<_>>();
    let (result, _, _) = futures::future::select_all(accepts).await;
    result.map(|(stream, _)| stream)
}

async fn handle_connection(
    mut stream: TcpStream,
    expected_state: &str,
) -> Option<std::result::Result<String, String>> {
    let request = read_request_head(&mut stream).await?;
    let mut parts = request.lines().next()?.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;

    if method != "GET" {
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method Not Allowed",
        )
        .await;
        return None;
    }

    let Ok(url) = url::Url::parse(&format!("http://localhost{target}")) else {
        write_html(
            &mut stream,
            "400 Bad Request",
            "Something went wrong",
            "Invalid sign-in callback. Close this tab and try again in Anarlog.",
        )
        .await;
        return None;
    };

    if url.path() != "/auth/callback" {
        write_response(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Not Found",
        )
        .await;
        return None;
    }

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut client_id: Option<String> = None;
    let mut error: Option<String> = None;
    let mut error_description: Option<String> = None;

    for (key, value) in url.query_pairs() {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        match key.as_ref() {
            "code" if code.is_none() => code = Some(trimmed.to_owned()),
            "state" if state.is_none() => state = Some(trimmed.to_owned()),
            "client_id" if client_id.is_none() => client_id = Some(trimmed.to_owned()),
            "error" if error.is_none() => error = Some(trimmed.to_owned()),
            "error_description" if error_description.is_none() => {
                error_description = Some(trimmed.to_owned())
            }
            _ => {}
        }
    }

    if state.as_deref() != Some(expected_state) {
        write_html(
            &mut stream,
            "400 Bad Request",
            "Sign-in expired",
            "This sign-in link expired or does not match the active request. Close this tab and try connecting again in Anarlog.",
        )
        .await;
        return None;
    }

    if let Some(error_code) = error {
        let detail = sanitize_message(error_description.as_deref().unwrap_or(&error_code));
        write_html(
            &mut stream,
            "400 Bad Request",
            "Sign-in cancelled",
            &format!("{detail}. Close this tab and return to Anarlog."),
        )
        .await;
        return Some(Err(detail));
    }

    if let Some(code) = code
        && code.len() <= MAX_CODE_BYTES
        && !code.contains(['\r', '\n'])
    {
        write_html(
            &mut stream,
            "200 OK",
            "Connected successfully",
            "You can close this tab and return to Anarlog.",
        )
        .await;
        let mut callback = url::form_urlencoded::Serializer::new(String::new());
        callback.append_pair("code", &code);
        callback.append_pair("state", expected_state);
        if let Some(client_id) = client_id {
            callback.append_pair("client_id", &client_id);
        }
        return Some(Ok(format!(
            "http://127.0.0.1/auth/callback?{}",
            callback.finish()
        )));
    }

    write_html(
        &mut stream,
        "400 Bad Request",
        "Something went wrong",
        "Missing authorization code. Close this tab and try connecting again in Anarlog.",
    )
    .await;
    None
}

async fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    let result = tokio::time::timeout(CONNECTION_READ_TIMEOUT, async {
        loop {
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            data.extend_from_slice(&chunk[..count]);
            if data.windows(4).any(|window| window == b"\r\n\r\n") {
                return std::str::from_utf8(&data).ok().map(str::to_owned);
            }
            if data.len() >= MAX_REQUEST_BYTES {
                return None;
            }
        }
    })
    .await;
    result.ok().flatten()
}

fn sanitize_message(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .take(240)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Sign-in was declined or failed.".into()
    } else {
        trimmed.to_owned()
    }
}

fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

async fn write_html(stream: &mut TcpStream, status: &str, title: &str, description: &str) {
    let title = html_escape(title);
    let description = html_escape(description);
    let body = format!(
        "<!DOCTYPE html>\
<html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>Anarlog</title>\
<style>\
body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:24px;\
font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;background:#fafaf9;color:#1c1917;}}\
.card{{max-width:420px;width:100%;text-align:center;}}\
h1{{margin:0 0 12px;font-size:24px;font-weight:600;letter-spacing:-0.01em;}}\
p{{margin:0;font-size:14px;line-height:1.5;color:#57534e;}}\
@media(prefers-color-scheme:dark){{body{{background:#141413;color:#f5f5f4;}}p{{color:#a8a29e;}}}}\
</style></head>\
<body><div class=\"card\"><h1>{title}</h1><p>{description}</p></div></body></html>"
    );
    write_response(stream, status, "text/html; charset=utf-8", &body).await;
}

async fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
Content-Type: {content_type}\r\n\
Content-Length: {}\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\
\r\n\
{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_server_ignores_wrong_state_and_other_paths_then_returns_code() {
        let server = LoopbackServer::bind(0).await.unwrap();
        let port = server.port();
        let cancel = CancellationToken::new();
        let wait = tokio::spawn(server.wait_for_code("expected-state".into(), cancel));

        let client = reqwest::Client::new();
        let not_found = client
            .get(format!("http://127.0.0.1:{port}/favicon.ico"))
            .send()
            .await
            .unwrap();
        assert_eq!(not_found.status(), reqwest::StatusCode::NOT_FOUND);

        let mismatched = client
            .get(format!(
                "http://127.0.0.1:{port}/auth/callback?code=stale&state=other-state"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(mismatched.status(), reqwest::StatusCode::BAD_REQUEST);

        let accepted = client
            .get(format!(
                "http://127.0.0.1:{port}/auth/callback?code=real-code&state=expected-state"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), reqwest::StatusCode::OK);
        let html = accepted.text().await.unwrap();
        assert!(html.contains("Connected successfully"));

        assert_eq!(
            wait.await.unwrap().unwrap(),
            "http://127.0.0.1/auth/callback?code=real-code&state=expected-state"
        );
    }

    #[tokio::test]
    async fn loopback_server_cancels_cleanly_and_releases_port() {
        let server = LoopbackServer::bind(0).await.unwrap();
        let port = server.port();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let wait = tokio::spawn(server.wait_for_code("state-1".into(), cancel));

        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();

        assert!(matches!(wait.await.unwrap(), Err(ServiceError::Cancelled)));
        let rebound = LoopbackServer::bind(port).await;
        assert!(rebound.is_ok(), "cancelled listener must free its port");
    }
}
