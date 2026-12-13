use anlg_http::ANARLOG_USER_AGENT;
use serde::Deserialize;
use tokio::time::{Duration, sleep};

use crate::error::Error;
use crate::types::{ChatCompletionRequest, ChatCompletionResponse};
use crate::types::{ResponsesRequest, ResponsesResponse};

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

// App attribution per https://openrouter.ai/docs/app-attribution
const APP_REFERER: &str = "https://anarlog.so";
const APP_TITLE: &str = "Anarlog";
const APP_CATEGORIES: &str = "writing-assistant,personal-agent";

#[derive(Debug, Clone)]
pub struct Client {
    api_key: String,
    base_url: String,
    client: reqwest::Client,
}

#[derive(serde::Serialize)]
struct RequestBody<'a, T> {
    #[serde(flatten)]
    request: &'a T,
    stream: bool,
}

impl Client {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            client: reqwest::Client::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    // Centralizes the auth + app-attribution headers so every request method
    // below only has to build the URL/body and pick GET vs POST.
    fn with_request_headers(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("User-Agent", ANARLOG_USER_AGENT)
            .header("HTTP-Referer", APP_REFERER)
            .header("X-Title", APP_TITLE)
            .header("X-OpenRouter-Categories", APP_CATEGORIES)
    }

    pub async fn chat_completion(
        &self,
        req: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, Error> {
        let url = format!("{}/chat/completions", self.base_url);
        let body = RequestBody {
            request: req,
            stream: false,
        };

        let resp = self
            .with_request_headers(self.client.post(&url))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let message = error_body(resp).await;
            return Err(Error::Api { status, message });
        }

        Ok(resp.json().await?)
    }

    pub async fn responses(&self, req: &ResponsesRequest) -> Result<ResponsesResponse, Error> {
        let url = format!("{}/responses", self.base_url);
        let body = RequestBody {
            request: req,
            stream: false,
        };

        let resp = self
            .with_request_headers(self.client.post(&url))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let message = error_body(resp).await;
            return Err(Error::Api { status, message });
        }

        Ok(resp.json().await?)
    }

    pub async fn generation_total_cost_with_retry(
        &self,
        generation_id: &str,
        max_attempts: usize,
    ) -> Result<Option<f64>, Error> {
        if !generation_id.starts_with("gen-") {
            return Ok(None);
        }

        let max_attempts = max_attempts.max(1);
        for attempt in 1..=max_attempts {
            match self.generation_total_cost(generation_id).await {
                Ok(cost) => return Ok(cost),
                Err(Error::Api { status, .. })
                    if (status == 429 || status >= 500) && attempt < max_attempts =>
                {
                    sleep(Duration::from_millis((attempt as u64) * 200)).await;
                }
                Err(err) => return Err(err),
            }
        }

        Ok(None)
    }

    async fn generation_total_cost(&self, generation_id: &str) -> Result<Option<f64>, Error> {
        #[derive(Deserialize)]
        struct GenerationResponse {
            data: GenerationData,
        }

        #[derive(Deserialize)]
        struct GenerationData {
            total_cost: f64,
        }

        let url = format!("{}/generation?id={}", self.base_url, generation_id);
        let resp = self
            .with_request_headers(self.client.get(&url))
            .send()
            .await?;

        if resp.status().as_u16() == 404 {
            return Ok(None);
        }

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let message = error_body(resp).await;
            return Err(Error::Api { status, message });
        }

        let body: GenerationResponse = resp.json().await?;
        Ok(Some(body.data.total_cost))
    }
}

async fn error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::with_capacity(
        response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or_default()
            .min(MAX_ERROR_BODY_BYTES),
    );
    let mut truncated = response
        .content_length()
        .is_some_and(|length| length > MAX_ERROR_BODY_BYTES as u64);
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        let keep = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..keep]);
        if keep < chunk.len() {
            truncated = true;
            break;
        }
        if body.len() == MAX_ERROR_BODY_BYTES {
            if let Ok(Some(_)) = response.chunk().await {
                truncated = true;
            }
            break;
        }
    }

    let mut body = String::from_utf8_lossy(&body).into_owned();
    if truncated {
        body.push_str("\n[response body truncated]");
    }
    body
}
