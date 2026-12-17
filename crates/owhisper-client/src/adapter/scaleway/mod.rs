use std::path::Path;

use crate::adapter::openai_compatible_batch::{OpenAICompatibleBatchConfig, transcribe};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, LanguageQuality, LanguageSupport,
};
use crate::error::Error;
use owhisper_interface::ListenParams;

#[derive(Clone, Default)]
pub struct ScalewayAdapter;

impl ScalewayAdapter {
    pub const API_BASE: &'static str = "https://api.scaleway.ai/v1";

    pub fn is_valid_base(base: &str) -> bool {
        let base = base.trim_end_matches('/');
        base == Self::API_BASE
            || base
                .strip_prefix("https://api.scaleway.ai/")
                .and_then(|path| path.strip_suffix("/v1"))
                .is_some_and(|project| uuid::Uuid::try_parse(project).is_ok())
    }

    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }
}

impl BatchSttAdapter for ScalewayAdapter {
    fn provider_name(&self) -> &'static str {
        "scaleway"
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
                    "Scaleway requires an API key.",
                    false,
                ));
            }
            if !api_base.is_empty() && !Self::is_valid_base(api_base) {
                return Err(Error::provider_failure("Invalid Scaleway API URL.", false));
            }
            Self::upload(client, api_base, api_key, params, &path).await
        })
    }
}

impl ScalewayAdapter {
    async fn upload(
        client: &ClientWithMiddleware,
        api_base: &str,
        api_key: &str,
        params: &ListenParams,
        path: &Path,
    ) -> Result<owhisper_interface::batch::Response, Error> {
        let send = |format| {
            transcribe(
                client,
                api_base,
                api_key,
                params,
                path,
                OpenAICompatibleBatchConfig {
                    provider: "scaleway",
                    default_api_base: Self::API_BASE,
                    default_model: "whisper-large-v3",
                    transcription_path: "audio/transcriptions",
                    response_format: Some(format),
                    timestamp_field: None,
                    include_language: true,
                    include_prompt: true,
                },
            )
        };
        let response = match send("verbose_json").await {
            Err(Error::UnexpectedStatus { status, body })
                if matches!(status.as_u16(), 400 | 422)
                    && (body.contains("response_format") || body.contains("verbose_json")) =>
            {
                send("json").await
            }
            response => response,
        };
        let mut response = response.map_err(|error| match error {
            Error::UnexpectedStatus { status, .. } => Error::UnexpectedStatus {
                status,
                body: "Scaleway transcription failed.".into(),
            },
            other => other,
        })?;
        let alternative = &mut response.results.channels[0].alternatives[0];
        if alternative.words.is_empty() && !alternative.transcript.is_empty() {
            let duration = response.metadata["duration"].as_f64();
            #[cfg(feature = "local")]
            let duration = duration.or_else(|| {
                use anlg_audio_utils::Source;
                anlg_audio_utils::source_from_path(path)
                    .ok()?
                    .total_duration()
                    .map(|duration| duration.as_secs_f64())
            });
            let duration = duration
                .filter(|seconds| *seconds > 0.)
                .unwrap_or_else(|| alternative.transcript.split_whitespace().count() as f64 * 0.4);
            alternative.words =
                super::MetaAdapter::word_spans(&alternative.transcript, 0., duration)
                    .into_iter()
                    .map(|(word, start, end)| owhisper_interface::batch::Word {
                        word: word.into(),
                        punctuated_word: Some(word.into()),
                        start,
                        end,
                        confidence: 1.,
                        channel: 0,
                        speaker: None,
                    })
                    .collect();
            response.metadata["timing_source"] = "synthetic_text".into();
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn rejects_missing_credentials_and_untrusted_destinations_before_upload() {
        let client = crate::http_client::create_client();
        for (base, key) in [
            ("", "  "),
            ("http://api.scaleway.ai/v1", "test-key"),
            ("https://api.scaleway.ai.example.org/v1", "test-key"),
            ("https://user@api.scaleway.ai/v1", "test-key"),
            ("https://api.scaleway.ai/v1?token=secret", "test-key"),
        ] {
            let result = ScalewayAdapter
                .transcribe_file(&client, base, key, &ListenParams::default(), "missing.wav")
                .await;
            assert!(matches!(
                result,
                Err(Error::ProviderFailure {
                    retryable: false,
                    ..
                })
            ));
        }
    }

    #[tokio::test]
    async fn does_not_expose_provider_error_bodies() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("test-key"))
            .mount(&server)
            .await;
        let error = ScalewayAdapter::upload(
            &crate::http_client::create_client(),
            &server.uri(),
            "test-key",
            &ListenParams::default(),
            Path::new(anlg_data::english_1::AUDIO_PATH),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("401"));
        assert!(!error.to_string().contains("test-key"));
    }

    #[tokio::test]
    async fn falls_back_to_plain_text_timing_only_on_format_rejection() {
        let server = MockServer::start().await;
        let format_is = |format: &'static str| {
            move |request: &wiremock::Request| {
                String::from_utf8_lossy(&request.body).contains(&format!("\r\n\r\n{format}\r\n"))
            }
        };
        Mock::given(method("POST"))
            .and(format_is("verbose_json"))
            .respond_with(ResponseTemplate::new(422).set_body_string("Unsupported response_format"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(format_is("json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Hello again",
                "usage": {"type": "duration", "seconds": 3}
            })))
            .mount(&server)
            .await;
        let response = ScalewayAdapter::upload(
            &crate::http_client::create_client(),
            &server.uri(),
            "test-key",
            &ListenParams::default(),
            Path::new(anlg_data::english_1::AUDIO_PATH),
        )
        .await
        .unwrap();
        assert_eq!(response.metadata["timing_source"], "synthetic_text");
        let words = &response.results.channels[0].alternatives[0].words;
        assert_eq!(words[0].word, "Hello");
        assert_eq!(words[0].start, 0.);
        assert_eq!(words[0].end, 1.5);
        assert_eq!(words[1].word, "again");
        assert_eq!(words[1].end, 3.);
        assert_eq!(
            response.results.channels[0].alternatives[0].transcript,
            "Hello again"
        );
    }

    #[tokio::test]
    async fn spreads_segment_timings_into_words_when_scaleway_returns_none() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "usage": { "type": "duration", "seconds": 8 },
                "language": "en",
                "text": " Hello! How is the weather today in Paris? Everything is fine?",
                "segments": [
                    {
                        "id": 0,
                        "start": 0.0,
                        "end": 4.2,
                        "text": " Hello! How is the weather today in Paris?",
                        "no_speech_prob": null
                    },
                    {
                        "id": 1,
                        "start": 4.2,
                        "end": 8.0,
                        "text": " Everything is fine?",
                        "no_speech_prob": null
                    }
                ],
                "words": null
            })))
            .mount(&server)
            .await;
        let params = ListenParams {
            model: Some("whisper-large-v3".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            keywords: vec!["Anarlog".to_string(), "Scaleway".to_string()],
            ..Default::default()
        };

        let response = ScalewayAdapter::upload(
            &crate::http_client::create_client(),
            &server.uri(),
            "test-key",
            &params,
            Path::new(anlg_data::english_1::AUDIO_PATH),
        )
        .await
        .unwrap();

        let requests = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains("whisper-large-v3"));
        assert!(body.contains("verbose_json"));
        assert!(!body.contains("name=\"timestamp_granularities[]\""));
        assert!(body.contains("name=\"language\""));
        assert!(body.contains("name=\"prompt\"\r\n\r\nAnarlog, Scaleway"));

        assert_eq!(
            response.metadata["timing_source"],
            "provider_segment_interpolated"
        );
        let alternative = &response.results.channels[0].alternatives[0];
        assert_eq!(
            alternative.transcript,
            "Hello! How is the weather today in Paris? Everything is fine?"
        );
        let words = &alternative.words;
        assert_eq!(words.len(), 11, "each segment is split into its words");
        assert_eq!(words[0].word, "Hello!");
        assert_eq!(words[0].start, 0.0);
        assert_eq!(words[7].word, "Paris?");
        assert_eq!(words[7].end, 4.2);
        assert_eq!(words[8].word, "Everything");
        assert_eq!(words[8].start, 4.2);
        assert_eq!(words[10].end, 8.0);
        assert!(
            words
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start + 1e-9)
        );
    }
}
