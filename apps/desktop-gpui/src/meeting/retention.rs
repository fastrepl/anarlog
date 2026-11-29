use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anlg_listener_core::actors::recorder::delete_capture_audio;
use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;

use super::config;
use super::model::{Retention, failure};
use super::store::{integer, statement, string};

#[derive(Clone, Default)]
pub struct Activities(Arc<Mutex<ActivityState>>);

#[derive(Default)]
struct ActivityState {
    sessions: HashSet<SessionId>,
    frozen: bool,
}

pub struct StartupLease(Activities);

pub struct Activity {
    registry: Activities,
    session: SessionId,
}

impl Activities {
    pub fn acquire(&self, session: SessionId) -> Result<Activity> {
        let mut state = self.0.lock().map_err(failure)?;
        if state.frozen || !state.sessions.insert(session.clone()) {
            return Err(ServiceError::Busy);
        }
        Ok(Activity {
            registry: self.clone(),
            session,
        })
    }

    pub fn startup(&self) -> Result<StartupLease> {
        let mut state = self.0.lock().map_err(failure)?;
        if state.frozen || !state.sessions.is_empty() {
            return Err(ServiceError::Busy);
        }
        state.frozen = true;
        Ok(StartupLease(self.clone()))
    }
}

impl Drop for StartupLease {
    fn drop(&mut self) {
        self.0
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .frozen = false;
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .sessions
            .remove(&self.session);
    }
}

fn reject_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(failure(
            "Audio storage directory is a symlink; cleanup refused.",
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failure(error)),
    }
}

fn find_session_dir_safe(dir: &Path, session_id: &str) -> Result<Option<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failure(error)),
    };
    let mut subdirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(failure)?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(failure)?;
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name == session_id {
            if file_type.is_symlink() {
                return Err(failure(
                    "Audio storage directory is a symlink; cleanup refused.",
                ));
            }
            if file_type.is_dir() {
                return Ok(Some(path));
            }
        }
        // `file_type.is_dir()` never follows symlinks; skip UUID session folders.
        if file_type.is_dir() && !anlg_fs_sync_core::is_uuid(name) {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for subdir in subdirs {
        if let Some(found) = find_session_dir_safe(&subdir, session_id)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn validate_directory_chain(base: &Path, directory: &Path) -> Result<()> {
    let relative = directory
        .strip_prefix(base)
        .map_err(|_| failure("Audio storage directory escapes the vault sessions root."))?;
    let mut current = base.to_path_buf();
    reject_symlink(&current)?;
    for component in relative.components() {
        let Component::Normal(segment) = component else {
            return Err(failure("Audio storage directory path is invalid."));
        };
        current.push(segment);
        reject_symlink(&current)?;
    }
    if base.exists() {
        anlg_fs_sync_core::resolve_path_inside_base(base, directory).map_err(failure)?;
    }
    Ok(())
}

pub fn session_directory(vault: &Path, session: &SessionId) -> Result<PathBuf> {
    let mut components = Path::new(session.0.as_ref()).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || session.0.contains('\\')
    {
        return Err(failure("Session ID is not a safe audio directory name."));
    }
    let sessions = vault.join("sessions");
    reject_symlink(&sessions)?;
    if let Some(found) = find_session_dir_safe(&sessions, session.0.as_ref())? {
        validate_directory_chain(&sessions, &found)?;
        return Ok(found);
    }
    let directory = sessions.join(session.0.as_ref());
    reject_symlink(&directory)?;
    Ok(directory)
}

/// Validates that a finalized recording path reported by capture lifecycle lies directly inside
/// the session's resolved vault directory (supporting nested vault subfolders) and is a regular
/// non-symlink audio file.
pub fn validate_session_audio_path(
    vault: &Path,
    session: &SessionId,
    audio_path: &Path,
) -> Result<PathBuf> {
    let directory = session_directory(vault, session)?;
    let sessions = vault.join("sessions");
    let canonical_dir =
        anlg_fs_sync_core::resolve_path_inside_base(&sessions, &directory).map_err(failure)?;
    let metadata = std::fs::symlink_metadata(audio_path).map_err(failure)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(failure("Finalized audio path is not a regular file."));
    }
    let canonical_audio =
        anlg_fs_sync_core::resolve_path_inside_base(&canonical_dir, audio_path).map_err(failure)?;
    if canonical_audio.parent() != Some(canonical_dir.as_path()) {
        return Err(failure(
            "Finalized audio path does not belong to the session directory.",
        ));
    }
    let Some(filename) = canonical_audio.file_name().and_then(|name| name.to_str()) else {
        return Err(failure("Finalized audio path has an invalid filename."));
    };
    if !matches!(filename, "audio.mp3" | "audio.wav" | "audio.ogg") {
        return Err(failure("Finalized audio path has an unsupported filename."));
    }
    Ok(canonical_audio)
}

fn directory_has_capture_audio(directory: &Path) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "audio-recovery" || name == ".delete-audio-on-stop" {
            return Ok(true);
        }
        if (matches!(name.as_ref(), "audio.mp3.tmp" | "audio.wav.tmp")
            || ((name.starts_with("audio.") || name.starts_with("audio_"))
                && matches!(
                    entry.path().extension().and_then(|ext| ext.to_str()),
                    Some("wav" | "mp3" | "ogg" | "opus" | "m4a" | "flac")
                )))
            && entry.file_type()?.is_file()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Shipping sweeps retention every minute, so a changed policy applies within one.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// One retention pass under the current policy; an unreadable policy keeps every recording.
pub async fn sweep(runtime: &RuntimeHandle, vault: PathBuf, activities: Activities) -> Result<()> {
    let preferences = config::preferences(runtime).await?;
    let retention = Retention::from_setting(preferences.value("audio_retention"))?;
    let now = chrono::Utc::now().timestamp_millis();
    cleanup(runtime, vault, activities, retention, now).await?;
    Ok(())
}

/// Deletes local audio whose retention expired, and tombstoned audio under any policy. Active
/// recordings and uploads hold an activity, and pending recovery a lifecycle marker.
pub async fn cleanup(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    retention: Retention,
    now_ms: i64,
) -> Result<Vec<SessionId>> {
    let cutoff = match retention {
        Retention::Never => now_ms,
        Retention::Days(days) => now_ms.saturating_sub(i64::from(days) * 86_400_000),
        Retention::Forever => i64::MIN,
    };
    let mut cursor = String::new();
    let mut deleted = Vec::new();
    loop {
        let after = cursor.clone();
        let page = runtime.submit(move |services| async move {
            services.executor.execute(
                "SELECT id, CAST(unixepoch(created_at) * 1000 AS INTEGER) AS created_ms, EXISTS (SELECT 1 FROM session_attachments a LEFT JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NOT NULL AND COALESCE(l.availability, 'present') != 'absent') AS tombstone, EXISTS (SELECT 1 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND l.availability = 'present') AS local_present, deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_attachments a WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NULL AND json_valid(a.metadata_json) AND json_extract(a.metadata_json, '$.transcript_status') = 'processing') AS expirable, EXISTS (SELECT 1 FROM transcripts t WHERE t.session_id = sessions.id AND t.deleted_at IS NULL AND json_valid(t.words_json) AND json_array_length(t.words_json) > 0) AS has_words FROM sessions WHERE id > ? AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = 'capture_lifecycle_pending:' || sessions.id) ORDER BY id LIMIT 100".into(),
                vec![json!(after)]).await.map_err(failure)
        })?.receive().await?;
        if page.is_empty() {
            break;
        }
        for row in page {
            cursor = string(&row, "id")?.to_owned();
            // Like shipping, "Don't save" waits for a transcript and trashed notes keep theirs.
            let tombstone = integer(&row, "tombstone")? != 0;
            let local_present = integer(&row, "local_present")? != 0;
            let expired = integer(&row, "expirable")? != 0
                && integer(&row, "created_ms").unwrap_or(i64::MAX) <= cutoff
                && (retention != Retention::Never || integer(&row, "has_words")? != 0);
            if !tombstone && !expired {
                continue;
            }
            let session = SessionId(cursor.clone().into());
            let _lease = match activities.acquire(session.clone()) {
                Ok(lease) => lease,
                Err(ServiceError::Busy) => continue,
                Err(error) => return Err(error),
            };
            let directory = session_directory(&vault, &session)?;
            let removed_audio = tokio::task::spawn_blocking(move || {
                if std::fs::symlink_metadata(&directory)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    return Err(failure("Refusing audio cleanup through a symlink."));
                }
                let had_audio = directory_has_capture_audio(&directory).map_err(failure)?;
                if had_audio {
                    delete_capture_audio(&directory).map_err(failure)?;
                }
                Ok(had_audio)
            })
            .await
            .map_err(failure)??;
            if !removed_audio && !tombstone && !local_present {
                continue;
            }
            let id = session.clone();
            runtime.submit(move |services| async move {
                services.executor.execute_transaction(vec![
                    statement(
                        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability) \
                         SELECT id, session_id, relative_path, 'absent' FROM session_attachments \
                         WHERE session_id = ? AND source_type = 'session_audio' AND source_id = 'primary' \
                         ON CONFLICT(attachment_id) DO UPDATE SET availability = 'absent', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') \
                         WHERE availability != 'absent'",
                        vec![json!(id)],
                        None,
                    ),
                    statement(
                        "UPDATE attachment_transfer_jobs \
                         SET phase = 'completed', \
                             completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), \
                             last_error = '', \
                             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
                         WHERE session_id = ? \
                           AND direction = 'download' \
                           AND phase IN ('queued', 'retry_wait', 'failed') \
                           AND attachment_id IN ( \
                             SELECT id FROM session_attachments \
                             WHERE session_id = ? AND source_type = 'session_audio' AND source_id = 'primary' \
                           )",
                        vec![json!(id), json!(id)],
                        None,
                    ),
                ]).await.map_err(failure)?;
                Ok(())
            })?.receive().await?;
            deleted.push(session);
        }
    }
    Ok(deleted)
}
