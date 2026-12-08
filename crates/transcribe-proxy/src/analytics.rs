use std::time::Duration;

use anlg_analytics::{AnalyticsClient, AnalyticsPayload};

#[derive(Debug, Clone)]
pub struct SttEvent {
    pub fingerprint: Option<String>,
    pub user_id: Option<String>,
    pub provider: String,
    pub duration: Duration,
}

pub trait SttAnalyticsReporter: Send + Sync {
    fn report_stt(
        &self,
        event: SttEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

impl SttAnalyticsReporter for AnalyticsClient {
    fn report_stt(
        &self,
        event: SttEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let payload = AnalyticsPayload::builder("$stt_request")
                .with("$stt_provider", event.provider.clone())
                .with("$stt_duration", event.duration.as_secs_f64());

            let payload = if let Some(user_id) = &event.user_id {
                payload
                    .group("account", user_id.clone())
                    .with("user_id", user_id.clone())
            } else {
                payload
            };

            let distinct_id = event.user_id.or(event.fingerprint).unwrap_or_else(|| {
                let fallback_id = uuid::Uuid::new_v4().to_string();
                tracing::warn!(
                    anarlog.stt.provider.name = %event.provider,
                    "device_fingerprint missing, using an ephemeral analytics id"
                );
                fallback_id
            });
            if self.event(distinct_id, payload.build()).await.is_err() {
                tracing::warn!(error.type = "analytics_delivery_failed", "analytics event failed");
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use anlg_analytics::AnalyticsClientBuilder;
    use axum::{Router, body::Bytes};

    use super::*;

    #[tokio::test]
    async fn signed_in_stt_requests_are_keyed_on_the_account_not_the_device() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        let posthog = Router::new().fallback(move |body: Bytes| async move {
            let _ = tx.send(body);
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, posthog).await });
        let client = AnalyticsClientBuilder::default()
            .with_posthog_endpoint("test-key", endpoint)
            .build();

        client
            .report_stt(SttEvent {
                fingerprint: Some("device-fingerprint".to_string()),
                user_id: Some("user-1".to_string()),
                provider: "deepgram".to_string(),
                duration: Duration::from_secs(1),
            })
            .await;

        let event: serde_json::Value = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(event["$distinct_id"], "user-1");
        assert_eq!(event["properties"]["$groups"]["account"], "user-1");
    }
}
