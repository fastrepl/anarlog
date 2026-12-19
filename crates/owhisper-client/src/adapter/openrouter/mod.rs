use std::path::Path;

use base64::Engine;
use owhisper_interface::ListenParams;
use owhisper_interface::batch::Response;

use crate::adapter::openai_compatible_batch::{self, OpenAICompatibleBatchConfig, transcribe};
use crate::adapter::{
    BatchFuture, BatchSttAdapter, ClientWithMiddleware, LanguageQuality, LanguageSupport,
    append_path_if_missing,
};
use crate::error::Error;

const DEFAULT_API_BASE: &str = "https://openrouter.ai/api/v1";
const DEFAULT_MODEL: &str = "openai/gpt-transcribe";
const TRANSCRIPTION_PATH: &str = "audio/transcriptions";

const RETIRED_MODELS: &[(&str, &str)] = &[
    ("x-ai/grok-stt-1.0", "x-ai/grok-stt-2.0"),
    (
        "qwen/qwen3-asr-flash-2026-02-10",
        "qwen/qwen-audio-3.1-asr-flash",
    ),
];

fn current_model(model: &str) -> &str {
    RETIRED_MODELS
        .iter()
        .find(|(retired, _)| *retired == model)
        .map_or(model, |(_, successor)| successor)
}

const APP_REFERER: &str = "https://anarlog.so";
const APP_TITLE: &str = "Anarlog";
const APP_CATEGORIES: &str = "writing-assistant,personal-agent";

pub(crate) fn with_attribution_headers(
    builder: reqwest_middleware::RequestBuilder,
) -> reqwest_middleware::RequestBuilder {
    builder
        .header("HTTP-Referer", APP_REFERER)
        .header("X-Title", APP_TITLE)
        .header("X-OpenRouter-Categories", APP_CATEGORIES)
}

#[derive(Clone, Default)]
pub struct OpenRouterAdapter;

impl OpenRouterAdapter {
    pub fn failure_message(status: u16) -> &'static str {
        match status {
            400 => {
                "OpenRouter rejected the request for this model. Pick another model, or check that it supports this kind of request."
            }
            401 => "OpenRouter didn't accept the API key. Check the OpenRouter key in Settings.",
            402 => {
                "Your OpenRouter credits or this key's spending limit ran out. Add credits or raise the key's limit on openrouter.ai."
            }
            403 => {
                "OpenRouter blocked this request. Your key's guardrails may not allow this model, provider or region, or a content filter flagged it. Pick a model listed for your key, or ask your OpenRouter admin."
            }
            404 => {
                "OpenRouter has no provider for this model that fits your privacy, provider and region settings. Pick a model listed for your key, or review your OpenRouter privacy settings."
            }
            408 => "OpenRouter timed out waiting for the model. Try again.",
            413 => "This request is too large for the selected OpenRouter model.",
            429 => "OpenRouter is rate limiting this key or model. Try again in a moment.",
            502 | 503 => {
                "The model's providers on OpenRouter are unavailable right now. Try again, or pick another model."
            }
            _ => "OpenRouter couldn't complete the request. Try again.",
        }
    }

    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }
}

impl BatchSttAdapter for OpenRouterAdapter {
    fn provider_name(&self) -> &'static str {
        "openrouter"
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
            let client = crate::http_client::create_client_without_redirects(api_base);
            transcribe_openrouter(&client, api_base, api_key, params, &path)
                .await
                .map_err(|error| match error {
                    Error::UnexpectedStatus { status, .. } => Error::UnexpectedStatus {
                        status,
                        body: Self::failure_message(status.as_u16()).into(),
                    },
                    error => error,
                })
        })
    }
}

async fn transcribe_openrouter(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    path: &Path,
) -> Result<Response, Error> {
    let model = current_model(openai_compatible_batch::resolve_model(
        params,
        DEFAULT_MODEL,
    ));
    let params = &ListenParams {
        model: Some(model.to_string()),
        ..params.clone()
    };

    match provider_options_for_model(model, params) {
        Some(request) => {
            transcribe_with_provider_options(
                client, api_base, api_key, params, path, model, request,
            )
            .await
        }
        None => {
            transcribe(
                client,
                api_base,
                api_key,
                params,
                path,
                OpenAICompatibleBatchConfig {
                    provider: "openrouter",
                    default_api_base: DEFAULT_API_BASE,
                    default_model: DEFAULT_MODEL,
                    transcription_path: TRANSCRIPTION_PATH,
                    response_format: None,
                    timestamp_field: None,
                    include_language: true,
                    include_prompt: false,
                },
            )
            .await
        }
    }
}

struct ProviderOptionsRequest {
    options: serde_json::Map<String, serde_json::Value>,
    needs_verbose_json: bool,
}

fn provider_options_for_model(
    model: &str,
    params: &ListenParams,
) -> Option<ProviderOptionsRequest> {
    match model {
        "openai/gpt-transcribe" if !params.keywords.is_empty() => {
            let mut options = serde_json::Map::new();
            options.insert(
                "openai".to_string(),
                serde_json::json!({ "keywords": params.keywords }),
            );
            Some(ProviderOptionsRequest {
                options,
                needs_verbose_json: false,
            })
        }
        "microsoft/mai-transcribe-2" | "microsoft/mai-transcribe-2.5" => {
            let mut options = serde_json::Map::new();
            options.insert(
                "azure".to_string(),
                serde_json::json!({ "diarization": { "enabled": true } }),
            );
            Some(ProviderOptionsRequest {
                options,
                needs_verbose_json: true,
            })
        }
        "x-ai/grok-stt-2.0"
            if params.num_speakers.is_some()
                || params.min_speakers.is_some()
                || params.max_speakers.is_some() =>
        {
            let mut options = serde_json::Map::new();
            options.insert("xai".to_string(), serde_json::json!({ "diarize": true }));
            Some(ProviderOptionsRequest {
                options,
                needs_verbose_json: true,
            })
        }
        "deepgram/nova-3" => {
            let mut options = serde_json::Map::new();
            options.insert(
                "deepgram".to_string(),
                serde_json::json!({ "diarize": true }),
            );
            Some(ProviderOptionsRequest {
                options,
                needs_verbose_json: true,
            })
        }
        _ => None,
    }
}

async fn transcribe_with_provider_options(
    client: &ClientWithMiddleware,
    api_base: &str,
    api_key: &str,
    params: &ListenParams,
    file_path: &Path,
    model: &str,
    request: ProviderOptionsRequest,
) -> Result<Response, Error> {
    let audio = tokio::fs::read(file_path)
        .await
        .map_err(|error| Error::AudioProcessing(error.to_string()))?;
    let format = file_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("wav");

    let mut body = serde_json::json!({
        "model": model,
        "input_audio": {
            "data": base64::engine::general_purpose::STANDARD.encode(audio),
            "format": format,
        },
        "provider": { "options": request.options },
    });

    if request.needs_verbose_json {
        body["response_format"] = serde_json::Value::String("verbose_json".to_string());
        body["timestamp_granularities"] = serde_json::json!(["segment", "word"]);
    }
    if let Some(language) = params.languages.first() {
        body["language"] = serde_json::Value::String(language.iso639().code().to_string());
    }

    let mut url: url::Url = if api_base.is_empty() {
        DEFAULT_API_BASE
            .parse()
            .expect("invalid_default_openrouter_api_base")
    } else {
        api_base.parse().map_err(|error: url::ParseError| {
            Error::AudioProcessing(format!("invalid api_base: {error}"))
        })?
    };
    append_path_if_missing(&mut url, TRANSCRIPTION_PATH);

    let response = with_attribution_headers(client.post(url.to_string()).bearer_auth(api_key))
        .json(&body)
        .send()
        .await?;

    openai_compatible_batch::parse_response("openrouter", response).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn transcribe_with(
        params: &ListenParams,
        response_json: serde_json::Value,
    ) -> (wiremock::Request, Response) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_json))
            .mount(&server)
            .await;

        let response = OpenRouterAdapter
            .transcribe_file(
                &crate::http_client::create_client(),
                &server.uri(),
                "test-key",
                params,
                anlg_data::english_1::AUDIO_PATH,
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        (requests.into_iter().next().unwrap(), response)
    }

    fn content_type(request: &wiremock::Request) -> String {
        request
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test]
    async fn saved_retired_models_are_sent_as_their_successor() {
        for (saved, sent) in [
            ("x-ai/grok-stt-1.0", "x-ai/grok-stt-2.0"),
            (
                "qwen/qwen3-asr-flash-2026-02-10",
                "qwen/qwen-audio-3.1-asr-flash",
            ),
            ("fish-audio/transcribe-1", "fish-audio/transcribe-1"),
        ] {
            let params = ListenParams {
                model: Some(saved.to_string()),
                ..Default::default()
            };

            let (request, _) =
                transcribe_with(&params, serde_json::json!({"text": "Hello."})).await;

            let body = String::from_utf8_lossy(&request.body);
            assert!(
                body.contains(&format!("\r\n\r\n{sent}\r\n")),
                "saved: {saved}"
            );
            assert!(saved == sent || !body.contains(saved), "saved: {saved}");
        }
    }

    #[tokio::test]
    async fn multipart_upload_is_used_when_no_json_path_option_is_needed() {
        for model in [
            "openai/gpt-4o-mini-transcribe",
            "openai/gpt-transcribe",
            "google/chirp-3",
            "x-ai/grok-stt-2.0",
            "mistralai/voxtral-mini-transcribe",
        ] {
            let params = ListenParams {
                model: Some(model.to_string()),
                languages: vec![anlg_language::ISO639::En.into()],
                keywords: if model == "google/chirp-3" {
                    vec!["Hyprnote".to_string()]
                } else {
                    vec![]
                },
                ..Default::default()
            };

            let (request, response) = transcribe_with(
                &params,
                serde_json::json!({"text": "Hello from OpenRouter."}),
            )
            .await;

            assert!(
                content_type(&request).starts_with("multipart/form-data"),
                "model: {model}"
            );
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains(model), "model: {model}");
            assert!(body.contains("name=\"language\""), "model: {model}");
            assert!(!body.contains("response_format"), "model: {model}");
            assert_eq!(
                response.results.channels[0].alternatives[0].transcript,
                "Hello from OpenRouter."
            );
        }
    }

    #[tokio::test]
    async fn forwards_dictionary_keywords_as_openai_provider_options_for_gpt_transcribe() {
        let params = ListenParams {
            model: Some("openai/gpt-transcribe".to_string()),
            languages: vec![anlg_language::ISO639::En.into()],
            keywords: vec!["Hyprnote".to_string(), "Anarlog".to_string()],
            ..Default::default()
        };

        let (request, _) = transcribe_with(
            &params,
            serde_json::json!({"text": "Hello from OpenRouter."}),
        )
        .await;

        assert!(content_type(&request).starts_with("application/json"));

        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "openai/gpt-transcribe");
        assert_eq!(body["language"], "en");
        assert!(!body["input_audio"]["data"].as_str().unwrap().is_empty());
        assert_eq!(body["input_audio"]["format"], "wav");
        assert!(body.get("response_format").is_none());
        assert_eq!(
            body["provider"]["options"]["openai"]["keywords"],
            serde_json::json!(["Hyprnote", "Anarlog"])
        );
    }

    #[tokio::test]
    async fn whisper_models_get_no_prompt_through_openrouter() {
        let params = ListenParams {
            model: Some("openai/whisper-large-v3-turbo".to_string()),
            keywords: vec!["Anarlog".to_string()],
            ..Default::default()
        };

        let (request, _) = transcribe_with(
            &params,
            serde_json::json!({"text": "Hello from OpenRouter."}),
        )
        .await;

        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("openai/whisper-large-v3-turbo"));
        assert!(!body.contains("name=\"prompt\""));
    }

    #[tokio::test]
    async fn diarization_routes_through_json_provider_options() {
        for (model, params_extra, option_path) in [
            (
                "microsoft/mai-transcribe-2",
                ListenParams::default(),
                &["azure", "diarization", "enabled"][..],
            ),
            (
                "microsoft/mai-transcribe-2.5",
                ListenParams::default(),
                &["azure", "diarization", "enabled"][..],
            ),
            (
                "x-ai/grok-stt-2.0",
                ListenParams {
                    num_speakers: Some(2),
                    ..Default::default()
                },
                &["xai", "diarize"][..],
            ),
            (
                "deepgram/nova-3",
                ListenParams::default(),
                &["deepgram", "diarize"][..],
            ),
        ] {
            let params = ListenParams {
                model: Some(model.to_string()),
                languages: vec![anlg_language::ISO639::En.into()],
                ..params_extra
            };

            let is_azure = model.starts_with("microsoft/mai-transcribe-");
            let response_json = if is_azure {
                serde_json::json!({
                    "text": "Hello there. Hi, how are you?",
                    "segments": [
                        { "id": 0, "start": 0.0, "end": 1.2, "text": "Hello there.", "speaker": 0 },
                        { "id": 1, "start": 1.5, "end": 3.1, "text": "Hi, how are you?", "speaker": 1 }
                    ],
                    "words": [
                        { "word": "Hello", "start": 0.0, "end": 0.4 },
                        { "word": "there.", "start": 0.4, "end": 1.2 }
                    ]
                })
            } else {
                serde_json::json!({
                    "text": "Hello there. Hi, how are you?",
                    "words": [
                        { "word": "Hello", "start": 0.0, "end": 0.4, "speaker": 0 },
                        { "word": "there.", "start": 0.4, "end": 1.2, "speaker": 1 }
                    ]
                })
            };

            let (request, response) = transcribe_with(&params, response_json).await;

            assert!(
                content_type(&request).starts_with("application/json"),
                "model: {model}"
            );

            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["response_format"], "verbose_json");
            if model != "deepgram/nova-3" {
                assert_eq!(
                    body["timestamp_granularities"],
                    serde_json::json!(["segment", "word"]),
                    "model: {model}"
                );
            }
            let mut option = &body["provider"]["options"];
            for key in option_path {
                option = &option[key];
            }
            assert_eq!(*option, true, "model: {model}");

            let words = &response.results.channels[0].alternatives[0].words;
            assert_eq!(words[0].speaker, Some(0));
            assert_eq!(words[0].channel, crate::adapter::MIXED_CAPTURE_CHANNEL);
            if !is_azure {
                assert_eq!(words[1].speaker, Some(1));
            } else {
                assert_eq!(words[1].speaker, Some(0));
            }
        }
    }

    #[tokio::test]
    async fn failures_keep_the_status_but_not_the_openrouter_body() {
        for status in [401u16, 402, 403, 404, 429, 503] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/audio/transcriptions"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(serde_json::json!({
                        "error": {
                            "code": status,
                            "message": "Key sk-or-v1-fixture blocked: synthetic meeting words",
                        }
                    })),
                )
                .mount(&server)
                .await;

            let error = OpenRouterAdapter
                .transcribe_file(
                    &crate::http_client::create_client(),
                    &server.uri(),
                    "sk-or-v1-fixture",
                    &ListenParams::default(),
                    anlg_data::english_1::AUDIO_PATH,
                )
                .await
                .unwrap_err();

            let Error::UnexpectedStatus { status: got, body } = error else {
                panic!("status {status}: unexpected error {error:?}");
            };
            assert_eq!(got.as_u16(), status);
            assert_eq!(body, OpenRouterAdapter::failure_message(status));
            assert!(body.starts_with("OpenRouter") || body.contains("OpenRouter"));
            assert!(!body.contains("sk-or") && !body.contains("meeting words"));
        }
    }

    #[tokio::test]
    async fn a_redirect_never_carries_the_key_or_audio_elsewhere() {
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "should not be reached"
            })))
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "location",
                format!("{}/audio/transcriptions", elsewhere.uri()),
            ))
            .mount(&server)
            .await;

        for model in ["openai/whisper-large-v3", "deepgram/nova-3"] {
            let error = OpenRouterAdapter
                .transcribe_file(
                    &crate::http_client::create_client(),
                    &server.uri(),
                    "sk-or-v1-fixture",
                    &ListenParams {
                        model: Some(model.into()),
                        ..Default::default()
                    },
                    anlg_data::english_1::AUDIO_PATH,
                )
                .await
                .unwrap_err();

            assert!(
                matches!(error, Error::UnexpectedStatus { status, .. } if status.as_u16() == 307),
                "{model}: {error:?}"
            );
        }
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }
}
