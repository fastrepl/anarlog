use std::sync::Arc;

use anlg_http::ANARLOG_USER_AGENT;
use futures_util::future::BoxFuture;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware, Next};
use reqwest_tracing::TracingMiddleware;

pub(crate) type RequestHeaders =
    Arc<dyn Fn(&url::Url) -> Option<Vec<(String, String)>> + Send + Sync>;

fn is_loopback(url: &url::Url) -> bool {
    url.host_str().is_some_and(|host| {
        anlg_http::is_loopback_host(host) && anlg_http::permits(host, url.port_or_known_default())
    })
}

fn local_only(
    builder: reqwest::ClientBuilder,
    policy: reqwest::redirect::Policy,
) -> reqwest::ClientBuilder {
    builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if is_loopback(attempt.url()) {
                policy.redirect(attempt)
            } else {
                attempt.stop()
            }
        }))
}

pub(crate) fn build_reqwest_client(destination: &str) -> reqwest::Client {
    let builder = anlg_http::client_builder_for(destination).user_agent(ANARLOG_USER_AGENT);
    if url::Url::parse(destination).is_ok_and(|url| is_loopback(&url)) {
        local_only(builder, reqwest::redirect::Policy::default())
    } else {
        builder
    }
    .build()
    .expect("valid Anarlog user agent")
}

pub(crate) fn create_client_without_redirects(destination: &str) -> ClientWithMiddleware {
    let builder = anlg_http::client_builder_for(destination)
        .user_agent(ANARLOG_USER_AGENT)
        .redirect(reqwest::redirect::Policy::none());
    let builder = if url::Url::parse(destination).is_ok_and(|url| is_loopback(&url)) {
        builder.no_proxy()
    } else {
        builder
    };
    ClientBuilder::new(builder.build().expect("valid Anarlog user agent"))
        .with(TracingMiddleware::default())
        .build()
}

pub fn create_client() -> ClientWithMiddleware {
    create_client_with_headers(&[], None)
}

pub fn create_client_with_headers(
    extra_headers: &[(String, String)],
    request_headers: Option<RequestHeaders>,
) -> ClientWithMiddleware {
    let mut headers = HeaderMap::new();
    insert_headers(&mut headers, extra_headers);
    let proxy_headers = !headers.is_empty();
    let build = |local: bool| {
        let builder = |proxy_headers: bool| {
            let policy = redirect_policy(proxy_headers, request_headers.clone());
            if local {
                local_only(reqwest::Client::builder(), policy)
            } else {
                anlg_http::client_builder().redirect(policy)
            }
            .user_agent(ANARLOG_USER_AGENT)
        };
        let mut client = builder(proxy_headers);
        if proxy_headers {
            client = client.default_headers(headers.clone());
        }
        client
            .build()
            .unwrap_or_else(|_| builder(false).build().expect("valid Anarlog user agent"))
    };
    let direct = build(true);
    let mut client = ClientBuilder::new(build(false)).with(TracingMiddleware::default());
    if let Some(request_headers) = request_headers {
        client = client.with(middleware(move |mut request, extensions, next| {
            let headers = request_headers(request.url()).unwrap_or_default();
            insert_headers(request.headers_mut(), &headers);
            Box::pin(next.run(request, extensions))
        }));
    }
    route_loopback(client, direct).build()
}

fn route_loopback(client: ClientBuilder, direct: reqwest::Client) -> ClientBuilder {
    client.with(middleware(move |request, extensions, next| {
        let url = request.url();
        let permitted = url
            .host_str()
            .is_some_and(|host| anlg_http::permits(host, url.port_or_known_default()));
        if is_loopback(url) && permitted {
            let direct = direct.clone();
            Box::pin(async move { Ok(direct.execute(request).await?) })
        } else {
            Box::pin(next.run(request, extensions))
        }
    }))
}

fn redirect_policy(
    proxy_headers: bool,
    request_headers: Option<RequestHeaders>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if proxy_headers && attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let next = attempt.url();
        let first = attempt.previous().first();
        if first.is_some_and(|url| url.host_str() == Some("api.scaleway.ai"))
            || next.host_str() == Some("api.scaleway.ai")
        {
            return attempt.stop();
        }
        let same_proxy_origin = first.is_some_and(|origin| {
            origin.host() == next.host()
                && origin.port_or_known_default() == next.port_or_known_default()
                && (next.scheme() == origin.scheme()
                    || (origin.scheme() == "http" && next.scheme() == "https"))
        });
        let leaves_proxy = proxy_headers
            && !(same_proxy_origin && crate::adapter::is_anarlog_proxy(next.as_str()));
        let in_request_headers_scope = |url: &url::Url| {
            request_headers
                .as_ref()
                .is_some_and(|headers| headers(url).is_some())
        };
        let touches_request_headers_scope =
            first.is_some_and(in_request_headers_scope) || in_request_headers_scope(next);
        if leaves_proxy || touches_request_headers_scope {
            attempt.error("redirect to non-proxy destination blocked")
        } else {
            reqwest::redirect::Policy::default().redirect(attempt)
        }
    })
}

fn insert_headers(map: &mut HeaderMap, headers: &[(String, String)]) {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    }
}

fn middleware<F>(handle: F) -> F
where
    F: for<'a> Fn(
            reqwest::Request,
            &'a mut http::Extensions,
            Next<'a>,
        ) -> BoxFuture<'a, reqwest_middleware::Result<reqwest::Response>>
        + Send
        + Sync
        + 'static,
{
    handle
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    async fn answer_with(
        status: &'static str,
        headers: &'static str,
        body: &'static str,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        address
    }

    #[tokio::test]
    async fn local_requests_skip_the_proxy_while_remote_ones_from_the_same_client_keep_it() {
        let proxy = answer_with("200 OK", "", "proxy").await;
        let server = answer_with("200 OK", "", "server").await;
        let redirect = answer_with(
            "302 Found",
            "Location: http://storage.example/upload\r\n",
            "",
        )
        .await;
        let proxied = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://{proxy}")).unwrap())
            .build()
            .unwrap();
        let local = format!("http://{redirect}/");
        let from_middleware_client = create_client().get(&local).send().await.unwrap();
        assert_eq!(from_middleware_client.status(), reqwest::StatusCode::FOUND);
        let from_plain_client = build_reqwest_client(&local)
            .get(&local)
            .send()
            .await
            .unwrap();
        assert_eq!(from_plain_client.status(), reqwest::StatusCode::FOUND);
        let client = route_loopback(
            ClientBuilder::new(proxied),
            reqwest::Client::builder().no_proxy().build().unwrap(),
        )
        .build();

        for (url, expected) in [
            (format!("http://{server}/v1/listen"), "server"),
            ("http://storage.example/upload".to_string(), "proxy"),
        ] {
            let body = client.get(&url).send().await.unwrap().text().await.unwrap();
            assert_eq!(body, expected, "{url}");
        }
    }
}
