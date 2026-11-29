use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anlg_listener_core::actors::recorder::delete_capture_audio;
use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;

use super::config;
use super::model::{Retention, failure};
use super::store::{integer, string};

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

fn validate_session_id_name(session: &SessionId) -> Result<()> {
    let mut components = Path::new(session.0.as_ref()).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || session.0.contains('\\')
    {
        return Err(failure("Session ID is not a safe audio directory name."));
    }
    Ok(())
}

struct SessionDirectoryIndex {
    sessions_root: PathBuf,
    entries: HashMap<String, std::result::Result<PathBuf, String>>,
}

impl SessionDirectoryIndex {
    fn build(vault: &Path) -> Result<Self> {
        let sessions_root = vault.join("sessions");
        reject_symlink(&sessions_root)?;
        let mut entries = HashMap::new();
        Self::walk(&sessions_root, &mut entries)?;
        Ok(Self {
            sessions_root,
            entries,
        })
    }

    fn walk(
        dir: &Path,
        entries: &mut HashMap<String, std::result::Result<PathBuf, String>>,
    ) -> Result<()> {
        let read = match std::fs::read_dir(dir) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(failure(error)),
        };
        let mut children = Vec::new();
        for entry in read {
            let entry = entry.map_err(failure)?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(failure)?;
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            children.push((name.to_owned(), path, file_type));
        }
        children.sort_by(|a, b| a.1.cmp(&b.1));
        let mut subdirs = Vec::new();
        for (name, path, file_type) in children {
            if file_type.is_symlink() {
                entries.entry(name).or_insert_with(|| {
                    Err("Audio storage directory is a symlink; cleanup refused.".to_owned())
                });
            } else if file_type.is_dir() {
                let is_uuid = anlg_fs_sync_core::is_uuid(&name);
                entries.entry(name).or_insert_with(|| Ok(path.clone()));
                if !is_uuid {
                    subdirs.push(path);
                }
            }
        }
        for subdir in subdirs {
            Self::walk(&subdir, entries)?;
        }
        Ok(())
    }

    fn resolve_existing(&self, session: &SessionId) -> Result<Option<PathBuf>> {
        validate_session_id_name(session)?;
        match self.entries.get(session.0.as_ref()) {
            Some(Ok(path)) => {
                validate_directory_chain(&self.sessions_root, path)?;
                Ok(Some(path.clone()))
            }
            Some(Err(message)) => Err(failure(message)),
            None => Ok(None),
        }
    }
}

pub fn session_directory(vault: &Path, session: &SessionId) -> Result<PathBuf> {
    validate_session_id_name(session)?;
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

/// Deletes local audio whose retention expired, and tombstoned or pending-unlink audio under any
/// policy. Active recordings and uploads hold an activity, and pending recovery a lifecycle marker.
pub async fn cleanup(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    retention: Retention,
    now_ms: i64,
) -> Result<Vec<SessionId>> {
    cleanup_with_unlinker(runtime, vault, activities, retention, now_ms, |directory| {
        delete_capture_audio(directory).map_err(failure)
    })
    .await
}

pub(super) async fn cleanup_with_unlinker(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    retention: Retention,
    now_ms: i64,
    unlink: impl Fn(&Path) -> Result<()> + Send + Sync + 'static,
) -> Result<Vec<SessionId>> {
    let unlink = Arc::new(unlink);
    let cutoff = match retention {
        Retention::Never => now_ms,
        Retention::Days(days) => now_ms.saturating_sub(i64::from(days) * 86_400_000),
        Retention::Forever => i64::MIN,
    };
    let mut cursor = String::new();
    let mut deleted = Vec::new();
    let mut dir_index: Option<Arc<SessionDirectoryIndex>> = None;
    loop {
        let after = cursor.clone();
        let page = runtime.submit(move |services| async move {
            services.executor.execute(
                "SELECT id, CAST(unixepoch(created_at) * 1000 AS INTEGER) AS created_ms, \
                 EXISTS (SELECT 1 FROM session_attachments a LEFT JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NOT NULL AND (COALESCE(l.availability, 'present') != 'absent' OR COALESCE(l.pending_unlink, 0) != 0)) AS tombstone, \
                 EXISTS (SELECT 1 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND l.pending_unlink != 0) AS pending_unlink, \
                 EXISTS (SELECT 1 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND l.availability = 'present') AS local_present, \
                 COALESCE((SELECT a.sha256 FROM session_attachments a WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' ORDER BY a.updated_at DESC, a.id LIMIT 1), '') AS catalog_sha256, \
                 COALESCE((SELECT l.absent_sha256 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' ORDER BY a.updated_at DESC, a.id LIMIT 1), '') AS absent_sha256, \
                 deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_attachments a WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NULL AND json_valid(a.metadata_json) AND json_extract(a.metadata_json, '$.transcript_status') = 'processing') AS expirable, \
                 EXISTS (SELECT 1 FROM transcripts t WHERE t.session_id = sessions.id AND t.deleted_at IS NULL AND json_valid(t.words_json) AND json_array_length(t.words_json) > 0) AS has_words \
                 FROM sessions WHERE id > ? AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = 'capture_lifecycle_pending:' || sessions.id) ORDER BY id LIMIT 100".into(),
                vec![json!(after)]).await.map_err(failure)
        })?.receive().await?;
        if page.is_empty() {
            break;
        }
        for row in page {
            cursor = string(&row, "id")?.to_owned();
            // Like shipping, "Don't save" waits for a transcript and trashed notes keep theirs.
            let tombstone = integer(&row, "tombstone")? != 0;
            let pending_unlink = integer(&row, "pending_unlink")? != 0;
            let local_present = integer(&row, "local_present")? != 0;
            let catalog_sha256 = string(&row, "catalog_sha256")
                .unwrap_or_default()
                .to_owned();
            let absent_sha256 = string(&row, "absent_sha256").unwrap_or_default().to_owned();
            let expired = integer(&row, "expirable")? != 0
                && integer(&row, "created_ms").unwrap_or(i64::MAX) <= cutoff
                && (retention != Retention::Never || integer(&row, "has_words")? != 0);
            if !tombstone && !pending_unlink && !expired {
                continue;
            }
            let session = SessionId(cursor.clone().into());
            let _lease = match activities.acquire(session.clone()) {
                Ok(lease) => lease,
                Err(ServiceError::Busy) => continue,
                Err(error) => return Err(error),
            };
            let index = match &dir_index {
                Some(index) => index.clone(),
                None => {
                    let vault_for_index = vault.clone();
                    let built = Arc::new(
                        tokio::task::spawn_blocking(move || {
                            SessionDirectoryIndex::build(&vault_for_index)
                        })
                        .await
                        .map_err(failure)??,
                    );
                    dir_index = Some(built.clone());
                    built
                }
            };
            let existing_directory = index.resolve_existing(&session)?;
            let (had_audio, disk_sha256) = if let Some(directory) = existing_directory.clone() {
                tokio::task::spawn_blocking(move || {
                    if std::fs::symlink_metadata(&directory)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    {
                        return Err(failure("Refusing audio cleanup through a symlink."));
                    }
                    let had_audio = directory_has_capture_audio(&directory).map_err(failure)?;
                    let disk_sha256 = if let Some(audio_path) =
                        anlg_fs_sync_core::audio::path(&directory)
                        && std::fs::symlink_metadata(&audio_path)
                            .is_ok_and(|metadata| metadata.file_type().is_file())
                    {
                        anlg_fs_sync_core::audio::metadata(&directory)
                            .map_err(failure)?
                            .map(|meta| meta.sha256)
                    } else {
                        None
                    };
                    Ok((had_audio, disk_sha256))
                })
                .await
                .map_err(failure)??
            } else {
                (false, None)
            };
            if !had_audio && !tombstone && !local_present && !pending_unlink {
                continue;
            }
            let target_sha256 = if let Some(sha) = disk_sha256 {
                Some(sha)
            } else if pending_unlink {
                Some(absent_sha256)
            } else if tombstone || local_present {
                Some(catalog_sha256)
            } else {
                None
            };
            // Invalidate in-flight restores and record pending unlink for the exact evicted
            // version BEFORE unlinking on disk so a concurrent restore commit cannot publish the
            // recording back, while an interrupted or failed unlink remains retryable.
            if let Some(target_sha) = target_sha256.clone() {
                let id = session.clone();
                runtime
                    .submit(move |services| async move {
                        anlg_db_app::begin_session_audio_unlink(
                            services.db.pool(),
                            id.0.as_ref(),
                            &target_sha,
                        )
                        .await
                        .map_err(failure)?;
                        Ok(())
                    })?
                    .receive()
                    .await?;
            }
            // Resolve fallback path too when an in-flight download may have created the directory
            // right before `begin_session_audio_unlink` acquired the SQLite write lock.
            let cleanup_dir = match existing_directory {
                Some(directory) => Some(directory),
                None if local_present || tombstone || pending_unlink => {
                    let candidate = index.sessions_root.join(session.0.as_ref());
                    reject_symlink(&candidate)?;
                    candidate.exists().then_some(candidate)
                }
                None => None,
            };
            if let Some(directory) = cleanup_dir {
                let unlink = unlink.clone();
                tokio::task::spawn_blocking(move || {
                    if std::fs::symlink_metadata(&directory)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    {
                        return Err(failure("Refusing audio cleanup through a symlink."));
                    }
                    unlink(&directory)
                })
                .await
                .map_err(failure)??;
            }
            if let Some(target_sha) = target_sha256 {
                let id = session.clone();
                runtime
                    .submit(move |services| async move {
                        anlg_db_app::finish_session_audio_unlink(
                            services.db.pool(),
                            id.0.as_ref(),
                            &target_sha,
                        )
                        .await
                        .map_err(failure)?;
                        Ok(())
                    })?
                    .receive()
                    .await?;
            }
            deleted.push(session);
        }
    }
    Ok(deleted)
}
