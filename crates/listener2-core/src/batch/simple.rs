mod direct;
mod engines;
mod google_cloud;
mod local;

pub use engines::{AppleSpeechEngine, SoniqoEngine};

pub(super) use direct::{CHANNEL_SPLIT_METADATA_KEY, run_direct_batch_for_adapter_kind};
pub(super) use local::{
    ChannelCollapse, ResampledChannelFile, resample_audio_to_channel_files_until,
    resample_audio_to_channel_files_with, run_apple_speech_batch, run_soniqo_batch,
};

#[cfg(test)]
use super::upload::segment_plan;
#[cfg(test)]
use direct::{
    DIRECT_BATCH_TIMEOUT_CEILING, DIRECT_BATCH_TIMEOUT_FLOOR, RATE_LIMIT_BASE_DELAY,
    RATE_LIMIT_MAX_DELAY, direct_batch_timeout_for_audio, merge_channel_responses,
    merge_segment_responses, prepare_anarlog_batch_upload, rate_limit_retry_delay,
    run_channel_split_batch, run_direct_batch, run_direct_batch_with_timeout,
    uploads_channels_separately,
};
#[cfg(test)]
use local::{
    FixedSoniqoFileChunkIterator, LOCAL_BATCH_CANCELLED, MAX_LOCAL_BATCH_CHANNELS,
    SONIQO_DIARIZATION_MAX_SAMPLES, SONIQO_DIRECT_MIC_MIN_RMS, SONIQO_PARAKEET_MAX_CHUNK_SAMPLES,
    SONIQO_PROGRESS_MAX, SONIQO_PROGRESS_PLANNED, SoniqoChunkStrategy, audio_rms,
    collect_soniqo_channel_transcripts, ensure_soniqo_diarization_within_limit,
    resample_audio_to_channel_files, soniqo_batch_progress, soniqo_chunk_strategy,
    soniqo_diarization_plan_within_limit, soniqo_diarization_speaker_count, soniqo_language_hint,
};

#[cfg(test)]
mod tests;
