use super::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, DeepgramAdapter, DeepgramModel,
    LanguageSupport, http, openai_compatible_batch::resolve_model,
};
use crate::error::Error;
use owhisper_interface::{ListenParams, batch::Response};
use serde_json::Value;
use std::{path::Path, time::Duration};

const MODEL: &str = "deepgram/nova-3";

#[derive(Clone, Default)]
pub struct AimlapiAdapter;

impl AimlapiAdapter {
    pub const API_BASE: &'static str = "https://api.aimlapi.com/v1";

    pub fn is_valid_base(base: &str) -> bool {
        base.trim_end_matches('/') == Self::API_BASE
    }

    pub fn language_support_batch(languages: &[anlg_language::Language]) -> LanguageSupport {
        DeepgramAdapter::language_support_batch(languages, Some(DeepgramModel::Nova3General))
    }

    async fn read_job(response: reqwest::Response) -> Result<Value, Error> {
        let status = response.status();
        if !status.is_success() {
            return Err(Error::provider_failure_with_status(
                status,
                format!("AI/ML API transcription returned HTTP {status}."),
                status.as_u16() == 429,
            ));
        }
        response.json().await.map_err(|_| {
            Error::provider_failure("Invalid AI/ML API transcription response.", false)
        })
    }

    fn transcript(mut result: Value) -> Result<Response, Error> {
        if let Some(channels) = result.pointer_mut("/results/channels")
            && channels.is_object()
        {
            *channels = Value::Array(vec![channels.take()]);
        }
        super::deepgram::parse_batch(result)
    }

    async fn upload(
        client: &ClientWithMiddleware,
        base: &str,
        key: &str,
        params: &ListenParams,
        path: &Path,
        interval: Duration,
    ) -> Result<Response, Error> {
        if resolve_model(params, MODEL) != MODEL {
            return Err(Error::provider_failure(
                "Unsupported AI/ML API transcription model.",
                false,
            ));
        }
        let mut form = reqwest::multipart::Form::new()
            .text("model", MODEL)
            .text("smart_format", "true")
            .part("audio", http::streaming_file_part(path).await?);
        form = match params.languages.as_slice() {
            [language] => form.text("language", language.iso639().code().to_string()),
            _ => form.text("detect_language", "true"),
        };
        let response = client
            .post(format!("{base}/stt/create"))
            .bearer_auth(key)
            .multipart(form)
            .send()
            .await?;
        let job = Self::read_job(response).await?;
        let id = job["generation_id"]
            .as_str()
            .filter(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .ok_or_else(|| Error::provider_failure("Invalid AI/ML API transcription ID.", false))?;
        let url = format!("{base}/stt/{id}");
        loop {
            tokio::time::sleep(interval).await;
            let Ok(response) = client.get(url.as_str()).bearer_auth(key).send().await else {
                continue;
            };
            if response.status().is_server_error() || response.status().as_u16() == 429 {
                continue;
            }
            let mut job = Self::read_job(response).await?;
            match job["status"].as_str() {
                Some("queued" | "generating") => continue,
                Some("completed") => return Self::transcript(job["result"].take()),
                _ => {
                    return Err(Error::provider_failure(
                        "AI/ML API transcription failed.",
                        false,
                    ));
                }
            }
        }
    }
}

impl BatchSttAdapter for AimlapiAdapter {
    fn provider_name(&self) -> &'static str {
        "aimlapi"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        Self::language_support_batch(languages).is_supported()
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        client: &'a ClientWithMiddleware,
        api_base: &'a str,
        api_key: &'a str,
        params: &'a ListenParams,
        file_path: P,
    ) -> BatchFuture<'a> {
        let path = file_path.as_ref().to_path_buf();
        Box::pin(async move {
            if api_key.trim().is_empty() {
                return Err(Error::provider_failure(
                    "AI/ML API requires an API key.",
                    false,
                ));
            }
            if !api_base.is_empty() && !Self::is_valid_base(api_base) {
                return Err(Error::provider_failure(
                    "Invalid AI/ML API endpoint.",
                    false,
                ));
            }
            tokio::time::timeout(
                Duration::from_secs(900),
                Self::upload(
                    client,
                    Self::API_BASE,
                    api_key.trim(),
                    params,
                    &path,
                    Duration::from_secs(5),
                ),
            )
            .await
            .map_err(|_| Error::provider_failure("AI/ML API transcription timed out.", false))?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, header, method, path},
    };

    async fn fixture(server: &MockServer) -> Result<Response, Error> {
        let client = reqwest_middleware::ClientBuilder::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
        )
        .build();
        let audio = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        std::fs::write(audio.path(), b"RIFF-test-audio").unwrap();
        Mock::given(method("POST"))
            .and(path("/v1/stt/create"))
            .and(header("authorization", "Bearer voice-key"))
            .and(body_string_contains("name=\"audio\""))
            .and(body_string_contains("RIFF-test-audio"))
            .and(body_string_contains(MODEL))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"generation_id":"job-1","status":"queued"})),
            )
            .expect(1)
            .mount(server)
            .await;
        tokio::time::timeout(
            Duration::from_secs(5),
            AimlapiAdapter::upload(
                &client,
                &format!("{}/v1", server.uri()),
                "voice-key",
                &ListenParams::default(),
                audio.path(),
                Duration::ZERO,
            ),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn aimlapi_polls_without_resubmitting_and_preserves_word_times() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/job-1"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/job-1"))
            .and(header("authorization", "Bearer voice-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":"generating"})))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let completed = json!({
            "status": "completed",
            "result": {
                "metadata": {},
                "results": {"channels": [{"alternatives": [{
                    "transcript": "Hello",
                    "confidence": 0.97,
                    "words": [{"word": "Hello", "start": 0.1, "end": 0.4, "confidence": 0.97}]
                }]}]}
            }
        });
        Mock::given(method("GET"))
            .and(path("/v1/stt/job-1"))
            .and(header("authorization", "Bearer voice-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(completed))
            .expect(1)
            .mount(&server)
            .await;
        let result = fixture(&server).await.unwrap();
        let alt = &result.results.channels[0].alternatives[0];
        assert_eq!(alt.transcript, "Hello");
        assert_eq!((alt.words[0].start, alt.words[0].end), (0.1, 0.4));
    }

    #[tokio::test]
    async fn aimlapi_redacts_provider_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/job-1"))
            .respond_with(ResponseTemplate::new(403).set_body_string("private-content"))
            .expect(1)
            .mount(&server)
            .await;
        let error = fixture(&server).await.unwrap_err();
        assert!(!error.to_string().contains("private-content"));
        assert!(error.to_string().contains("403"));
    }

    #[tokio::test]
    async fn aimlapi_stops_on_failed_job() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/job-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":"error"})))
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            fixture(&server).await,
            Err(Error::ProviderFailure {
                retryable: false,
                ..
            })
        ));
    }

    #[test]
    fn aimlapi_accepts_single_channel_and_rejects_missing_result() {
        let response = AimlapiAdapter::transcript(json!({
            "metadata": {},
            "results": {"channels": {"alternatives": [{"transcript":"Hi","confidence":0.97}]}}
        }))
        .unwrap();
        assert_eq!(
            response.results.channels[0].alternatives[0].transcript,
            "Hi"
        );
        assert!(AimlapiAdapter::transcript(Value::Null).is_err());
    }

    #[test]
    fn aimlapi_restricts_credentials_to_official_base() {
        assert!(AimlapiAdapter::is_valid_base("https://api.aimlapi.com/v1/"));
        assert!(!AimlapiAdapter::is_valid_base(
            "https://api.aimlapi.com.example.org/v1"
        ));
        assert!(!AimlapiAdapter::is_valid_base("http://api.aimlapi.com/v1"));
    }
}
