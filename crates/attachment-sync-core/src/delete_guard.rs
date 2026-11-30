use std::collections::HashSet;
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anlg_db_app::{ATTACHMENT_LOCAL_PRESENT_SQL, RETENTION_EVICTED_AUDIO_SQL};
use anlg_e2ee::{
    AttachmentBlobCiphertextMetadata, AttachmentBlobContext, AttachmentBlobMetadata,
    AttachmentBlobPlaintextMetadata, WorkspaceKey,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::{
    cleanup_shared_upload_path, file_matches, file_matches_cancellable,
    file_matches_cancellable_async, sync_destination_directory, valid_cache_id, valid_sha256,
};
use crate::control::DownloadOperation;
use crate::error::{Error, Result};
use crate::layout::TransferPaths;
use crate::models::{
    CommitDeleteGuardOutcome, DeleteCommitLocalDisposition, DeleteGuardOutcome,
    DeleteSourcePreflight, LocalAttachment, PreparedDeleteGuard,
};
use crate::validation::{
    FORMAT_VERSION, MAX_CIPHERTEXT_BYTES, attachment_backup_refs, plaintext_metadata,
    private_object_id, validate_opaque_id, validate_plaintext_size,
};

pub const DELETE_GUARD_ORPHAN_GRACE: Duration = Duration::from_secs(15 * 60);

pub const DELETE_PREFLIGHT_SELECT: &str = "SELECT
   job.attachment_id,
   job.session_id,
   job.workspace_id,
   job.expected_sha256,
   job.expected_size_bytes,
   job.object_key,
   job.cache_id,
   job.ciphertext_sha256,
   job.ciphertext_size_bytes,
   attachment.id AS current_attachment_id,
   attachment.relative_path,
   attachment.source_type,
   attachment.sha256 AS attachment_sha256,
   attachment.size_bytes AS attachment_size_bytes,
   attachment.cloud_object_key AS attachment_cloud_object_key,
   attachment.cloud_sync_enabled,
   attachment.deleted_at,
   COALESCE(local.availability, 'absent') AS local_availability,
   COALESCE(local.absent_sha256, '') AS local_absent_sha256,
   COALESCE(local.pending_unlink, 0) AS local_pending_unlink
 FROM attachment_transfer_jobs AS job
 LEFT JOIN session_attachments AS attachment
   ON attachment.id = job.attachment_id
  AND attachment.session_id = job.session_id
  AND attachment.workspace_id = job.workspace_id
 LEFT JOIN attachment_local_state AS local
   ON local.attachment_id = attachment.id
 WHERE job.id = ? AND job.attempt_count = ?
   AND job.direction = 'delete' AND job.phase = 'finalizing'
 LIMIT 1";

pub struct DeleteGuardFileGuard {
    path: Option<PathBuf>,
}

struct CancellableReader<R> {
    inner: R,
    cancellation: CancellationToken,
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        let read = self.inner.read(buffer)?;
        if self.cancellation.is_cancelled() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        Ok(read)
    }
}

impl DeleteGuardFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn disarm(mut self) {
        self.path = None;
    }
}

impl Drop for DeleteGuardFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = cleanup_delete_guard_path(&path);
        }
    }
}

pub enum DeleteGuardReconcile {
    Ready(Vec<PathBuf>),
    Retry {
        staged: tempfile::NamedTempFile,
        conflicts: Vec<PathBuf>,
        error: Error,
    },
}

pub fn delete_source_attachment(record: &DeleteSourcePreflight) -> Result<Option<LocalAttachment>> {
    let Some(attachment_id) = record.current_attachment_id.as_ref() else {
        return Ok(None);
    };
    if record.deleted_at.is_some() {
        return Ok(None);
    }
    let cloud_object_key = record
        .attachment_cloud_object_key
        .as_ref()
        .ok_or(Error::InvalidTransferState)?;
    if cloud_object_key != &record.object_key {
        return Ok(None);
    }
    let sha256 = record
        .attachment_sha256
        .as_ref()
        .ok_or(Error::InvalidTransferState)?;
    let size_bytes = record
        .attachment_size_bytes
        .ok_or(Error::InvalidTransferState)?;
    if sha256 != &record.expected_sha256 || size_bytes != record.expected_size_bytes {
        return Ok(None);
    }
    if !matches!(record.cloud_sync_enabled, Some(0 | 1)) {
        return Err(Error::InvalidTransferState);
    }
    Ok(Some(LocalAttachment {
        attachment_id: attachment_id.clone(),
        session_id: record.session_id.clone(),
        workspace_id: record.workspace_id.clone(),
        relative_path: record
            .relative_path
            .clone()
            .ok_or(Error::InvalidTransferState)?,
        source_type: record
            .source_type
            .clone()
            .ok_or(Error::InvalidTransferState)?,
        sha256: sha256.clone(),
        size_bytes,
    }))
}

pub fn delete_commit_local_disposition(
    record: &DeleteSourcePreflight,
) -> Result<DeleteCommitLocalDisposition> {
    let Some(attachment) = delete_source_attachment(record)? else {
        return Ok(DeleteCommitLocalDisposition::NoLiveReference);
    };
    if record.is_retention_evicted() {
        return Ok(DeleteCommitLocalDisposition::PreserveRetentionAbsence);
    }
    Ok(DeleteCommitLocalDisposition::RestoreLocal(attachment))
}

pub fn exact_delete_dependency(record: &DeleteSourcePreflight) -> Result<bool> {
    if delete_source_attachment(record)?.is_none() {
        return Ok(false);
    }
    Ok(record.cloud_sync_enabled == Some(1)
        || record.local_availability != "present"
        || record.local_pending_unlink != 0
        || record.is_retention_evicted())
}

pub fn same_delete_job(left: &DeleteSourcePreflight, right: &DeleteSourcePreflight) -> bool {
    left.attachment_id == right.attachment_id
        && left.session_id == right.session_id
        && left.workspace_id == right.workspace_id
        && left.expected_sha256 == right.expected_sha256
        && left.expected_size_bytes == right.expected_size_bytes
        && left.object_key == right.object_key
        && left.cache_id == right.cache_id
        && left.ciphertext_sha256 == right.ciphertext_sha256
        && left.ciphertext_size_bytes == right.ciphertext_size_bytes
}

pub fn delete_guard_metadata(
    record: &DeleteSourcePreflight,
    key: &WorkspaceKey,
    remote_workspace_id: &str,
    plaintext: &AttachmentBlobPlaintextMetadata,
) -> Result<Option<AttachmentBlobMetadata>> {
    if record.cache_id.is_empty()
        || !valid_cache_id(&record.cache_id)
        || !valid_sha256(&record.ciphertext_sha256)
    {
        return Ok(None);
    }
    let ciphertext_size = match u64::try_from(record.ciphertext_size_bytes) {
        Ok(size) if size > 0 && size <= MAX_CIPHERTEXT_BYTES => size,
        _ => return Ok(None),
    };
    let expected_size = key.attachment_blob_ciphertext_size(
        remote_workspace_id,
        &record.attachment_id,
        plaintext.size_bytes,
    )?;
    if ciphertext_size != expected_size {
        return Ok(None);
    }
    Ok(Some(AttachmentBlobMetadata {
        version: u8::try_from(FORMAT_VERSION).map_err(|_| Error::InvalidMetadata)?,
        plaintext: plaintext.clone(),
        ciphertext: AttachmentBlobCiphertextMetadata::from_hex(
            ciphertext_size,
            &record.ciphertext_sha256,
        )?,
    }))
}

pub fn delete_source_changed(error: &Error) -> bool {
    match error {
        Error::LocalAttachmentUnavailable
        | Error::ChecksumMismatch
        | Error::E2ee(anlg_e2ee::AttachmentBlobError::SourceMismatch) => true,
        Error::Io(source) => source.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

pub fn seal_delete_guard(
    key: &WorkspaceKey,
    context: &AttachmentBlobContext,
    source_path: &Path,
    guard_path: &Path,
    expected: &AttachmentBlobPlaintextMetadata,
    cancellation: &CancellationToken,
) -> Result<(AttachmentBlobMetadata, DeleteGuardFileGuard)> {
    let mut source = CancellableReader {
        inner: std::fs::File::open(source_path)?,
        cancellation: cancellation.clone(),
    };
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut destination = options.open(guard_path)?;
    let guard = DeleteGuardFileGuard::new(guard_path.to_path_buf());
    let metadata = match key.seal_attachment_blob(context, &mut source, &mut destination, expected)
    {
        Ok(metadata) => metadata,
        Err(anlg_e2ee::AttachmentBlobError::Io(error))
            if error.kind() == std::io::ErrorKind::ConnectionAborted =>
        {
            return Err(Error::Cancelled);
        }
        Err(error) => return Err(error.into()),
    };
    destination.sync_all()?;
    Ok((metadata, guard))
}

pub fn stage_delete_guard_restore(
    key: &WorkspaceKey,
    context: &AttachmentBlobContext,
    guard_path: &Path,
    destination_parent: &Path,
    expected: &AttachmentBlobMetadata,
    cancellation: &CancellationToken,
) -> Result<tempfile::NamedTempFile> {
    std::fs::create_dir_all(destination_parent)?;
    let mut source = CancellableReader {
        inner: std::fs::File::open(guard_path)?,
        cancellation: cancellation.clone(),
    };
    let mut temp = tempfile::NamedTempFile::new_in(destination_parent)?;
    match key.open_attachment_blob(context, &mut source, &mut temp, expected) {
        Ok(_) => {}
        Err(anlg_e2ee::AttachmentBlobError::Io(error))
            if error.kind() == std::io::ErrorKind::ConnectionAborted =>
        {
            return Err(Error::Cancelled);
        }
        Err(error) => return Err(error.into()),
    }
    temp.flush()?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

pub fn reconcile_staged_delete_guard(
    staged: tempfile::NamedTempFile,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<Vec<PathBuf>> {
    match reconcile_staged_delete_guard_once(
        staged,
        destination,
        expected_size,
        expected_sha256,
        Vec::new(),
    )? {
        DeleteGuardReconcile::Ready(conflicts) => Ok(conflicts),
        DeleteGuardReconcile::Retry { error, .. } => Err(error),
    }
}

pub fn reconcile_staged_delete_guard_once(
    staged: tempfile::NamedTempFile,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    conflicts: Vec<PathBuf>,
) -> Result<DeleteGuardReconcile> {
    reconcile_staged_delete_guard_once_with_sync(
        staged,
        destination,
        expected_size,
        expected_sha256,
        conflicts,
        sync_destination_directory,
    )
}

fn reconcile_staged_delete_guard_once_with_sync<S>(
    staged: tempfile::NamedTempFile,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    mut conflicts: Vec<PathBuf>,
    mut sync_dir: S,
) -> Result<DeleteGuardReconcile>
where
    S: FnMut(&Path) -> Result<()>,
{
    let parent = destination
        .parent()
        .ok_or(Error::LocalAttachmentUnavailable)?;
    if let Err(error) = std::fs::create_dir_all(parent) {
        return Ok(DeleteGuardReconcile::Retry {
            staged,
            conflicts,
            error: error.into(),
        });
    }

    match regular_file_matches(destination, expected_size, expected_sha256) {
        Ok(true) => {
            if let Err(error) = sync_dir(parent) {
                return Ok(DeleteGuardReconcile::Retry {
                    staged,
                    conflicts,
                    error,
                });
            }
            return Ok(DeleteGuardReconcile::Ready(conflicts));
        }
        Ok(false) => {}
        Err(error) => {
            return Ok(DeleteGuardReconcile::Retry {
                staged,
                conflicts,
                error,
            });
        }
    }
    match std::fs::symlink_metadata(destination) {
        Ok(_) => {
            let conflict = unique_attachment_conflict_path(destination)?;
            match std::fs::rename(destination, &conflict) {
                Ok(()) => {
                    conflicts.push(conflict);
                    if let Err(error) = sync_dir(parent) {
                        return Ok(DeleteGuardReconcile::Retry {
                            staged,
                            conflicts,
                            error,
                        });
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Ok(DeleteGuardReconcile::Retry {
                        staged,
                        conflicts,
                        error: error.into(),
                    });
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Ok(DeleteGuardReconcile::Retry {
                staged,
                conflicts,
                error: error.into(),
            });
        }
    }
    match staged.persist_noclobber(destination) {
        Ok(_) => {
            sync_dir(parent)?;
            Ok(DeleteGuardReconcile::Ready(conflicts))
        }
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(DeleteGuardReconcile::Retry {
                staged: error.file,
                conflicts,
                error: Error::DeleteGuardChanged,
            })
        }
        Err(error) => Ok(DeleteGuardReconcile::Retry {
            staged: error.file,
            conflicts,
            error: Error::Io(error.error),
        }),
    }
}

fn regular_file_matches(path: &Path, expected_size: u64, expected_sha256: &str) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => Ok(false),
        Ok(_) => file_matches(path, expected_size, expected_sha256),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn unique_attachment_conflict_path(destination: &Path) -> Result<PathBuf> {
    let parent = destination
        .parent()
        .ok_or(Error::LocalAttachmentUnavailable)?;
    let filename = destination
        .file_name()
        .ok_or(Error::LocalAttachmentUnavailable)?
        .to_string_lossy();
    Ok(parent.join(format!("{filename}.anarlog-conflict-{}", Uuid::new_v4())))
}

pub async fn create_delete_guard_root(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    let metadata = tokio::fs::symlink_metadata(path).await?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::CacheUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}

pub fn delete_guard_path(root: &Path, guard_id: &str) -> Result<PathBuf> {
    if !valid_cache_id(guard_id) {
        return Err(Error::InvalidTransferState);
    }
    Ok(root.join(format!("{guard_id}.anb1")))
}

pub async fn guarded_file_matches_async(
    path: PathBuf,
    expected_size: u64,
    expected_sha256: String,
    cancellation: CancellationToken,
) -> Result<bool> {
    tokio::task::spawn_blocking(move || {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !metadata.file_type().is_file() {
            return Ok(false);
        }
        file_matches_cancellable(&path, expected_size, &expected_sha256, &cancellation)
    })
    .await
    .map_err(|_| Error::CacheUnavailable)?
}

pub fn cleanup_delete_guard_path(path: &Path) -> Result<bool> {
    cleanup_shared_upload_path(path)
}

pub async fn cleanup_linked_delete_guard(paths: &TransferPaths, guard_id: &str) {
    if !valid_cache_id(guard_id) {
        return;
    }
    let Ok(path) = delete_guard_path(&paths.delete_guard_root(), guard_id) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || cleanup_delete_guard_path(&path)).await;
}

pub fn reconcile_delete_guard_files(
    root: &Path,
    referenced: &HashSet<String>,
    orphan_before: SystemTime,
) -> Result<u64> {
    let root_metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    if !root_metadata.file_type().is_dir() || root_metadata.file_type().is_symlink() {
        return Err(Error::CacheUnavailable);
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut removed = 0_u64;
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() && !file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "anb1") {
            continue;
        }
        let guard_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        if valid_cache_id(guard_id) && referenced.contains(guard_id) {
            continue;
        }
        if std::fs::symlink_metadata(&path)?.modified()? > orphan_before {
            continue;
        }
        if cleanup_delete_guard_path(&path)? {
            removed = removed.saturating_add(1);
        }
    }
    Ok(removed)
}

fn collect_orphan_delete_guard_candidates(
    root: &Path,
    referenced: &HashSet<String>,
    orphan_before: SystemTime,
) -> Result<Vec<(PathBuf, Option<String>)>> {
    let root_metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !root_metadata.file_type().is_dir() || root_metadata.file_type().is_symlink() {
        return Err(Error::CacheUnavailable);
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() && !file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "anb1") {
            continue;
        }
        let guard_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        let valid_id = if valid_cache_id(guard_id) {
            if referenced.contains(guard_id) {
                continue;
            }
            Some(guard_id.to_string())
        } else {
            None
        };
        let modified = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.modified()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if modified > orphan_before {
            continue;
        }
        candidates.push((path, valid_id));
    }
    Ok(candidates)
}

pub async fn reconcile_delete_guards(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
) -> Result<u64> {
    let orphan_before = SystemTime::now()
        .checked_sub(DELETE_GUARD_ORPHAN_GRACE)
        .ok_or(Error::CacheUnavailable)?;
    reconcile_delete_guards_before(pool, paths, orphan_before).await
}

async fn reconcile_delete_guards_before(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
    orphan_before: SystemTime,
) -> Result<u64> {
    let referenced = sqlx::query_scalar::<_, String>(
        "SELECT cache_id FROM attachment_transfer_jobs
         WHERE direction = 'delete' AND phase <> 'completed' AND cache_id <> ''",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .filter(|cache_id| valid_cache_id(cache_id))
    .collect::<HashSet<_>>();
    let root = paths.delete_guard_root();
    let candidates = tokio::task::spawn_blocking(move || {
        collect_orphan_delete_guard_candidates(&root, &referenced, orphan_before)
    })
    .await
    .map_err(|_| Error::CacheUnavailable)??;
    if candidates.is_empty() {
        return Ok(0);
    }
    reconcile_delete_guard_candidates(pool, candidates, orphan_before).await
}

async fn reconcile_delete_guard_candidates(
    pool: &sqlx::SqlitePool,
    candidates: Vec<(PathBuf, Option<String>)>,
    orphan_before: SystemTime,
) -> Result<u64> {
    let mut removed = 0_u64;
    for (path, valid_id) in candidates {
        // Run each check-and-unlink step inside a spawned task so dropping the
        // outer sweep future cannot drop the BEGIN IMMEDIATE transaction (and
        // release the SQLite write lock) before the blocking unlink finishes.
        let pool = pool.clone();
        let unlinked = tokio::spawn(async move {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            if let Some(guard_id) = valid_id.as_deref() {
                let is_referenced: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                       SELECT 1 FROM attachment_transfer_jobs
                       WHERE direction = 'delete' AND phase <> 'completed' AND cache_id = ?
                     )",
                )
                .bind(guard_id)
                .fetch_one(&mut *tx)
                .await?;
                if is_referenced {
                    tx.commit().await?;
                    return Ok(false);
                }
            }
            let path_for_unlink = path.clone();
            let unlinked = tokio::task::spawn_blocking(move || -> Result<bool> {
                let metadata = match std::fs::symlink_metadata(&path_for_unlink) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(error) => return Err(error.into()),
                };
                if metadata.modified()? > orphan_before {
                    return Ok(false);
                }
                cleanup_delete_guard_path(&path_for_unlink)
            })
            .await
            .map_err(|_| Error::CacheUnavailable)??;
            tx.commit().await?;
            Ok::<bool, Error>(unlinked)
        })
        .await
        .map_err(|_| Error::CacheUnavailable)??;
        if unlinked {
            removed = removed.saturating_add(1);
        }
    }
    Ok(removed)
}

async fn clear_delete_guard_link(
    pool: &sqlx::SqlitePool,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    record: &DeleteSourcePreflight,
) -> Result<()> {
    operation.ensure_active()?;
    if record.cache_id.is_empty()
        && record.ciphertext_sha256.is_empty()
        && record.ciphertext_size_bytes == 0
    {
        return Ok(());
    }
    operation.begin_commit()?;
    let cleared = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET cache_id = '', ciphertext_sha256 = '', ciphertext_size_bytes = 0,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND attempt_count = ?
           AND direction = 'delete' AND phase = 'finalizing'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ? AND object_key = ?
           AND cache_id = ? AND ciphertext_sha256 = ? AND ciphertext_size_bytes = ?",
    )
    .bind(job_id)
    .bind(attempt_count)
    .bind(&record.attachment_id)
    .bind(&record.session_id)
    .bind(&record.workspace_id)
    .bind(&record.expected_sha256)
    .bind(record.expected_size_bytes)
    .bind(&record.object_key)
    .bind(&record.cache_id)
    .bind(&record.ciphertext_sha256)
    .bind(record.ciphertext_size_bytes)
    .execute(pool)
    .await?;
    if cleared.rows_affected() != 1 {
        return Err(Error::DeleteGuardChanged);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare_delete_guard<F, K>(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
    resolve_source_path: F,
    workspace_key: K,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    create_guard: bool,
) -> Result<PreparedDeleteGuard>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
{
    operation.ensure_active()?;
    validate_opaque_id(job_id)?;
    if attempt_count <= 0 {
        return Err(Error::InvalidTransferState);
    }
    let record = sqlx::query_as::<_, DeleteSourcePreflight>(DELETE_PREFLIGHT_SELECT)
        .bind(job_id)
        .bind(attempt_count)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::InvalidTransferState)?;
    if !valid_sha256(&record.expected_sha256) || record.object_key.is_empty() {
        return Err(Error::InvalidMetadata);
    }
    let expected = plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
    let expected_size = expected.size_bytes;
    let remote_workspace_id =
        anlg_db_app::local_library_remote_workspace(pool, &record.workspace_id).await?;
    let key = workspace_key(&remote_workspace_id)?;
    let (attachment_ref, version_ref) =
        attachment_backup_refs(&key, &remote_workspace_id, &record.attachment_id, &expected)?;
    let prepared = |outcome| PreparedDeleteGuard {
        attachment_ref: attachment_ref.clone(),
        version_ref: version_ref.clone(),
        outcome,
    };
    if !create_guard {
        return Ok(prepared(DeleteGuardOutcome::Skip));
    }
    let Some(attachment) = delete_source_attachment(&record)? else {
        clear_delete_guard_link(pool, operation, job_id, attempt_count, &record).await?;
        cleanup_linked_delete_guard(paths, &record.cache_id).await;
        return Ok(prepared(DeleteGuardOutcome::DeleteDirectly));
    };
    if record.is_retention_evicted() || record.local_pending_unlink != 0 {
        return Ok(prepared(DeleteGuardOutcome::Skip));
    }

    let object_id = private_object_id(&record.object_key)?;
    let context = AttachmentBlobContext::new(
        remote_workspace_id.clone(),
        record.attachment_id.clone(),
        object_id,
    )?;
    let guard_root = paths.delete_guard_root();
    create_delete_guard_root(&guard_root).await?;

    if let Some(metadata) = delete_guard_metadata(&record, &key, &remote_workspace_id, &expected)? {
        let guard_path = delete_guard_path(&guard_root, &record.cache_id)?;
        if guarded_file_matches_async(
            guard_path,
            metadata.ciphertext.size_bytes,
            metadata.ciphertext.sha256_hex(),
            operation.cancellation().clone(),
        )
        .await?
        {
            operation.ensure_active()?;
            return Ok(prepared(DeleteGuardOutcome::DeleteWithGuard {
                guard_id: record.cache_id,
            }));
        }
    }

    let source_path = match resolve_source_path(&attachment) {
        Ok(path) if path.is_file() => path,
        Ok(_) | Err(Error::LocalAttachmentUnavailable) => {
            clear_delete_guard_link(pool, operation, job_id, attempt_count, &record).await?;
            cleanup_linked_delete_guard(paths, &record.cache_id).await;
            return Ok(prepared(DeleteGuardOutcome::Skip));
        }
        Err(error) => return Err(error),
    };
    if !file_matches_cancellable_async(
        source_path.clone(),
        expected_size,
        record.expected_sha256.clone(),
        operation.cancellation().clone(),
    )
    .await?
    {
        clear_delete_guard_link(pool, operation, job_id, attempt_count, &record).await?;
        cleanup_linked_delete_guard(paths, &record.cache_id).await;
        return Ok(prepared(DeleteGuardOutcome::Skip));
    }
    operation.ensure_active()?;

    let guard_id = Uuid::new_v4().to_string();
    let guard_path = delete_guard_path(&guard_root, &guard_id)?;
    let guard_path_for_seal = guard_path.clone();
    let operation_cancellation = operation.cancellation().clone();
    let seal_result = tokio::task::spawn_blocking(move || {
        seal_delete_guard(
            &key,
            &context,
            &source_path,
            &guard_path_for_seal,
            &expected,
            &operation_cancellation,
        )
    })
    .await
    .map_err(|_| Error::CacheUnavailable)?;
    let (metadata, guard) = match seal_result {
        Ok(result) => result,
        Err(error) if delete_source_changed(&error) => {
            clear_delete_guard_link(pool, operation, job_id, attempt_count, &record).await?;
            cleanup_linked_delete_guard(paths, &record.cache_id).await;
            return Ok(prepared(DeleteGuardOutcome::Skip));
        }
        Err(error) => return Err(error),
    };
    operation.ensure_active()?;
    let guard_root_for_sync = guard_root.clone();
    tokio::task::spawn_blocking(move || sync_destination_directory(&guard_root_for_sync))
        .await
        .map_err(|_| Error::CacheUnavailable)??;
    operation.ensure_active()?;
    let ciphertext_sha256 = metadata.ciphertext.sha256_hex();
    let ciphertext_size_bytes =
        i64::try_from(metadata.ciphertext.size_bytes).map_err(|_| Error::InvalidMetadata)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let guard_exists = match tokio::fs::symlink_metadata(&guard_path).await {
        Ok(metadata) => metadata.file_type().is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if !guard_exists {
        return Err(Error::CacheUnavailable);
    }
    operation.begin_commit()?;
    let update_guard_sql = format!(
        "UPDATE attachment_transfer_jobs
         SET cache_id = ?, ciphertext_sha256 = ?, ciphertext_size_bytes = ?,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND attempt_count = ?
           AND direction = 'delete' AND phase = 'finalizing'
           AND attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND expected_sha256 = ? AND expected_size_bytes = ? AND object_key = ?
           AND cache_id = ? AND ciphertext_sha256 = ? AND ciphertext_size_bytes = ?
           AND EXISTS (
             SELECT 1 FROM session_attachments AS attachment
             JOIN attachment_local_state AS local
               ON local.attachment_id = attachment.id
             WHERE attachment.id = attachment_transfer_jobs.attachment_id
               AND attachment.session_id = attachment_transfer_jobs.session_id
               AND attachment.workspace_id = attachment_transfer_jobs.workspace_id
               AND attachment.sha256 = attachment_transfer_jobs.expected_sha256
               AND attachment.size_bytes = attachment_transfer_jobs.expected_size_bytes
               AND attachment.cloud_object_key = attachment_transfer_jobs.object_key
               AND attachment.relative_path = ? AND attachment.source_type = ?
               AND attachment.deleted_at IS NULL
               AND {ATTACHMENT_LOCAL_PRESENT_SQL}
               AND NOT {RETENTION_EVICTED_AUDIO_SQL}
           )"
    );
    let updated = sqlx::query(sqlx::AssertSqlSafe(update_guard_sql))
        .bind(&guard_id)
        .bind(&ciphertext_sha256)
        .bind(ciphertext_size_bytes)
        .bind(job_id)
        .bind(attempt_count)
        .bind(&record.attachment_id)
        .bind(&record.session_id)
        .bind(&record.workspace_id)
        .bind(&record.expected_sha256)
        .bind(record.expected_size_bytes)
        .bind(&record.object_key)
        .bind(&record.cache_id)
        .bind(&record.ciphertext_sha256)
        .bind(record.ciphertext_size_bytes)
        .bind(&attachment.relative_path)
        .bind(&attachment.source_type)
        .execute(&mut *transaction)
        .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::DeleteGuardChanged);
    }
    transaction.commit().await?;
    guard.disarm();
    cleanup_linked_delete_guard(paths, &record.cache_id).await;
    Ok(prepared(DeleteGuardOutcome::DeleteWithGuard { guard_id }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionEvictedDeletePolicy {
    DeferToCancel,
    RecoverFromGuard,
}

#[allow(clippy::too_many_arguments)]
pub async fn commit_delete_guard<F, K, L, LFut, Guard>(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
    resolve_destination: F,
    workspace_key: K,
    acquire_write_lock: L,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    guard_id: Option<&str>,
) -> Result<CommitDeleteGuardOutcome>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
    L: Fn() -> LFut,
    LFut: Future<Output = Guard>,
{
    commit_delete_guard_with_reconcile(
        pool,
        paths,
        resolve_destination,
        workspace_key,
        acquire_write_lock,
        operation,
        job_id,
        attempt_count,
        guard_id,
        RetentionEvictedDeletePolicy::DeferToCancel,
        reconcile_staged_delete_guard_once,
    )
    .await
}

/// Recovers a recording from its linked sealed delete guard and clears the dead cloud reference
/// after server cancellation reports `attachment_backup_delete_too_late`.
///
/// Unlike [`commit_delete_guard`], this recovers matching retention-evicted `session_audio`
/// recordings because the server has already claimed the cloud backup and the sealed delete guard
/// is the only remaining copy. The guard stays linked until the playable copy and DB commit succeed.
#[allow(clippy::too_many_arguments)]
pub async fn recover_expired_delete_guard<F, K, L, LFut, Guard>(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
    resolve_destination: F,
    workspace_key: K,
    acquire_write_lock: L,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    guard_id: Option<&str>,
) -> Result<()>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
    L: Fn() -> LFut,
    LFut: Future<Output = Guard>,
{
    match commit_delete_guard_with_reconcile(
        pool,
        paths,
        resolve_destination,
        workspace_key,
        acquire_write_lock,
        operation,
        job_id,
        attempt_count,
        guard_id,
        RetentionEvictedDeletePolicy::RecoverFromGuard,
        reconcile_staged_delete_guard_once,
    )
    .await?
    {
        CommitDeleteGuardOutcome::Committed => Ok(()),
        CommitDeleteGuardOutcome::RetentionEvictedNeedsCancel => Err(Error::InvalidTransferState),
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_delete_guard_with_reconcile<F, K, L, LFut, Guard, R>(
    pool: &sqlx::SqlitePool,
    paths: &TransferPaths,
    resolve_destination: F,
    workspace_key: K,
    acquire_write_lock: L,
    operation: &DownloadOperation,
    job_id: &str,
    attempt_count: i64,
    guard_id: Option<&str>,
    retention_policy: RetentionEvictedDeletePolicy,
    mut reconcile: R,
) -> Result<CommitDeleteGuardOutcome>
where
    F: Fn(&LocalAttachment) -> Result<PathBuf>,
    K: Fn(&str) -> Result<WorkspaceKey>,
    L: Fn() -> LFut,
    LFut: Future<Output = Guard>,
    R: FnMut(
        tempfile::NamedTempFile,
        &Path,
        u64,
        &str,
        Vec<PathBuf>,
    ) -> Result<DeleteGuardReconcile>,
{
    operation.ensure_active()?;
    validate_opaque_id(job_id)?;
    let guard_id = match guard_id {
        Some(id) if valid_cache_id(id) => id,
        Some(_) => return Err(Error::InvalidTransferState),
        None => "",
    };
    if attempt_count <= 0 {
        return Err(Error::InvalidTransferState);
    }
    let record = sqlx::query_as::<_, DeleteSourcePreflight>(DELETE_PREFLIGHT_SELECT)
        .bind(job_id)
        .bind(attempt_count)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::DeleteGuardChanged)?;
    if record.cache_id != guard_id {
        return Err(Error::DeleteGuardChanged);
    }
    if !valid_sha256(&record.expected_sha256) || record.object_key.is_empty() {
        return Err(Error::InvalidTransferState);
    }
    let initial_restore = match delete_commit_local_disposition(&record)? {
        DeleteCommitLocalDisposition::RestoreLocal(attachment) => Some(attachment),
        DeleteCommitLocalDisposition::PreserveRetentionAbsence => match retention_policy {
            RetentionEvictedDeletePolicy::DeferToCancel => None,
            RetentionEvictedDeletePolicy::RecoverFromGuard => delete_source_attachment(&record)?,
        },
        DeleteCommitLocalDisposition::NoLiveReference => None,
    };
    let staged = match initial_restore {
        Some(attachment) => {
            if guard_id.is_empty() {
                return Err(Error::DeleteGuardChanged);
            }
            let expected = plaintext_metadata(&record.expected_sha256, record.expected_size_bytes)?;
            let remote_workspace_id =
                anlg_db_app::local_library_remote_workspace(pool, &record.workspace_id).await?;
            let key = workspace_key(&remote_workspace_id)?;
            let metadata = delete_guard_metadata(&record, &key, &remote_workspace_id, &expected)?
                .ok_or(Error::DeleteGuardChanged)?;
            let context = AttachmentBlobContext::new(
                remote_workspace_id.clone(),
                record.attachment_id.clone(),
                private_object_id(&record.object_key)?,
            )?;
            let guard_path = delete_guard_path(&paths.delete_guard_root(), guard_id)?;
            if !guarded_file_matches_async(
                guard_path.clone(),
                metadata.ciphertext.size_bytes,
                metadata.ciphertext.sha256_hex(),
                operation.cancellation().clone(),
            )
            .await?
            {
                return Err(Error::CacheUnavailable);
            }
            let destination = resolve_destination(&attachment).map_err(|error| match error {
                Error::InvalidMetadata | Error::LocalAttachmentUnavailable => {
                    Error::DeleteGuardChanged
                }
                error => error,
            })?;
            let destination_parent = destination
                .parent()
                .ok_or(Error::LocalAttachmentUnavailable)?
                .to_path_buf();
            let operation_cancellation = operation.cancellation().clone();
            let staged = tokio::task::spawn_blocking(move || {
                stage_delete_guard_restore(
                    &key,
                    &context,
                    &guard_path,
                    &destination_parent,
                    &metadata,
                    &operation_cancellation,
                )
            })
            .await
            .map_err(|_| Error::CacheUnavailable)??;
            Some((staged, destination, attachment))
        }
        None => None,
    };
    operation.ensure_active()?;

    let mut staged =
        staged.map(|(file, destination, attachment)| (file, destination, attachment, Vec::new()));
    let mut retry_delays = [0, 50, 250, 1_000].into_iter();
    let mut last_retry_error = None;
    let mut commit_started = false;
    let (_write_guard, mut transaction, current, current_attachment) = loop {
        let Some(delay_ms) = retry_delays.next() else {
            return Err(last_retry_error.unwrap_or(Error::CacheUnavailable));
        };
        if !commit_started {
            operation.ensure_active()?;
        }
        if delay_ms > 0 {
            if commit_started {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            } else {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    () = operation.cancellation().cancelled() => return Err(Error::Cancelled),
                }
            }
        }

        let write_guard = acquire_write_lock().await;
        if !commit_started {
            operation.ensure_active()?;
        }
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = sqlx::query_as::<_, DeleteSourcePreflight>(DELETE_PREFLIGHT_SELECT)
            .bind(job_id)
            .bind(attempt_count)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(Error::DeleteGuardChanged)?;
        if !same_delete_job(&record, &current) || current.cache_id != guard_id {
            return Err(Error::DeleteGuardChanged);
        }
        let current_attachment = match delete_commit_local_disposition(&current)? {
            DeleteCommitLocalDisposition::RestoreLocal(attachment) => {
                if staged
                    .as_ref()
                    .map(|(_, _, staged_attachment, _)| staged_attachment)
                    != Some(&attachment)
                {
                    return Err(Error::DeleteGuardChanged);
                }
                Some(attachment)
            }
            DeleteCommitLocalDisposition::NoLiveReference => {
                drop(staged.take());
                None
            }
            DeleteCommitLocalDisposition::PreserveRetentionAbsence => match retention_policy {
                RetentionEvictedDeletePolicy::DeferToCancel => {
                    // Live session_audio was retention-evicted while remote deletion was in flight;
                    // never clear `cloud_object_key`, retire the delete job, or delete the sealed
                    // guard until the caller cancels the exact server delete request.
                    drop(staged.take());
                    transaction.rollback().await?;
                    drop(write_guard);
                    return Ok(CommitDeleteGuardOutcome::RetentionEvictedNeedsCancel);
                }
                RetentionEvictedDeletePolicy::RecoverFromGuard => {
                    let attachment =
                        delete_source_attachment(&current)?.ok_or(Error::DeleteGuardChanged)?;
                    if staged
                        .as_ref()
                        .map(|(_, _, staged_attachment, _)| staged_attachment)
                        != Some(&attachment)
                    {
                        return Err(Error::DeleteGuardChanged);
                    }
                    Some(attachment)
                }
            },
        };

        // Cross the commit boundary before the first filesystem mutation so
        // cancellation before this point leaves destination untouched, and
        // cancellation after it completes the matching DB commit instead of
        // returning Cancelled with uncommitted filesystem changes.
        if !commit_started {
            operation.begin_commit()?;
            commit_started = true;
        }

        if current_attachment.is_some() {
            let (file, destination, attachment, conflicts) =
                staged.take().ok_or(Error::DeleteGuardChanged)?;
            let expected_size = validate_plaintext_size(current.expected_size_bytes)?;
            match reconcile(
                file,
                &destination,
                expected_size,
                &current.expected_sha256,
                conflicts,
            )? {
                DeleteGuardReconcile::Ready(conflicts) => drop(conflicts),
                DeleteGuardReconcile::Retry {
                    staged: file,
                    conflicts,
                    error,
                } => {
                    staged = Some((file, destination, attachment, conflicts));
                    last_retry_error = Some(error);
                    transaction.rollback().await?;
                    drop(write_guard);
                    continue;
                }
            }
        }

        break (write_guard, transaction, current, current_attachment);
    };

    if let Some(attachment) = current_attachment.as_ref() {
        let retention_guard_sql = match retention_policy {
            RetentionEvictedDeletePolicy::DeferToCancel => {
                format!("AND NOT {RETENTION_EVICTED_AUDIO_SQL}")
            }
            RetentionEvictedDeletePolicy::RecoverFromGuard => String::new(),
        };
        let local_state_sql = format!(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink, updated_at
             )
             SELECT attachment.id, attachment.session_id, attachment.relative_path,
                    'present', '', 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             FROM session_attachments AS attachment
             LEFT JOIN attachment_local_state AS local
               ON local.attachment_id = attachment.id
             JOIN attachment_transfer_jobs AS job
               ON job.id = ? AND job.attempt_count = ?
              AND job.direction = 'delete' AND job.phase = 'finalizing'
              AND job.attachment_id = attachment.id
              AND job.session_id = attachment.session_id
              AND job.workspace_id = attachment.workspace_id
              AND job.expected_sha256 = attachment.sha256
              AND job.expected_size_bytes = attachment.size_bytes
              AND job.object_key = attachment.cloud_object_key
              AND job.cache_id = ? AND job.ciphertext_sha256 = ?
              AND job.ciphertext_size_bytes = ?
             WHERE attachment.id = ? AND attachment.session_id = ?
               AND attachment.workspace_id = ? AND attachment.relative_path = ?
               AND attachment.source_type = ? AND attachment.deleted_at IS NULL
               {retention_guard_sql}
             ON CONFLICT(attachment_id) DO UPDATE SET
               session_id = excluded.session_id,
               relative_path = excluded.relative_path,
               availability = excluded.availability,
               absent_sha256 = '',
               pending_unlink = 0,
               updated_at = excluded.updated_at"
        );
        let local_state = sqlx::query(sqlx::AssertSqlSafe(local_state_sql))
            .bind(job_id)
            .bind(attempt_count)
            .bind(&current.cache_id)
            .bind(&current.ciphertext_sha256)
            .bind(current.ciphertext_size_bytes)
            .bind(&current.attachment_id)
            .bind(&current.session_id)
            .bind(&current.workspace_id)
            .bind(&attachment.relative_path)
            .bind(&attachment.source_type)
            .execute(&mut *transaction)
            .await?;
        if local_state.rows_affected() != 1 {
            return Err(Error::DeleteGuardChanged);
        }
        if retention_policy == RetentionEvictedDeletePolicy::RecoverFromGuard
            && attachment.source_type == "session_audio"
        {
            anlg_db_app::set_session_audio_retention_exempt(
                &mut transaction,
                &attachment.session_id,
                &attachment.sha256,
            )
            .await?;
        }
    }

    sqlx::query(
        "UPDATE session_attachments
         SET storage_kind = 'local_file', cloud_object_key = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND cloud_object_key = ?
           AND EXISTS (
             SELECT 1 FROM attachment_transfer_jobs AS job
             WHERE job.id = ? AND job.attempt_count = ?
               AND job.direction = 'delete' AND job.phase = 'finalizing'
               AND job.attachment_id = ? AND job.session_id = ?
               AND job.workspace_id = ? AND job.expected_sha256 = ?
               AND job.expected_size_bytes = ? AND job.object_key = ?
               AND job.cache_id = ? AND job.ciphertext_sha256 = ?
               AND job.ciphertext_size_bytes = ?
           )",
    )
    .bind(&current.attachment_id)
    .bind(&current.object_key)
    .bind(job_id)
    .bind(attempt_count)
    .bind(&current.attachment_id)
    .bind(&current.session_id)
    .bind(&current.workspace_id)
    .bind(&current.expected_sha256)
    .bind(current.expected_size_bytes)
    .bind(&current.object_key)
    .bind(&current.cache_id)
    .bind(&current.ciphertext_sha256)
    .bind(current.ciphertext_size_bytes)
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed',
             cache_id = '',
             completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = ''
         WHERE attachment_id = ? AND session_id = ? AND workspace_id = ?
           AND direction = 'download'
           AND expected_sha256 = ? AND expected_size_bytes = ?
           AND (
             object_key = ?
             OR EXISTS (
               SELECT 1 FROM session_attachments AS attachment
               WHERE attachment.id = ? AND attachment.cloud_object_key = ''
             )
           )
           AND phase <> 'completed'
           AND EXISTS (
             SELECT 1 FROM attachment_transfer_jobs AS job
             WHERE job.id = ? AND job.attempt_count = ?
               AND job.direction = 'delete' AND job.phase = 'finalizing'
               AND job.attachment_id = ? AND job.session_id = ?
               AND job.workspace_id = ? AND job.expected_sha256 = ?
               AND job.expected_size_bytes = ? AND job.object_key = ?
               AND job.cache_id = ? AND job.ciphertext_sha256 = ?
               AND job.ciphertext_size_bytes = ?
           )",
    )
    .bind(&current.attachment_id)
    .bind(&current.session_id)
    .bind(&current.workspace_id)
    .bind(&current.expected_sha256)
    .bind(current.expected_size_bytes)
    .bind(&current.object_key)
    .bind(&current.attachment_id)
    .bind(job_id)
    .bind(attempt_count)
    .bind(&current.attachment_id)
    .bind(&current.session_id)
    .bind(&current.workspace_id)
    .bind(&current.expected_sha256)
    .bind(current.expected_size_bytes)
    .bind(&current.object_key)
    .bind(&current.cache_id)
    .bind(&current.ciphertext_sha256)
    .bind(current.ciphertext_size_bytes)
    .execute(&mut *transaction)
    .await?;

    let replacement_upload_sql = format!(
        "INSERT OR IGNORE INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes
         )
         SELECT ?, attachment.id, attachment.session_id, attachment.workspace_id,
                'upload', attachment.sha256, attachment.size_bytes
         FROM session_attachments AS attachment
         JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE attachment.id = ? AND attachment.cloud_sync_enabled = 1
           AND attachment.cloud_object_key = '' AND attachment.deleted_at IS NULL
           AND {ATTACHMENT_LOCAL_PRESENT_SQL}
           AND NOT {RETENTION_EVICTED_AUDIO_SQL}
           AND EXISTS (
             SELECT 1 FROM attachment_transfer_jobs AS job
             WHERE job.id = ? AND job.attempt_count = ?
               AND job.direction = 'delete' AND job.phase = 'finalizing'
               AND job.attachment_id = ? AND job.session_id = ?
               AND job.workspace_id = ? AND job.expected_sha256 = ?
               AND job.expected_size_bytes = ? AND job.object_key = ?
               AND job.cache_id = ? AND job.ciphertext_sha256 = ?
               AND job.ciphertext_size_bytes = ?
           )"
    );
    sqlx::query(sqlx::AssertSqlSafe(replacement_upload_sql))
        .bind(Uuid::new_v4().to_string())
        .bind(&current.attachment_id)
        .bind(job_id)
        .bind(attempt_count)
        .bind(&current.attachment_id)
        .bind(&current.session_id)
        .bind(&current.workspace_id)
        .bind(&current.expected_sha256)
        .bind(current.expected_size_bytes)
        .bind(&current.object_key)
        .bind(&current.cache_id)
        .bind(&current.ciphertext_sha256)
        .bind(current.ciphertext_size_bytes)
        .execute(&mut *transaction)
        .await?;

    let completed = sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'completed', cache_id = '', ciphertext_sha256 = '',
             ciphertext_size_bytes = 0, last_error = '',
             completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND attempt_count = ? AND direction = 'delete'
           AND phase = 'finalizing' AND attachment_id = ? AND session_id = ?
           AND workspace_id = ? AND expected_sha256 = ?
           AND expected_size_bytes = ? AND object_key = ?
           AND cache_id = ? AND ciphertext_sha256 = ? AND ciphertext_size_bytes = ?",
    )
    .bind(job_id)
    .bind(attempt_count)
    .bind(&current.attachment_id)
    .bind(&current.session_id)
    .bind(&current.workspace_id)
    .bind(&current.expected_sha256)
    .bind(current.expected_size_bytes)
    .bind(&current.object_key)
    .bind(&current.cache_id)
    .bind(&current.ciphertext_sha256)
    .bind(current.ciphertext_size_bytes)
    .execute(&mut *transaction)
    .await?;
    if completed.rows_affected() != 1 {
        return Err(Error::DeleteGuardChanged);
    }
    transaction.commit().await?;
    drop(_write_guard);
    cleanup_linked_delete_guard(paths, guard_id).await;
    Ok(CommitDeleteGuardOutcome::Committed)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::cache::hex_digest;

    fn delete_source_record(cloud_sync_enabled: i64) -> DeleteSourcePreflight {
        DeleteSourcePreflight {
            attachment_id: "attachment-1".to_string(),
            session_id: "session-1".to_string(),
            workspace_id: "workspace-1".to_string(),
            expected_sha256: "a".repeat(64),
            expected_size_bytes: 1,
            object_key:
                "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1"
                    .to_string(),
            cache_id: String::new(),
            ciphertext_sha256: String::new(),
            ciphertext_size_bytes: 0,
            current_attachment_id: Some("attachment-1".to_string()),
            relative_path: Some("attachments/file.bin".to_string()),
            source_type: Some("note_upload".to_string()),
            attachment_sha256: Some("a".repeat(64)),
            attachment_size_bytes: Some(1),
            attachment_cloud_object_key: Some(
                "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222.anb1"
                    .to_string(),
            ),
            cloud_sync_enabled: Some(cloud_sync_enabled),
            deleted_at: None,
            local_availability: "present".to_string(),
            local_absent_sha256: String::new(),
            local_pending_unlink: 0,
        }
    }

    #[test]
    fn exact_dependency_and_delete_guard_conflict_preservation() {
        let mut enabled = delete_source_record(1);
        assert!(exact_delete_dependency(&enabled).unwrap());

        enabled.cloud_sync_enabled = Some(0);
        enabled.local_availability = "absent".to_string();
        assert!(exact_delete_dependency(&enabled).unwrap());

        enabled.local_availability = "present".to_string();
        assert!(!exact_delete_dependency(&enabled).unwrap());

        let directory = tempfile::tempdir().unwrap();
        let canonical = b"canonical private attachment";
        let local_edit = b"local edit";
        let source_path = directory.path().join("source.bin");
        let guard_path = directory.path().join(format!("{}.anb1", Uuid::new_v4()));
        let destination = directory.path().join("destination.bin");
        std::fs::write(&source_path, canonical).unwrap();
        std::fs::write(&destination, local_edit).unwrap();

        let key = anlg_e2ee::RecoveryKey::generate()
            .unwrap()
            .workspace_key("workspace-a")
            .unwrap();
        let context =
            AttachmentBlobContext::new("workspace-a", "attachment-a", Uuid::new_v4().to_string())
                .unwrap();
        let expected = AttachmentBlobPlaintextMetadata::from_hex(
            canonical.len() as u64,
            &hex_digest(Sha256::digest(canonical).as_slice()),
        )
        .unwrap();
        let (metadata, guard) = seal_delete_guard(
            &key,
            &context,
            &source_path,
            &guard_path,
            &expected,
            &CancellationToken::new(),
        )
        .unwrap();
        guard.disarm();

        let staged = stage_delete_guard_restore(
            &key,
            &context,
            &guard_path,
            directory.path(),
            &metadata,
            &CancellationToken::new(),
        )
        .unwrap();
        let conflicts = reconcile_staged_delete_guard(
            staged,
            &destination,
            canonical.len() as u64,
            &expected.sha256_hex(),
        )
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), canonical);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(std::fs::read(&conflicts[0]).unwrap(), local_edit);
    }

    #[test]
    fn reconcile_delete_guard_files_retains_referenced_and_fresh_guards() {
        let directory = tempfile::tempdir().unwrap();
        let live = Uuid::new_v4().to_string();
        let orphan = Uuid::new_v4().to_string();
        std::fs::write(directory.path().join(format!("{live}.anb1")), b"live").unwrap();
        std::fs::write(directory.path().join(format!("{orphan}.anb1")), b"orphan").unwrap();

        let removed = reconcile_delete_guard_files(
            directory.path(),
            &HashSet::from([live.clone()]),
            SystemTime::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(removed, 1);
        assert!(directory.path().join(format!("{live}.anb1")).is_file());
        assert!(!directory.path().join(format!("{orphan}.anb1")).exists());
    }

    #[test]
    fn seal_delete_guard_preserves_existing_file_on_create_new_collision() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = b"canonical private attachment";
        let existing_bytes = b"pre-existing guard contents";
        let source_path = directory.path().join("source.bin");
        let guard_path = directory.path().join(format!("{}.anb1", Uuid::new_v4()));
        std::fs::write(&source_path, canonical).unwrap();
        std::fs::write(&guard_path, existing_bytes).unwrap();

        let key = anlg_e2ee::RecoveryKey::generate()
            .unwrap()
            .workspace_key("workspace-a")
            .unwrap();
        let context =
            AttachmentBlobContext::new("workspace-a", "attachment-a", Uuid::new_v4().to_string())
                .unwrap();
        let expected = AttachmentBlobPlaintextMetadata::from_hex(
            canonical.len() as u64,
            &hex_digest(Sha256::digest(canonical).as_slice()),
        )
        .unwrap();

        let err = seal_delete_guard(
            &key,
            &context,
            &source_path,
            &guard_path,
            &expected,
            &CancellationToken::new(),
        )
        .err()
        .expect("seal_delete_guard must reject an existing guard_path");
        assert!(
            matches!(&err, Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(std::fs::read(&guard_path).unwrap(), existing_bytes);
    }

    #[test]
    fn reconcile_staged_delete_guard_requires_directory_sync_on_existing_match() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = b"durable restored attachment";
        let expected_sha256 = hex_digest(Sha256::digest(canonical).as_slice());
        let destination = directory.path().join("restored.bin");

        // First attempt: persist_noclobber places destination, then sync fails.
        let staged_first = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        std::fs::write(staged_first.path(), canonical).unwrap();
        let first_err = reconcile_staged_delete_guard_once_with_sync(
            staged_first,
            &destination,
            canonical.len() as u64,
            &expected_sha256,
            Vec::new(),
            |_| Err(Error::Io(std::io::Error::other("sync failed"))),
        )
        .err()
        .expect("persist path must fail when directory sync fails");
        assert!(matches!(first_err, Error::Io(_)));
        assert_eq!(std::fs::read(&destination).unwrap(), canonical);

        // Retry with checksum-matching destination must STILL require directory sync before Ready.
        let staged_retry = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        std::fs::write(staged_retry.path(), canonical).unwrap();
        let staged_after_retry = match reconcile_staged_delete_guard_once_with_sync(
            staged_retry,
            &destination,
            canonical.len() as u64,
            &expected_sha256,
            Vec::new(),
            |_| Err(Error::Io(std::io::Error::other("sync still failing"))),
        )
        .unwrap()
        {
            DeleteGuardReconcile::Retry {
                staged,
                error: Error::Io(_),
                ..
            } => staged,
            DeleteGuardReconcile::Ready(_) => {
                panic!("matching destination must not return Ready before directory sync succeeds")
            }
            DeleteGuardReconcile::Retry { error, .. } => panic!("unexpected error: {error}"),
        };

        let mut synced = false;
        match reconcile_staged_delete_guard_once_with_sync(
            staged_after_retry,
            &destination,
            canonical.len() as u64,
            &expected_sha256,
            Vec::new(),
            |_| {
                synced = true;
                Ok(())
            },
        )
        .unwrap()
        {
            DeleteGuardReconcile::Ready(conflicts) => assert!(conflicts.is_empty()),
            DeleteGuardReconcile::Retry { error, .. } => {
                panic!("expected Ready once sync succeeds, got {error}")
            }
        }
        assert!(synced);
    }

    struct CommitFixture {
        _dir: tempfile::TempDir,
        db: anlg_db_core::Db,
        paths: TransferPaths,
        attachment_path: PathBuf,
        recovery_key: anlg_e2ee::RecoveryKey,
        object_key: String,
        canonical: Vec<u8>,
        sha256: String,
    }

    impl CommitFixture {
        async fn setup(canonical: &[u8]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
            anlg_db_app::prepare_schema(&db).await.unwrap();
            sqlx::query(
                "INSERT INTO sessions (id, workspace_id, title) VALUES ('s1', 'ws1', 'Note')",
            )
            .execute(db.pool())
            .await
            .unwrap();

            let sha256 = hex_digest(Sha256::digest(canonical).as_slice());
            let object_key = format!("{}/{}.anb1", Uuid::new_v4(), Uuid::new_v4());
            let attachment_path = dir
                .path()
                .join("session")
                .join("attachments")
                .join("doc.bin");
            std::fs::create_dir_all(attachment_path.parent().unwrap()).unwrap();
            std::fs::write(&attachment_path, canonical).unwrap();

            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES ('att-1', 'ws1', 's1', 'doc.bin', 'attachments/doc.bin',
                           'application/octet-stream', ?, ?, 'private_cloud', ?, 0,
                           'note_upload', 'doc.bin')",
            )
            .bind(canonical.len() as i64)
            .bind(&sha256)
            .bind(&object_key)
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES ('att-1', 's1', 'attachments/doc.bin', 'present')",
            )
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, object_key, phase, attempt_count
                 ) VALUES ('job-del', 'att-1', 's1', 'ws1', 'delete', ?, ?, ?, 'finalizing', 1)",
            )
            .bind(&sha256)
            .bind(canonical.len() as i64)
            .bind(&object_key)
            .execute(db.pool())
            .await
            .unwrap();

            let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
            let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
            Self {
                _dir: dir,
                db,
                paths,
                attachment_path,
                recovery_key,
                object_key,
                canonical: canonical.to_vec(),
                sha256,
            }
        }

        fn workspace_key(&self, remote_workspace_id: &str) -> Result<WorkspaceKey> {
            self.recovery_key
                .workspace_key(remote_workspace_id)
                .map_err(|_| Error::WorkspaceKeyUnavailable)
        }

        async fn prepare_guard(&self) -> String {
            let control = crate::control::DownloadControl::default();
            let op_id = Uuid::new_v4().to_string();
            control.begin(&op_id, None).unwrap();
            let op = control.start(&op_id, None).unwrap();
            let prepared = prepare_delete_guard(
                self.db.pool(),
                &self.paths,
                |_| Ok(self.attachment_path.clone()),
                |ws| self.workspace_key(ws),
                &op,
                "job-del",
                1,
                true,
            )
            .await
            .unwrap();
            match prepared.outcome {
                DeleteGuardOutcome::DeleteWithGuard { guard_id } => guard_id,
                other => panic!("expected DeleteWithGuard, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn reconcile_delete_guards_rechecks_published_links_before_unlink() {
        let fixture = CommitFixture::setup(b"guarded attachment").await;
        let guard_root = fixture.paths.delete_guard_root();
        create_delete_guard_root(&guard_root).await.unwrap();

        let orphan_id = Uuid::new_v4().to_string();
        let orphan_path = delete_guard_path(&guard_root, &orphan_id).unwrap();
        std::fs::write(&orphan_path, b"stale orphan").unwrap();

        // Simulate a file sealed before the sweep snapshot and published before unlink.
        let published_id = Uuid::new_v4().to_string();
        let published_path = delete_guard_path(&guard_root, &published_id).unwrap();
        std::fs::write(&published_path, b"published guard").unwrap();

        let cutoff = SystemTime::now() + Duration::from_secs(60);
        let stale_candidates =
            collect_orphan_delete_guard_candidates(&guard_root, &HashSet::new(), cutoff).unwrap();
        assert_eq!(stale_candidates.len(), 2);

        // Publication commits after the initial scan but before unlink.
        sqlx::query(
            "UPDATE attachment_transfer_jobs
             SET cache_id = ?, ciphertext_sha256 = ?, ciphertext_size_bytes = 15
             WHERE id = 'job-del'",
        )
        .bind(&published_id)
        .bind("e".repeat(64))
        .execute(fixture.db.pool())
        .await
        .unwrap();

        let removed =
            reconcile_delete_guard_candidates(fixture.db.pool(), stale_candidates, cutoff)
                .await
                .unwrap();
        assert_eq!(removed, 1);
        assert!(published_path.is_file());
        assert!(!orphan_path.exists());
    }

    #[tokio::test]
    async fn commit_delete_guard_restores_local_file_and_completes_job() {
        let fixture = CommitFixture::setup(b"canonical bytes for delete commit").await;
        let guard_id = fixture.prepare_guard().await;
        let guard_path = delete_guard_path(&fixture.paths.delete_guard_root(), &guard_id).unwrap();
        assert!(guard_path.is_file());

        // Remove the local file after preparing the guard to verify full restoration.
        std::fs::remove_file(&fixture.attachment_path).unwrap();

        let control = crate::control::DownloadControl::default();
        let op_id = Uuid::new_v4().to_string();
        control.begin(&op_id, None).unwrap();
        let op = control.start(&op_id, None).unwrap();

        assert_eq!(
            commit_delete_guard(
                fixture.db.pool(),
                &fixture.paths,
                |_| Ok(fixture.attachment_path.clone()),
                |ws| fixture.workspace_key(ws),
                || async {},
                &op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap(),
            CommitDeleteGuardOutcome::Committed
        );

        assert_eq!(
            std::fs::read(&fixture.attachment_path).unwrap(),
            fixture.canonical
        );
        assert!(!guard_path.exists());

        let (storage_kind, cloud_object_key): (String, String) = sqlx::query_as(
            "SELECT storage_kind, cloud_object_key FROM session_attachments WHERE id = 'att-1'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(storage_kind, "local_file");
        assert!(cloud_object_key.is_empty());

        let availability: String = sqlx::query_scalar(
            "SELECT availability FROM attachment_local_state WHERE attachment_id = 'att-1'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(availability, "present");

        let (phase, cache_id, ct_sha, ct_size): (String, String, String, i64) = sqlx::query_as(
            "SELECT phase, cache_id, ciphertext_sha256, ciphertext_size_bytes
             FROM attachment_transfer_jobs WHERE id = 'job-del'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(phase, "completed");
        assert!(cache_id.is_empty());
        assert!(ct_sha.is_empty());
        assert_eq!(ct_size, 0);
    }

    #[tokio::test]
    async fn commit_delete_guard_recovers_reenabled_sync_with_replacement_upload() {
        let fixture = CommitFixture::setup(b"reenabled sync attachment bytes").await;
        let guard_id = fixture.prepare_guard().await;

        // User re-enables cloud sync after remote delete succeeded but before local commit.
        // Also simulate an obsolete queued download for the now-deleted object_key.
        sqlx::query("UPDATE session_attachments SET cloud_sync_enabled = 1 WHERE id = 'att-1'")
            .execute(fixture.db.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase
             ) VALUES ('job-old-dl', 'att-1', 's1', 'ws1', 'download', ?, ?, ?, 'queued')",
        )
        .bind(&fixture.sha256)
        .bind(fixture.canonical.len() as i64)
        .bind(&fixture.object_key)
        .execute(fixture.db.pool())
        .await
        .unwrap();

        let control = crate::control::DownloadControl::default();
        let op_id = Uuid::new_v4().to_string();
        control.begin(&op_id, None).unwrap();
        let op = control.start(&op_id, None).unwrap();

        assert_eq!(
            commit_delete_guard(
                fixture.db.pool(),
                &fixture.paths,
                |_| Ok(fixture.attachment_path.clone()),
                |ws| fixture.workspace_key(ws),
                || async {},
                &op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap(),
            CommitDeleteGuardOutcome::Committed
        );

        // Local file is preserved, stale remote key is cleared, delete job is completed,
        // obsolete download is retired, and a fresh replacement upload job is queued.
        assert_eq!(
            std::fs::read(&fixture.attachment_path).unwrap(),
            fixture.canonical
        );
        let (storage_kind, cloud_object_key, sync_enabled): (String, String, i64) = sqlx::query_as(
            "SELECT storage_kind, cloud_object_key, cloud_sync_enabled
             FROM session_attachments WHERE id = 'att-1'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(storage_kind, "local_file");
        assert!(cloud_object_key.is_empty());
        assert_eq!(sync_enabled, 1);

        let del_phase: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del'")
                .fetch_one(fixture.db.pool())
                .await
                .unwrap();
        assert_eq!(del_phase, "completed");

        let old_dl_phase: String = sqlx::query_scalar(
            "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-old-dl'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(old_dl_phase, "completed");

        let queued_uploads: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attachment_transfer_jobs
             WHERE attachment_id = 'att-1' AND direction = 'upload' AND phase = 'queued'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(queued_uploads, 1);
    }

    #[tokio::test]
    async fn commit_delete_guard_cancellation_is_atomic_across_first_filesystem_mutation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Case 1: Cancellation before the first filesystem mutation leaves destination untouched.
        let fixture = CommitFixture::setup(b"canonical before cancel").await;
        let guard_id = fixture.prepare_guard().await;
        let local_edit = b"local edit kept untouched";
        std::fs::write(&fixture.attachment_path, local_edit).unwrap();

        let control = crate::control::DownloadControl::default();
        let op_id = Uuid::new_v4().to_string();
        control.begin(&op_id, None).unwrap();
        let op = control.start(&op_id, None).unwrap();
        let cancel_control = control.clone();
        let cancel_op_id = op_id.clone();

        let err = commit_delete_guard(
            fixture.db.pool(),
            &fixture.paths,
            |_| Ok(fixture.attachment_path.clone()),
            |ws| fixture.workspace_key(ws),
            move || {
                let cancel_control = cancel_control.clone();
                let cancel_op_id = cancel_op_id.clone();
                async move {
                    cancel_control.cancel(&cancel_op_id).unwrap();
                }
            },
            &op,
            "job-del",
            1,
            Some(&guard_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled));
        assert_eq!(std::fs::read(&fixture.attachment_path).unwrap(), local_edit);
        let dir_entries: Vec<_> = std::fs::read_dir(fixture.attachment_path.parent().unwrap())
            .unwrap()
            .collect();
        assert_eq!(dir_entries.len(), 1);
        let phase: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del'")
                .fetch_one(fixture.db.pool())
                .await
                .unwrap();
        assert_eq!(phase, "finalizing");

        // Case 2: Cancellation after crossing the commit boundary completes the DB commit
        // across both retry backoff and Ready instead of returning Cancelled with uncommitted
        // filesystem mutations, deterministically regardless of filesystem privilege level.
        {
            let fixture = CommitFixture::setup(b"canonical after commit boundary").await;
            let guard_id = fixture.prepare_guard().await;
            std::fs::remove_file(&fixture.attachment_path).unwrap();

            let control = crate::control::DownloadControl::default();
            let op_id = Uuid::new_v4().to_string();
            control.begin(&op_id, None).unwrap();
            let op = control.start(&op_id, None).unwrap();
            let calls = std::sync::Arc::new(AtomicUsize::new(0));
            let calls_for_lock = calls.clone();
            let cancel_control = control.clone();
            let cancel_op_id = op_id.clone();
            let mut reconcile_attempts = 0usize;

            commit_delete_guard_with_reconcile(
                fixture.db.pool(),
                &fixture.paths,
                |_| Ok(fixture.attachment_path.clone()),
                |ws| fixture.workspace_key(ws),
                move || {
                    let attempt = calls_for_lock.fetch_add(1, Ordering::SeqCst);
                    let cancel_control = cancel_control.clone();
                    let cancel_op_id = cancel_op_id.clone();
                    async move {
                        if attempt == 1 {
                            // Cancel while already past the commit boundary; attempt 1
                            // still hits Retry so attempt 2 exercises loop ensure_active
                            // and backoff sleep with cancellation already signalled.
                            cancel_control.cancel(&cancel_op_id).unwrap();
                        }
                    }
                },
                &op,
                "job-del",
                1,
                Some(&guard_id),
                RetentionEvictedDeletePolicy::DeferToCancel,
                move |staged, destination, expected_size, expected_sha256, conflicts| {
                    let attempt = reconcile_attempts;
                    reconcile_attempts += 1;
                    if attempt < 2 {
                        Ok(DeleteGuardReconcile::Retry {
                            staged,
                            conflicts,
                            error: Error::Io(std::io::Error::other("simulated transient persist")),
                        })
                    } else {
                        reconcile_staged_delete_guard_once(
                            staged,
                            destination,
                            expected_size,
                            expected_sha256,
                            conflicts,
                        )
                    }
                },
            )
            .await
            .unwrap();

            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert_eq!(
                std::fs::read(&fixture.attachment_path).unwrap(),
                fixture.canonical
            );
            let phase: String = sqlx::query_scalar(
                "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del'",
            )
            .fetch_one(fixture.db.pool())
            .await
            .unwrap();
            assert_eq!(phase, "completed");
        }
    }

    #[tokio::test]
    async fn commit_delete_guard_retires_transferring_download_and_queues_replacement_upload() {
        let fixture = CommitFixture::setup(b"canonical with active download").await;
        let guard_id = fixture.prepare_guard().await;

        // Re-enable sync and simulate a concurrent matching download in `transferring`
        // holding the live-version slot before the delete commit runs.
        sqlx::query("UPDATE session_attachments SET cloud_sync_enabled = 1 WHERE id = 'att-1'")
            .execute(fixture.db.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
             ) VALUES ('job-dl-active', 'att-1', 's1', 'ws1', 'download', ?, ?, ?, 'dl-cache', 'transferring', 1)",
        )
        .bind(&fixture.sha256)
        .bind(fixture.canonical.len() as i64)
        .bind(&fixture.object_key)
        .execute(fixture.db.pool())
        .await
        .unwrap();

        let control = crate::control::DownloadControl::default();
        let op_id = Uuid::new_v4().to_string();
        control.begin(&op_id, None).unwrap();
        let op = control.start(&op_id, None).unwrap();

        assert_eq!(
            commit_delete_guard(
                fixture.db.pool(),
                &fixture.paths,
                |_| Ok(fixture.attachment_path.clone()),
                |ws| fixture.workspace_key(ws),
                || async {},
                &op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap(),
            CommitDeleteGuardOutcome::Committed
        );

        let (dl_phase, dl_cache): (String, String) = sqlx::query_as(
            "SELECT phase, cache_id FROM attachment_transfer_jobs WHERE id = 'job-dl-active'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(dl_phase, "completed");
        assert_eq!(dl_cache, "");

        let upload_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attachment_transfer_jobs
             WHERE attachment_id = 'att-1' AND direction = 'upload' AND phase = 'queued'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(upload_count, 1);
    }

    #[tokio::test]
    async fn commit_delete_guard_preserves_active_download_for_newer_cloud_object() {
        let fixture = CommitFixture::setup(b"canonical moved to newer object").await;
        // Attachment now points to object B while a stale delete job for object A commits.
        let newer_object_key = format!("{}/{}.anb1", Uuid::new_v4(), Uuid::new_v4());
        sqlx::query(
            "UPDATE session_attachments SET cloud_object_key = ?, cloud_sync_enabled = 1 WHERE id = 'att-1'",
        )
        .bind(&newer_object_key)
        .execute(fixture.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE attachment_local_state SET availability = 'absent' WHERE attachment_id = 'att-1'",
        )
        .execute(fixture.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
             ) VALUES ('job-dl-newer', 'att-1', 's1', 'ws1', 'download', ?, ?, ?, 'dl-newer-cache', 'transferring', 1)",
        )
        .bind(&fixture.sha256)
        .bind(fixture.canonical.len() as i64)
        .bind(&newer_object_key)
        .execute(fixture.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE attachment_transfer_jobs SET phase = 'finalizing' WHERE id = 'job-del'",
        )
        .execute(fixture.db.pool())
        .await
        .unwrap();

        let control = crate::control::DownloadControl::default();
        let op_id = Uuid::new_v4().to_string();
        control.begin(&op_id, None).unwrap();
        let op = control.start(&op_id, None).unwrap();

        commit_delete_guard(
            fixture.db.pool(),
            &fixture.paths,
            |_| Ok(fixture.attachment_path.clone()),
            |ws| fixture.workspace_key(ws),
            || async {},
            &op,
            "job-del",
            1,
            None,
        )
        .await
        .unwrap();

        let (dl_phase, dl_cache): (String, String) = sqlx::query_as(
            "SELECT phase, cache_id FROM attachment_transfer_jobs WHERE id = 'job-dl-newer'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .unwrap();
        assert_eq!(dl_phase, "transferring");
        assert_eq!(dl_cache, "dl-newer-cache");
    }

    #[tokio::test]
    async fn commit_delete_guard_requests_cancel_and_preserves_backup_and_guard_for_retention_evicted_audio()
     {
        for evict_during_write_lock in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
            anlg_db_app::prepare_schema(&db).await.unwrap();
            sqlx::query(
                "INSERT INTO sessions (id, workspace_id, title) VALUES ('s1', 'ws1', 'Audio')",
            )
            .execute(db.pool())
            .await
            .unwrap();

            let canonical = b"ID3-evicted-session-audio-bytes";
            let sha256 = hex_digest(Sha256::digest(canonical).as_slice());
            let object_key = format!("{}/{}.anb1", Uuid::new_v4(), Uuid::new_v4());
            let audio_path = dir.path().join("session").join("audio.mp3");
            std::fs::create_dir_all(audio_path.parent().unwrap()).unwrap();
            std::fs::write(&audio_path, canonical).unwrap();

            sqlx::query(
                "INSERT INTO session_attachments (
                   id, workspace_id, session_id, filename, relative_path, content_type,
                   size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                   source_type, source_id
                 ) VALUES (
                   'session-audio:s1', 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                   ?, ?, 'private_cloud', ?, 0, 'session_audio', 'primary'
                 )",
            )
            .bind(canonical.len() as i64)
            .bind(&sha256)
            .bind(&object_key)
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                 VALUES ('session-audio:s1', 's1', 'audio.mp3', 'present')",
            )
            .execute(db.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO attachment_transfer_jobs (
                   id, attachment_id, session_id, workspace_id, direction,
                   expected_sha256, expected_size_bytes, object_key, phase, attempt_count
                 ) VALUES ('job-del', 'session-audio:s1', 's1', 'ws1', 'delete', ?, ?, ?, 'finalizing', 1)",
            )
            .bind(&sha256)
            .bind(canonical.len() as i64)
            .bind(&object_key)
            .execute(db.pool())
            .await
            .unwrap();

            let paths = TransferPaths::new(dir.path().join("cache"), dir.path().join("data"));
            let recovery_key = anlg_e2ee::RecoveryKey::generate().unwrap();
            let control = crate::control::DownloadControl::default();
            let prep_id = Uuid::new_v4().to_string();
            control.begin(&prep_id, None).unwrap();
            let prep_op = control.start(&prep_id, None).unwrap();
            let prepared = prepare_delete_guard(
                db.pool(),
                &paths,
                |_| Ok(audio_path.clone()),
                |ws| {
                    recovery_key
                        .workspace_key(ws)
                        .map_err(|_| Error::WorkspaceKeyUnavailable)
                },
                &prep_op,
                "job-del",
                1,
                true,
            )
            .await
            .unwrap();
            let guard_id = match prepared.outcome {
                DeleteGuardOutcome::DeleteWithGuard { guard_id } => guard_id,
                other => panic!("expected DeleteWithGuard, got {other:?}"),
            };
            let guard_path = delete_guard_path(&paths.delete_guard_root(), &guard_id).unwrap();
            assert!(guard_path.is_file());

            if !evict_during_write_lock {
                // Retention evicts local audio while remote `schedule_delete` is in flight.
                anlg_db_app::begin_session_audio_unlink(db.pool(), "s1", &sha256)
                    .await
                    .unwrap();
                std::fs::remove_file(&audio_path).unwrap();
                anlg_db_app::finish_session_audio_unlink(db.pool(), "s1", &sha256)
                    .await
                    .unwrap();
            }

            let commit_id = Uuid::new_v4().to_string();
            control.begin(&commit_id, None).unwrap();
            let commit_op = control.start(&commit_id, None).unwrap();
            let pool_for_lock = db.pool().clone();
            let sha_for_lock = sha256.clone();
            let audio_for_lock = audio_path.clone();
            let evicted_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let outcome = commit_delete_guard(
                db.pool(),
                &paths,
                |_| Ok(audio_path.clone()),
                |ws| {
                    recovery_key
                        .workspace_key(ws)
                        .map_err(|_| Error::WorkspaceKeyUnavailable)
                },
                move || {
                    let pool = pool_for_lock.clone();
                    let sha = sha_for_lock.clone();
                    let path = audio_for_lock.clone();
                    let evicted_once = evicted_once.clone();
                    async move {
                        if evict_during_write_lock
                            && !evicted_once.swap(true, std::sync::atomic::Ordering::SeqCst)
                        {
                            // Retention completes between initial guard staging and write-lock
                            // acquisition.
                            anlg_db_app::begin_session_audio_unlink(&pool, "s1", &sha)
                                .await
                                .unwrap();
                            std::fs::remove_file(&path).unwrap();
                            anlg_db_app::finish_session_audio_unlink(&pool, "s1", &sha)
                                .await
                                .unwrap();
                        }
                    }
                },
                &commit_op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap();
            assert_eq!(
                outcome,
                CommitDeleteGuardOutcome::RetentionEvictedNeedsCancel,
                "commit_delete_guard must request server cancel instead of dropping the last copy (during_lock={evict_during_write_lock})"
            );

            assert!(
                !audio_path.exists(),
                "commit_delete_guard must not resurrect retention-evicted audio (during_lock={evict_during_write_lock})"
            );
            assert!(
                guard_path.is_file(),
                "sealed delete guard must remain on disk until server cancel succeeds (during_lock={evict_during_write_lock})"
            );

            let (storage_kind, cloud_key): (String, String) = sqlx::query_as(
                "SELECT storage_kind, cloud_object_key
                 FROM session_attachments WHERE id = 'session-audio:s1'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            assert_eq!(storage_kind, "private_cloud");
            assert_eq!(cloud_key, object_key);

            let (availability, absent_sha, pending_unlink): (String, String, i64) = sqlx::query_as(
                "SELECT availability, absent_sha256, pending_unlink
                 FROM attachment_local_state WHERE attachment_id = 'session-audio:s1'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            assert_eq!(availability, "absent");
            assert_eq!(absent_sha, sha256);
            assert_eq!(pending_unlink, 0);

            let (del_phase, del_cache_id): (String, String) = sqlx::query_as(
                "SELECT phase, cache_id FROM attachment_transfer_jobs WHERE id = 'job-del'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            assert_eq!(del_phase, "finalizing");
            assert_eq!(del_cache_id, guard_id);

            // If server cancellation returns `attachment_backup_delete_too_late`, a failed recovery
            // attempt must keep the guard linked and cloud reference intact until recovery commits.
            let fail_recover_id = Uuid::new_v4().to_string();
            control.begin(&fail_recover_id, None).unwrap();
            let fail_recover_op = control.start(&fail_recover_id, None).unwrap();
            let err = recover_expired_delete_guard(
                db.pool(),
                &paths,
                |_| Ok(audio_path.clone()),
                |_| Err(Error::WorkspaceKeyUnavailable),
                || async {},
                &fail_recover_op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::WorkspaceKeyUnavailable));
            assert!(guard_path.is_file());
            assert!(!audio_path.exists());
            assert_eq!(
                anlg_db_app::get_session_audio_retention_exempt_sha(db.pool(), "s1")
                    .await
                    .unwrap(),
                None
            );

            // Once recovery succeeds, the recording is restored from the guard, the dead cloud
            // reference is cleared, a durable retention exemption is recorded, the delete job
            // completes, and the guard file is removed.
            let recover_id = Uuid::new_v4().to_string();
            control.begin(&recover_id, None).unwrap();
            let recover_op = control.start(&recover_id, None).unwrap();
            recover_expired_delete_guard(
                db.pool(),
                &paths,
                |_| Ok(audio_path.clone()),
                |ws| {
                    recovery_key
                        .workspace_key(ws)
                        .map_err(|_| Error::WorkspaceKeyUnavailable)
                },
                || async {},
                &recover_op,
                "job-del",
                1,
                Some(&guard_id),
            )
            .await
            .unwrap();

            assert_eq!(std::fs::read(&audio_path).unwrap(), canonical);
            assert!(!guard_path.exists());
            assert_eq!(
                anlg_db_app::get_session_audio_retention_exempt_sha(db.pool(), "s1")
                    .await
                    .unwrap(),
                Some(sha256.clone())
            );
            let (recovered_kind, recovered_key): (String, String) = sqlx::query_as(
                "SELECT storage_kind, cloud_object_key
                 FROM session_attachments WHERE id = 'session-audio:s1'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            assert_eq!(recovered_kind, "local_file");
            assert!(recovered_key.is_empty());
            let (recovered_avail, recovered_absent, recovered_pending): (String, String, i64) =
                sqlx::query_as(
                    "SELECT availability, absent_sha256, pending_unlink
                     FROM attachment_local_state WHERE attachment_id = 'session-audio:s1'",
                )
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert_eq!(recovered_avail, "present");
            assert!(recovered_absent.is_empty());
            assert_eq!(recovered_pending, 0);
            let (recovered_phase, recovered_cache_id): (String, String) = sqlx::query_as(
                "SELECT phase, cache_id FROM attachment_transfer_jobs WHERE id = 'job-del'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            assert_eq!(recovered_phase, "completed");
            assert!(recovered_cache_id.is_empty());
        }
    }
}
