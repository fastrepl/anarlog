use std::future::Future;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub const ANARLOG_USER_AGENT: &str = "Anarlog";

/// Whether a URL's host (IPv6 in brackets) is this machine, including the unspecified address
/// local servers listen on. Clients skip the system proxy for it, as browsers do: no proxy can
/// reach this machine's servers, and reqwest doesn't honour Windows' `<local>` and `127.*` proxy
/// bypass entries.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| {
            let ip = ip.to_canonical();
            ip.is_loopback() || ip.is_unspecified()
        })
}

pub trait HttpClient: Send + Sync {
    fn get(&self, path: &str) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    fn post(
        &self,
        path: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    fn put(&self, path: &str, body: Vec<u8>)
    -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    fn patch(
        &self,
        path: &str,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    fn delete(&self, path: &str) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;
}

#[cfg(test)]
mod tests {
    use super::is_loopback_host;

    #[test]
    fn this_machine_is_loopback_in_every_spelling() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "app.localhost",
            "127.0.0.1",
            "127.1.2.3",
            "[::1]",
            "0.0.0.0",
            "[::]",
            "[::ffff:7f00:1]",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "example.com",
            "localhost.example.com",
            "10.0.0.1",
            "[::ffff:a00:1]",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }
}
