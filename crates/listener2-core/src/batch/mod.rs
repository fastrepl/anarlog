mod accumulator;
mod bleed;
mod consolidate;
mod diarize;
mod progressive;
mod simple;
#[cfg(test)]
mod test_fixtures;
mod upload;

use std::sync::Arc;

use owhisper_client::{AdapterKind, BatchSttAdapter, OpenAIAdapter, ZoomScribeAdapter};

use crate::{BatchEvent, BatchRuntime};

use bleed::suppress_cross_channel_bleed;
use consolidate::consolidate_hosted_speakers;
pub use diarize::KnownSpeaker;
use diarize::apply_local_diarization;
use progressive::run_progressive_batch_session;
pub use simple::{AppleSpeechEngine, SoniqoEngine};
use simple::{run_apple_speech_batch, run_direct_batch_for_adapter_kind, run_soniqo_batch};
pub use upload::remove_derived_recovery_audio;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, strum::Display, strum::EnumString)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum BatchProvider {
    Argmax,
    #[serde(rename = "whispercpp")]
    #[strum(serialize = "whispercpp")]
    WhisperLocal,
    Deepgram,
    Soniox,
    AssemblyAI,
    Fireworks,
    OpenAI,
    OpenRouter,
    Scaleway,
    SiliconFlow,
    Zai,
    Gladia,
    ElevenLabs,
    Pyannote,
    DashScope,
    Mistral,
    #[serde(rename = "zoom_scribe")]
    #[strum(serialize = "zoom_scribe")]
    ZoomScribe,
    Meta,
    #[serde(alias = "hyprnote")]
    Anarlog,
    Am,
    Soniqo,
    AppleSpeech,
    AquaVoice,
    Cartesia,
    Cohere,
    FishAudio,
    #[serde(rename = "aws_transcribe")]
    #[strum(serialize = "aws_transcribe")]
    AwsTranscribe,
    #[serde(rename = "azure_speech")]
    #[strum(serialize = "azure_speech")]
    AzureSpeech,
    #[serde(rename = "google_cloud")]
    #[strum(serialize = "google_cloud")]
    GoogleCloud,
    #[serde(rename = "google_generative_ai")]
    #[strum(serialize = "google_generative_ai")]
    GoogleGenerativeAi,
    Groq,
    RevAi,
    Speechmatics,
    Together,
    Xai,
    SmallestAI,
    WisprFlow,
}

impl BatchProvider {
    pub fn to_adapter_kind(&self) -> Option<AdapterKind> {
        match self {
            Self::Argmax => Some(AdapterKind::Argmax),
            Self::Deepgram => Some(AdapterKind::Deepgram),
            Self::Soniox => Some(AdapterKind::Soniox),
            Self::AssemblyAI => Some(AdapterKind::AssemblyAI),
            Self::Fireworks => Some(AdapterKind::Fireworks),
            Self::OpenAI => Some(AdapterKind::OpenAI),
            Self::OpenRouter => Some(AdapterKind::OpenRouter),
            Self::Scaleway => Some(AdapterKind::Scaleway),
            Self::SiliconFlow => Some(AdapterKind::SiliconFlow),
            Self::Zai => Some(AdapterKind::Zai),
            Self::Gladia => Some(AdapterKind::Gladia),
            Self::ElevenLabs => Some(AdapterKind::ElevenLabs),
            Self::Pyannote => Some(AdapterKind::Pyannote),
            Self::Mistral => Some(AdapterKind::Mistral),
            Self::ZoomScribe => Some(AdapterKind::ZoomScribe),
            Self::Meta => Some(AdapterKind::Meta),
            Self::Anarlog => Some(AdapterKind::Anarlog),
            Self::AquaVoice => Some(AdapterKind::AquaVoice),
            Self::Cartesia => Some(AdapterKind::Cartesia),
            Self::Cohere => Some(AdapterKind::Cohere),
            Self::FishAudio => Some(AdapterKind::FishAudio),
            Self::AwsTranscribe => Some(AdapterKind::AwsTranscribe),
            Self::AzureSpeech => Some(AdapterKind::AzureSpeech),
            Self::GoogleCloud => Some(AdapterKind::GoogleCloud),
            Self::GoogleGenerativeAi => Some(AdapterKind::GoogleGenerativeAi),
            Self::Groq => Some(AdapterKind::Groq),
            Self::RevAi => Some(AdapterKind::RevAi),
            Self::Speechmatics => Some(AdapterKind::Speechmatics),
            Self::Together => Some(AdapterKind::Together),
            Self::Xai => Some(AdapterKind::Xai),
            Self::SmallestAI => Some(AdapterKind::SmallestAI),
            Self::WisprFlow => Some(AdapterKind::WisprFlow),
            Self::Am | Self::WhisperLocal | Self::Soniqo | Self::AppleSpeech | Self::DashScope => {
                None
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BatchParams {
    pub session_id: String,
    pub provider: BatchProvider,
    pub file_path: String,
    #[serde(default)]
    pub model: Option<String>,
    pub base_url: String,
    pub api_key: String,
    #[serde(default)]
    pub languages: Vec<anlg_language::Language>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub num_speakers: Option<u32>,
    #[serde(default)]
    pub min_speakers: Option<u32>,
    #[serde(default)]
    pub max_speakers: Option<u32>,
    /// Voiceprints of expected participants; consulted on device to label
    /// local transcripts and to consolidate hosted ones, never sent to a
    /// provider.
    #[serde(default)]
    pub known_speakers: Vec<KnownSpeaker>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BatchRunMode {
    Direct,
    Streamed,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BatchRunOutput {
    pub session_id: String,
    pub mode: BatchRunMode,
    pub response: owhisper_interface::batch::Response,
    /// Window coverage, for engines whose windows the pipeline runs itself. In-process only.
    #[serde(skip)]
    #[cfg_attr(feature = "specta", specta(skip))]
    pub coverage: Option<anlg_transcribe_core::CoverageCounts>,
}

pub async fn run_batch(
    runtime: Arc<dyn BatchRuntime>,
    params: BatchParams,
) -> crate::Result<BatchRunOutput> {
    runtime.emit(BatchEvent::BatchStarted {
        session_id: params.session_id.clone(),
    });

    let session_id = params.session_id.clone();
    let result = run_batch_inner(runtime.clone(), params).await;

    if let Err(error) = &result {
        let (code, message) = match error {
            crate::Error::BatchFailed(failure) => (failure.code(), failure.to_string()),
            _ => (crate::BatchErrorCode::Unknown, error.to_string()),
        };

        runtime.emit(BatchEvent::BatchFailed {
            session_id,
            code,
            error: message,
        });
    } else {
        let output = result.as_ref().unwrap();

        runtime.emit(BatchEvent::BatchResponse {
            session_id: output.session_id.clone(),
            response: output.response.clone(),
            mode: output.mode,
        });
        runtime.emit(BatchEvent::BatchCompleted {
            session_id: output.session_id.clone(),
        });
    }

    result
}

/// Whether this run transcribes on-device, in which case speaker labels come
/// from the local diarizer.
pub fn uses_local_diarization(params: &BatchParams) -> bool {
    diarize::is_local_batch(params)
}

pub fn expects_progressive_batch(params: &BatchParams) -> bool {
    match params.provider {
        BatchProvider::Am | BatchProvider::OpenAI => {
            let listen_params = owhisper_interface::ListenParams {
                model: params.model.clone(),
                languages: params.languages.clone(),
                ..Default::default()
            };

            supports_progressive_batch(
                resolve_batch_adapter_kind(params, &listen_params),
                listen_params.model.as_deref(),
            )
        }
        BatchProvider::WhisperLocal => true,
        _ => false,
    }
}

async fn run_batch_inner(
    runtime: Arc<dyn BatchRuntime>,
    params: BatchParams,
) -> crate::Result<BatchRunOutput> {
    let metadata_joined = tokio::task::spawn_blocking({
        let path = params.file_path.clone();
        move || anlg_audio_utils::audio_file_metadata(path)
    })
    .await;

    let metadata_result = match metadata_joined {
        Ok(result) => result,
        Err(_err) => {
            tracing::warn!(error.type = "audio_metadata_task_join_failed", "audio_metadata_task_join_failed");
            return Err(crate::BatchFailure::AudioMetadataJoinFailed.into());
        }
    };

    let metadata = match metadata_result {
        Ok(metadata) => metadata,
        Err(err) => {
            let raw_error = err.to_string();
            let message = format_user_friendly_error(&raw_error);
            log_batch_failure("audio_metadata_read", &raw_error);
            return Err(crate::BatchFailure::AudioMetadataReadFailed { message }.into());
        }
    };

    let listen_params = build_listen_params(&params, metadata.channels, metadata.sample_rate);

    let post_process = (runtime.clone(), params.clone(), listen_params.clone());
    let mut output = match params.provider {
        BatchProvider::Am | BatchProvider::OpenAI => {
            let adapter_kind = resolve_batch_adapter_kind(&params, &listen_params);
            if supports_progressive_batch(adapter_kind, listen_params.model.as_deref()) {
                run_progressive_batch_session(runtime, params, listen_params).await
            } else {
                run_direct_batch_for_adapter_kind(runtime, adapter_kind, params, listen_params)
                    .await
            }
        }
        BatchProvider::WhisperLocal => {
            run_progressive_batch_session(runtime, params, listen_params).await
        }
        BatchProvider::Soniqo => run_soniqo_batch(runtime, params, listen_params).await,
        BatchProvider::AppleSpeech => run_apple_speech_batch(runtime, params, listen_params).await,
        BatchProvider::DashScope => Err(crate::BatchFailure::BatchCapabilityUnsupported {
            provider: batch_provider_label(BatchProvider::DashScope),
        }
        .into()),
        ref provider => {
            let adapter_kind = provider
                .to_adapter_kind()
                .expect("all non-special BatchProvider variants have an AdapterKind mapping");
            run_direct_batch_for_adapter_kind(runtime, adapter_kind, params, listen_params).await
        }
    }?;

    let (runtime, params, listen_params) = post_process;
    suppress_bleed(&params.provider, &mut output.response);
    apply_local_diarization(runtime.clone(), &params, &listen_params, &mut output).await;
    consolidate_hosted_speakers(runtime, &params, &listen_params, &mut output).await;
    Ok(output)
}

fn suppress_bleed(provider: &BatchProvider, response: &mut owhisper_interface::batch::Response) {
    suppress_cross_channel_bleed(response);
    if matches!(provider, BatchProvider::ZoomScribe) {
        ZoomScribeAdapter::default().normalize_batch_response(response);
    }
}

fn resolve_batch_adapter_kind(
    params: &BatchParams,
    listen_params: &owhisper_interface::ListenParams,
) -> AdapterKind {
    let resolved = AdapterKind::from_url_and_languages(
        &params.base_url,
        &listen_params.languages,
        listen_params.model.as_deref(),
    );
    if matches!(params.provider, BatchProvider::OpenAI) && resolved != AdapterKind::AmazonBedrock {
        AdapterKind::OpenAI
    } else {
        resolved
    }
}

fn supports_progressive_batch(adapter_kind: AdapterKind, model: Option<&str>) -> bool {
    match adapter_kind {
        AdapterKind::Argmax => true,
        AdapterKind::OpenAI => OpenAIAdapter::supports_progressive_batch_model(model),
        _ => false,
    }
}

fn build_listen_params(
    params: &BatchParams,
    channels: u8,
    sample_rate: u32,
) -> owhisper_interface::ListenParams {
    owhisper_interface::ListenParams {
        model: params.model.clone(),
        channels,
        sample_rate,
        languages: params.languages.clone(),
        keywords: params.keywords.clone(),
        num_speakers: params.num_speakers,
        min_speakers: params.min_speakers,
        max_speakers: params.max_speakers,
        mic_num_speakers: None,
        custom_query: None,
    }
}

pub(super) fn batch_provider_label(provider: BatchProvider) -> String {
    provider.to_string()
}

pub(super) fn session_span(session_id: &str) -> tracing::Span {
    let _ = session_id;
    tracing::info_span!("session")
}

pub(super) fn log_batch_failure(operation: &str, error: &str) {
    if anlg_user_error::is_user_error_text(error) {
        tracing::warn!(
            anarlog.operation = operation,
            error.type = "user_error",
            "batch_operation_rejected"
        );
    } else {
        tracing::warn!(
            anarlog.operation = operation,
            error.type = "batch_operation_failed",
            "batch_operation_failed"
        );
    }
}

pub(super) fn format_user_friendly_error(error: &str) -> String {
    let error_lower = error.to_lowercase();

    if error_lower.contains("401") || error_lower.contains("unauthorized") {
        return "Authentication failed. Please check your API key in settings.".to_string();
    }
    if error_lower.contains("403") || error_lower.contains("forbidden") {
        return "Access denied. Your API key may not have permission for this operation."
            .to_string();
    }
    if error_lower.contains("429") || error_lower.contains("rate limit") {
        return "Rate limit exceeded. Wait a few minutes or check your provider plan's quota, then try again.".to_string();
    }
    if error_lower.contains("timeout") {
        return "Connection timed out. Please check your internet connection and try again."
            .to_string();
    }
    if error_lower.contains("connection refused")
        || error_lower.contains("failed to connect")
        || error_lower.contains("network")
    {
        return "Could not connect to the transcription service. Please check your internet connection.".to_string();
    }
    if error_lower.contains("413")
        || error_lower.contains("requesttoolarge")
        || error_lower.contains("payload too large")
        || error_lower.contains("file too large")
        || error_lower.contains("upload limit")
        || error_lower.contains("audio duration")
    {
        return "This recording is too large for the selected transcription provider. Try another provider or split the recording.".to_string();
    }
    if error_lower.contains("invalid audio")
        || error_lower.contains("unsupported format")
        || error_lower.contains("codec")
    {
        return "The audio file format is not supported. Please try a different file.".to_string();
    }
    if error_lower.contains("file not found") || error_lower.contains("no such file") {
        return "Audio file not found. The recording may have been moved or deleted.".to_string();
    }

    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listen_params(model: Option<&str>) -> owhisper_interface::ListenParams {
        owhisper_interface::ListenParams {
            model: model.map(ToOwned::to_owned),
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        }
    }

    fn batch_params(provider: BatchProvider, base_url: &str) -> BatchParams {
        BatchParams {
            session_id: "session".to_string(),
            provider,
            file_path: "/tmp/audio.wav".to_string(),
            model: None,
            base_url: base_url.to_string(),
            api_key: "key".to_string(),
            languages: vec![anlg_language::ISO639::En.into()],
            keywords: vec![],
            num_speakers: None,
            min_speakers: None,
            max_speakers: None,
            known_speakers: vec![],
        }
    }

    #[test]
    fn zoom_chinese_text_stays_unspaced_after_bleed_suppression() {
        use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};

        let word = |text: &str, start: f64, channel: i32| Word {
            word: text.to_string(),
            start,
            end: start + 0.4,
            confidence: 1.0,
            channel,
            speaker: None,
            punctuated_word: Some(text.to_string()),
        };
        let channel = |transcript: &str, words: Vec<Word>| Channel {
            alternatives: vec![Alternatives {
                transcript: transcript.to_string(),
                confidence: 1.0,
                words,
            }],
        };
        let mut response = Response {
            metadata: serde_json::json!({"provider": "zoom_scribe", "model": "zoom-scribe-zh"}),
            results: Results {
                channels: vec![
                    channel(
                        "你好世界中国人",
                        vec![
                            word("你好", 0.0, 0),
                            word("世界", 0.4, 0),
                            word("中国", 3.0, 0),
                            word("人", 3.4, 0),
                        ],
                    ),
                    channel("你好世界", vec![word("你好", 0.0, 1), word("世界", 0.4, 1)]),
                ],
            },
        };

        suppress_bleed(&BatchProvider::ZoomScribe, &mut response);

        let mic = &response.results.channels[0].alternatives[0];
        let words: Vec<&str> = mic.words.iter().map(|word| word.word.as_str()).collect();
        assert_eq!(words, ["中国", "人"]);
        assert_eq!(mic.transcript, "中国人");
    }

    #[test]
    fn build_listen_params_preserves_speaker_options() {
        let mut params = batch_params(BatchProvider::Pyannote, "https://api.pyannote.ai");
        params.num_speakers = Some(3);
        params.min_speakers = Some(2);
        params.max_speakers = Some(4);

        let listen_params = build_listen_params(&params, 2, 48_000);
        assert_eq!(listen_params.num_speakers, Some(3));
        assert_eq!(listen_params.min_speakers, Some(2));
        assert_eq!(listen_params.max_speakers, Some(4));
        assert_eq!(listen_params.channels, 2);
        assert_eq!(listen_params.sample_rate, 48_000);
        assert!(listen_params.custom_query.is_none());
    }

    #[test]
    fn am_routes_each_backend_to_its_batch_mode() {
        let cases = [
            (
                "https://api.pyannote.ai",
                None,
                AdapterKind::Pyannote,
                false,
            ),
            (
                "https://api.deepgram.com/v1",
                None,
                AdapterKind::Deepgram,
                false,
            ),
            ("http://localhost:50060/v1", None, AdapterKind::Argmax, true),
            (
                "https://api.openai.com/v1",
                Some("gpt-4o-transcribe"),
                AdapterKind::OpenAI,
                true,
            ),
            (
                "https://api.openai.com/v1",
                Some("gpt-4o-transcribe-diarize"),
                AdapterKind::OpenAI,
                false,
            ),
        ];

        for (base_url, model, expected_adapter_kind, expected_progressive) in cases {
            let params = batch_params(BatchProvider::Am, base_url);
            let adapter_kind = resolve_batch_adapter_kind(&params, &listen_params(model));

            assert_eq!(adapter_kind, expected_adapter_kind);
            assert_eq!(
                supports_progressive_batch(adapter_kind, model),
                expected_progressive
            );
        }
    }

    #[test]
    fn only_local_batches_expect_progressive() {
        let cases = [
            (BatchProvider::Anarlog, "https://api.anarlog.so/stt", false),
            (BatchProvider::Am, "https://api.anarlog.so/stt", false),
            (BatchProvider::Am, "http://localhost:50060/v1", true),
            (BatchProvider::OpenAI, "http://localhost:9000/v1", true),
            (
                BatchProvider::OpenAI,
                "http://localhost:9000/v1?provider=amazon_bedrock",
                false,
            ),
        ];

        for (provider, base_url, expected) in cases {
            assert_eq!(
                expects_progressive_batch(&batch_params(provider, base_url)),
                expected
            );
        }
    }

    #[test]
    fn provider_size_limit_errors_are_explained() {
        let errors = [
            r#"UnexpectedStatus { status: 400, body: "Audio file exceeds the 25 MB multipart upload limit." }"#,
            r#"UnexpectedStatus { status: 400, body: "{\"error\":{\"message\":\"audio duration 1500.012 seconds is longer than 1400 seconds which is the maximum for this model\"}}" }"#,
        ];

        for error in errors {
            let message = format_user_friendly_error(error);
            assert!(message.starts_with("This recording is too large"));
        }
    }

    #[tokio::test]
    async fn run_batch_suppresses_stereo_bleed_for_direct_multichannel_providers() {
        let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let mut writer = hound::WavWriter::create(
            source.path(),
            hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..16_000 {
            writer.write_sample(1000_i16).unwrap();
            writer.write_sample(-1000_i16).unwrap();
        }
        writer.finalize().unwrap();

        let deepgram_body = serde_json::json!({
            "metadata": { "channels": 2 },
            "results": {
                "channels": [
                    {
                        "alternatives": [{
                            "transcript": "Sounds good. Let's ship Friday. Yeah.",
                            "confidence": 0.99,
                            "words": [
                                { "word": "sounds", "punctuated_word": "Sounds", "start": 0.0, "end": 0.3, "confidence": 0.99, "speaker": 0 },
                                { "word": "good", "punctuated_word": "good.", "start": 0.3, "end": 0.6, "confidence": 0.99, "speaker": 0 },
                                { "word": "let's", "punctuated_word": "Let's", "start": 2.08, "end": 2.35, "confidence": 0.95, "speaker": 0 },
                                { "word": "ship", "punctuated_word": "ship", "start": 2.35, "end": 2.65, "confidence": 0.95, "speaker": 0 },
                                { "word": "friday", "punctuated_word": "Friday.", "start": 2.65, "end": 3.05, "confidence": 0.95, "speaker": 0 },
                                { "word": "yeah", "punctuated_word": "Yeah.", "start": 5.05, "end": 5.35, "confidence": 0.99, "speaker": 0 }
                            ]
                        }]
                    },
                    {
                        "alternatives": [{
                            "transcript": "Let's ship Friday. Yeah",
                            "confidence": 0.99,
                            "words": [
                                { "word": "let's", "punctuated_word": "Let's", "start": 2.00, "end": 2.30, "confidence": 0.99, "speaker": 1 },
                                { "word": "ship", "punctuated_word": "ship", "start": 2.30, "end": 2.60, "confidence": 0.99, "speaker": 1 },
                                { "word": "friday", "punctuated_word": "Friday.", "start": 2.60, "end": 3.00, "confidence": 0.99, "speaker": 1 },
                                { "word": "yeah", "punctuated_word": "Yeah", "start": 5.00, "end": 5.30, "confidence": 0.99, "speaker": 1 }
                            ]
                        }]
                    }
                ]
            }
        });

        let app = axum::Router::new().fallback(move |_audio: axum::body::Bytes| {
            let body = deepgram_body.clone();
            async move { axum::Json(body) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        struct CaptureRuntime(Arc<std::sync::Mutex<Vec<BatchEvent>>>);
        impl BatchRuntime for CaptureRuntime {
            fn emit(&self, event: BatchEvent) {
                self.0.lock().unwrap().push(event);
            }
            fn is_cancelled(&self) -> bool {
                false
            }
        }

        let mut params = batch_params(BatchProvider::Deepgram, &format!("http://{address}/v1"));
        params.file_path = source.path().to_string_lossy().into_owned();
        let output = run_batch(Arc::new(CaptureRuntime(emitted.clone())), params)
            .await
            .unwrap();
        server.abort();

        let mic_alt = &output.response.results.channels[0].alternatives[0];
        let mic_words: Vec<&str> = mic_alt.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(mic_words, vec!["sounds", "good", "yeah"]);
        assert_eq!(mic_alt.transcript, "Sounds good. Yeah.");

        let remote_alt = &output.response.results.channels[1].alternatives[0];
        let remote_words: Vec<&str> = remote_alt.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(remote_words, vec!["let's", "ship", "friday", "yeah"]);

        let emitted_response = emitted
            .lock()
            .unwrap()
            .iter()
            .find_map(|event| match event {
                BatchEvent::BatchResponse { response, .. } => Some(response.clone()),
                _ => None,
            })
            .expect("BatchResponse event must be emitted");
        assert_eq!(emitted_response, output.response);
    }

    struct ErrorEvents(Arc<std::sync::atomic::AtomicUsize>);

    impl tracing::Subscriber for ErrorEvents {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::ERROR {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn a_failed_batch_returns_its_kind_without_logging_an_error_event() {
        let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let mut writer = hound::WavWriter::create(
            source.path(),
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..16_000 {
            writer.write_sample(1000_i16).unwrap();
        }
        writer.finalize().unwrap();

        let app = axum::Router::new().fallback(|_audio: axum::body::Bytes| async {
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _subscriber = tracing::subscriber::set_default(ErrorEvents(errors.clone()));
        let mut params = batch_params(BatchProvider::Deepgram, &format!("http://{address}/v1"));
        params.file_path = source.path().to_string_lossy().into_owned();
        let error = run_batch(Arc::new(test_fixtures::NeverCancelled), params)
            .await
            .unwrap_err();
        server.abort();

        assert_eq!(error.kind().as_str(), "provider_unavailable");
        assert_eq!(errors.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
