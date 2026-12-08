use anlg_analytics::{AnalyticsClient, AnalyticsPayload};

#[derive(Debug, Clone)]
pub struct GenerationEvent {
    pub fingerprint: Option<String>,
    pub user_id: Option<String>,
    pub generation_id: String,
    pub model: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub latency: f64,
    pub http_status: u16,
    pub total_cost: Option<f64>,
    pub provider_name: String,
    pub base_url: String,
}

pub trait AnalyticsReporter: Send + Sync {
    fn report_generation(
        &self,
        event: GenerationEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

impl AnalyticsReporter for AnalyticsClient {
    fn report_generation(
        &self,
        event: GenerationEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let payload = AnalyticsPayload::builder("$ai_generation")
                .with("$ai_provider", event.provider_name.clone())
                .with("$ai_model", event.model.clone())
                .with("$ai_input_tokens", event.input_tokens)
                .with("$ai_output_tokens", event.output_tokens)
                .with("$ai_latency", event.latency)
                .with("$ai_http_status", event.http_status)
                .with("$ai_base_url", event.base_url.clone());

            let payload = if let Some(cost) = event.total_cost {
                payload.with("$ai_total_cost_usd", cost)
            } else {
                payload
            };

            let payload = if let Some(user_id) = &event.user_id {
                payload
                    .group("account", user_id.clone())
                    .with("user_id", user_id.clone())
            } else {
                payload
            };

            let distinct_id = event.user_id.or(event.fingerprint).unwrap_or_else(|| {
                tracing::warn!("device_fingerprint missing, using an ephemeral analytics id");
                event.generation_id.clone()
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
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;

    #[tokio::test]
    async fn signed_in_generations_are_keyed_on_the_account_not_the_device() {
        let posthog = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&posthog)
            .await;
        let client = AnalyticsClientBuilder::default()
            .with_posthog_endpoint("test-key", posthog.uri())
            .build();

        client
            .report_generation(GenerationEvent {
                fingerprint: Some("device-fingerprint".to_string()),
                user_id: Some("user-1".to_string()),
                generation_id: "generation-1".to_string(),
                model: "openai/gpt-4o".to_string(),
                input_tokens: 1,
                output_tokens: 1,
                latency: 0.1,
                http_status: 200,
                total_cost: None,
                provider_name: "openrouter".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
            })
            .await;

        let requests = posthog.received_requests().await.unwrap();
        let event: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(event["$distinct_id"], "user-1");
        assert_eq!(event["properties"]["$groups"]["account"], "user-1");
    }
}
