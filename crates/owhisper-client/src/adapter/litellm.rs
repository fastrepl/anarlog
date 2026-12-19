use std::path::Path;

use owhisper_interface::ListenParams;

use crate::adapter::openai_compatible_batch::{
    OpenAICompatibleBatchConfig, resolve_model, transcribe,
};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, LanguageQuality, LanguageSupport,
};
use crate::error::Error;

#[derive(Clone, Default)]
pub struct LiteLlmAdapter;

impl LiteLlmAdapter {
    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }
}

impl BatchSttAdapter for LiteLlmAdapter {
    fn provider_name(&self) -> &'static str {
        "litellm"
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
            if api_base.trim().is_empty() {
                return Err(Error::AudioProcessing(
                    "LiteLLM gateway URL is missing".into(),
                ));
            }
            let model = resolve_model(params, "");
            if model.trim().is_empty() {
                return Err(Error::AudioProcessing(
                    "LiteLLM transcription model is missing".into(),
                ));
            }
            let word_timestamps = model.to_ascii_lowercase().contains("whisper");
            transcribe(
                client,
                api_base,
                api_key,
                params,
                &path,
                OpenAICompatibleBatchConfig {
                    provider: "litellm",
                    default_api_base: api_base,
                    default_model: model,
                    transcription_path: "audio/transcriptions",
                    response_format: word_timestamps.then_some("verbose_json"),
                    timestamp_field: word_timestamps.then_some("timestamp_granularities[]"),
                    include_language: true,
                    include_prompt: true,
                },
            )
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn transcribe_with(server: &MockServer, base: &str, key: &str, model: &str) -> String {
        LiteLlmAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                base,
                key,
                &ListenParams {
                    model: Some(model.to_string()),
                    ..Default::default()
                },
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let request = requests.last().unwrap();
        assert!(
            key.is_empty() == !request.headers.contains_key("authorization"),
            "authorization header must match whether a key is saved"
        );
        String::from_utf8_lossy(&request.body).into_owned()
    }

    #[tokio::test]
    async fn sends_the_gateway_alias_under_a_path_prefix_with_an_optional_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/litellm/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "text": "Synthetic fixture." })),
            )
            .mount(&server)
            .await;
        let base = format!("{}/litellm/v1", server.uri());

        let body = transcribe_with(&server, &base, "", "team-transcribe").await;
        assert!(body.contains("name=\"model\"\r\n\r\nteam-transcribe\r\n"));
        assert!(!body.contains("response_format"));

        Mock::given(method("POST"))
            .and(path("/litellm/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer sk-virtual-fixture"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "text": "Synthetic fixture." })),
            )
            .mount(&server)
            .await;
        let body = transcribe_with(&server, &base, "sk-virtual-fixture", "team-whisper").await;
        assert!(body.contains("name=\"response_format\"\r\n\r\nverbose_json\r\n"));
    }

    #[tokio::test]
    async fn refuses_to_upload_without_a_chosen_model() {
        let server = MockServer::start().await;
        let error = LiteLlmAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &server.uri(),
                "",
                &ListenParams::default(),
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::AudioProcessing(_)));
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
