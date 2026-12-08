use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use backon::{ConstantBuilder, Retryable};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use tokio_tungstenite::{client_async_tls, connect_async, tungstenite::client::IntoClientRequest};

pub type WebSocketRetryCallback = Arc<dyn Fn(WebSocketRetryEvent) + Send + Sync>;
pub(crate) type RequestHeaders = Arc<dyn Fn(&Uri) -> Vec<(String, String)> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct WebSocketConnectPolicy {
    pub connect_timeout: std::time::Duration,
    pub max_attempts: usize,
    pub retry_delay: std::time::Duration,
}

impl Default for WebSocketConnectPolicy {
    fn default() -> Self {
        Self {
            connect_timeout: std::time::Duration::from_secs(5),
            max_attempts: 3,
            retry_delay: std::time::Duration::from_millis(750),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebSocketRetryEvent {
    pub attempt: usize,
    pub max_attempts: usize,
    pub error: String,
}

pub(crate) async fn connect_with_retry(
    request: tokio_tungstenite::tungstenite::ClientRequestBuilder,
    policy: &WebSocketConnectPolicy,
    proxy: &Matcher,
    on_retry: Option<&WebSocketRetryCallback>,
    request_headers: Option<&RequestHeaders>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    crate::Error,
> {
    let max_attempts = policy.max_attempts.max(1);
    if max_attempts == 1 {
        return try_connect(
            request,
            request_headers,
            proxy,
            policy.connect_timeout,
            1,
            max_attempts,
        )
        .await;
    }

    let attempts_made = Arc::new(AtomicUsize::new(0));
    let attempts_ref = attempts_made.clone();

    let result = (|| {
        let request = request.clone();
        let attempts_ref = attempts_ref.clone();
        async move {
            let attempt = attempts_ref.fetch_add(1, Ordering::SeqCst) + 1;
            try_connect(
                request,
                request_headers,
                proxy,
                policy.connect_timeout,
                attempt,
                max_attempts,
            )
            .await
        }
    })
    .retry(
        ConstantBuilder::default()
            .with_delay(policy.retry_delay)
            .with_max_times(max_attempts - 1),
    )
    .when(|e: &crate::Error| e.is_retryable_connect_error())
    .adjust(|e: &crate::Error, dur| {
        if let crate::Error::ConnectFailed {
            retry_after_secs: Some(secs),
            ..
        } = e
        {
            // Retry-After may replace a scheduled delay, but never adds an attempt past the limit.
            dur.map(|_| std::time::Duration::from_secs(*secs))
        } else {
            dur
        }
    })
    .notify(|e: &crate::Error, dur| {
        let attempt = attempts_ref.load(Ordering::SeqCst);
        tracing::warn!(
            attempt,
            max_attempts,
            delay_ms = dur.as_millis() as u64,
            "ws_connect_retry: {:?}",
            e
        );
        if let Some(callback) = on_retry {
            callback(WebSocketRetryEvent {
                attempt: attempt + 1,
                max_attempts,
                error: e.to_string(),
            });
        }
    })
    .await;

    match result {
        Ok(stream) => Ok(stream),
        Err(error @ crate::Error::ConnectRetriesExhausted { .. }) => Err(error),
        Err(error) if !error.is_retryable_connect_error() => Err(error),
        Err(error) => {
            let attempts = attempts_made.load(Ordering::SeqCst);
            let retry_after_secs = error.retry_after_secs();
            Err(crate::Error::connect_retries_exhausted(
                attempts,
                error.to_string(),
                error.status_code(),
                retry_after_secs,
            ))
        }
    }
}

async fn try_connect(
    req: tokio_tungstenite::tungstenite::ClientRequestBuilder,
    request_headers: Option<&RequestHeaders>,
    proxy: &Matcher,
    timeout: std::time::Duration,
    attempt: usize,
    max_attempts: usize,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    crate::Error,
> {
    let mut req = req
        .into_client_request()
        .map_err(|error| crate::Error::invalid_request(error.to_string()))?;
    for (name, value) in request_headers.map_or_else(Vec::new, |headers| headers(req.uri())) {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            req.headers_mut().insert(name, value);
        }
    }

    // AWS WAF and similar firewalls reject WebSocket upgrades without a User-Agent.
    if !req.headers().contains_key("user-agent") {
        req.headers_mut().insert(
            "user-agent",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static("ws-client/0.1.0"),
        );
    }

    let redacted_request = format!("{:?}", RedactedRequest(&req));
    let tunnel = tunnel_proxy(proxy, req.uri());

    tracing::info!(
        attempt,
        max_attempts,
        request = %redacted_request,
        proxy = ?tunnel,
        "connect_async"
    );

    let failed = |error| crate::Error::connect_failed(attempt, max_attempts, &error);
    let connect = async {
        let Some(proxy) = &tunnel else {
            return connect_async(req).await.map_err(failed);
        };
        let (stream, status, retry_after_secs) = open_tunnel(proxy, req.uri())
            .await
            .map_err(|error| failed(error.into()))?;
        if !(200..300).contains(&status) {
            return Err(crate::Error::proxy_refused(
                attempt,
                max_attempts,
                status,
                retry_after_secs,
            ));
        }
        client_async_tls(req, stream).await.map_err(failed)
    };

    let (ws_stream, _) = match tokio::time::timeout(timeout, connect).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            tracing::warn!(
                attempt,
                max_attempts,
                request = %redacted_request,
                error = %error,
                "connect_async_failed"
            );
            return Err(error);
        }
        Err(_) => return Err(crate::Error::connect_timeout(attempt, max_attempts)),
    };

    Ok(ws_stream)
}

fn tunnel_proxy(proxy: &Matcher, uri: &Uri) -> Option<Intercept> {
    // Plain ws endpoints are self-hosted intranet servers, which proxies won't CONNECT to.
    if uri.scheme_str() != Some("wss") {
        return None;
    }
    let host = uri.host()?;
    // Local and LAN speech servers stay direct, since a corporate proxy usually can't reach them.
    let is_local = host.eq_ignore_ascii_case("localhost")
        || host
            .rsplit_once('.')
            .is_some_and(|(_, tld)| tld.eq_ignore_ascii_case("local"))
        || match host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
        {
            Ok(std::net::IpAddr::V4(ip)) => {
                ip.is_loopback() || ip.is_private() || ip.is_link_local()
            }
            Ok(std::net::IpAddr::V6(ip)) => {
                ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
            }
            Err(_) => false,
        };
    if is_local {
        return None;
    }

    let lookup = Uri::builder()
        .scheme("https")
        .authority(uri.authority()?.as_str())
        .path_and_query("/")
        .build()
        .ok()?;
    // Only plain HTTP proxies can tunnel here; SOCKS and TLS proxies fall back to a direct connection.
    proxy
        .intercept(&lookup)
        .filter(|intercept| intercept.uri().scheme_str() == Some("http"))
}

async fn open_tunnel(
    proxy: &Intercept,
    uri: &Uri,
) -> std::io::Result<(TcpStream, u16, Option<u64>)> {
    let proxy_host = proxy.uri().host().unwrap_or_default();
    let mut stream = TcpStream::connect((
        proxy_host.trim_start_matches('[').trim_end_matches(']'),
        proxy.uri().port_u16().unwrap_or(80),
    ))
    .await?;

    let host = uri.host().unwrap_or_default();
    let port = uri.port_u16().unwrap_or(443);
    let mut request =
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n").into_bytes();
    if let Some(auth) = proxy.basic_auth() {
        request.extend_from_slice(b"Proxy-Authorization: ");
        request.extend_from_slice(auth.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    stream.write_all(&request).await?;

    // Read byte by byte so no bytes of the tunnelled stream are consumed with the response.
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= 8192 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "proxy response headers too long",
            ));
        }
        response.push(stream.read_u8().await?);
    }
    let response = String::from_utf8_lossy(&response);
    let mut lines = response.split("\r\n");
    let status = lines
        .next()
        .and_then(|status_line| status_line.split(' ').nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid proxy CONNECT response",
            )
        })?;
    let retry_after_secs = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case("retry-after") {
            return None;
        }
        value.trim().parse::<u64>().ok()
    });

    Ok((stream, status, retry_after_secs))
}

struct RedactedRequest<'a>(&'a tokio_tungstenite::tungstenite::handshake::client::Request);

impl fmt::Debug for RedactedRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedRequest")
            .field("uri", &redact_uri(self.0.uri()))
            .field("headers", &RedactedHeaders(self.0.headers()))
            .finish()
    }
}

fn redact_uri(uri: &tokio_tungstenite::tungstenite::http::Uri) -> String {
    let raw = uri.to_string();
    let Ok(mut url) = url::Url::parse(&raw) else {
        return "<redacted-uri>".to_string();
    };
    let has_userinfo = !url.username().is_empty() || url.password().is_some();
    if has_userinfo {
        let _ = url.set_username("<redacted>");
        let _ = url.set_password(Some("<redacted>"));
    }
    let has_query = url.query().is_some();
    let pairs = url
        .query_pairs()
        .map(|(key, _)| (key.into_owned(), "<redacted>"))
        .collect::<Vec<_>>();

    if !has_userinfo && !has_query {
        return raw;
    }
    if has_query {
        url.query_pairs_mut().clear().extend_pairs(&pairs);
    }
    url.to_string()
}

struct RedactedHeaders<'a>(&'a HeaderMap<HeaderValue>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut entries = self
            .0
            .iter()
            .map(|(name, value)| {
                let key = name.as_str().to_ascii_lowercase();
                let value = if is_safe_header(&key) {
                    value.to_str().unwrap_or("<non-utf8>").to_string()
                } else {
                    redact_header_value(&key, value)
                };
                (key, value)
            })
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        f.debug_list()
            .entries(
                entries
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            )
            .finish()
    }
}

fn is_safe_header(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-encoding"
            | "cache-control"
            | "connection"
            | "host"
            | "pragma"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "upgrade"
            | "user-agent"
    )
}

fn redact_header_value(name: &str, value: &HeaderValue) -> String {
    let raw = value.to_str().unwrap_or("<non-utf8>");
    if name == "authorization" || name == "proxy-authorization" {
        let mut parts = raw.splitn(2, ' ');
        let scheme = parts.next().unwrap_or_default();
        if parts.next().is_some() && !scheme.is_empty() {
            return format!("{scheme} <redacted>");
        }
    }
    "<redacted>".to_string()
}

#[cfg(test)]
mod tests {
    use tokio_tungstenite::tungstenite::{
        client::IntoClientRequest,
        http::{HeaderMap, HeaderValue},
    };

    use super::{RedactedHeaders, RedactedRequest, open_tunnel, redact_header_value, tunnel_proxy};
    use futures_util::{SinkExt, StreamExt};
    use hyper_util::client::proxy::matcher::Matcher;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::{Message, http::Uri};

    #[test]
    fn redacted_headers_redacts_sensitive_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Token secret-key"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("secret-api-key"));
        headers.insert(
            "x-goog-api-key",
            HeaderValue::from_static("secret-google-key"),
        );
        headers.insert(
            "ocp-apim-subscription-key",
            HeaderValue::from_static("secret-azure-key"),
        );
        headers.insert("api-key", HeaderValue::from_static("secret-generic-key"));
        headers.insert("cookie", HeaderValue::from_static("session=secret-cookie"));
        headers.insert(
            "x-custom-token",
            HeaderValue::from_static("secret-custom-token"),
        );
        headers.insert("user-agent", HeaderValue::from_static("ws-client/0.1.0"));

        let redacted = format!("{:?}", RedactedHeaders(&headers));

        assert!(redacted.contains("(\"authorization\", \"Token <redacted>\")"));
        assert!(redacted.contains("(\"x-api-key\", \"<redacted>\")"));
        assert!(redacted.contains("(\"x-goog-api-key\", \"<redacted>\")"));
        assert!(redacted.contains("(\"ocp-apim-subscription-key\", \"<redacted>\")"));
        assert!(redacted.contains("(\"api-key\", \"<redacted>\")"));
        assert!(redacted.contains("(\"cookie\", \"<redacted>\")"));
        assert!(redacted.contains("(\"x-custom-token\", \"<redacted>\")"));
        assert!(redacted.contains("(\"user-agent\", \"ws-client/0.1.0\")"));
        assert!(!redacted.contains("secret-google-key"));
        assert!(!redacted.contains("secret-azure-key"));
        assert!(!redacted.contains("secret-generic-key"));
        assert!(!redacted.contains("secret-cookie"));
        assert!(!redacted.contains("secret-custom-token"));
    }

    #[test]
    fn redacted_request_hides_query_and_header_credentials() {
        let mut request = "wss://username-secret:secret-password@example.com/live?key=secret-query-key&provider=google_generative_ai&access_token=secret-access-token&apikey=secret-alias-key"
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "x-goog-api-key",
            HeaderValue::from_static("secret-header-key"),
        );

        let redacted = format!("{:?}", RedactedRequest(&request));

        assert!(redacted.contains("example.com/live?"));
        assert!(redacted.contains("key=%3Credacted%3E"));
        assert!(redacted.contains("provider=%3Credacted%3E"));
        assert!(redacted.contains("access_token=%3Credacted%3E"));
        assert!(redacted.contains("apikey=%3Credacted%3E"));
        assert!(redacted.contains("(\"x-goog-api-key\", \"<redacted>\")"));
        assert!(!redacted.contains("username-secret"));
        assert!(!redacted.contains("secret-password"));
        assert!(!redacted.contains("secret-query-key"));
        assert!(!redacted.contains("secret-access-token"));
        assert!(!redacted.contains("secret-alias-key"));
        assert!(!redacted.contains("secret-header-key"));
    }

    #[test]
    fn tunnel_proxy_skips_plain_ws_no_proxy_local_hosts_and_proxies_it_cannot_speak() {
        let http = Matcher::builder()
            .all("http://proxy.corp:3128")
            .no("internal.corp")
            .build();
        let socks = Matcher::builder().all("socks5://proxy.corp:1080").build();
        let tls = Matcher::builder().all("https://proxy.corp:443").build();

        for (matcher, url, expected) in [
            (
                &http,
                "wss://stt.example.test/listen",
                Some("http://proxy.corp:3128/"),
            ),
            (&http, "ws://stt.example.test/listen", None),
            (&http, "wss://stt.internal.corp/listen", None),
            (
                &http,
                "wss://203.0.113.10/v1",
                Some("http://proxy.corp:3128/"),
            ),
            (&http, "wss://localhost:50060/v1", None),
            (&http, "wss://LOCALHOST:50060/v1", None),
            (&http, "wss://[::1]:8080/", None),
            (&http, "wss://192.168.1.2:8443/v1", None),
            (&http, "wss://169.254.10.1/v1", None),
            (&http, "wss://[fd00::1]:8443/v1", None),
            (&http, "wss://[fe80::1]/v1", None),
            (&http, "wss://stt.local/v1", None),
            (&socks, "wss://stt.example.test/listen", None),
            (&tls, "wss://stt.example.test/listen", None),
        ] {
            let uri = url.parse::<Uri>().unwrap();
            assert_eq!(
                tunnel_proxy(matcher, &uri).map(|proxy| proxy.uri().to_string()),
                expected.map(String::from),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn open_tunnel_hands_over_a_clean_stream_after_the_proxy_answers() {
        let speech = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let speech_addr = speech.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = speech.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if message.is_text() {
                    socket.send(message).await.unwrap();
                }
            }
        });

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = proxy.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.unwrap());
            }
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut upstream = TcpStream::connect(speech_addr).await.unwrap();
            let _ = copy_bidirectional(&mut client, &mut upstream).await;
        });

        let proxy = Matcher::builder()
            .https(format!("http://{proxy_addr}"))
            .build()
            .intercept(&Uri::from_static("https://stt.example.test/"))
            .unwrap();
        let uri = format!("wss://{speech_addr}/listen")
            .parse::<Uri>()
            .unwrap();
        let (stream, status, _) = open_tunnel(&proxy, &uri).await.unwrap();
        let (mut socket, _) =
            tokio_tungstenite::client_async(format!("ws://{speech_addr}/listen"), stream)
                .await
                .unwrap();
        socket
            .send(Message::text("through the tunnel"))
            .await
            .unwrap();

        assert_eq!(status, 200);
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::text("through the tunnel")
        );
    }

    #[test]
    fn redact_authorization_preserves_scheme() {
        let value = HeaderValue::from_static("Bearer abc123");
        assert_eq!(
            redact_header_value("authorization", &value),
            "Bearer <redacted>"
        );
    }
}
