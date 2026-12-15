use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use owhisper_client::{
    AdapterKind, AmazonBedrockAdapter, AnarlogAdapter, AquaVoiceAdapter, ArgmaxAdapter,
    AssemblyAIAdapter, AwsTranscribeAdapter, AzureSpeechAdapter, BatchSttAdapter, BatchUploadLimit,
    CartesiaAdapter, CohereAdapter, DeepgramAdapter, ElevenLabsAdapter, FireworksAdapter,
    FishAudioAdapter, GladiaAdapter, GoogleCloudAdapter, GoogleGenerativeAiAdapter, GroqAdapter,
    MetaAdapter, MistralAdapter, OpenAIAdapter, OpenRouterAdapter, PyannoteAdapter, RevAiAdapter,
    ScalewayAdapter, SiliconFlowAdapter, SmallestAIAdapter, SonioxAdapter, SpeechmaticsAdapter,
    TogetherAdapter, WisprFlowAdapter, XaiAdapter, ZaiAdapter, ZoomScribeAdapter,
};
use owhisper_interface::batch::{Alternatives, Channel, Response, Results};
use tracing::Instrument;

use super::super::upload::{audio_duration, segment_plan, split_batch_upload_with_channels};
use super::super::{
    BatchParams, BatchRunMode, BatchRunOutput, format_user_friendly_error, log_batch_failure,
    session_span,
};
use crate::BatchRuntime;

pub(super) const DIRECT_BATCH_TIMEOUT_FLOOR: Duration = Duration::from_secs(15 * 60);
pub(super) const DIRECT_BATCH_TIMEOUT_CEILING: Duration = Duration::from_secs(6 * 60 * 60);
const DIRECT_BATCH_TIMEOUT_BUFFER: Duration = Duration::from_secs(5 * 60);
const DIRECT_BATCH_AUDIO_DURATION_MULTIPLIER: u32 = 2;
const ANARLOG_PROXY_MAX_AUDIO_BYTES: u64 = 512 * 1024 * 1024;
// Provider quotas are mostly per-minute windows. Segmented uploads fire several
// requests back to back, so a 429 usually clears within the next minute.
const RATE_LIMIT_MAX_RETRIES: u32 = 3;
pub(super) const RATE_LIMIT_BASE_DELAY: Duration = Duration::from_secs(15);
pub(super) const RATE_LIMIT_MAX_DELAY: Duration = Duration::from_secs(90);

pub(super) enum PreparedBatchUpload {
    Original(PathBuf),
    Compressed {
        _temp_dir: tempfile::TempDir,
        path: PathBuf,
    },
}

impl PreparedBatchUpload {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Original(path) | Self::Compressed { path, .. } => path,
        }
    }
}

/// Marks a response whose channels were transcribed one upload at a time, so
/// unlabeled channels get the same on-device diarization as local providers.
pub(in crate::batch) const CHANNEL_SPLIT_METADATA_KEY: &str = "channel_split";

pub(super) fn uploads_channels_separately(adapter_kind: AdapterKind, channels: u8) -> bool {
    channels > 1
        && matches!(
            adapter_kind,
            AdapterKind::Groq | AdapterKind::Scaleway | AdapterKind::Together
        )
}

macro_rules! dispatch_batch {
    ($runtime:expr, $ak:expr, $params:expr, $lp:expr, $limit:expr,
     { $($var:ident => $adapter:ty),+ $(,)? },
     unsupported: [$($unsup:ident),* $(,)?]
    ) => {
        match $ak {
            $(AdapterKind::$var => {
                let provider = AdapterKind::$var.to_string();
                if uploads_channels_separately(AdapterKind::$var, $lp.channels) {
                    run_channel_split_batch::<$adapter>($runtime, &provider, $params, $lp, $limit)
                        .await
                } else {
                    run_direct_batch::<$adapter>(&provider, $params, $lp, $limit).await
                }
            })+
            $(AdapterKind::$unsup => {
                Err(crate::BatchFailure::DirectBatchUnsupported {
                    provider: AdapterKind::$unsup.to_string(),
                }.into())
            })*
        }
    };
}

pub(in crate::batch) async fn run_direct_batch_for_adapter_kind(
    runtime: Arc<dyn BatchRuntime>,
    adapter_kind: AdapterKind,
    params: BatchParams,
    listen_params: owhisper_interface::ListenParams,
) -> crate::Result<BatchRunOutput> {
    if adapter_kind == AdapterKind::Anarlog {
        return run_anarlog_batch(params, listen_params).await;
    }
    if adapter_kind == AdapterKind::GoogleCloud {
        return super::google_cloud::run(params, listen_params).await;
    }

    let limit = adapter_kind.batch_upload_limit(listen_params.model.as_deref());

    dispatch_batch!(runtime, adapter_kind, params, listen_params, limit, {
        Argmax => ArgmaxAdapter,
        Cartesia => CartesiaAdapter,
        Deepgram => DeepgramAdapter,
        Soniox => SonioxAdapter,
        AssemblyAI => AssemblyAIAdapter,
        Fireworks => FireworksAdapter,
        OpenAI => OpenAIAdapter,
        AmazonBedrock => AmazonBedrockAdapter,
        OpenRouter => OpenRouterAdapter,
        Scaleway => ScalewayAdapter,
        SiliconFlow => SiliconFlowAdapter,
        Zai => ZaiAdapter,
        Gladia => GladiaAdapter,
        ElevenLabs => ElevenLabsAdapter,
        Pyannote => PyannoteAdapter,
        Mistral => MistralAdapter,
        ZoomScribe => ZoomScribeAdapter,
        Meta => MetaAdapter,
        Anarlog => AnarlogAdapter,
        AquaVoice => AquaVoiceAdapter,
        Cohere => CohereAdapter,
        FishAudio => FishAudioAdapter,
        AwsTranscribe => AwsTranscribeAdapter,
        AzureSpeech => AzureSpeechAdapter,
        GoogleCloud => GoogleCloudAdapter,
        GoogleGenerativeAi => GoogleGenerativeAiAdapter,
        Groq => GroqAdapter,
        RevAi => RevAiAdapter,
        Speechmatics => SpeechmaticsAdapter,
        Together => TogetherAdapter,
        Xai => XaiAdapter,
        SmallestAI => SmallestAIAdapter,
        WisprFlow => WisprFlowAdapter,
    }, unsupported: [DashScope, Nari, Inworld, Gradium, Modulate, Alebex, Nvidia])
}

async fn run_anarlog_batch(
    mut params: BatchParams,
    listen_params: owhisper_interface::ListenParams,
) -> crate::Result<BatchRunOutput> {
    let upload =
        prepare_anarlog_batch_upload(&params.file_path, ANARLOG_PROXY_MAX_AUDIO_BYTES).await?;
    params.file_path = upload.path().to_string_lossy().into_owned();
    run_direct_batch::<AnarlogAdapter>(
        &AdapterKind::Anarlog.to_string(),
        params,
        listen_params,
        None,
    )
    .await
}

pub(super) async fn prepare_anarlog_batch_upload(
    file_path: &str,
    max_bytes: u64,
) -> crate::Result<PreparedBatchUpload> {
    let source_path = PathBuf::from(file_path);
    let source_size = tokio::fs::metadata(&source_path).await?.len();
    if source_size <= max_bytes {
        return Ok(PreparedBatchUpload::Original(source_path));
    }

    let is_wav = source_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"));
    if !is_wav {
        return Err(crate::BatchFailure::DirectRequestFailed {
            provider: AdapterKind::Anarlog.to_string(),
            kind: crate::BatchFailureKind::InputTooLarge,
            message:
                "This recording is too large for cloud transcription. Convert it to MP3 and try again."
                    .to_string(),
        }
        .into());
    }

    let temp_dir =
        super::super::upload::temporary_audio_directory(file_path).map_err(|_error| {
            tracing::warn!(
                error.type = "temp_dir_create_failed",
                "large_batch_audio_temp_dir_failed"
            );
            crate::BatchFailure::DirectRequestFailed {
                provider: AdapterKind::Anarlog.to_string(),
                kind: crate::BatchFailureKind::Internal,
                message: "Anarlog couldn't prepare this large recording for transcription."
                    .to_string(),
            }
        })?;
    let encoded_path = temp_dir.path().join("audio.mp3");
    let encode_source = source_path.clone();
    let encode_target = encoded_path.clone();
    tokio::task::spawn_blocking(move || anlg_mp3::encode_wav(&encode_source, &encode_target))
        .await
        .map_err(|_error| {
            tracing::warn!(
                error.type = "local_task_join_failed",
                "large_batch_audio_encode_task_failed"
            );
            crate::BatchFailure::DirectRequestFailed {
                provider: AdapterKind::Anarlog.to_string(),
                kind: crate::BatchFailureKind::Internal,
                message: "Anarlog couldn't prepare this large recording for transcription."
                    .to_string(),
            }
        })?
        .map_err(|_error| {
            tracing::warn!(
                error.type = "audio_encode_failed",
                "large_batch_audio_encode_failed"
            );
            crate::BatchFailure::DirectRequestFailed {
                provider: AdapterKind::Anarlog.to_string(),
                kind: crate::BatchFailureKind::Internal,
                message: "Anarlog couldn't prepare this large recording for transcription."
                    .to_string(),
            }
        })?;

    let encoded_size = tokio::fs::metadata(&encoded_path).await?.len();
    if encoded_size > max_bytes {
        return Err(crate::BatchFailure::DirectRequestFailed {
            provider: AdapterKind::Anarlog.to_string(),
            kind: crate::BatchFailureKind::InputTooLarge,
            message:
                "This recording is too large for cloud transcription. Split it into smaller files and try again."
                    .to_string(),
        }
        .into());
    }

    tracing::info!(
        source_size,
        encoded_size,
        "large_batch_audio_compressed_for_upload"
    );

    Ok(PreparedBatchUpload::Compressed {
        _temp_dir: temp_dir,
        path: encoded_path,
    })
}

pub(super) async fn run_direct_batch<A: BatchSttAdapter>(
    provider: &str,
    params: BatchParams,
    listen_params: owhisper_interface::ListenParams,
    limit: Option<BatchUploadLimit>,
) -> crate::Result<BatchRunOutput> {
    let audio_duration = audio_duration(&params.file_path);
    let timeout = direct_batch_timeout_for_audio(audio_duration);

    let adapter = A::default();
    let unsupported_container = adapter
        .accepted_audio_extensions()
        .is_some_and(|extensions| {
            !Path::new(&params.file_path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    extensions
                        .iter()
                        .any(|accepted| ext.eq_ignore_ascii_case(accepted))
                })
        });
    let plan = segment_plan(&params.file_path, audio_duration, limit)
        .map(|duration| {
            adapter
                .compression_retry_duration()
                .map_or(duration, |compression| duration.min(compression))
        })
        .or_else(|| {
            unsupported_container
                .then(|| adapter.compression_retry_duration())
                .flatten()
        });
    match plan {
        Some(segment_duration) => {
            run_segmented_batch::<A>(provider, params, listen_params, segment_duration, timeout)
                .await
        }
        None => run_direct_batch_with_timeout::<A>(provider, params, listen_params, timeout).await,
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Splits a multichannel recording into one mono file per channel, transcribes
/// each through the normal direct path (segmenting oversized channels as
/// usual), and returns a response with one transcript channel per recorded
/// channel.
pub(super) async fn run_channel_split_batch<A: BatchSttAdapter>(
    runtime: Arc<dyn BatchRuntime>,
    provider: &str,
    params: BatchParams,
    mut listen_params: owhisper_interface::ListenParams,
    limit: Option<BatchUploadLimit>,
) -> crate::Result<BatchRunOutput> {
    let source_path = params.file_path.clone();
    let drop_cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(drop_cancelled.clone());
    let split_runtime = runtime.clone();
    let split_drop_cancelled = drop_cancelled.clone();
    let split = tokio::task::spawn_blocking(move || {
        let is_cancelled =
            || split_runtime.is_cancelled() || split_drop_cancelled.load(Ordering::Acquire);
        if is_cancelled() {
            return Err(super::local::LOCAL_BATCH_CANCELLED.to_string());
        }
        let source = anlg_audio_utils::source_from_path(&source_path).map_err(|e| e.to_string())?;
        super::resample_audio_to_channel_files_with(
            &source_path,
            source,
            is_cancelled,
            super::ChannelCollapse::Identical,
        )
    })
    .await;
    let channel_files = match split {
        Ok(Ok(files)) => files,
        Ok(Err(message)) => {
            log_batch_failure("channel_split", &message);
            return Err(crate::BatchFailure::DirectRequestFailed {
                provider: provider.to_string(),
                kind: crate::BatchFailureKind::AudioUnreadable,
                message: format_user_friendly_error(&message),
            }
            .into());
        }
        Err(_) => {
            tracing::warn!(
                error.type = "channel_split_task_join_failed",
                "channel_split_task_join_failed"
            );
            return Err(crate::BatchFailure::DirectRequestFailed {
                provider: provider.to_string(),
                kind: crate::BatchFailureKind::Internal,
                message: "Could not split the recording into channels.".to_string(),
            }
            .into());
        }
    };

    listen_params.channels = 1;
    let mut responses = Vec::with_capacity(channel_files.len());
    for channel_file in &channel_files {
        if runtime.is_cancelled() {
            return Err(crate::BatchFailure::DirectRequestFailed {
                provider: provider.to_string(),
                kind: crate::BatchFailureKind::Cancelled,
                message: super::local::LOCAL_BATCH_CANCELLED.to_string(),
            }
            .into());
        }
        if channel_file.is_digital_silence() {
            responses.push(Response {
                metadata: serde_json::Value::Null,
                results: Results { channels: vec![] },
            });
            continue;
        }
        let mut channel_params = params.clone();
        channel_params.file_path = channel_file.file.path().to_string_lossy().into_owned();
        let output =
            run_direct_batch::<A>(provider, channel_params, listen_params.clone(), limit).await?;
        responses.push(output.response);
    }

    Ok(BatchRunOutput {
        session_id: params.session_id,
        mode: BatchRunMode::Direct,
        response: merge_channel_responses(responses),
        coverage: None,
    })
}

/// Combines per-channel responses into one multichannel response. Every word
/// is moved onto its recorded channel; providers report channel 0 (or the
/// mixed-capture channel for diarized words) because each upload was mono.
/// Cross-channel speaker bleed is suppressed uniformly in `run_batch_inner` so
/// every multichannel provider runs the same single pass.
pub(super) fn merge_channel_responses(responses: Vec<Response>) -> Response {
    let mut metadata = serde_json::Value::Null;
    let mut channels = Vec::with_capacity(responses.len());
    let mut timing_sources = Vec::with_capacity(responses.len());
    let mut timing_segments = Vec::with_capacity(responses.len());

    for (index, response) in responses.into_iter().enumerate() {
        timing_sources.push(response.metadata["timing_source"].clone());
        timing_segments.push(response.metadata["timing_segments_by_channel"][0].clone());
        if metadata.is_null() {
            metadata = response.metadata;
        }
        let channel_index = i32::try_from(index).unwrap_or(i32::MAX);
        let mut transcripts = Vec::new();
        let mut words = Vec::new();
        let mut confidence = None;
        for channel in response.results.channels {
            for alternative in channel.alternatives.into_iter().take(1) {
                if !alternative.transcript.trim().is_empty() {
                    transcripts.push(alternative.transcript.trim().to_string());
                }
                confidence.get_or_insert(alternative.confidence);
                words.extend(alternative.words.into_iter().map(|mut word| {
                    word.channel = channel_index;
                    word
                }));
            }
        }
        words.sort_by(|a, b| a.start.total_cmp(&b.start));
        channels.push(Channel {
            alternatives: vec![Alternatives {
                transcript: transcripts.join(" "),
                confidence: confidence.unwrap_or(1.0),
                words,
            }],
        });
    }

    if !metadata.is_object() {
        metadata = serde_json::json!({});
    }
    metadata[CHANNEL_SPLIT_METADATA_KEY] = serde_json::Value::Bool(true);
    if timing_sources.iter().any(serde_json::Value::is_string) {
        metadata["timing_sources_by_channel"] = timing_sources.into();
    }
    if timing_segments.iter().any(serde_json::Value::is_array) {
        metadata["timing_segments_by_channel"] = timing_segments.into();
    }

    Response {
        metadata,
        results: Results { channels },
    }
}

async fn run_segmented_batch<A: BatchSttAdapter>(
    provider: &str,
    params: BatchParams,
    mut listen_params: owhisper_interface::ListenParams,
    segment_duration: Duration,
    timeout: Duration,
) -> crate::Result<BatchRunOutput> {
    if !A::default().preserve_upload_channels() {
        listen_params.channels = 1;
    }
    let segments = split_batch_upload_with_channels(
        &params.file_path,
        segment_duration,
        provider,
        listen_params.channels,
    )
    .await?;

    let mut responses = Vec::with_capacity(segments.paths().len());
    for path in segments.paths() {
        let mut segment_params = params.clone();
        segment_params.file_path = path.to_string_lossy().into_owned();

        let output = run_direct_batch_with_timeout::<A>(
            provider,
            segment_params,
            listen_params.clone(),
            timeout,
        )
        .await?;
        responses.push(output.response);
    }

    let mut response = merge_segment_responses(responses, segment_duration);
    A::default().normalize_batch_response(&mut response);
    Ok(BatchRunOutput {
        session_id: params.session_id,
        mode: BatchRunMode::Direct,
        response,
        coverage: None,
    })
}

/// Segments are transcribed independently, so their timestamps restart at zero.
pub(super) fn merge_segment_responses(
    responses: Vec<Response>,
    segment_duration: Duration,
) -> Response {
    let channel_count = responses
        .iter()
        .map(|response| response.results.channels.len())
        .max()
        .unwrap_or(1);
    if channel_count > 1 {
        let mut grouped: Vec<Vec<Response>> = (0..channel_count).map(|_| Vec::new()).collect();
        for response in responses {
            let mut channels = response.results.channels.into_iter();
            for group in &mut grouped {
                group.push(Response {
                    metadata: response.metadata.clone(),
                    results: Results {
                        channels: channels.next().into_iter().collect(),
                    },
                });
            }
        }
        let mut merged = grouped
            .into_iter()
            .map(|group| merge_segment_responses(group, segment_duration));
        let mut response = merged.next().expect("at least two channels");
        for next in merged {
            response.results.channels.extend(next.results.channels);
        }
        return response;
    }
    let mut metadata = serde_json::Value::Null;
    let mut speaker_labels = Vec::new();
    let mut speaker_segments = Vec::new();
    let mut timing_segments = Vec::new();
    let mut speaker_offset = 0;
    let mut transcripts: Vec<String> = Vec::new();
    let mut words = Vec::new();

    for (index, response) in responses.into_iter().enumerate() {
        let offset = segment_duration.as_secs_f64() * index as f64;
        if let Some(intervals) = response.metadata["timing_segments_by_channel"][0].as_array() {
            for interval in intervals {
                if let Some(start) = interval["start"].as_f64() {
                    timing_segments.push(
                        serde_json::json!({"start": start + offset, "source": interval["source"]}),
                    );
                }
            }
        } else if response.metadata["provider"] == "scaleway"
            && let Some(source) = response.metadata["timing_source"].as_str()
        {
            timing_segments.push(serde_json::json!({"start": offset, "source": source}));
        }
        let segment_speaker_labels = response
            .metadata
            .get("speaker_labels")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        speaker_labels.extend(segment_speaker_labels.iter().cloned());
        speaker_segments.extend(
            response
                .metadata
                .get("speaker_segments")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .cloned()
                .map(|mut segment| {
                    for field in ["start", "end"] {
                        if let Some(value) = segment.get_mut(field)
                            && let Some(time) = value.as_f64()
                        {
                            *value = serde_json::json!(time + offset);
                        }
                    }
                    segment
                }),
        );
        if metadata.is_null() {
            metadata = response.metadata;
        }

        let Some(alternative) = response
            .results
            .channels
            .into_iter()
            .next()
            .and_then(|channel| channel.alternatives.into_iter().next())
        else {
            continue;
        };

        let transcript = alternative.transcript.trim();
        if !transcript.is_empty() {
            transcripts.push(transcript.to_string());
        }
        let segment_speaker_count = alternative
            .words
            .iter()
            .filter_map(|word| word.speaker)
            .max()
            .map_or(0, |speaker| speaker + 1)
            .max(segment_speaker_labels.len());
        words.extend(alternative.words.into_iter().map(|mut word| {
            word.start += offset;
            word.end += offset;
            word.speaker = word.speaker.map(|speaker| speaker + speaker_offset);
            word
        }));
        speaker_offset += segment_speaker_count;
    }

    if let Some(object) = metadata.as_object_mut() {
        if !timing_segments.is_empty() {
            object.insert(
                "timing_segments_by_channel".into(),
                serde_json::json!([timing_segments]),
            );
        }
        if !speaker_labels.is_empty() {
            object.insert(
                "speaker_labels".to_string(),
                serde_json::Value::Array(speaker_labels),
            );
        }
        if !speaker_segments.is_empty() {
            object.insert(
                "speaker_segments".to_string(),
                serde_json::Value::Array(speaker_segments),
            );
        }
    }

    Response {
        metadata: if metadata.is_null() {
            serde_json::json!({})
        } else {
            metadata
        },
        results: Results {
            channels: vec![Channel {
                alternatives: vec![Alternatives {
                    transcript: transcripts.join(" "),
                    confidence: 1.0,
                    words,
                }],
            }],
        },
    }
}

pub(super) async fn run_direct_batch_with_timeout<A: BatchSttAdapter>(
    provider: &str,
    params: BatchParams,
    listen_params: owhisper_interface::ListenParams,
    timeout: Duration,
) -> crate::Result<BatchRunOutput> {
    let span = session_span(&params.session_id);

    async {
        let client = owhisper_client::BatchClient::<A>::builder()
            .api_base(params.base_url.clone())
            .api_key(params.api_key.clone())
            .params(listen_params.clone())
            .request_headers(anlg_host::usage_data_headers)
            .build();

        tracing::debug!("transcribing file");
        let response = match tokio::time::timeout(
            timeout,
            transcribe_with_compression_retry(&client, provider, &params, &listen_params),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => {
                let raw_error = format!("{err:?}");
                let message = format_user_friendly_error(&raw_error);
                log_batch_failure("direct_batch_transcription", &raw_error);
                return Err(crate::BatchFailure::DirectRequestFailed {
                    provider: provider.to_string(),
                    kind: (&err).into(),
                    message,
                }
                .into());
            }
            Err(_) => {
                tracing::warn!(
                    timeout_seconds = timeout.as_secs(),
                    "batch transcription timed out"
                );
                return Err(crate::BatchFailure::DirectRequestTimedOut {
                    provider: provider.to_string(),
                    timeout_seconds: timeout.as_secs(),
                }
                .into());
            }
        };
        tracing::info!("batch transcription completed");

        Ok(BatchRunOutput {
            session_id: params.session_id,
            mode: BatchRunMode::Direct,
            response,
            coverage: None,
        })
    }
    .instrument(span)
    .await
}

async fn transcribe_with_compression_retry<A: BatchSttAdapter>(
    client: &owhisper_client::BatchClient<A>,
    provider: &str,
    params: &BatchParams,
    listen_params: &owhisper_interface::ListenParams,
) -> Result<Response, owhisper_client::Error> {
    let result = transcribe_with_rate_limit_retry(client, &params.file_path).await;
    let rejected_audio = matches!(&result, Err(owhisper_client::Error::RequestTooLarge { .. }))
        || matches!(
            &result, Err(owhisper_client::Error::UnexpectedStatus { status, .. }) if matches!(status.as_u16(), 413 | 415)
        );
    let Some(duration) = A::default()
        .compression_retry_duration()
        .filter(|_| rejected_audio)
    else {
        return result;
    };
    let mut retry_params = listen_params.clone();
    if !A::default().preserve_upload_channels() {
        retry_params.channels = 1;
    }
    let compressed = split_batch_upload_with_channels(
        &params.file_path,
        duration,
        provider,
        retry_params.channels,
    )
    .await
    .map_err(|_| {
        owhisper_client::Error::AudioProcessing(
            "Anarlog couldn't compress this recording for transcription.".into(),
        )
    })?;
    let retry_client = owhisper_client::BatchClient::<A>::builder()
        .api_base(params.base_url.clone())
        .api_key(params.api_key.clone())
        .params(retry_params)
        .request_headers(anlg_host::usage_data_headers)
        .build();
    let mut responses = Vec::with_capacity(compressed.paths().len());
    for path in compressed.paths() {
        responses
            .push(transcribe_with_rate_limit_retry(&retry_client, &path.to_string_lossy()).await?);
    }
    let mut response = merge_segment_responses(responses, duration);
    A::default().normalize_batch_response(&mut response);
    Ok(response)
}

async fn transcribe_with_rate_limit_retry<A: BatchSttAdapter>(
    client: &owhisper_client::BatchClient<A>,
    file_path: &str,
) -> Result<Response, owhisper_client::Error> {
    let mut attempt = 0;
    loop {
        let error = match client.transcribe_file(file_path).await {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if attempt >= RATE_LIMIT_MAX_RETRIES {
            return Err(error);
        }
        let Some(delay) = rate_limit_retry_delay(&error, attempt) else {
            return Err(error);
        };
        attempt += 1;
        tracing::warn!(
            attempt,
            delay_seconds = delay.as_secs(),
            "batch transcription rate limited, retrying"
        );
        tokio::time::sleep(delay).await;
    }
}

pub(super) fn rate_limit_retry_delay(
    error: &owhisper_client::Error,
    attempt: u32,
) -> Option<Duration> {
    let body = match error {
        owhisper_client::Error::UnexpectedStatus { status, body } if status.as_u16() == 429 => {
            Some(body.as_str())
        }
        owhisper_client::Error::ProviderFailure {
            status: Some(status),
            ..
        } if status.as_u16() == 429 => None,
        _ => return None,
    };
    let backoff = RATE_LIMIT_BASE_DELAY.saturating_mul(2u32.saturating_pow(attempt));
    let delay = body.and_then(server_retry_delay).unwrap_or(backoff);
    Some(delay.min(RATE_LIMIT_MAX_DELAY))
}

/// Google APIs return `google.rpc.RetryInfo` in the 429 body, e.g.
/// `{"error":{"details":[{"retryDelay":"37s"}]}}`.
fn server_retry_delay(body: &str) -> Option<Duration> {
    let payload: serde_json::Value = serde_json::from_str(body).ok()?;
    payload
        .pointer("/error/details")?
        .as_array()?
        .iter()
        .find_map(|detail| detail.get("retryDelay"))
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.strip_suffix('s'))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(Duration::from_secs_f64)
}

pub(super) fn direct_batch_timeout_for_audio(audio_duration: Option<Duration>) -> Duration {
    let timeout = audio_duration
        .map(|duration| {
            duration
                .saturating_mul(DIRECT_BATCH_AUDIO_DURATION_MULTIPLIER)
                .saturating_add(DIRECT_BATCH_TIMEOUT_BUFFER)
        })
        .unwrap_or(DIRECT_BATCH_TIMEOUT_FLOOR);

    timeout
        .max(DIRECT_BATCH_TIMEOUT_FLOOR)
        .min(DIRECT_BATCH_TIMEOUT_CEILING)
}

#[cfg(test)]
mod review_tests {
    use super::*;
    #[test]
    fn segmented_stereo_merge_keeps_both_channels_and_separate_speaker_offsets() {
        let response = |index| Response {
            metadata: serde_json::json!({}),
            results: Results {
                channels: (0..2)
                    .map(|channel| Channel {
                        alternatives: vec![Alternatives {
                            transcript: format!("chunk{index}-channel{channel}"),
                            confidence: 1.0,
                            words: vec![owhisper_interface::batch::Word {
                                word: "word".into(),
                                punctuated_word: None,
                                start: 0.2,
                                end: 0.5,
                                confidence: 1.0,
                                speaker: Some(1),
                                channel,
                            }],
                        }],
                    })
                    .collect(),
            },
        };
        let merged =
            merge_segment_responses(vec![response(0), response(1)], Duration::from_secs(10));
        assert_eq!(merged.results.channels.len(), 2);
        for (i, channel) in merged.results.channels.iter().enumerate() {
            let alternative = &channel.alternatives[0];
            assert_eq!(
                alternative.transcript,
                format!("chunk0-channel{i} chunk1-channel{i}")
            );
            assert_eq!(alternative.words[1].start, 10.2);
            assert_eq!(alternative.words[1].channel, i as i32);
            assert_ne!(alternative.words[0].speaker, alternative.words[1].speaker);
        }
    }
}
