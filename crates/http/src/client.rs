use std::{
    future::{Ready, ready},
    task::{Context, Poll},
};

use crate::{Error, REFUSED, is_device_only, permits};

pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if is_device_only() {
        builder.no_proxy().connector_layer(Refuse)
    } else {
        builder
    }
}

pub fn client_builder_for(destination: &str) -> reqwest::ClientBuilder {
    let own = is_device_only()
        && reqwest::Url::parse(destination).is_ok_and(|url| {
            url.host_str()
                .is_some_and(|host| permits(host, url.port_or_known_default()))
        });
    if own {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
    } else {
        client_builder()
    }
}

#[derive(Clone)]
struct Refuse;

impl<S> tower_layer::Layer<S> for Refuse {
    type Service = Refused<S>;

    fn layer(&self, connector: S) -> Self::Service {
        Refused(connector)
    }
}

#[derive(Clone)]
struct Refused<S>(S);

impl<S, R> tower_service::Service<R> for Refused<S>
where
    S: tower_service::Service<R, Error = Error>,
{
    type Response = S::Response;
    type Error = Error;
    type Future = Ready<Result<S::Response, Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: R) -> Self::Future {
        ready(Err(REFUSED.into()))
    }
}
