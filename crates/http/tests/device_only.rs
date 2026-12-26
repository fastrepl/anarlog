#![cfg(feature = "client")]

use std::time::Duration;

use anlg_http_utils::{
    client_builder, client_builder_for, own_server, permits, restrict_to_this_device,
};
use tokio::net::TcpListener;

async fn is_reached(listener: &TcpListener, client: reqwest::Client, url: String) -> bool {
    let request = client.get(url).timeout(Duration::from_millis(500)).send();
    tokio::select! {
        accepted = listener.accept() => accepted.is_ok(),
        _ = request => false,
    }
}

#[tokio::test]
async fn device_only_reaches_nothing_but_servers_this_app_started() {
    let own = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own_url = format!("http://{}/v1", own.local_addr().unwrap());
    let other_url = format!("http://{}/v1", other.local_addr().unwrap());
    let client = |url: &str| client_builder_for(url).build().unwrap();

    assert!(is_reached(&other, client(&other_url), other_url.clone()).await);

    restrict_to_this_device();
    let registered = own_server(own.local_addr().unwrap());
    assert!(is_reached(&own, client(&own_url), own_url.clone()).await);
    assert!(!is_reached(&other, client(&other_url), other_url.clone()).await);
    let general = client_builder().no_proxy().build().unwrap();
    assert!(!is_reached(&own, general, own_url.clone()).await);

    let port = Some(own.local_addr().unwrap().port());
    for host in ["localhost", "127.0.0.1.example.com", "example.com", "[::1]"] {
        assert!(!permits(host, port), "{host}");
    }

    drop(registered);
    assert!(!is_reached(&own, client(&own_url), own_url).await);
}
