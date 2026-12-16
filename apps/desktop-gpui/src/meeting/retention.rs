use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::config;
use super::model::{Retention, failure};
use super::store::{integer, string};

/// Per-session async mutex serializing local session audio filesystem mutations across retention
/// unlinks, manual deletions, capture cleanup, and cloud attachment restore/delete-guard commits.
#[derive(Clone, Default)]
pub struct SessionAudioLocks(Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>);

impl SessionAudioLocks {
    pub async fn lock(&self, session_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(session_id.to_owned()).or_default().clone()
        };
        lock.lock_owned().await
    }
}

#[derive(Clone, Default)]
pub struct Activities {
    state: Arc<Mutex<ActivityState>>,
    audio_locks: SessionAudioLocks,
    released: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct ActivityState {
    sessions: HashSet<SessionId>,
    frozen: bool,
}

pub struct Freeze(Activities);

pub struct Activity {
    pub(super) registry: Activities,
    pub(super) session: SessionId,
}

impl Activities {
    pub fn session_audio_locks(&self) -> SessionAudioLocks {
        self.audio_locks.clone()
    }

    pub async fn lock_session_audio(&self, session_id: &str) -> OwnedMutexGuard<()> {
        self.audio_locks.lock(session_id).await
    }

    #[cfg(test)]
    pub(crate) fn has_session_audio_waiter(&self, session_id: &str) -> bool {
        let locks = self
            .audio_locks
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        locks
            .get(session_id)
            .is_some_and(|lock| Arc::strong_count(lock) > 2)
    }

    pub fn freeze(&self) -> Result<Freeze> {
        let mut state = self.state.lock().map_err(failure)?;
        if state.frozen || !state.sessions.is_empty() {
            return Err(ServiceError::Busy);
        }
        state.frozen = true;
        Ok(Freeze(self.clone()))
    }

    pub fn acquire(&self, session: SessionId) -> Result<Activity> {
        let mut state = self.state.lock().map_err(failure)?;
        if state.frozen || !state.sessions.insert(session.clone()) {
            return Err(ServiceError::Busy);
        }
        Ok(Activity {
            registry: self.clone(),
            session,
        })
    }

    pub(crate) async fn acquire_for_recovery(&self, session: &SessionId) -> Result<Activity> {
        loop {
            let released = self.released.notified();
            match self.acquire(session.clone()) {
                Err(ServiceError::Busy) => released.await,
                result => return result,
            }
        }
    }
}

impl Activity {
    pub(crate) fn session_audio_locks(&self) -> SessionAudioLocks {
        self.registry.session_audio_locks()
    }
}

impl Drop for Freeze {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .frozen = false;
        self.0.released.notify_waiters();
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.registry
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .sessions
            .remove(&self.session);
        self.registry.released.notify_waiters();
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

/// Removes every local recording format and capture auxiliary artifact in `directory` for
/// session-wide deletion (explicit manual deletion or synced tombstone cleanup). Callers must hold
/// the per-session audio lock so a concurrent restore cannot publish into `directory`.
pub(crate) fn unlink_all_session_audio(directory: &Path) -> Result<bool> {
    if std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(failure("Refusing audio cleanup through a symlink."));
    }
    anlg_fs_sync_core::audio::delete_all(directory).map_err(failure)
}

/// Revalidates primary session audio files in `directory` against `expected_sha256` and removes
/// only artifacts belonging to that version, leaving any concurrently restored replacement
/// recording (same or different format) untouched.
pub(crate) fn unlink_session_audio_version(
    directory: &Path,
    expected_sha256: Option<&str>,
) -> Result<bool> {
    if std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(failure("Refusing audio cleanup through a symlink."));
    }
    anlg_fs_sync_core::audio::delete_version(directory, expected_sha256).map_err(failure)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UnlinkTarget {
    /// Session-wide deletion (synced tombstone): remove every recording format and capture artifact.
    All,
    /// Version-specific local eviction: remove only artifacts belonging to the targeted SHA-256.
    Version(Option<String>),
}

fn retention_session_columns() -> String {
    let exempt_prefix = anlg_db_app::SESSION_AUDIO_RETENTION_EXEMPT_SETTING_PREFIX;
    format!(
        "id, CAST(unixepoch(created_at) * 1000 AS INTEGER) AS created_ms, \
         EXISTS (SELECT 1 FROM session_attachments a LEFT JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NOT NULL AND (COALESCE(l.availability, 'present') != 'absent' OR COALESCE(l.pending_unlink, 0) != 0)) AS tombstone, \
         EXISTS (SELECT 1 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND l.pending_unlink != 0) AS pending_unlink, \
         EXISTS (SELECT 1 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND l.availability = 'present') AS local_present, \
         COALESCE((SELECT a.sha256 FROM session_attachments a WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' ORDER BY a.updated_at DESC, a.id LIMIT 1), '') AS catalog_sha256, \
         COALESCE((SELECT l.absent_sha256 FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' ORDER BY a.updated_at DESC, a.id LIMIT 1), '') AS absent_sha256, \
         COALESCE((SELECT CASE WHEN json_valid(s.value_json) AND json_type(s.value_json, '$.sha256') = 'text' THEN json_extract(s.value_json, '$.sha256') ELSE '' END FROM app_settings s WHERE s.id = '{exempt_prefix}' || sessions.id LIMIT 1), '') AS retention_exempt_sha256, \
         deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_attachments a WHERE a.session_id = sessions.id AND a.source_type = 'session_audio' AND a.source_id = 'primary' AND a.deleted_at IS NULL AND json_valid(a.metadata_json) AND (json_extract(a.metadata_json, '$.transcript_status') = 'processing' OR COALESCE(json_extract(CASE WHEN json_valid(a.metadata_json) THEN a.metadata_json ELSE '{{}}' END, '$.untranscribed_audio'), 0) = 1)) AS expirable, \
         EXISTS (SELECT 1 FROM transcripts t WHERE t.session_id = sessions.id AND t.deleted_at IS NULL AND json_valid(t.words_json) AND json_array_length(t.words_json) > 0) AS has_words"
    )
}

struct RetentionCandidate {
    id: String,
    tombstone: bool,
    pending_unlink: bool,
    local_present: bool,
    catalog_sha256: String,
    absent_sha256: String,
    retention_exempt_sha256: String,
    expired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RetentionAction {
    Skip,
    /// Synced or manual tombstone: fence catalog hash (if any) and remove all local audio artifacts.
    UnlinkTombstone {
        fence_sha256: String,
    },
    /// Resume an unfinished version-scoped unlink (even under `Retention::Forever`).
    ResumePendingUnlink {
        target_sha256: String,
    },
    /// Evict an expired primary audio version (or leftover uncataloged capture artifacts).
    EvictExpired {
        target_sha256: Option<String>,
    },
}

impl RetentionAction {
    fn fence_sha256(&self) -> Option<&str> {
        match self {
            Self::Skip => None,
            Self::UnlinkTombstone { fence_sha256 } => Some(fence_sha256.as_str()),
            Self::ResumePendingUnlink { target_sha256 } => Some(target_sha256.as_str()),
            Self::EvictExpired { target_sha256 } => target_sha256.as_deref(),
        }
    }

    fn unlink_target(&self) -> UnlinkTarget {
        match self {
            Self::UnlinkTombstone { .. } => UnlinkTarget::All,
            Self::ResumePendingUnlink { target_sha256 } => {
                UnlinkTarget::Version(Some(target_sha256.clone()))
            }
            Self::EvictExpired { target_sha256 } => UnlinkTarget::Version(target_sha256.clone()),
            Self::Skip => UnlinkTarget::Version(None),
        }
    }
}

impl RetentionCandidate {
    fn from_row(row: &Value, retention: Retention, cutoff: i64) -> Result<Self> {
        let id = string(row, "id")?.to_owned();
        // Like shipping, "Don't save" waits for a transcript and trashed notes keep theirs.
        let tombstone = integer(row, "tombstone")? != 0;
        let pending_unlink = integer(row, "pending_unlink")? != 0;
        let local_present = integer(row, "local_present")? != 0;
        let catalog_sha256 = string(row, "catalog_sha256").unwrap_or_default().to_owned();
        let absent_sha256 = string(row, "absent_sha256").unwrap_or_default().to_owned();
        let retention_exempt_sha256 = string(row, "retention_exempt_sha256")
            .unwrap_or_default()
            .to_owned();
        let expired = integer(row, "expirable")? != 0
            && integer(row, "created_ms").unwrap_or(i64::MAX) <= cutoff
            && (retention != Retention::Never || integer(row, "has_words")? != 0);
        Ok(Self {
            id,
            tombstone,
            pending_unlink,
            local_present,
            catalog_sha256,
            absent_sha256,
            retention_exempt_sha256,
            expired,
        })
    }

    fn is_retention_exempt(&self, sha256: &str) -> bool {
        !sha256.is_empty() && self.retention_exempt_sha256 == sha256
    }

    fn eligible(&self) -> bool {
        self.tombstone
            || self.pending_unlink
            || (self.expired && !self.is_retention_exempt(&self.catalog_sha256))
    }

    fn plan_action(
        &self,
        had_audio: bool,
        primary_files: &[anlg_fs_sync_core::audio::AudioFileMetadata],
    ) -> RetentionAction {
        if !self.eligible() {
            return RetentionAction::Skip;
        }
        if !had_audio && !self.tombstone && !self.local_present && !self.pending_unlink {
            return RetentionAction::Skip;
        }
        if self.tombstone {
            return RetentionAction::UnlinkTombstone {
                fence_sha256: self.catalog_sha256.clone(),
            };
        }
        if !self.expired && self.pending_unlink {
            return RetentionAction::ResumePendingUnlink {
                target_sha256: self.absent_sha256.clone(),
            };
        }
        if !primary_files.is_empty() {
            let target_sha256 = if !self.catalog_sha256.is_empty()
                && primary_files
                    .iter()
                    .any(|meta| meta.sha256 == self.catalog_sha256)
            {
                self.catalog_sha256.clone()
            } else {
                primary_files[0].sha256.clone()
            };
            if self.is_retention_exempt(&target_sha256) {
                return RetentionAction::Skip;
            }
            return RetentionAction::EvictExpired {
                target_sha256: Some(target_sha256),
            };
        }
        if self.pending_unlink {
            return RetentionAction::ResumePendingUnlink {
                target_sha256: self.absent_sha256.clone(),
            };
        }
        if self.local_present {
            if self.is_retention_exempt(&self.catalog_sha256) {
                return RetentionAction::Skip;
            }
            return RetentionAction::EvictExpired {
                target_sha256: Some(self.catalog_sha256.clone()),
            };
        }
        if self.is_retention_exempt(&self.catalog_sha256) {
            return RetentionAction::Skip;
        }
        RetentionAction::EvictExpired {
            target_sha256: None,
        }
    }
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
    cleanup_with_unlinker(
        runtime,
        vault,
        activities,
        retention,
        now_ms,
        |directory, target| async move {
            tokio::task::spawn_blocking(move || match target {
                UnlinkTarget::All => unlink_all_session_audio(&directory).map(|_| ()),
                UnlinkTarget::Version(expected_sha256) => {
                    unlink_session_audio_version(&directory, expected_sha256.as_deref()).map(|_| ())
                }
            })
            .await
            .map_err(failure)?
        },
    )
    .await
}

pub(super) async fn cleanup_with_unlinker<F, Fut>(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    retention: Retention,
    now_ms: i64,
    unlink: F,
) -> Result<Vec<SessionId>>
where
    F: Fn(PathBuf, UnlinkTarget) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    let cutoff = match retention {
        Retention::Never => now_ms,
        Retention::Days(days) => now_ms.saturating_sub(i64::from(days) * 86_400_000),
        Retention::Forever => i64::MIN,
    };
    runtime
        .submit(move |services| async move {
            let mut tx = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            anlg_db_app::reconcile_backed_up_session_audio_retention_exemptions(&mut tx)
                .await
                .map_err(failure)?;
            tx.commit().await.map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await?;
    let columns = retention_session_columns();
    let page_sql = format!(
        "SELECT {columns} FROM sessions \
         WHERE id > ? AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = 'capture_lifecycle_pending:' || sessions.id) \
         ORDER BY id LIMIT 100"
    );
    let single_sql = format!(
        "SELECT {columns} FROM sessions \
         WHERE id = ? AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = 'capture_lifecycle_pending:' || sessions.id) \
         LIMIT 1"
    );
    let mut cursor = String::new();
    let mut deleted = Vec::new();
    let mut dir_index: Option<Arc<SessionDirectoryIndex>> = None;
    loop {
        let after = cursor.clone();
        let query = page_sql.clone();
        let page = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(query, vec![json!(after)])
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        if page.is_empty() {
            break;
        }
        for row in page {
            let candidate = RetentionCandidate::from_row(&row, retention, cutoff)?;
            cursor = candidate.id.clone();
            if !candidate.eligible() {
                continue;
            }
            let session = SessionId(cursor.clone().into());
            let _lease = match activities.acquire(session.clone()) {
                Ok(lease) => lease,
                Err(ServiceError::Busy) => continue,
                Err(error) => return Err(error),
            };
            // Serialize retention inspection, DB fencing, and version-targeted unlink against
            // concurrent cloud attachment restore publication for the same session.
            let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;

            // Re-read eligibility and eviction state under the per-session audio lock so a
            // concurrent restore that committed right before we acquired the lock is observed.
            let fresh_id = session.clone();
            let fresh_query = single_sql.clone();
            let fresh_rows = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(fresh_query, vec![json!(fresh_id)])
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await?;
            let Some(fresh_row) = fresh_rows.first() else {
                continue;
            };
            let current = RetentionCandidate::from_row(fresh_row, retention, cutoff)?;
            if !current.eligible() {
                continue;
            }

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
            let existing_directory = match index.resolve_existing(&session) {
                Ok(Some(directory)) => Some(directory),
                Ok(None) => {
                    let candidate_dir = index.sessions_root.join(session.0.as_ref());
                    match reject_symlink(&candidate_dir) {
                        Ok(()) => candidate_dir.exists().then_some(candidate_dir),
                        Err(error) => {
                            tracing::warn!(
                                session_id = %session.0,
                                %error,
                                "skipping session audio retention after directory check failure"
                            );
                            continue;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = %session.0,
                        %error,
                        "skipping session audio retention after directory lookup failure"
                    );
                    continue;
                }
            };
            let (had_audio, primary_files) = if let Some(directory) = existing_directory.clone() {
                let is_tombstone = current.tombstone;
                match tokio::task::spawn_blocking(move || {
                    if std::fs::symlink_metadata(&directory)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    {
                        return Err(failure("Refusing audio cleanup through a symlink."));
                    }
                    if is_tombstone {
                        return Ok((true, Vec::new()));
                    }
                    let had_audio = directory_has_capture_audio(&directory).map_err(failure)?;
                    let primary_files =
                        anlg_fs_sync_core::audio::primary_files_metadata(&directory)
                            .map_err(failure)?;
                    Ok((had_audio, primary_files))
                })
                .await
                .map_err(failure)?
                {
                    Ok(inspected) => inspected,
                    Err(error) => {
                        tracing::warn!(
                            session_id = %session.0,
                            %error,
                            "skipping session audio retention after audio inspection failure"
                        );
                        continue;
                    }
                }
            } else {
                (false, Vec::new())
            };
            let action = current.plan_action(had_audio, &primary_files);
            if action == RetentionAction::Skip {
                continue;
            }
            let target_sha256 = action.fence_sha256().map(str::to_owned);
            let unlink_target = action.unlink_target();
            // Invalidate in-flight uploads and restores and record pending unlink for the exact
            // evicted version BEFORE unlinking on disk so neither a concurrent restore nor a
            // concurrent upload can commit stale state after unlink, while an interrupted or
            // failed unlink remains retryable.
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
            if let Some(directory) = existing_directory {
                unlink(directory, unlink_target).await?;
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
