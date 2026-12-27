use std::future::{Future, pending};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, extract::State, http::StatusCode};
use owhisper_client::BatchSttAdapter;
use owhisper_interface::batch::Response;
use tokio::sync::Notify;

use anlg_transcribe_core::TARGET_SAMPLE_RATE;

use super::super::BatchParams;
use super::*;

#[derive(Clone, Default)]
struct HangingHttpAdapter;

impl BatchSttAdapter for HangingHttpAdapter {
    fn provider_name(&self) -> &'static str {
        "hanging-http"
    }

    fn is_supported_languages(
        &self,
        _languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        true
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        client: &'a reqwest_middleware::ClientWithMiddleware,
        api_base: &'a str,
        _api_key: &'a str,
        _params: &'a owhisper_interface::ListenParams,
        _file_path: P,
    ) -> Pin<
        Box<dyn Future<Output = std::result::Result<Response, owhisper_client::Error>> + Send + 'a>,
    > {
        Box::pin(async move {
            client.post(api_base).body("audio").send().await?;
            panic!("hanging provider unexpectedly responded");
        })
    }
}

static SEGMENT_UPLOADS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[derive(Clone, Default)]
struct RecordingAdapter;

impl BatchSttAdapter for RecordingAdapter {
    fn provider_name(&self) -> &'static str {
        "recording"
    }

    fn is_supported_languages(
        &self,
        _languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        true
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        _client: &'a reqwest_middleware::ClientWithMiddleware,
        _api_base: &'a str,
        _api_key: &'a str,
        _params: &'a owhisper_interface::ListenParams,
        file_path: P,
    ) -> Pin<
        Box<dyn Future<Output = std::result::Result<Response, owhisper_client::Error>> + Send + 'a>,
    > {
        let path = file_path.as_ref().to_path_buf();
        Box::pin(async move {
            let mut uploads = SEGMENT_UPLOADS.lock().unwrap();
            let index = uploads.len();
            uploads.push(path.to_string_lossy().into_owned());

            Ok(Response {
                metadata: serde_json::json!({ "provider": "recording" }),
                results: owhisper_interface::batch::Results {
                    channels: vec![owhisper_interface::batch::Channel {
                        alternatives: vec![owhisper_interface::batch::Alternatives {
                            transcript: format!("segment {index}"),
                            confidence: 1.0,
                            words: vec![owhisper_interface::batch::Word {
                                word: format!("segment{index}"),
                                start: 0.25,
                                end: 0.75,
                                confidence: 1.0,
                                channel: 0,
                                speaker: None,
                                punctuated_word: None,
                            }],
                        }],
                    }],
                },
            })
        })
    }
}

static RATE_LIMITED_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const RATE_LIMITED_FAILURES: usize = 2;

#[derive(Clone, Default)]
struct RateLimitedAdapter;

impl BatchSttAdapter for RateLimitedAdapter {
    fn provider_name(&self) -> &'static str {
        "rate-limited"
    }

    fn is_supported_languages(
        &self,
        _languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        true
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        _client: &'a reqwest_middleware::ClientWithMiddleware,
        _api_base: &'a str,
        _api_key: &'a str,
        _params: &'a owhisper_interface::ListenParams,
        _file_path: P,
    ) -> Pin<
        Box<dyn Future<Output = std::result::Result<Response, owhisper_client::Error>> + Send + 'a>,
    > {
        Box::pin(async move {
            let call = RATE_LIMITED_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call < RATE_LIMITED_FAILURES {
                return Err(owhisper_client::Error::UnexpectedStatus {
                    status: reqwest_middleware::reqwest::StatusCode::TOO_MANY_REQUESTS,
                    body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"7s"}]}}"#.to_string(),
                });
            }

            Ok(Response {
                metadata: serde_json::json!({ "provider": "rate-limited" }),
                results: owhisper_interface::batch::Results {
                    channels: vec![owhisper_interface::batch::Channel {
                        alternatives: vec![owhisper_interface::batch::Alternatives {
                            transcript: "recovered".to_string(),
                            confidence: 1.0,
                            words: vec![],
                        }],
                    }],
                },
            })
        })
    }
}

#[derive(Clone)]
struct HangingProviderState {
    request_started: Arc<Notify>,
    request_cancelled: Arc<Notify>,
}

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn hanging_provider(State(state): State<HangingProviderState>) -> StatusCode {
    let _cancelled = NotifyOnDrop(state.request_cancelled.clone());
    state.request_started.notify_one();
    pending::<()>().await;
    StatusCode::OK
}

fn write_test_wav(path: &Path) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    writer.write_sample(0.0f32).unwrap();
    writer.finalize().unwrap();
}

fn write_test_wav_samples(path: &Path, samples: usize) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..samples {
        writer.write_sample(0.0f32).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn direct_timeout_scales_with_audio_duration_and_is_bounded() {
    assert_eq!(
        direct_batch_timeout_for_audio(None),
        DIRECT_BATCH_TIMEOUT_FLOOR
    );
    assert_eq!(
        direct_batch_timeout_for_audio(Some(Duration::from_secs(60 * 60))),
        Duration::from_secs(2 * 60 * 60 + 5 * 60)
    );
    assert_eq!(
        direct_batch_timeout_for_audio(Some(Duration::from_secs(24 * 60 * 60))),
        DIRECT_BATCH_TIMEOUT_CEILING
    );
}

#[test]
fn segments_only_when_a_provider_limit_is_exceeded() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);
    let path = source.path().to_str().unwrap();
    let size = std::fs::metadata(source.path()).unwrap().len();
    let limit = |max_bytes, max_duration| {
        Some(owhisper_client::BatchUploadLimit {
            max_bytes,
            max_duration,
        })
    };

    assert_eq!(segment_plan(path, None, None), None);
    assert_eq!(
        segment_plan(path, None, limit(size, Duration::from_secs(60))),
        None
    );
    assert_eq!(
        segment_plan(path, None, limit(size - 1, Duration::from_secs(60))),
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        segment_plan(
            path,
            Some(Duration::from_secs(61)),
            limit(size, Duration::from_secs(60))
        ),
        Some(Duration::from_secs(60))
    );
}

#[test]
fn openai_diarize_splits_below_the_shared_openai_duration_cap() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);
    let path = source.path().to_str().unwrap();
    let size = std::fs::metadata(source.path()).unwrap().len();
    let diarize = owhisper_client::AdapterKind::OpenAI
        .batch_upload_limit(Some("gpt-4o-transcribe-diarize"))
        .unwrap();
    let transcribe = owhisper_client::AdapterKind::OpenAI
        .batch_upload_limit(Some("gpt-4o-transcribe"))
        .unwrap();
    let meeting = Some(Duration::from_secs_f64(1500.012));

    assert!(
        size < transcribe.max_bytes,
        "fixture must be size-eligible so duration is the trigger"
    );
    assert_eq!(
        segment_plan(path, Some(Duration::from_secs(1450)), Some(transcribe)),
        None
    );
    assert_eq!(
        segment_plan(path, Some(Duration::from_secs(1450)), Some(diarize)),
        Some(diarize.max_duration)
    );
    assert_eq!(
        segment_plan(path, meeting, Some(diarize)),
        Some(diarize.max_duration)
    );
    assert!(diarize.max_duration < Duration::from_secs(1400));
}

#[test]
fn merges_segment_transcripts_onto_a_single_timeline() {
    let segment = |transcript: &str, start: f64| Response {
        metadata: serde_json::json!({ "provider": "openrouter" }),
        results: owhisper_interface::batch::Results {
            channels: vec![owhisper_interface::batch::Channel {
                alternatives: vec![owhisper_interface::batch::Alternatives {
                    transcript: transcript.to_string(),
                    confidence: 1.0,
                    words: vec![owhisper_interface::batch::Word {
                        word: transcript.to_string(),
                        start,
                        end: start + 0.5,
                        confidence: 1.0,
                        channel: 0,
                        speaker: None,
                        punctuated_word: None,
                    }],
                }],
            }],
        },
    };

    let merged = merge_segment_responses(
        vec![segment("first", 1.0), segment("second", 2.0)],
        Duration::from_secs(600),
    );

    let alternative = &merged.results.channels[0].alternatives[0];
    assert_eq!(alternative.transcript, "first second");
    assert_eq!(alternative.words[0].start, 1.0);
    assert_eq!(alternative.words[1].start, 602.0);
    assert_eq!(alternative.words[1].end, 602.5);
    assert_eq!(merged.metadata["provider"], "openrouter");

    let mut first = segment("first", 1.);
    first.metadata = serde_json::json!({"provider":"scaleway","timing_source":"provider_word"});
    let mut last = segment("last", 0.);
    last.metadata = serde_json::json!({"provider":"scaleway","timing_source":"synthetic_text"});
    let mixed = merge_segment_responses(vec![first, last], Duration::from_secs(600));
    let merged = merge_channel_responses(vec![segment("mic", 0.), mixed]);
    let words = &merged.results.channels[1].alternatives[0].words;
    assert_eq!(words[1].start, 600.);
    assert_eq!(
        merged.metadata["timing_segments_by_channel"][1],
        serde_json::json!([
            {"start":0.0,"source":"provider_word"},
            {"start":600.0,"source":"synthetic_text"}
        ])
    );
}

#[test]
fn keeps_diarized_segment_speakers_distinct() {
    let segment = |label: &str, speaker: usize, start: f64| Response {
        metadata: serde_json::json!({
            "speaker_labels": [label],
            "speaker_segments": [{
                "speaker": label,
                "start": start,
                "end": start + 0.5,
            }],
        }),
        results: owhisper_interface::batch::Results {
            channels: vec![owhisper_interface::batch::Channel {
                alternatives: vec![owhisper_interface::batch::Alternatives {
                    transcript: label.to_string(),
                    confidence: 1.0,
                    words: vec![owhisper_interface::batch::Word {
                        word: label.to_string(),
                        start,
                        end: start + 0.5,
                        confidence: 1.0,
                        channel: 0,
                        speaker: Some(speaker),
                        punctuated_word: None,
                    }],
                }],
            }],
        },
    };

    let merged = merge_segment_responses(
        vec![segment("speaker_a", 0, 1.0), segment("speaker_b", 0, 2.0)],
        Duration::from_secs(600),
    );

    let alternative = &merged.results.channels[0].alternatives[0];
    assert_eq!(alternative.words[0].speaker, Some(0));
    assert_eq!(alternative.words[1].speaker, Some(1));
    assert_eq!(
        merged.metadata["speaker_labels"],
        serde_json::json!(["speaker_a", "speaker_b"])
    );
    assert_eq!(merged.metadata["speaker_segments"][0]["start"], 1.0);
    assert_eq!(merged.metadata["speaker_segments"][1]["start"], 602.0);
}

#[tokio::test]
async fn oversized_audio_is_uploaded_one_segment_at_a_time() {
    SEGMENT_UPLOADS.lock().unwrap().clear();
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize * 3);
    let size = std::fs::metadata(source.path()).unwrap().len();

    let params = BatchParams {
        session_id: "segment-test".to_string(),
        provider: super::super::BatchProvider::OpenRouter,
        file_path: source.path().to_string_lossy().into_owned(),
        model: None,
        base_url: "https://openrouter.ai/api/v1".to_string(),
        api_key: "test".to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };

    let output = run_direct_batch::<RecordingAdapter>(
        "recording",
        params,
        owhisper_interface::ListenParams::default(),
        Some(owhisper_client::BatchUploadLimit {
            max_bytes: size - 1,
            max_duration: Duration::from_secs(1),
        }),
    )
    .await
    .unwrap();

    let uploads = SEGMENT_UPLOADS.lock().unwrap().clone();
    assert_eq!(uploads.len(), 3, "3s of audio in 1s segments");
    for upload in &uploads {
        assert!(upload.ends_with(".mp3"), "segment was not re-encoded");
        assert!(!std::path::Path::new(upload).exists(), "segment leaked");
    }

    let alternative = &output.response.results.channels[0].alternatives[0];
    assert_eq!(alternative.transcript, "segment 0 segment 1 segment 2");
    assert_eq!(alternative.words[0].start, 0.25);
    assert_eq!(alternative.words[2].start, 2.25);
    assert!(source.path().exists());
}

#[tokio::test]
async fn compresses_oversized_legacy_wav_before_anarlog_upload() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);
    let source_size = std::fs::metadata(source.path()).unwrap().len();
    let max_bytes = source_size / 2;

    let upload = prepare_anarlog_batch_upload(source.path().to_str().unwrap(), max_bytes)
        .await
        .unwrap();

    assert_eq!(upload.path().extension().unwrap(), "mp3");
    assert!(std::fs::metadata(upload.path()).unwrap().len() <= max_bytes);
    assert!(source.path().exists());
}

#[tokio::test]
async fn keeps_anarlog_uploads_that_fit_without_reencoding() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav(source.path());
    let source_path = source.path().to_path_buf();
    let max_bytes = std::fs::metadata(&source_path).unwrap().len();

    let upload = prepare_anarlog_batch_upload(source_path.to_str().unwrap(), max_bytes)
        .await
        .unwrap();

    assert_eq!(upload.path(), source_path);
}

#[tokio::test]
async fn direct_provider_timeout_cancels_non_responding_request() {
    let request_started = Arc::new(Notify::new());
    let request_cancelled = Arc::new(Notify::new());
    let state = HangingProviderState {
        request_started: request_started.clone(),
        request_cancelled: request_cancelled.clone(),
    };
    let app = Router::new().fallback(hanging_provider).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let audio = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav(audio.path());
    let params = BatchParams {
        session_id: "timeout-test".to_string(),
        provider: super::super::BatchProvider::OpenAI,
        file_path: audio.path().to_string_lossy().into_owned(),
        model: Some("whisper-1".to_string()),
        base_url: format!("http://{address}/v1"),
        api_key: "test".to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };
    let request = tokio::spawn(run_direct_batch_with_timeout::<HangingHttpAdapter>(
        "hanging-http",
        params,
        owhisper_interface::ListenParams {
            model: Some("whisper-1".to_string()),
            channels: 1,
            sample_rate: TARGET_SAMPLE_RATE,
            languages: vec![anlg_language::ISO639::En.into()],
            ..Default::default()
        },
        Duration::from_secs(5),
    ));

    tokio::time::timeout(Duration::from_secs(6), request_started.notified())
        .await
        .expect("provider did not receive the request");
    let error = request
        .await
        .expect("batch task panicked")
        .expect_err("non-responding provider should time out");

    match error {
        crate::Error::BatchFailed(failure) => {
            assert_eq!(failure.code(), crate::BatchErrorCode::TimedOut);
            assert!(matches!(
                failure,
                crate::BatchFailure::DirectRequestTimedOut { .. }
            ));
        }
        other => panic!("unexpected timeout error: {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(2), request_cancelled.notified())
        .await
        .expect("provider request was not cancelled");

    server.abort();
}

#[tokio::test(start_paused = true)]
async fn rate_limited_direct_request_is_retried_until_it_succeeds() {
    RATE_LIMITED_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let audio = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav(audio.path());
    let params = BatchParams {
        session_id: "rate-limit-test".to_string(),
        provider: super::super::BatchProvider::GoogleGenerativeAi,
        file_path: audio.path().to_string_lossy().into_owned(),
        model: None,
        base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
        api_key: "test".to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };

    let started = tokio::time::Instant::now();
    let output = run_direct_batch_with_timeout::<RateLimitedAdapter>(
        "rate-limited",
        params,
        owhisper_interface::ListenParams::default(),
        DIRECT_BATCH_TIMEOUT_FLOOR,
    )
    .await
    .unwrap();

    assert_eq!(
        RATE_LIMITED_CALLS.load(std::sync::atomic::Ordering::SeqCst),
        RATE_LIMITED_FAILURES + 1
    );
    assert_eq!(
        output.response.results.channels[0].alternatives[0].transcript,
        "recovered"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(7 * RATE_LIMITED_FAILURES as u64),
        "waits the server-provided retryDelay before each retry"
    );
}

#[test]
fn rate_limit_retry_delay_backs_off_and_honors_server_hint() {
    let rate_limited = |body: &str| owhisper_client::Error::UnexpectedStatus {
        status: reqwest_middleware::reqwest::StatusCode::TOO_MANY_REQUESTS,
        body: body.to_string(),
    };

    assert_eq!(
        rate_limit_retry_delay(&rate_limited("slow down"), 0),
        Some(RATE_LIMIT_BASE_DELAY)
    );
    assert_eq!(
        rate_limit_retry_delay(&rate_limited("slow down"), 1),
        Some(RATE_LIMIT_BASE_DELAY * 2)
    );
    assert_eq!(
        rate_limit_retry_delay(&rate_limited("slow down"), 2),
        Some(RATE_LIMIT_BASE_DELAY * 4)
    );
    assert_eq!(
        rate_limit_retry_delay(&rate_limited("slow down"), 10),
        Some(RATE_LIMIT_MAX_DELAY)
    );
    assert_eq!(
        rate_limit_retry_delay(
            &rate_limited(r#"{"error":{"details":[{"retryDelay":"42.5s"}]}}"#),
            0
        ),
        Some(Duration::from_secs_f64(42.5))
    );
    assert_eq!(
        rate_limit_retry_delay(
            &rate_limited(r#"{"error":{"details":[{"retryDelay":"600s"}]}}"#),
            0
        ),
        Some(RATE_LIMIT_MAX_DELAY)
    );
    assert_eq!(
        rate_limit_retry_delay(
            &owhisper_client::Error::provider_failure_with_status(
                reqwest_middleware::reqwest::StatusCode::TOO_MANY_REQUESTS,
                "quota",
                true,
            ),
            0
        ),
        Some(RATE_LIMIT_BASE_DELAY)
    );
    assert_eq!(
        rate_limit_retry_delay(
            &owhisper_client::Error::UnexpectedStatus {
                status: reqwest_middleware::reqwest::StatusCode::BAD_REQUEST,
                body: "rate limit".to_string(),
            },
            0
        ),
        None
    );
    assert_eq!(
        rate_limit_retry_delay(&owhisper_client::Error::AudioProcessing("429".into()), 0),
        None
    );
}

#[test]
fn parakeet_batch_reads_bounded_contiguous_chunks_from_disk() {
    let file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    let total_samples = SONIQO_PARAKEET_MAX_CHUNK_SAMPLES * 2 + TARGET_SAMPLE_RATE as usize;
    write_test_wav_samples(file.path(), total_samples);
    let chunks =
        FixedSoniqoFileChunkIterator::new(file, SONIQO_PARAKEET_MAX_CHUNK_SAMPLES).unwrap();
    let mut previous_end = 0usize;
    let mut chunk_count = 0usize;

    for chunk in chunks {
        let chunk = chunk.unwrap();
        assert_eq!(chunk.sample_start, previous_end);
        assert!(chunk.samples.len() <= SONIQO_PARAKEET_MAX_CHUNK_SAMPLES);
        previous_end = chunk.sample_end;
        chunk_count += 1;
    }

    assert_eq!(chunk_count, 3);
    assert_eq!(previous_end, total_samples);
}

#[test]
fn soniqo_chunk_strategy_preserves_each_model_input_contract() {
    for model in [
        anlg_transcribe_soniqo::SoniqoModel::ParakeetStreaming,
        anlg_transcribe_soniqo::SoniqoModel::ParakeetBatch,
    ] {
        assert_eq!(
            soniqo_chunk_strategy(model),
            SoniqoChunkStrategy::Fixed {
                max_samples: SONIQO_PARAKEET_MAX_CHUNK_SAMPLES,
            }
        );
    }

    for model in [
        anlg_transcribe_soniqo::SoniqoModel::Omnilingual,
        anlg_transcribe_soniqo::SoniqoModel::Qwen3Small,
        anlg_transcribe_soniqo::SoniqoModel::Qwen3Large,
    ] {
        assert_eq!(
            soniqo_chunk_strategy(model),
            SoniqoChunkStrategy::SpeechAware
        );
    }
}

#[test]
fn channel_spooling_stops_cooperatively_when_cancelled() {
    let source_file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source_file.path(), TARGET_SAMPLE_RATE as usize);
    let source = anlg_audio_utils::source_from_path(source_file.path()).unwrap();
    let cancellation_checks = std::cell::Cell::new(0usize);

    let error = resample_audio_to_channel_files_until("source.wav", source, || {
        let current = cancellation_checks.get();
        cancellation_checks.set(current + 1);
        current > 0
    })
    .expect_err("resampling should stop after cancellation");

    assert!(error.contains(LOCAL_BATCH_CANCELLED));
    assert!(cancellation_checks.get() >= 2);
}

#[test]
fn long_exact_speaker_diarization_is_omitted_from_the_plan() {
    assert!(ensure_soniqo_diarization_within_limit(SONIQO_DIARIZATION_MAX_SAMPLES).is_ok());
    let error =
        ensure_soniqo_diarization_within_limit(SONIQO_DIARIZATION_MAX_SAMPLES + 1).unwrap_err();

    assert!(error.contains("10 minutes"));
    assert!(error.contains("without an exact speaker count"));

    let maximum_channel = [SONIQO_DIARIZATION_MAX_SAMPLES];
    assert!(soniqo_diarization_plan_within_limit(
        &maximum_channel,
        Some(2)
    ));
    let long_channel = [SONIQO_DIARIZATION_MAX_SAMPLES + 1];
    assert!(soniqo_diarization_plan_within_limit(&long_channel, None));
    assert!(!soniqo_diarization_plan_within_limit(
        &long_channel,
        Some(2)
    ));
    let long_stereo = [
        SONIQO_DIARIZATION_MAX_SAMPLES + 1,
        SONIQO_DIARIZATION_MAX_SAMPLES + 1,
    ];
    assert!(soniqo_diarization_plan_within_limit(&long_stereo, Some(2)));
    assert!(!soniqo_diarization_plan_within_limit(&long_stereo, Some(3)));
}

#[test]
fn channel_spooling_preserves_channel_order_without_retaining_audio() {
    let directory = tempfile::tempdir().unwrap();
    let source_path = directory.path().join("source.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(&source_path, spec).unwrap();
    for sample in [0.1, 0.9, 0.2, 0.8] {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    let source = anlg_audio_utils::source_from_path(&source_path).unwrap();

    let channels = resample_audio_to_channel_files(source_path.to_str().unwrap(), source).unwrap();

    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].sample_count, 2);
    assert_eq!(channels[0].file.path().parent(), Some(directory.path()));
    let read = channels
        .iter()
        .map(|channel| {
            hound::WavReader::open(channel.file.path())
                .unwrap()
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(read, vec![vec![0.1, 0.2], vec![0.9, 0.8]]);
}

#[test]
fn channel_spooling_discards_effectively_identical_duplicate_channel() {
    let directory = tempfile::tempdir().unwrap();
    let source_path = directory.path().join("source.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(&source_path, spec).unwrap();
    for sample in [0.1, 0.1001, 0.2, 0.2001] {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    let source = anlg_audio_utils::source_from_path(&source_path).unwrap();

    let channels = resample_audio_to_channel_files(source_path.to_str().unwrap(), source).unwrap();

    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].sample_count, 2);
}

#[test]
fn channel_spooling_rejects_unsupported_channel_count_before_reading_audio() {
    let source_file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    let writer = hound::WavWriter::create(
        source_file.path(),
        hound::WavSpec {
            channels: (MAX_LOCAL_BATCH_CHANNELS + 1) as u16,
            sample_rate: TARGET_SAMPLE_RATE,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    writer.finalize().unwrap();
    let source = anlg_audio_utils::source_from_path(source_file.path()).unwrap();

    let error = match resample_audio_to_channel_files("source.wav", source) {
        Ok(_) => panic!("unsupported channel count should fail"),
        Err(error) => error,
    };

    assert!(error.contains("at most 8 audio channels"));
    assert!(error.contains("declares 9"));
}

#[test]
fn direct_mic_gate_rejects_only_quiet_chunks() {
    assert!(audio_rms(&[0.0007; 100]) < SONIQO_DIRECT_MIC_MIN_RMS);
    assert!(audio_rms(&[0.0009; 100]) >= SONIQO_DIRECT_MIC_MIN_RMS);
}

#[test]
fn parakeet_batch_window_bounds_force_coreml_shape_3000() {
    let minimum_mel_frames = TARGET_SAMPLE_RATE as usize * 20 / 160 + 1;
    let maximum_mel_frames = SONIQO_PARAKEET_MAX_CHUNK_SAMPLES / 160 + 1;

    assert!(minimum_mel_frames > 2000);
    assert!(maximum_mel_frames <= 3000);
}

#[test]
fn soniqo_language_hint_uses_base_language_code() {
    assert_eq!(soniqo_language_hint(Some("de-DE")).as_deref(), Some("de"));
    assert_eq!(soniqo_language_hint(Some("en_US")).as_deref(), Some("en"));
    assert_eq!(soniqo_language_hint(Some(" fr ")).as_deref(), Some("fr"));
    assert_eq!(soniqo_language_hint(Some("")).as_deref(), None);
    assert_eq!(soniqo_language_hint(None).as_deref(), None);
}

#[test]
fn soniqo_diarization_uses_remote_count_for_system_channel() {
    assert_eq!(soniqo_diarization_speaker_count(Some(3), 2, 0), None);
    assert_eq!(soniqo_diarization_speaker_count(Some(3), 2, 1), Some(2));
}

#[test]
fn soniqo_diarization_uses_total_count_for_mono_audio() {
    assert_eq!(soniqo_diarization_speaker_count(Some(2), 1, 0), Some(2));
    assert_eq!(soniqo_diarization_speaker_count(Some(1), 1, 0), None);
    assert_eq!(soniqo_diarization_speaker_count(None, 1, 0), None);
}

#[test]
fn soniqo_progress_starts_after_chunk_planning() {
    assert_eq!(soniqo_batch_progress(0, 10), SONIQO_PROGRESS_PLANNED);
    assert_eq!(soniqo_batch_progress(0, 0), SONIQO_PROGRESS_PLANNED);
}

#[test]
fn soniqo_progress_caps_before_completion() {
    assert!((soniqo_batch_progress(5, 10) - 0.5).abs() < 1e-9);
    assert_eq!(soniqo_batch_progress(10, 10), SONIQO_PROGRESS_MAX);
    assert_eq!(soniqo_batch_progress(11, 10), SONIQO_PROGRESS_MAX);
}

#[test]
fn collect_soniqo_channel_transcripts_keeps_channel_slots() {
    let transcripts = collect_soniqo_channel_transcripts([
        Ok(anlg_transcribe_soniqo::FileTranscript::new(
            "hello".to_string(),
            1.0,
        )),
        Err("native chunk failed".to_string()),
    ])
    .unwrap();

    assert_eq!(transcripts.len(), 2);
    assert_eq!(transcripts[0].text, "hello");
    assert_eq!(transcripts[1].text, "");
}

#[test]
fn collect_soniqo_channel_transcripts_preserves_later_channel_index() {
    let transcripts = collect_soniqo_channel_transcripts([
        Err("first failed".to_string()),
        Ok(anlg_transcribe_soniqo::FileTranscript::new(
            "system audio".to_string(),
            1.0,
        )),
    ])
    .unwrap();

    let response = anlg_transcribe_soniqo::batch_response_from_channels(
        anlg_transcribe_soniqo::SoniqoModel::ParakeetBatch,
        transcripts,
    );
    let alternative = &response.results.channels[1].alternatives[0];

    assert_eq!(response.results.channels.len(), 2);
    assert_eq!(response.results.channels[0].alternatives[0].transcript, "");
    assert_eq!(alternative.transcript, "system audio");
    assert_eq!(alternative.words[0].channel, 1);
}

#[test]
fn collect_soniqo_channel_transcripts_errors_when_all_channels_fail() {
    let error = collect_soniqo_channel_transcripts([
        Err("first failed".to_string()),
        Err("second failed".to_string()),
    ])
    .unwrap_err();

    assert_eq!(error, "Soniqo failed to transcribe all 2 audio channel(s).");
}

#[tokio::test]
async fn zoom_scribe_compresses_unknown_containers_and_gateway_rejections() {
    use axum::{
        Json,
        response::{Html, IntoResponse},
        routing::post,
    };
    let app = Router::new().route(
        "/transcribe",
        post(|Json(payload): Json<serde_json::Value>| async move {
            let audio = payload["file"].as_str().unwrap();
            if audio.starts_with("data:audio/wav;base64,") {
                return (StatusCode::PAYLOAD_TOO_LARGE, Html("<html>413</html>")).into_response();
            }
            assert!(audio.starts_with("data:audio/mpeg;base64,"));
            assert_eq!(payload["config"]["channel_separation"], false);
            Json(
                serde_json::json!({"result":{"text_display":"Converted recording.","segments":[
                    {"start":0.0,"end":1.0,"text":"Converted recording.","speaker":"Speaker 1"}
                ]}}),
            )
            .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    for suffix in ["", ".wav"] {
        let source = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);
        let output = run_direct_batch_for_adapter_kind(
            Arc::new(super::super::test_fixtures::NeverCancelled),
            owhisper_client::AdapterKind::ZoomScribe,
            BatchParams {
                session_id: "zoom-conversion".into(),
                provider: super::super::BatchProvider::ZoomScribe,
                file_path: source.path().to_string_lossy().into_owned(),
                model: Some("zoom-scribe-multilingual".into()),
                base_url: format!("http://{address}"),
                api_key: "test-key".into(),
                languages: vec![],
                keywords: vec![],
                num_speakers: None,
                min_speakers: None,
                max_speakers: None,
                known_speakers: vec![],
            },
            owhisper_interface::ListenParams::default(),
        )
        .await
        .unwrap();
        let alternative = &output.response.results.channels[0].alternatives[0];
        assert_eq!(alternative.transcript, "Converted recording.");
        assert_eq!(alternative.words[0].channel, 2);
        assert!(source.path().exists());
    }
    server.abort();
}

#[tokio::test]
async fn zoom_scribe_compression_retry_keeps_the_usage_data_opt_out() {
    use axum::{Json, http::HeaderMap, response::IntoResponse, routing::post};
    let opt_outs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = opt_outs.clone();
    let app = Router::new().route(
        "/transcribe",
        post(
            move |headers: HeaderMap, Json(payload): Json<serde_json::Value>| async move {
                seen.lock().unwrap().push(
                    headers
                        .get("x-anarlog-usage-data")
                        .map(|value| value.to_str().unwrap().to_owned()),
                );
                if payload["file"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:audio/wav;")
                {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
                Json(serde_json::json!({"result":{"segments":[
                    {"start":0.0,"end":1.0,"text":"Retried.","speaker":"Speaker 1"}
                ]}}))
                .into_response()
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    anlg_host::set_first_party_api(&format!("http://{address}"));
    anlg_host::set_usage_data_shared(false);
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);
    let output = run_direct_batch_for_adapter_kind(
        Arc::new(super::super::test_fixtures::NeverCancelled),
        owhisper_client::AdapterKind::ZoomScribe,
        BatchParams {
            session_id: "zoom-usage-data".into(),
            provider: super::super::BatchProvider::ZoomScribe,
            file_path: source.path().to_string_lossy().into_owned(),
            model: Some("zoom-scribe-multilingual".into()),
            base_url: format!("http://{address}"),
            api_key: "test-key".into(),
            languages: vec![],
            keywords: vec![],
            num_speakers: None,
            min_speakers: None,
            max_speakers: None,
            known_speakers: vec![],
        },
        owhisper_interface::ListenParams::default(),
    )
    .await
    .unwrap();
    anlg_host::set_first_party_api("");
    server.abort();
    assert_eq!(
        output.response.results.channels[0].alternatives[0].transcript,
        "Retried."
    );
    assert_eq!(
        *opt_outs.lock().unwrap(),
        [Some("off".to_owned()), Some("off".to_owned())]
    );
}

#[tokio::test]
async fn zoom_scribe_preserves_stereo_through_conversion_and_413_415_retry() {
    use anlg_audio_utils::Source;
    use axum::{Json, routing::post};
    use base64::{Engine, engine::general_purpose::STANDARD};
    for rejection in [
        StatusCode::PAYLOAD_TOO_LARGE,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    ] {
        let app = Router::new().route(
            "/transcribe",
            post(move |body: axum::body::Bytes| async move {
                use axum::response::IntoResponse;
                assert!(body.len() <= 2_000_000);
                let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let audio = payload["file"].as_str().unwrap();
                if audio.starts_with("data:audio/wav;") {
                    return rejection.into_response();
                }
                assert_eq!(payload["config"]["channel_separation"], true);
                let bytes = STANDARD.decode(audio.split_once(',').unwrap().1).unwrap();
                let compressed = tempfile::Builder::new().suffix(".mp3").tempfile().unwrap();
                std::fs::write(compressed.path(), bytes).unwrap();
                let decoded = anlg_audio_utils::source_from_path(compressed.path()).unwrap();
                assert_eq!(u16::from(decoded.channels()), 2);
                Json(serde_json::json!({"result":{"segments":[
                    {"start":0.1,"end":0.4,"text":"microphone", "channel":0,"speaker":"Speaker 1"},
                    {"start":0.5,"end":0.9,"text":"system", "channel":1,"speaker":"Speaker 2"}
                ]}}))
                .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        for (suffix, seconds) in [(".unknown", 1), (".wav", 1), (".wav", 81)] {
            let source = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
            let mut wav = hound::WavWriter::create(
                source.path(),
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 16000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for i in 0..16000 * seconds {
                wav.write_sample((i % 1000) as i16).unwrap();
                wav.write_sample(-(i % 1700) as i16).unwrap();
            }
            wav.finalize().unwrap();
            let output = run_direct_batch_for_adapter_kind(
                Arc::new(super::super::test_fixtures::NeverCancelled),
                owhisper_client::AdapterKind::ZoomScribe,
                BatchParams {
                    session_id: "stereo-review".into(),
                    provider: super::super::BatchProvider::ZoomScribe,
                    file_path: source.path().to_string_lossy().into_owned(),
                    model: Some("zoom-scribe-multilingual".into()),
                    base_url: format!("http://{address}"),
                    api_key: "test-key".into(),
                    languages: vec![],
                    keywords: vec![],
                    num_speakers: None,
                    min_speakers: None,
                    max_speakers: None,
                    known_speakers: vec![],
                },
                owhisper_interface::ListenParams {
                    channels: 2,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(output.response.results.channels.len(), 2);
            for (i, text) in ["microphone", "system"].iter().enumerate() {
                let alternative = &output.response.results.channels[i].alternatives[0];
                if seconds == 81 {
                    assert_eq!(alternative.transcript, format!("{text} {text}"));
                    assert_eq!(
                        alternative.words[1].start,
                        80.0 + alternative.words[0].start
                    );
                    assert_eq!(alternative.words[1].channel, i as i32);
                } else {
                    assert_eq!(&alternative.transcript, text);
                }
                assert_eq!(alternative.words[0].channel, i as i32);
            }
            assert!(source.path().exists());
        }
        server.abort();
    }
}

static CHANNEL_UPLOADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn take_channel_uploads(key: &str) -> Vec<String> {
    CHANNEL_UPLOADS
        .lock()
        .unwrap()
        .remove(key)
        .unwrap_or_default()
}

#[derive(Clone, Default)]
struct ChannelLevelAdapter;

impl BatchSttAdapter for ChannelLevelAdapter {
    fn provider_name(&self) -> &'static str {
        "channel-level"
    }

    fn is_supported_languages(
        &self,
        _languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        true
    }

    fn transcribe_file<'a, P: AsRef<Path> + Send + 'a>(
        &'a self,
        _client: &'a reqwest_middleware::ClientWithMiddleware,
        _api_base: &'a str,
        api_key: &'a str,
        params: &'a owhisper_interface::ListenParams,
        file_path: P,
    ) -> Pin<
        Box<dyn Future<Output = std::result::Result<Response, owhisper_client::Error>> + Send + 'a>,
    > {
        let path = file_path.as_ref().to_path_buf();
        let upload_key = api_key.to_string();
        let channels = params.channels;
        Box::pin(async move {
            let mut reader = hound::WavReader::open(&path).unwrap();
            assert_eq!(reader.spec().channels, 1, "each upload must be mono");
            assert_eq!(channels, 1, "listen params must describe a mono upload");
            let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
            let level = samples.iter().sum::<f32>() / samples.len().max(1) as f32;
            let label = if level > 0.0 { "mic" } else { "system" };
            CHANNEL_UPLOADS
                .lock()
                .unwrap()
                .entry(upload_key)
                .or_default()
                .push(path.to_string_lossy().into_owned());

            Ok(Response {
                metadata: serde_json::json!({ "provider": "channel-level" }),
                results: owhisper_interface::batch::Results {
                    channels: vec![owhisper_interface::batch::Channel {
                        alternatives: vec![owhisper_interface::batch::Alternatives {
                            transcript: label.to_string(),
                            confidence: 1.0,
                            words: vec![owhisper_interface::batch::Word {
                                word: label.to_string(),
                                start: 0.25,
                                end: 0.75,
                                confidence: 1.0,
                                channel: 0,
                                speaker: None,
                                punctuated_word: None,
                            }],
                        }],
                    }],
                },
            })
        })
    }
}

fn write_stereo_test_wav(path: &Path, samples: usize, mic: f32, system: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..samples {
        writer.write_sample(mic).unwrap();
        writer.write_sample(system).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn only_downmixing_providers_upload_channels_separately() {
    use owhisper_client::AdapterKind;

    for kind in [
        AdapterKind::Groq,
        AdapterKind::Aimlapi,
        AdapterKind::Scaleway,
        AdapterKind::Together,
    ] {
        assert!(uploads_channels_separately(kind, 2), "{kind} should split");
        assert!(
            !uploads_channels_separately(kind, 1),
            "{kind} mono must not split"
        );
    }
    for kind in [
        AdapterKind::OpenRouter,
        AdapterKind::SiliconFlow,
        AdapterKind::Zai,
    ] {
        assert!(
            !uploads_channels_separately(kind, 2),
            "{kind} keeps the mixed upload"
        );
    }
}

fn write_sparse_remote_speech_wav(path: &Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    let total = TARGET_SAMPLE_RATE as usize * 10;
    let burst = TARGET_SAMPLE_RATE as usize / 5;
    for index in 0..total {
        let remote = if index < burst {
            if index % 2 == 0 { 0.02 } else { -0.02 }
        } else {
            0.0
        };
        writer.write_sample(0.0f32).unwrap();
        writer.write_sample(remote).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn hosted_split_keeps_sparse_remote_channel() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_sparse_remote_speech_wav(source.path());
    let path = source.path().to_str().unwrap();

    let local = resample_audio_to_channel_files_with(
        path,
        anlg_audio_utils::source_from_path(path).unwrap(),
        || false,
        ChannelCollapse::MeanDifference,
    )
    .unwrap();
    assert_eq!(local.len(), 1, "local heuristic collapses this recording");

    let hosted = resample_audio_to_channel_files_with(
        path,
        anlg_audio_utils::source_from_path(path).unwrap(),
        || false,
        ChannelCollapse::Identical,
    )
    .unwrap();
    assert_eq!(hosted.len(), 2, "remote speech must not be dropped");
}

#[test]
fn hosted_split_keeps_distinct_speech_under_shared_audio() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(source.path(), spec).unwrap();
    let total = TARGET_SAMPLE_RATE as usize * 10;
    let burst = TARGET_SAMPLE_RATE as usize / 5;
    for index in 0..total {
        let shared = if index % 2 == 0 { 0.5 } else { -0.5 };
        let extra = if index < burst { 0.005 } else { 0.0 };
        writer.write_sample(shared).unwrap();
        writer.write_sample(shared + extra).unwrap();
    }
    writer.finalize().unwrap();
    let path = source.path().to_str().unwrap();

    let files = resample_audio_to_channel_files_with(
        path,
        anlg_audio_utils::source_from_path(path).unwrap(),
        || false,
        ChannelCollapse::Identical,
    )
    .unwrap();
    assert_eq!(files.len(), 2, "distinct remote speech must not be dropped");
}

#[test]
fn hosted_split_collapses_duplicated_channels() {
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_stereo_test_wav(source.path(), TARGET_SAMPLE_RATE as usize, 0.25, 0.25);
    let path = source.path().to_str().unwrap();

    let files = resample_audio_to_channel_files_with(
        path,
        anlg_audio_utils::source_from_path(path).unwrap(),
        || false,
        ChannelCollapse::Identical,
    )
    .unwrap();
    assert_eq!(
        files.len(),
        1,
        "a mono capture stored as stereo uploads once"
    );
}

#[test]
fn merges_channel_responses_onto_their_recorded_channels() {
    let response = |text: &str, speaker: Option<usize>, channel: i32| Response {
        metadata: serde_json::json!({ "provider": "groq" }),
        results: owhisper_interface::batch::Results {
            channels: vec![owhisper_interface::batch::Channel {
                alternatives: vec![owhisper_interface::batch::Alternatives {
                    transcript: text.to_string(),
                    confidence: 0.9,
                    words: vec![
                        owhisper_interface::batch::Word {
                            word: format!("{text}-late"),
                            start: 2.0,
                            end: 2.5,
                            confidence: 1.0,
                            channel,
                            speaker,
                            punctuated_word: None,
                        },
                        owhisper_interface::batch::Word {
                            word: format!("{text}-early"),
                            start: 1.0,
                            end: 1.5,
                            confidence: 1.0,
                            channel,
                            speaker,
                            punctuated_word: None,
                        },
                    ],
                }],
            }],
        },
    };

    let mut mic = response("mic", None, 0);
    mic.metadata["timing_source"] = "provider_word".into();
    let mut system = response("system", Some(1), 2);
    system.metadata["timing_source"] = "provider_segment_interpolated".into();
    let merged = merge_channel_responses(vec![mic, system]);

    assert_eq!(
        merged.metadata["timing_sources_by_channel"],
        serde_json::json!(["provider_word", "provider_segment_interpolated"])
    );
    assert_eq!(merged.results.channels.len(), 2);
    assert_eq!(merged.metadata["provider"], "groq");
    assert_eq!(merged.metadata[CHANNEL_SPLIT_METADATA_KEY], true);
    for (index, expected) in ["mic", "system"].into_iter().enumerate() {
        let alternative = &merged.results.channels[index].alternatives[0];
        assert_eq!(alternative.transcript, expected);
        assert_eq!(alternative.words[0].word, format!("{expected}-early"));
        assert!(
            alternative
                .words
                .iter()
                .all(|word| word.channel == index as i32)
        );
    }
    assert_eq!(
        merged.results.channels[1].alternatives[0].words[0].speaker,
        Some(1)
    );
}

#[tokio::test]
async fn stereo_recording_is_uploaded_one_channel_at_a_time() {
    let upload_key = "stereo-recording-one-channel-at-a-time";
    let _ = take_channel_uploads(upload_key);
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_stereo_test_wav(source.path(), TARGET_SAMPLE_RATE as usize, 0.25, -0.5);

    let params = BatchParams {
        session_id: "channel-split-test".to_string(),
        provider: super::super::BatchProvider::Groq,
        file_path: source.path().to_string_lossy().into_owned(),
        model: None,
        base_url: "https://api.groq.com/openai/v1".to_string(),
        api_key: upload_key.to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };
    let listen_params = owhisper_interface::ListenParams {
        channels: 2,
        ..Default::default()
    };

    let output = run_channel_split_batch::<ChannelLevelAdapter>(
        Arc::new(super::super::test_fixtures::NeverCancelled),
        "channel-level",
        params,
        listen_params,
        None,
    )
    .await
    .unwrap();

    let uploads = take_channel_uploads(upload_key);
    assert_eq!(uploads.len(), 2, "one upload per recorded channel");
    for upload in &uploads {
        assert!(!Path::new(upload).exists(), "channel file leaked");
    }

    let channels = &output.response.results.channels;
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].alternatives[0].transcript, "mic");
    assert_eq!(channels[1].alternatives[0].transcript, "system");
    assert_eq!(channels[1].alternatives[0].words[0].channel, 1);
    assert!(source.path().exists());
}

#[tokio::test]
async fn channel_split_skips_a_digitally_silent_channel() {
    use super::super::{BatchProvider, test_fixtures};

    let upload_key = "channel-split-skips-silent-channel";
    for (mic, system, uploads, expected) in [
        (0.0, -0.5, 1, &["", "system"][..]),
        (0.25, 0.0, 1, &["mic", ""]),
        (0.0001, -0.0001, 2, &["mic", "system"]),
        (0.0, 0.0, 0, &[""]),
        (0.0, -0.00005, 0, &["", ""]),
    ] {
        let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        write_stereo_test_wav(source.path(), TARGET_SAMPLE_RATE as usize, mic, system);
        let mut params = test_fixtures::params(
            BatchProvider::Groq,
            "https://api.groq.com/openai/v1",
            source.path().to_str().unwrap(),
        );
        params.api_key = upload_key.to_string();
        let output = run_channel_split_batch::<ChannelLevelAdapter>(
            Arc::new(test_fixtures::NeverCancelled),
            "channel-level",
            params,
            owhisper_interface::ListenParams {
                channels: 2,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            take_channel_uploads(upload_key).len(),
            uploads,
            "mic={mic}, system={system}"
        );
        let channels = &output.response.results.channels;
        assert_eq!(channels.len(), expected.len());
        for (index, &text) in expected.iter().enumerate() {
            let alternative = &channels[index].alternatives[0];
            assert_eq!(alternative.transcript, text);
            if text.is_empty() {
                assert!(alternative.words.is_empty());
            } else {
                assert_eq!(alternative.words[0].channel, index as i32);
            }
        }
    }
}

#[tokio::test]
async fn channel_split_stops_before_uploading_when_cancelled() {
    struct AlwaysCancelled;
    impl crate::BatchRuntime for AlwaysCancelled {
        fn emit(&self, _event: crate::BatchEvent) {}
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    let upload_key = "channel-split-cancel-before-upload";
    let _ = take_channel_uploads(upload_key);
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_stereo_test_wav(source.path(), TARGET_SAMPLE_RATE as usize, 0.25, -0.5);

    let params = BatchParams {
        session_id: "channel-split-cancel-test".to_string(),
        provider: super::super::BatchProvider::Groq,
        file_path: source.path().to_string_lossy().into_owned(),
        model: None,
        base_url: "https://api.groq.com/openai/v1".to_string(),
        api_key: upload_key.to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };
    let listen_params = owhisper_interface::ListenParams {
        channels: 2,
        ..Default::default()
    };

    let err = run_channel_split_batch::<ChannelLevelAdapter>(
        Arc::new(AlwaysCancelled),
        "channel-level",
        params,
        listen_params,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains(LOCAL_BATCH_CANCELLED),
        "expected cancellation error, got {err}"
    );
    assert!(
        take_channel_uploads(upload_key).is_empty(),
        "cancelled channel split must not upload any channel"
    );
}

#[tokio::test]
async fn channel_split_drop_aborts_in_flight_split_and_cleans_up_temp_files() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct GateFirstSplitBlock {
        calls: Arc<AtomicUsize>,
        entered_split: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_after_drop: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        finished: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl crate::BatchRuntime for GateFirstSplitBlock {
        fn emit(&self, _event: crate::BatchEvent) {}
        fn is_cancelled(&self) -> bool {
            let call_num = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            if call_num == 3 {
                if let Some(tx) = self.entered_split.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_after_drop.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            false
        }
    }

    impl Drop for GateFirstSplitBlock {
        fn drop(&mut self) {
            if let Some(tx) = self.finished.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    }

    let upload_key = "channel-split-drop-in-flight";
    let _ = take_channel_uploads(upload_key);
    let temp_dir = tempfile::tempdir().unwrap();
    let source_path = temp_dir.path().join("stereo.wav");
    write_stereo_test_wav(&source_path, TARGET_SAMPLE_RATE as usize, 0.25, -0.5);

    let calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let runtime = Arc::new(GateFirstSplitBlock {
        calls: calls.clone(),
        entered_split: Mutex::new(Some(entered_tx)),
        release_after_drop: Mutex::new(Some(release_rx)),
        finished: Mutex::new(Some(finished_tx)),
    });

    let params = BatchParams {
        session_id: "channel-split-drop-test".to_string(),
        provider: super::super::BatchProvider::Groq,
        file_path: source_path.to_string_lossy().into_owned(),
        model: None,
        base_url: "https://api.groq.com/openai/v1".to_string(),
        api_key: upload_key.to_string(),
        languages: vec![anlg_language::ISO639::En.into()],
        keywords: vec![],
        num_speakers: None,
        min_speakers: None,
        max_speakers: None,
        known_speakers: vec![],
    };
    let listen_params = owhisper_interface::ListenParams {
        channels: 2,
        ..Default::default()
    };

    let mut fut = Box::pin(run_channel_split_batch::<ChannelLevelAdapter>(
        runtime,
        "channel-level",
        params,
        listen_params,
        None,
    ));

    tokio::select! {
        biased;
        result = &mut fut => panic!("channel split completed before drop: {result:?}"),
        _ = entered_rx => {}
    }

    drop(fut);
    release_tx.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), finished_rx)
        .await
        .expect("blocking split task should exit promptly after drop")
        .unwrap();

    assert_eq!(
        calls.load(Ordering::Acquire),
        3,
        "CancelOnDrop must abort on the first in-flight block instead of finishing all blocks"
    );
    assert!(
        take_channel_uploads(upload_key).is_empty(),
        "dropped channel split must not upload any channel"
    );
    let remaining: Vec<std::path::PathBuf> = std::fs::read_dir(temp_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        remaining,
        vec![source_path],
        "aborted split must clean up temporary channel files"
    );
}

#[tokio::test]
async fn openrouter_failures_show_guidance_instead_of_the_response_body() {
    use axum::{Json, response::IntoResponse, routing::post};
    let app = Router::new().route(
        "/api/v1/audio/transcriptions",
        post(|_audio: axum::body::Bytes| async {
            (
                StatusCode::PAYMENT_REQUIRED,
                Json(serde_json::json!({"error": {
                    "code": 402,
                    "message": "Key sk-or-v1-fixture has insufficient credits",
                }})),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let source = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    write_test_wav_samples(source.path(), TARGET_SAMPLE_RATE as usize);

    let error = run_direct_batch_for_adapter_kind(
        Arc::new(super::super::test_fixtures::NeverCancelled),
        owhisper_client::AdapterKind::OpenRouter,
        BatchParams {
            session_id: "openrouter-credits".into(),
            provider: super::super::BatchProvider::OpenRouter,
            file_path: source.path().to_string_lossy().into_owned(),
            model: Some("openai/whisper-large-v3".into()),
            base_url: format!("http://{address}/api/v1"),
            api_key: "sk-or-v1-fixture".into(),
            languages: vec![],
            keywords: vec![],
            num_speakers: None,
            min_speakers: None,
            max_speakers: None,
            known_speakers: vec![],
        },
        owhisper_interface::ListenParams {
            model: Some("openai/whisper-large-v3".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        owhisper_client::OpenRouterAdapter::failure_message(402)
    );
    assert_eq!(error.kind(), crate::BatchFailureKind::ProviderAccount);
    server.abort();
}
