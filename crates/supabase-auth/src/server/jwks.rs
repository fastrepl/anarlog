use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use tokio::sync::RwLock;

const CACHE_DURATION: Duration = Duration::from_secs(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

enum Cache {
    Empty,
    Loaded { jwks: JwkSet, fetched_at: Instant },
}

impl Cache {
    fn fresh(&self, now: Instant) -> Option<JwkSet> {
        match self {
            Self::Loaded { jwks, fetched_at }
                if now.saturating_duration_since(*fetched_at) < CACHE_DURATION =>
            {
                Some(jwks.clone())
            }
            Self::Empty | Self::Loaded { .. } => None,
        }
    }
}

#[derive(Clone)]
pub(super) struct CachedJwks {
    url: String,
    cache: Arc<RwLock<Cache>>,
    http_client: reqwest::Client,
    request_timeout: Duration,
}

impl CachedJwks {
    pub fn new(url: String) -> Self {
        Self::new_with_timeout(url, REQUEST_TIMEOUT)
    }

    fn new_with_timeout(url: String, request_timeout: Duration) -> Self {
        Self {
            url,
            cache: Arc::new(RwLock::new(Cache::Empty)),
            http_client: reqwest::Client::builder()
                .timeout(request_timeout)
                .build()
                .expect("JWKS HTTP client must build"),
            request_timeout,
        }
    }

    pub async fn get(&self) -> super::Result<JwkSet> {
        tokio::time::timeout(self.request_timeout, self.get_inner())
            .await
            .map_err(|_| super::Error::JwksFetchFailed)?
    }

    async fn get_inner(&self) -> super::Result<JwkSet> {
        {
            let cache = self.cache.read().await;
            if let Some(jwks) = cache.fresh(Instant::now()) {
                return Ok(jwks);
            }
        }

        let mut cache = self.cache.write().await;
        if let Some(jwks) = cache.fresh(Instant::now()) {
            return Ok(jwks);
        }

        let jwks: JwkSet = self
            .http_client
            .get(&self.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| super::Error::JwksFetchFailed)?
            .json()
            .await
            .map_err(|_| super::Error::JwksFetchFailed)?;

        *cache = Cache::Loaded {
            jwks: jwks.clone(),
            fetched_at: Instant::now(),
        };

        Ok(jwks)
    }
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::*;

    #[test]
    fn cache_is_stale_when_empty_or_at_ttl() {
        let fetched_at = Instant::now();
        let loaded = Cache::Loaded {
            jwks: JwkSet { keys: vec![] },
            fetched_at,
        };
        for (cache, now, fresh) in [
            (&Cache::Empty, fetched_at, false),
            (
                &loaded,
                fetched_at + CACHE_DURATION - Duration::from_millis(1),
                true,
            ),
            (&loaded, fetched_at + CACHE_DURATION, false),
        ] {
            assert_eq!(cache.fresh(now).is_some(), fresh);
        }
    }

    #[tokio::test]
    async fn bounds_fetch_and_lock_waiters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(1))
                    .set_body_json(serde_json::json!({ "keys": [] })),
            )
            .mount(&server)
            .await;
        let jwks = CachedJwks::new_with_timeout(
            format!("{}/jwks.json", server.uri()),
            Duration::from_millis(50),
        );

        let (first, second) = tokio::join!(jwks.get(), jwks.get());

        assert!(matches!(first, Err(super::super::Error::JwksFetchFailed)));
        assert!(matches!(second, Err(super::super::Error::JwksFetchFailed)));
    }
}
