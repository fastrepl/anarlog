use std::path::PathBuf;
use std::time::Duration;

use anlg_audio_utils::Source;
use owhisper_client::BatchUploadLimit;

pub(in crate::batch) const CHANNEL_FILE_PREFIX: &str = "anarlog_channel_";

pub(in crate::batch) fn is_recovery_directory(path: &std::path::Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == "audio-recovery")
}

pub fn remove_derived_recovery_audio(recovery: &std::path::Path) -> std::io::Result<usize> {
    match std::fs::symlink_metadata(recovery) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the recovery folder is not a directory",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    let entries = std::fs::read_dir(recovery)?;
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let kind = entry.file_type()?;
        let result =
            if kind.is_file() && name.starts_with(CHANNEL_FILE_PREFIX) && name.ends_with(".wav") {
                std::fs::remove_file(entry.path())
            } else if kind.is_dir() && name.starts_with(".tmp") {
                std::fs::remove_dir_all(entry.path())
            } else {
                continue;
            };
        match result {
            Ok(()) => removed += 1,
            Err(error) => tracing::warn!(%error, "could not remove temporary recovery audio"),
        }
    }
    Ok(removed)
}

pub(in crate::batch) fn temporary_audio_directory(
    source: &str,
) -> std::io::Result<tempfile::TempDir> {
    let parent = std::path::Path::new(source).parent();
    if let Some(parent) = parent
        && is_recovery_directory(parent)
    {
        // Derived audio must share the capture's deletion boundary, including
        // cancellation while a blocking encoder is still finishing.
        tempfile::tempdir_in(parent)
    } else {
        tempfile::tempdir()
    }
}

pub(super) fn audio_duration(file_path: &str) -> Option<Duration> {
    anlg_audio_utils::source_from_path(file_path)
        .ok()
        .and_then(|source| source.total_duration())
}

/// Recordings past a provider's upload cap or per-request duration cap are
/// re-encoded as mono MP3 segments and sent one request at a time.
pub(super) fn segment_plan(
    file_path: &str,
    audio_duration: Option<Duration>,
    limit: Option<BatchUploadLimit>,
) -> Option<Duration> {
    let limit = limit?;
    let size = std::fs::metadata(file_path).ok()?.len();
    let too_long = audio_duration.is_some_and(|duration| duration > limit.max_duration);

    (size > limit.max_bytes || too_long).then_some(limit.max_duration)
}

pub(super) struct SegmentedUpload {
    _temp_dir: tempfile::TempDir,
    paths: Vec<PathBuf>,
}

impl SegmentedUpload {
    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

pub(super) async fn split_batch_upload(
    file_path: &str,
    segment_duration: Duration,
    provider: &str,
) -> crate::Result<SegmentedUpload> {
    split_batch_upload_with_channels(file_path, segment_duration, provider, 1).await
}

pub(super) async fn split_batch_upload_with_channels(
    file_path: &str,
    segment_duration: Duration,
    provider: &str,
    channels: u8,
) -> crate::Result<SegmentedUpload> {
    let failure = |kind, message: &str| crate::BatchFailure::DirectRequestFailed {
        provider: provider.to_string(),
        kind,
        message: message.to_string(),
    };

    let temp_dir = temporary_audio_directory(file_path).map_err(|_error| {
        tracing::warn!(
            error.type = "temp_dir_create_failed",
            "batch_audio_segment_temp_dir_failed"
        );
        failure(
            crate::BatchFailureKind::Internal,
            "Anarlog couldn't prepare this recording for transcription.",
        )
    })?;

    let source = PathBuf::from(file_path);
    let output_dir = temp_dir.path().to_path_buf();
    let paths = tokio::task::spawn_blocking(move || {
        anlg_mp3::encode_segments(&source, &output_dir, segment_duration, u16::from(channels))
    })
    .await
    .map_err(|_error| {
        tracing::warn!(
            error.type = "local_task_join_failed",
            "batch_audio_segment_task_failed"
        );
        failure(
            crate::BatchFailureKind::Internal,
            "Anarlog couldn't prepare this recording for transcription.",
        )
    })?
    .map_err(|_error| {
        tracing::warn!(
            error.type = "audio_encode_failed",
            "batch_audio_segment_failed"
        );
        failure(
            crate::BatchFailureKind::AudioUnreadable,
            "Anarlog couldn't split this recording for transcription.",
        )
    })?;

    if paths.is_empty() {
        return Err(failure(
            crate::BatchFailureKind::AudioUnreadable,
            "This recording has no audio to transcribe.",
        )
        .into());
    }

    tracing::info!(
        segments = paths.len(),
        segment_seconds = segment_duration.as_secs(),
        "batch audio split for provider upload limits"
    );

    Ok(SegmentedUpload {
        _temp_dir: temp_dir,
        paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_uploads_stay_inside_the_capture_deletion_boundary() {
        let root = tempfile::tempdir().unwrap();
        let recovery = root.path().join("audio-recovery");
        std::fs::create_dir(&recovery).unwrap();
        let source = recovery.join("chunk.mp3");
        let temporary = temporary_audio_directory(source.to_str().unwrap()).unwrap();
        assert!(temporary.path().starts_with(&recovery));
        std::fs::write(temporary.path().join("derived.wav"), b"private audio").unwrap();
        std::fs::remove_dir_all(&recovery).unwrap();
        assert!(!temporary.path().exists());
        assert!(temporary_audio_directory(source.to_str().unwrap()).is_err());
    }
}
