//! The welcome note's prerecorded demo meeting (shipping `welcome-note.constants.ts`): "Join &
//! record" opens it with autojoin, and when the video ends the page posts a per-recording token
//! from https://anarlog.so to a one-shot loopback address so Anarlog stops listening.

use std::time::Duration;

use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

pub const TRACKING_ID: &str = "anarlog-onboarding-demo-v1";
pub const URL: &str = "https://anarlog.so/onboarding-demo/";
const ORIGIN: &str = "https://anarlog.so";
const COMPLETE_PATH: &str = "/onboarding-demo/complete";
/// Longer than the demo video plus a slow page load; afterwards only Stop ends the recording.
const WAIT: Duration = Duration::from_secs(30 * 60);
const MAX_REQUEST_BYTES: usize = 8 * 1024;
const PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Anarlog</title><body style=\"font-family:system-ui,sans-serif;text-align:center;padding:48px\"><h1>Demo finished</h1><p>You can close this tab and go back to Anarlog.</p></body>";

/// A secret for one demo recording, which the page must post back.
pub fn token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The demo page's address with autojoin, the address it posts to when the video ends, and the
/// token it must post.
pub fn link(port: u16, token: &str) -> String {
    let mut url = url::Url::parse(URL).expect("valid demo URL");
    url.query_pairs_mut()
        .append_pair("autojoin", "1")
        .append_pair(
            "completion_url",
            &format!("http://127.0.0.1:{port}{COMPLETE_PATH}"),
        )
        .append_pair("completion_token", token);
    url.into()
}

pub async fn is_welcome(runtime: &RuntimeHandle, session: SessionId) -> Result<bool> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT id FROM sessions WHERE id=? AND deleted_at IS NULL AND CASE WHEN json_valid(event_json) THEN json_extract(event_json,'$.tracking_id') END=?".into(),
                    vec![json!(session.0), json!(TRACKING_ID)],
                )
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            Ok(!rows.is_empty())
        })?
        .receive()
        .await
}

/// Binds the completion address on 127.0.0.1 and hands its port to `bound`, then resolves
/// `true` once the demo page posts `token` from [`ORIGIN`], or `false` when `stop` is
/// cancelled (the recording ended) or after [`WAIT`]. Any other request is refused.
pub async fn wait_for_end(
    bound: futures::channel::oneshot::Sender<u16>,
    token: String,
    stop: CancellationToken,
) -> Result<bool> {
    wait_for_end_within(bound, token, stop, WAIT).await
}

async fn wait_for_end_within(
    bound: futures::channel::oneshot::Sender<u16>,
    token: String,
    stop: CancellationToken,
    wait: Duration,
) -> Result<bool> {
    let failed = |error: std::io::Error| ServiceError::Failed(error.to_string().into());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(failed)?;
    let port = listener.local_addr().map_err(failed)?.port();
    if bound.send(port).is_err() {
        return Ok(false);
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let (mut stream, _) = tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(false),
            _ = tokio::time::sleep_until(deadline) => return Ok(false),
            accepted = listener.accept() => accepted.map_err(failed)?,
        };
        let request = tokio::time::timeout(Duration::from_secs(5), read_request(&mut stream))
            .await
            .unwrap_or_default();
        let complete = is_completion(&request, &token);
        let response = if complete {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                PAGE.len()
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        };
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        if complete {
            return Ok(true);
        }
    }
}

/// The request's head and as much of its body as `Content-Length` names, within
/// [`MAX_REQUEST_BYTES`].
async fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    while request.len() < MAX_REQUEST_BYTES {
        let Ok(read) = stream.read(&mut chunk).await else {
            break;
        };
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
        if let Some(end) = head_end(&request)
            && request.len() >= end + content_length(&request[..end])
        {
            break;
        }
    }
    request
}

fn head_end(request: &[u8]) -> Option<usize> {
    request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
}

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0)
}

/// Only the page's form post: `POST` to the completion path from [`ORIGIN`] with this
/// recording's token.
fn is_completion(request: &[u8], token: &str) -> bool {
    let Some(end) = head_end(request) else {
        return false;
    };
    let head = String::from_utf8_lossy(&request[..end]);
    let mut lines = head.lines();
    if lines.next() != Some(format!("POST {COMPLETE_PATH} HTTP/1.1").as_str()) {
        return false;
    }
    let from_page = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("origin") && value.trim() == ORIGIN
        })
    });
    let body = &request[end..request.len().min(end + content_length(&request[..end]))];
    from_page
        && url::form_urlencoded::parse(body)
            .any(|(name, value)| name == "token" && same(value.as_bytes(), token.as_bytes()))
}

fn same(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |difference, (left, right)| difference | (left ^ right))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn send(port: u16, request: String) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    fn post(origin: &str, token: &str) -> String {
        let body = format!("token={token}");
        format!(
            "POST {COMPLETE_PATH} HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: {origin}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn only_the_demo_pages_post_with_this_recordings_token_stops_it() {
        runtime().block_on(async {
            let token = token();
            let (bound, port) = futures::channel::oneshot::channel();
            let waiting = tokio::spawn(wait_for_end_within(
                bound,
                token.clone(),
                CancellationToken::new(),
                Duration::from_secs(10),
            ));
            let port = port.await.unwrap();
            let link = url::Url::parse(&link(port, &token)).unwrap();
            let query = |key: &str| {
                link.query_pairs()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.into_owned())
            };
            assert_eq!(query("autojoin").as_deref(), Some("1"));
            assert_eq!(query("completion_token"), Some(token.clone()));
            let completion = url::Url::parse(&query("completion_url").unwrap()).unwrap();
            assert_eq!(completion.host_str(), Some("127.0.0.1"));
            assert_eq!(completion.path(), COMPLETE_PATH);

            for refused in [
                format!("GET {COMPLETE_PATH} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"),
                post("https://evil.example", &token),
                post(ORIGIN, &super::token()),
                post(ORIGIN, ""),
            ] {
                assert!(send(port, refused).await.starts_with("HTTP/1.1 404"));
            }
            assert!(!waiting.is_finished());
            assert!(
                send(port, post(ORIGIN, &token))
                    .await
                    .starts_with("HTTP/1.1 200")
            );
            assert!(waiting.await.unwrap().unwrap());
        });
    }

    #[test]
    fn the_demo_address_closes_when_the_recording_stops() {
        runtime().block_on(async {
            let stop = CancellationToken::new();
            let (bound, port) = futures::channel::oneshot::channel();
            let waiting = tokio::spawn(wait_for_end_within(
                bound,
                token(),
                stop.clone(),
                Duration::from_secs(10),
            ));
            let port = port.await.unwrap();
            stop.cancel();
            assert!(!waiting.await.unwrap().unwrap());
            assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
        });
    }
}
