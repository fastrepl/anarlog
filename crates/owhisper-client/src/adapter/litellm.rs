use std::path::Path;

use owhisper_interface::ListenParams;

use crate::adapter::openai_compatible_batch::{OpenAICompatibleBatchConfig, transcribe};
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
        _client: &'a ClientWithMiddleware,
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
            let model = params.model.as_deref().map(str::trim).unwrap_or_default();
            if model.is_empty() {
                return Err(Error::AudioProcessing(
                    "LiteLLM transcription model is missing".into(),
                ));
            }
            let word_timestamps = model.to_ascii_lowercase().contains("whisper");
            let client = crate::http_client::create_client_without_redirects(api_base);
            transcribe(
                &client,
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
            .map_err(|error| match error {
                Error::UnexpectedStatus { status, body } => Error::UnexpectedStatus {
                    status,
                    body: failure_message(status.as_u16(), &body).into(),
                },
                error => error,
            })
        })
    }
}

fn failure_message(status: u16, body: &str) -> &'static str {
    let budget = serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|value| value["error"]["type"] == "budget_exceeded");
    match status {
        _ if budget => "This LiteLLM key has used its budget.",
        401 => "LiteLLM didn't accept the virtual key.",
        403 => "This LiteLLM key can't use the selected transcription model.",
        404 => "LiteLLM couldn't find this route or transcription model.",
        429 => "LiteLLM is rate limiting this key.",
        300..=399 => "LiteLLM answered with a redirect. Enter the gateway's final URL.",
        500..=599 => "The LiteLLM gateway or its upstream provider failed.",
        _ => "LiteLLM rejected the transcription request.",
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
            key.is_empty() != request.headers.contains_key("authorization"),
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
        let body = transcribe_with(&server, &base, "", "auto").await;
        assert!(body.contains("name=\"model\"\r\n\r\nauto\r\n"));
    }

    #[tokio::test]
    async fn gateway_failures_keep_their_status_but_not_the_gateway_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {"message": "key sk-...fixture upstream 10.0.0.9", "type": "invalid_request_error"}
            })))
            .mount(&server)
            .await;
        let error = LiteLlmAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &format!("{}/v1", server.uri()),
                "",
                &ListenParams {
                    model: Some("team-transcribe".into()),
                    ..Default::default()
                },
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap_err();
        let shown = format!("{error:?}");
        assert!(matches!(error, Error::UnexpectedStatus { status, .. } if status == 400));
        assert!(
            !shown.contains("10.0.0.9") && !shown.contains("sk-"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn the_key_is_not_carried_through_a_gateway_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/team-a/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", "/team-b/v1/audio/transcriptions"),
            )
            .mount(&server)
            .await;
        let error = LiteLlmAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &format!("{}/team-a/v1", server.uri()),
                "sk-virtual-fixture",
                &ListenParams {
                    model: Some("team-transcribe".into()),
                    ..Default::default()
                },
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::UnexpectedStatus { status, .. } if status == 307));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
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
