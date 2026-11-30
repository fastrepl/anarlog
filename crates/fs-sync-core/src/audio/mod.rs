use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::error::AudioImportError;
use crate::path::is_uuid;
use crate::runtime::{AudioImportEvent, AudioImportRuntime};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

mod activity;
mod peaks;
pub use activity::has_speech;
pub use peaks::{AudioPeaks, PEAKS_PER_CHANNEL, cached_peaks, compute_peaks};

const AUDIO_FORMATS: [&str; 3] = ["audio.mp3", "audio.wav", "audio.ogg"];
const AUDIO_ARTIFACTS: [&str; 7] = [
    "audio.mp3",
    "audio.wav",
    "audio.ogg",
    "audio.mp3.tmp",
    "audio.wav.tmp",
    "audio_mic.wav",
    "audio_spk.wav",
];

#[derive(Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AudioSourceMetadata {
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AudioFileMetadata {
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
}

pub fn exists(session_dir: &Path) -> std::io::Result<bool> {
    AUDIO_FORMATS
        .iter()
        .map(|format| session_dir.join(format))
        .try_fold(false, |acc, path| {
            std::fs::exists(&path).map(|exists| acc || exists)
        })
}

pub fn has_artifacts(session_dir: &Path) -> std::io::Result<bool> {
    if std::fs::exists(session_dir.join("audio-recovery"))?
        || std::fs::exists(session_dir.join(".delete-audio-on-stop"))?
    {
        return Ok(true);
    }
    AUDIO_ARTIFACTS
        .iter()
        .map(|artifact| session_dir.join(artifact))
        .try_fold(false, |acc, path| {
            std::fs::exists(&path).map(|exists| acc || exists)
        })
}

pub fn delete(session_dir: &Path) -> std::io::Result<bool> {
    let recovery_deleted = match std::fs::remove_dir_all(session_dir.join("audio-recovery")) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let audio_deleted = delete_with(session_dir, |path| std::fs::remove_file(path))?;
    match std::fs::remove_file(session_dir.join(".delete-audio-on-stop")) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    Ok(audio_deleted || recovery_deleted)
}

#[derive(Clone, Copy)]
enum DeleteMode<'a> {
    All,
    Version(Option<&'a str>),
}

/// Removes every primary session audio format (`audio.mp3`, `audio.wav`, `audio.ogg`), legacy
/// playable formats (such as `audio.m4a`), and capture auxiliary/recovery artifacts in
/// `session_dir`, refusing symlink traversal. Callers performing session-wide deletion (explicit
/// manual deletion or synced tombstone cleanup) must hold the per-session audio lock so a
/// concurrent restore cannot publish into `session_dir` during cleanup.
pub fn delete_all(session_dir: &Path) -> std::io::Result<bool> {
    delete_matching(session_dir, DeleteMode::All)
}

/// Revalidates primary session audio files in `session_dir` against `expected_sha256` and removes
/// only artifacts belonging to that version. Any primary audio file whose SHA-256 differs from
/// `expected_sha256` (including a concurrently restored replacement under a different format) is
/// left untouched. Capture auxiliary artifacts are removed only when no preserved primary audio
/// file remains in `session_dir`.
pub fn delete_version(session_dir: &Path, expected_sha256: Option<&str>) -> std::io::Result<bool> {
    delete_matching(session_dir, DeleteMode::Version(expected_sha256))
}

fn delete_matching(session_dir: &Path, mode: DeleteMode<'_>) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(session_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session_audio_dir_symlink",
            ));
        }
        Ok(metadata) if !metadata.file_type().is_dir() => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }

    let expected_sha256 = match mode {
        DeleteMode::All => None,
        DeleteMode::Version(expected) => expected.filter(|sha| !sha.is_empty()),
    };
    let mut matching_primary = Vec::new();
    let mut preserved_primary = false;

    for format in AUDIO_FORMATS {
        let candidate = session_dir.join(format);
        let meta = match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        match mode {
            DeleteMode::All => matching_primary.push(candidate),
            DeleteMode::Version(_) => {
                if let Some(expected) = expected_sha256 {
                    match hash_audio_file(&candidate) {
                        Ok((_, sha256)) if sha256 == expected => matching_primary.push(candidate),
                        Ok(_) => preserved_primary = true,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    }
                } else {
                    preserved_primary = true;
                }
            }
        }
    }

    let mut recovery_deleted = false;
    let mut primary_deleted = false;
    if !preserved_primary {
        let entries = match std::fs::read_dir(session_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let file_type = entry.file_type()?;
            if name == "audio-recovery" && file_type.is_dir() {
                match std::fs::remove_dir_all(entry.path()) {
                    Ok(()) => recovery_deleted = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            } else if file_type.is_file()
                && (name == ".delete-audio-on-stop"
                    || (!AUDIO_FORMATS.contains(&name.as_ref())
                        && is_auxiliary_audio_filename(&name, &entry.path())))
            {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => {
                        if matches!(mode, DeleteMode::All) && name == "audio.m4a" {
                            primary_deleted = true;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }

    for path in matching_primary {
        match std::fs::remove_file(&path) {
            Ok(()) => primary_deleted = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    Ok(primary_deleted || recovery_deleted)
}

fn is_auxiliary_audio_filename(name: &str, path: &Path) -> bool {
    matches!(name, "audio.mp3.tmp" | "audio.wav.tmp")
        || ((name.starts_with("audio.") || name.starts_with("audio_"))
            && matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("wav" | "mp3" | "ogg" | "opus" | "m4a" | "flac")
            ))
}

pub fn copy(source_dir: &Path, target_dir: &Path) -> std::io::Result<bool> {
    let Some(source_path) = path(source_dir) else {
        return Ok(false);
    };
    if exists(target_dir)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "audio_target_exists",
        ));
    }

    std::fs::create_dir_all(target_dir)?;
    let Some(filename) = source_path.file_name() else {
        return Err(std::io::Error::other("audio_source_filename_missing"));
    };
    let target_path = target_dir.join(filename);
    if source_path == target_path {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "audio_copy_same_path",
        ));
    }

    std::fs::copy(&source_path, &target_path)?;
    Ok(true)
}

pub fn path(session_dir: &Path) -> Option<PathBuf> {
    AUDIO_FORMATS
        .iter()
        .map(|format| session_dir.join(format))
        .find(|path| path.exists())
}

fn audio_content_type(filename: &str) -> Option<&'static str> {
    match filename {
        "audio.mp3" => Some("audio/mpeg"),
        "audio.wav" => Some("audio/wav"),
        "audio.ogg" => Some("audio/ogg"),
        _ => None,
    }
}

fn hash_audio_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut size_bytes = 0_u64;

    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
        size_bytes = size_bytes
            .checked_add(bytes_read as u64)
            .ok_or_else(|| std::io::Error::other("audio_file_too_large"))?;
    }

    let sha256 = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            write!(&mut output, "{byte:02x}").unwrap();
            output
        });

    Ok((size_bytes, sha256))
}

pub fn primary_files_metadata(session_dir: &Path) -> std::io::Result<Vec<AudioFileMetadata>> {
    match std::fs::symlink_metadata(session_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session_audio_dir_symlink",
            ));
        }
        Ok(metadata) if !metadata.file_type().is_dir() => return Ok(Vec::new()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }

    let mut files = Vec::new();
    for format in AUDIO_FORMATS {
        let candidate = session_dir.join(format);
        let meta = match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(content_type) = audio_content_type(format) else {
            continue;
        };
        let (size_bytes, sha256) = match hash_audio_file(&candidate) {
            Ok(values) => values,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        files.push(AudioFileMetadata {
            filename: format.to_string(),
            content_type: content_type.to_string(),
            size_bytes,
            sha256,
        });
    }
    Ok(files)
}

pub fn metadata(session_dir: &Path) -> std::io::Result<Option<AudioFileMetadata>> {
    let Some(path) = path(session_dir) else {
        return Ok(None);
    };
    let Some(filename) = path.file_name().and_then(|filename| filename.to_str()) else {
        return Ok(None);
    };
    let Some(content_type) = audio_content_type(filename) else {
        return Ok(None);
    };
    let (size_bytes, sha256) = hash_audio_file(&path)?;

    Ok(Some(AudioFileMetadata {
        filename: filename.to_string(),
        content_type: content_type.to_string(),
        size_bytes,
        sha256,
    }))
}

fn delete_with(
    session_dir: &Path,
    mut remove_file: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let primary_path = path(session_dir);

    for artifact in AUDIO_ARTIFACTS {
        let artifact_path = session_dir.join(artifact);
        if primary_path.as_ref() == Some(&artifact_path) {
            continue;
        }
        if std::fs::exists(&artifact_path)? {
            remove_file(&artifact_path)?;
        }
    }

    let Some(primary_path) = primary_path else {
        return Ok(false);
    };
    remove_file(&primary_path)?;
    Ok(true)
}

pub fn delete_orphaned_expired(
    sessions_dir: &Path,
    known_session_ids: &[String],
    retention_ms: u64,
    now_ms: u64,
) -> std::io::Result<Vec<String>> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }

    let known_session_ids: HashSet<&str> = known_session_ids.iter().map(String::as_str).collect();
    let expires_before_ms = now_ms.saturating_sub(retention_ms);
    let mut deleted = Vec::new();

    delete_orphaned_expired_in_dir(
        sessions_dir,
        &known_session_ids,
        expires_before_ms,
        &mut deleted,
    )?;

    Ok(deleted)
}

pub fn source_metadata(source_path: &Path) -> std::io::Result<AudioSourceMetadata> {
    use anlg_audio_utils::Source;

    let metadata = std::fs::metadata(source_path)?;
    let created_at = metadata.created().ok().map(system_time_to_iso);
    let modified_at = metadata.modified().ok().map(system_time_to_iso);
    let duration_ms = anlg_audio_utils::source_from_path(source_path)
        .ok()
        .and_then(|source| source.total_duration())
        .or_else(|| anlg_audio_norm::probe_duration(source_path))
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());

    Ok(AudioSourceMetadata {
        created_at,
        modified_at,
        duration_ms,
    })
}

fn delete_orphaned_expired_in_dir(
    dir: &Path,
    known_session_ids: &HashSet<&str>,
    expires_before_ms: u64,
    deleted: &mut Vec<String>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };

        if is_uuid(name) {
            if known_session_ids.contains(name) || path.join("_meta.json").exists() {
                continue;
            }

            if orphan_audio_expired(&path, expires_before_ms)? {
                delete(&path)?;
                deleted.push(name.to_string());
            }
            continue;
        }

        delete_orphaned_expired_in_dir(&path, known_session_ids, expires_before_ms, deleted)?;
    }

    Ok(())
}

fn orphan_audio_expired(session_dir: &Path, expires_before_ms: u64) -> std::io::Result<bool> {
    let mut latest_modified_ms = None;
    for artifact in AUDIO_ARTIFACTS.into_iter().chain(["audio-recovery"]) {
        collect_audio_modified(&session_dir.join(artifact), &mut latest_modified_ms)?;
    }
    Ok(latest_modified_ms.is_some_and(|modified_ms| modified_ms <= expires_before_ms))
}

fn collect_audio_modified(path: &Path, latest: &mut Option<u64>) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_symlink() {
        return Ok(());
    }
    let modified_ms = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    *latest = Some(latest.map_or(modified_ms, |value| value.max(modified_ms)));
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            collect_audio_modified(&entry?.path(), latest)?;
        }
    }
    Ok(())
}

pub fn import_to_session(
    runtime: &dyn AudioImportRuntime,
    session_id: &str,
    session_dir: &Path,
    source_path: &Path,
) -> Result<PathBuf, AudioImportError> {
    runtime.emit(AudioImportEvent::Started {
        session_id: session_id.to_string(),
    });

    std::fs::create_dir_all(session_dir)?;

    let target_path = session_dir.join("audio.mp3");
    let tmp_path = session_dir.join("audio.mp3.tmp");

    let on_progress = {
        let session_id = session_id.to_string();
        let mut last_emitted: f64 = 0.0;
        let mut last_time = std::time::Instant::now();
        move |percentage: f64| {
            let now = std::time::Instant::now();
            if (percentage - last_emitted) >= 0.01
                || now.duration_since(last_time).as_millis() >= 100
            {
                runtime.emit(AudioImportEvent::Progress {
                    session_id: session_id.clone(),
                    percentage,
                });
                last_emitted = percentage;
                last_time = now;
            }
        }
    };

    let result = anlg_audio_norm::normalize_file(
        source_path,
        &tmp_path,
        &target_path,
        None,
        Some(on_progress),
    )
    .map(|_| ());
    match result {
        Ok(()) => {
            let final_path = target_path;
            runtime.emit(AudioImportEvent::Completed {
                session_id: session_id.to_string(),
            });
            Ok(final_path.to_path_buf())
        }
        Err(error) => {
            if tmp_path.exists() {
                let _ = std::fs::remove_file(&tmp_path);
            }
            runtime.emit(AudioImportEvent::Failed {
                session_id: session_id.to_string(),
                error: error.to_string(),
            });
            Err(error.into())
        }
    }
}

pub fn import_audio(
    source_path: &Path,
    tmp_path: &Path,
    target_path: &Path,
) -> Result<PathBuf, anlg_audio_norm::Error> {
    anlg_audio_norm::normalize_file(source_path, tmp_path, target_path, None, None::<fn(f64)>)
}

fn system_time_to_iso(time: std::time::SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_audio_utils::Source;
    use assert_fs::TempDir;
    use std::time::SystemTime;

    const MIN_MP3_BYTES: u64 = 1024;
    const KNOWN_SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";
    const ORPHAN_SESSION_ID: &str = "22222222-2222-4222-8222-222222222222";
    const META_SESSION_ID: &str = "33333333-3333-4333-8333-333333333333";
    const FRESH_ORPHAN_SESSION_ID: &str = "44444444-4444-4444-8444-444444444444";

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap()
    }

    fn write_audio(path: &Path) {
        std::fs::write(path, b"audio").unwrap();
    }

    #[test]
    fn copy_duplicates_primary_audio_without_artifacts() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        std::fs::create_dir_all(&source_dir).unwrap();
        write_audio(&source_dir.join("audio.wav"));
        write_audio(&source_dir.join("audio_mic.wav"));

        assert!(copy(&source_dir, &target_dir).unwrap());
        assert_eq!(
            std::fs::read(source_dir.join("audio.wav")).unwrap(),
            std::fs::read(target_dir.join("audio.wav")).unwrap()
        );
        assert!(!target_dir.join("audio_mic.wav").exists());
        assert!(source_dir.join("audio.wav").exists());
    }

    #[test]
    fn copy_without_source_audio_returns_false() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        std::fs::create_dir_all(&source_dir).unwrap();

        assert!(!copy(&source_dir, &target_dir).unwrap());
        assert!(!target_dir.exists() || path(&target_dir).is_none());
    }

    #[test]
    fn copy_refuses_when_target_already_has_audio() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let target_dir = temp.path().join("target");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        write_audio(&source_dir.join("audio.mp3"));
        write_audio(&target_dir.join("audio.wav"));

        let error = copy(&source_dir, &target_dir).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(error.to_string(), "audio_target_exists");
    }

    #[test]
    fn test_delete_removes_audio_artifacts() {
        let temp = TempDir::new().unwrap();
        let session_dir = temp.path();
        for artifact in AUDIO_ARTIFACTS {
            write_audio(&session_dir.join(artifact));
        }
        let note_path = session_dir.join("note.md");
        std::fs::write(&note_path, b"keep").unwrap();

        assert!(delete(session_dir).unwrap());

        for artifact in AUDIO_ARTIFACTS {
            assert!(!session_dir.join(artifact).exists());
        }
        assert!(note_path.exists());
    }

    #[test]
    fn deleting_audio_also_removes_pending_recovery_and_derived_files() {
        let temp = TempDir::new().unwrap();
        let recovery = temp.path().join("audio-recovery");
        std::fs::create_dir_all(recovery.join("upload")).unwrap();
        write_audio(&recovery.join("chunk.mp3"));
        write_audio(&recovery.join("upload").join("channel.wav"));
        std::fs::write(temp.path().join(".delete-audio-on-stop"), b"").unwrap();
        assert!(delete(temp.path()).unwrap());
        assert!(!recovery.exists());
        assert!(!temp.path().join(".delete-audio-on-stop").exists());
        assert!(!delete(temp.path()).unwrap());
    }

    #[test]
    fn retention_deletes_recovery_even_when_the_archive_cannot_be_removed() {
        let temp = TempDir::new().unwrap();
        let recovery = temp.path().join("audio-recovery");
        std::fs::create_dir_all(&recovery).unwrap();
        write_audio(&recovery.join("chunk.mp3"));
        std::fs::create_dir(temp.path().join("audio.mp3")).unwrap();
        std::fs::write(temp.path().join(".delete-audio-on-stop"), b"").unwrap();
        assert!(delete(temp.path()).is_err());
        assert!(!recovery.exists());
        assert!(temp.path().join(".delete-audio-on-stop").exists());
    }

    #[test]
    fn orphan_expiry_observes_recent_writes_inside_an_old_recovery_directory() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join(ORPHAN_SESSION_ID);
        let recovery = dir.join("audio-recovery");
        std::fs::create_dir_all(&recovery).unwrap();
        let chunk = recovery.join("recording.part");
        write_audio(&chunk);
        let created_ms = now_ms();
        let recent = UNIX_EPOCH + Duration::from_millis(created_ms + 100_000);
        std::fs::File::options()
            .write(true)
            .open(&chunk)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(recent))
            .unwrap();
        assert!(!orphan_audio_expired(&dir, created_ms + 50_000).unwrap());
        assert!(orphan_audio_expired(&dir, created_ms + 150_000).unwrap());
    }

    #[test]
    fn metadata_hashes_the_selected_final_audio_file() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("audio.mp3"), b"abc").unwrap();

        let metadata = metadata(temp.path()).unwrap().unwrap();

        assert_eq!(
            metadata,
            AudioFileMetadata {
                filename: "audio.mp3".to_string(),
                content_type: "audio/mpeg".to_string(),
                size_bytes: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                    .to_string(),
            }
        );
    }

    #[test]
    fn metadata_falls_back_to_supported_final_audio_formats() {
        let cases = [("audio.wav", "audio/wav"), ("audio.ogg", "audio/ogg")];

        for (filename, content_type) in cases {
            let temp = TempDir::new().unwrap();
            std::fs::write(temp.path().join(filename), b"audio").unwrap();

            let metadata = metadata(temp.path()).unwrap().unwrap();

            assert_eq!(metadata.filename, filename);
            assert_eq!(metadata.content_type, content_type);
        }
    }

    #[test]
    fn metadata_ignores_audio_artifacts() {
        let temp = TempDir::new().unwrap();
        for artifact in [
            "audio.mp3.tmp",
            "audio.wav.tmp",
            "audio_mic.wav",
            "audio_spk.wav",
        ] {
            write_audio(&temp.path().join(artifact));
        }

        assert_eq!(metadata(temp.path()).unwrap(), None);
    }

    #[test]
    fn delete_without_final_audio_returns_false() {
        let temp = TempDir::new().unwrap();
        write_audio(&temp.path().join("audio.mp3.tmp"));

        assert!(!delete(temp.path()).unwrap());
        assert!(!temp.path().join("audio.mp3.tmp").exists());
    }

    #[test]
    fn delete_version_removes_only_matching_hash_and_preserves_replacement_format() {
        let temp = TempDir::new().unwrap();
        let mp3 = temp.path().join("audio.mp3");
        let wav = temp.path().join("audio.wav");
        let mic = temp.path().join("audio_mic.wav");
        let recovery = temp.path().join("audio-recovery");
        std::fs::create_dir_all(&recovery).unwrap();
        std::fs::write(&mp3, b"old-mp3-bytes").unwrap();
        std::fs::write(&wav, b"new-wav-bytes").unwrap();
        std::fs::write(&mic, b"aux-mic").unwrap();
        std::fs::write(recovery.join("chunk.mp3"), b"chunk").unwrap();

        let files = primary_files_metadata(temp.path()).unwrap();
        assert_eq!(files.len(), 2);
        let sha_mp3 = files
            .iter()
            .find(|meta| meta.filename == "audio.mp3")
            .unwrap()
            .sha256
            .clone();
        let sha_wav = files
            .iter()
            .find(|meta| meta.filename == "audio.wav")
            .unwrap()
            .sha256
            .clone();

        // Targeting the old MP3 hash removes only audio.mp3 and leaves the replacement WAV intact.
        assert!(delete_version(temp.path(), Some(&sha_mp3)).unwrap());
        assert!(!mp3.exists());
        assert_eq!(std::fs::read(&wav).unwrap(), b"new-wav-bytes");
        assert!(mic.exists());

        // An untargeted or mismatched unlink leaves the replacement WAV intact.
        assert!(!delete_version(temp.path(), None).unwrap());
        assert!(!delete_version(temp.path(), Some(&sha_mp3)).unwrap());
        assert!(wav.exists());

        // Targeting the replacement WAV hash removes it along with capture auxiliary artifacts.
        assert!(delete_version(temp.path(), Some(&sha_wav)).unwrap());
        assert!(!wav.exists());
        assert!(!mic.exists());
        assert!(!recovery.exists());
    }

    #[test]
    fn delete_all_removes_every_recording_format_and_capture_artifact() {
        let temp = TempDir::new().unwrap();
        let mp3 = temp.path().join("audio.mp3");
        let wav = temp.path().join("audio.wav");
        let ogg = temp.path().join("audio.ogg");
        let m4a = temp.path().join("audio.m4a");
        let mic = temp.path().join("audio_mic.wav");
        let marker = temp.path().join(".delete-audio-on-stop");
        let recovery = temp.path().join("audio-recovery");
        let note = temp.path().join("note.md");
        std::fs::create_dir_all(&recovery).unwrap();
        std::fs::write(&mp3, b"mp3-bytes").unwrap();
        std::fs::write(&wav, b"wav-bytes").unwrap();
        std::fs::write(&ogg, b"ogg-bytes").unwrap();
        std::fs::write(&m4a, b"m4a-bytes").unwrap();
        std::fs::write(&mic, b"aux-mic").unwrap();
        std::fs::write(&marker, b"").unwrap();
        std::fs::write(recovery.join("chunk.mp3"), b"chunk").unwrap();
        std::fs::write(&note, b"keep-note").unwrap();

        assert!(delete_all(temp.path()).unwrap());
        assert!(!mp3.exists());
        assert!(!wav.exists());
        assert!(!ogg.exists());
        assert!(!m4a.exists());
        assert!(!mic.exists());
        assert!(!marker.exists());
        assert!(!recovery.exists());
        assert_eq!(std::fs::read(&note).unwrap(), b"keep-note");
        assert!(!delete_all(temp.path()).unwrap());
    }

    #[test]
    fn delete_preserves_primary_audio_when_auxiliary_deletion_fails() {
        let temp = TempDir::new().unwrap();
        let primary_path = temp.path().join("audio.mp3");
        let auxiliary_path = temp.path().join("audio.mp3.tmp");
        write_audio(&primary_path);
        write_audio(&auxiliary_path);

        let result = delete_with(temp.path(), |path| {
            if path == auxiliary_path {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "blocked auxiliary deletion",
                ));
            }
            std::fs::remove_file(path)
        });

        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(primary_path.exists());
    }

    #[test]
    fn test_delete_orphaned_expired_removes_nested_orphan_audio() {
        let temp = TempDir::new().unwrap();
        let sessions_dir = temp.path();
        let orphan_dir = sessions_dir.join("folder").join(ORPHAN_SESSION_ID);
        let known_dir = sessions_dir.join(KNOWN_SESSION_ID);
        let meta_dir = sessions_dir.join(META_SESSION_ID);
        std::fs::create_dir_all(&orphan_dir).unwrap();
        std::fs::create_dir_all(&known_dir).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();
        write_audio(&orphan_dir.join("audio.wav"));
        write_audio(&orphan_dir.join("audio_mic.wav"));
        write_audio(&known_dir.join("audio.wav"));
        write_audio(&meta_dir.join("audio.wav"));
        std::fs::write(meta_dir.join("_meta.json"), b"{}").unwrap();

        let deleted =
            delete_orphaned_expired(sessions_dir, &[KNOWN_SESSION_ID.to_string()], 0, now_ms())
                .unwrap();

        assert_eq!(deleted, vec![ORPHAN_SESSION_ID.to_string()]);
        assert!(!orphan_dir.join("audio.wav").exists());
        assert!(!orphan_dir.join("audio_mic.wav").exists());
        assert!(known_dir.join("audio.wav").exists());
        assert!(meta_dir.join("audio.wav").exists());
    }

    #[test]
    fn test_delete_orphaned_expired_keeps_fresh_orphan_audio() {
        let temp = TempDir::new().unwrap();
        let sessions_dir = temp.path();
        let orphan_dir = sessions_dir.join(FRESH_ORPHAN_SESSION_ID);
        std::fs::create_dir_all(&orphan_dir).unwrap();
        write_audio(&orphan_dir.join("audio.wav"));

        let deleted = delete_orphaned_expired(sessions_dir, &[], u64::MAX, now_ms()).unwrap();

        assert!(deleted.is_empty());
        assert!(orphan_dir.join("audio.wav").exists());
    }

    macro_rules! test_import_audio {
        ($($name:ident: $path:expr),* $(,)?) => {
            $(
                #[test]
                fn $name() {
                    let source_path = std::path::Path::new($path);
                    let temp = TempDir::new().unwrap();
                    let tmp_path = temp.path().join("tmp.mp3");
                    let target_path = temp.path().join("target.mp3");

                    let result = import_audio(source_path, &tmp_path, &target_path);
                    assert!(result.is_ok(), "import failed: {:?}", result.err());
                    assert!(target_path.exists());

                    let size = std::fs::metadata(&target_path).unwrap().len();
                    assert!(
                        size > MIN_MP3_BYTES,
                        "Output too small ({size} bytes), likely empty audio"
                    );
                }
            )*
        };
    }

    test_import_audio! {
        test_import_wav: anlg_data::english_1::AUDIO_PATH,
        test_import_mp3: anlg_data::english_1::AUDIO_MP3_PATH,
        test_import_mp4: anlg_data::english_1::AUDIO_MP4_PATH,
        test_import_m4a: anlg_data::english_1::AUDIO_M4A_PATH,
        test_import_ogg: anlg_data::english_1::AUDIO_OGG_PATH,
        test_import_flac: anlg_data::english_1::AUDIO_FLAC_PATH,
        test_import_aac: anlg_data::english_1::AUDIO_AAC_PATH,
        test_import_aiff: anlg_data::english_1::AUDIO_AIFF_PATH,
        test_import_caf: anlg_data::english_1::AUDIO_CAF_PATH,
    }

    #[test]
    fn source_metadata_reads_single_link_ogg_opus_and_defers_webm_duration() {
        let opus_meta = source_metadata(Path::new(anlg_data::english_1::AUDIO_OPUS_PATH)).unwrap();
        let duration_ms = opus_meta
            .duration_ms
            .expect("single-link Ogg Opus should report duration_ms");
        assert!(
            (170_000..=180_000).contains(&duration_ms),
            "opus: expected ~174s duration, got {duration_ms}ms"
        );

        let webm_meta = source_metadata(Path::new(anlg_data::english_1::AUDIO_WEBM_PATH)).unwrap();
        assert_eq!(
            webm_meta.duration_ms, None,
            "WebM must defer duration to decoded audio instead of container Info.Duration"
        );
    }

    #[test]
    fn test_import_stereo_mp3() {
        let source_path = std::path::Path::new(anlg_data::english_10::AUDIO_MP3_PATH);
        let temp = TempDir::new().unwrap();
        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");

        let result = import_audio(source_path, &tmp_path, &target_path);
        assert!(result.is_ok(), "import failed: {:?}", result.err());
        assert!(target_path.exists());

        let size = std::fs::metadata(&target_path).unwrap().len();
        assert!(
            size > MIN_MP3_BYTES,
            "Output too small ({size} bytes), likely empty audio"
        );

        let decoder = anlg_audio_utils::source_from_path(&target_path).unwrap();
        let channels: u16 = decoder.channels().into();
        assert_eq!(channels, 2, "stereo input should produce stereo output");
    }

    #[test]
    fn test_import_problem_m4a() {
        let source = match std::env::var("PROBLEM_M4A") {
            Ok(p) => PathBuf::from(p),
            Err(_) => return,
        };
        let temp = TempDir::new().unwrap();
        let result = import_audio(
            &source,
            &temp.path().join("tmp.mp3"),
            &temp.path().join("out.mp3"),
        );
        assert!(result.is_ok(), "import failed: {:?}", result.err());
    }

    #[test]
    fn test_import_problem2_m4a() {
        let source = match std::env::var("PROBLEM2_M4A") {
            Ok(p) => PathBuf::from(p),
            Err(_) => return,
        };
        let temp = TempDir::new().unwrap();
        let result = import_audio(
            &source,
            &temp.path().join("tmp.mp3"),
            &temp.path().join("out.mp3"),
        );
        assert!(result.is_ok(), "import failed: {:?}", result.err());
    }
}
