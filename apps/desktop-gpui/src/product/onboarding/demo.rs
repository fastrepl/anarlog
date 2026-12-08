//! The welcome note's prerecorded demo meeting (shipping `welcome-note.constants.ts`): "Join &
//! record" opens it with autojoin, and the page reports the video's end to a one-shot loopback
//! address so Anarlog stops listening.

use std::time::Duration;

use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub const TRACKING_ID: &str = "anarlog-onboarding-demo-v1";
pub const URL: &str = "https://anarlog.so/onboarding-demo/";
const COMPLETE_PATH: &str = "/onboarding-demo/complete";
/// Longer than the demo video plus a slow page load; afterwards only Stop ends the recording.
const WAIT: Duration = Duration::from_secs(30 * 60);
const MAX_REQUEST_BYTES: usize = 8 * 1024;
const PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Anarlog</title><body style=\"font-family:system-ui,sans-serif;text-align:center;padding:48px\"><h1>Demo finished</h1><p>You can close this tab and go back to Anarlog.</p></body>";

/// The demo page's address with autojoin and the address it calls when the video ends.
pub fn link(port: u16) -> String {
    let mut url = url::Url::parse(URL).expect("valid demo URL");
    url.query_pairs_mut()
        .append_pair("autojoin", "1")
        .append_pair(
            "completion_url",
            &format!("http://127.0.0.1:{port}{COMPLETE_PATH}"),
        );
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

/// Binds the completion address and hands its port to `bound`, then resolves `true` once the
/// demo page calls it, or `false` after [`WAIT`] or on `cancel`.
pub async fn wait_for_end(
    bound: futures::channel::oneshot::Sender<u16>,
    cancel: CancellationToken,
) -> Result<bool> {
    wait_for_end_within(bound, cancel, WAIT).await
}

async fn wait_for_end_within(
    bound: futures::channel::oneshot::Sender<u16>,
    cancel: CancellationToken,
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
            _ = cancel.cancelled() => return Ok(false),
            _ = tokio::time::sleep_until(deadline) => return Ok(false),
            accepted = listener.accept() => accepted.map_err(failed)?,
        };
        let mut request = vec![0; MAX_REQUEST_BYTES];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut request))
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or_default();
        let head = String::from_utf8_lossy(&request[..read]);
        let complete = head
            .lines()
            .next()
            .is_some_and(|line| line.starts_with(&format!("GET {COMPLETE_PATH} ")));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_page_reaches_the_app_when_its_video_ends() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (bound, port) = futures::channel::oneshot::channel();
            let waiting = tokio::spawn(wait_for_end_within(
                bound,
                CancellationToken::new(),
                Duration::from_secs(10),
            ));
            let port = port.await.unwrap();
            let link = url::Url::parse(&link(port)).unwrap();
            let completion = link
                .query_pairs()
                .find(|(key, _)| key == "completion_url")
                .map(|(_, value)| url::Url::parse(&value).unwrap())
                .unwrap();
            assert!(
                link.query_pairs()
                    .any(|(key, value)| key == "autojoin" && value == "1")
            );

            let get = |path: String| async move {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                stream
                    .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                response
            };
            assert!(get("/favicon.ico".into()).await.starts_with("HTTP/1.1 404"));
            assert!(!waiting.is_finished());
            assert!(
                get(completion.path().into())
                    .await
                    .starts_with("HTTP/1.1 200")
            );
            assert!(waiting.await.unwrap().unwrap());
        });
    }
}
