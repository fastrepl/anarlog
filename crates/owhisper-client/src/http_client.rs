use std::sync::Arc;

use anlg_http::ANARLOG_USER_AGENT;
use futures_util::future::BoxFuture;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware, Next};
use reqwest_tracing::TracingMiddleware;

/// Headers chosen for one outbound request from its destination, when the request is sent. `None`
/// marks a destination outside their scope. A redirect into or out of the scope is never followed,
/// since a followed hop would reuse the previous hop's headers.
pub(crate) type RequestHeaders =
    Arc<dyn Fn(&url::Url) -> Option<Vec<(String, String)>> + Send + Sync>;

/// A client for requests to `destination`, skipping the system proxy when it's this machine.
fn client_builder(destination: &str) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().user_agent(ANARLOG_USER_AGENT);
    if url::Url::parse(destination)
        .is_ok_and(|url| url.host_str().is_some_and(anlg_http::is_loopback_host))
    {
        builder.no_proxy()
    } else {
        builder
    }
}

pub(crate) fn build_reqwest_client(destination: &str) -> reqwest::Client {
    client_builder(destination)
        .build()
        .expect("valid Anarlog user agent")
}

pub fn create_client(destination: &str) -> ClientWithMiddleware {
    create_client_with_headers(destination, &[], None)
}

pub fn create_client_with_headers(
    destination: &str,
    extra_headers: &[(String, String)],
    request_headers: Option<RequestHeaders>,
) -> ClientWithMiddleware {
    let mut headers = HeaderMap::new();
    insert_headers(&mut headers, extra_headers);
    let proxy_headers = !headers.is_empty();
    let mut builder = client_builder(destination)
        .redirect(redirect_policy(proxy_headers, request_headers.clone()));
    if proxy_headers {
        builder = builder.default_headers(headers);
    }
    let reqwest_client = builder.build().unwrap_or_else(|_| {
        // The fallback drops the default headers, but the middleware still adds request headers.
        client_builder(destination)
            .redirect(redirect_policy(false, request_headers.clone()))
            .build()
            .expect("valid Anarlog user agent")
    });
    let mut client = ClientBuilder::new(reqwest_client).with(TracingMiddleware::default());
    if let Some(request_headers) = request_headers {
        client = client.with(middleware(move |mut request, extensions, next| {
            let headers = request_headers(request.url()).unwrap_or_default();
            insert_headers(request.headers_mut(), &headers);
            Box::pin(next.run(request, extensions))
        }));
    }
    client.build()
}

fn redirect_policy(
    proxy_headers: bool,
    request_headers: Option<RequestHeaders>,
) -> reqwest::redirect::Policy {
    if !proxy_headers && request_headers.is_none() {
        return reqwest::redirect::Policy::default();
    }
    reqwest::redirect::Policy::custom(move |attempt| {
        if proxy_headers && attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let next = attempt.url();
        let first = attempt.previous().first();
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
