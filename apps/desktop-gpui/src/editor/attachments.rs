use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anlg_attachment_sync_core::enqueue_attachment_hydration;
use anlg_db_execute::TransactionStatement;
use anlg_fs_sync_core::FsSyncCore;
use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;
use sha2::{Digest, Sha256};

pub use crate::product::cloud::attachments::{
    AttachmentHydrationState, AttachmentResolution, set_attachment_cloud_sync_enabled,
};

pub const MAX_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const CACHE_LIMIT: usize = 128;

static GLOBAL_SYNC_GENERATION: AtomicU64 = AtomicU64::new(0);

enum Source {
    File(PathBuf),
    Bytes { name: String, bytes: Vec<u8> },
}

type ReadyAttachmentCache = Arc<Mutex<HashMap<(SessionId, String, u64), AttachmentPreview>>>;

#[derive(Clone)]
pub struct AttachmentService {
    runtime: RuntimeHandle,
    vault: Arc<PathBuf>,
    generation: u64,
    ready_cache: ReadyAttachmentCache,
}

#[derive(Clone)]
pub struct AttachmentPreview {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub path: Arc<PathBuf>,
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

struct PartialFileGuard(Option<PathBuf>);

impl PartialFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn sanitize_filename(filename: &str) -> Result<String, ServiceError> {
    let clean = Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failure("Invalid filename"))?;
    if clean.is_empty() || clean.contains(['/', '\\', '\0']) || matches!(clean, "." | "..") {
        return Err(failure("Invalid filename"));
    }
    Ok(clean.to_owned())
}

fn create_unique_file(
    dir: &Path,
    safe_filename: &str,
) -> Result<(std::fs::File, PathBuf, String), ServiceError> {
    let path = Path::new(safe_filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(safe_filename);
    let extension = path.extension().and_then(|e| e.to_str());
    let mut counter = 0usize;
    loop {
        let candidate_name = if counter == 0 {
            safe_filename.to_owned()
        } else {
            match extension {
                Some(ext) => format!("{stem} {counter}.{ext}"),
                None => format!("{stem} {counter}"),
            }
        };
        let candidate_path = dir.join(&candidate_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate_path)
        {
            Ok(file) => return Ok((file, candidate_path, candidate_name)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
            Err(error) => return Err(failure(error)),
        }
    }
}

fn save_file_streaming(
    vault: &Path,
    session_id: &str,
    source: &Path,
    max_bytes: u64,
    cancel: &CancellationToken,
) -> Result<(AttachmentPreview, String), ServiceError> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failure("Invalid filename"))?
        .to_owned();
    let safe_name = sanitize_filename(&name)?;
    let mut input = std::fs::File::open(source).map_err(failure)?;
    let metadata = input.metadata().map_err(failure)?;
    if !metadata.is_file() {
        return Err(failure("Attachment source must be a regular file"));
    }
    if metadata.len() > max_bytes {
        return Err(failure("Attachments must be smaller than 512 MB"));
    }

    let core = FsSyncCore::new(vault.to_path_buf());
    let session_dir = core.resolve_session_dir(session_id).map_err(failure)?;
    let attachments_dir = session_dir.join("attachments");
    std::fs::create_dir_all(&attachments_dir).map_err(failure)?;

    let (mut output, dest_path, final_filename) = create_unique_file(&attachments_dir, &safe_name)?;
    let mut guard = PartialFileGuard::new(dest_path.clone());
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    loop {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let read = input.read(&mut buffer).map_err(failure)?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or_else(|| failure("Attachment size overflow"))?;
        if total_bytes > max_bytes {
            return Err(failure("Attachments must be smaller than 512 MB"));
        }
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read]).map_err(failure)?;
    }

    output.sync_all().map_err(failure)?;
    guard.disarm();

    let checksum = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let mime = mime_guess::from_path(&name)
        .first_or_octet_stream()
        .to_string();
    Ok((
        AttachmentPreview {
            id: final_filename,
            name,
            mime,
            size: total_bytes,
            path: Arc::new(dest_path),
        },
        checksum,
    ))
}

impl AttachmentService {
    pub fn new(runtime: RuntimeHandle, vault: PathBuf) -> Self {
        Self {
            runtime,
            vault: Arc::new(vault),
            generation: GLOBAL_SYNC_GENERATION.load(Ordering::Acquire),
            ready_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Advances the process-wide hydration generation so every live `AttachmentService` instance
    /// bypasses stale entries after `AttachmentsSynced` bumps.
    pub fn notify_synced(generation: u64) {
        GLOBAL_SYNC_GENERATION.fetch_max(generation, Ordering::AcqRel);
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self.ready_cache = Arc::new(Mutex::new(HashMap::new()));
        self
    }

    pub fn generation(&self) -> u64 {
        self.generation
            .max(GLOBAL_SYNC_GENERATION.load(Ordering::Acquire))
    }

    pub async fn import(
        &self,
        session: SessionId,
        source: PathBuf,
    ) -> Result<AttachmentPreview, String> {
        self.import_source_with_max_bytes(session, Source::File(source), MAX_BYTES)
            .await
    }

    pub async fn import_bytes(
        &self,
        session: SessionId,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<AttachmentPreview, String> {
        self.import_source_with_max_bytes(session, Source::Bytes { name, bytes }, MAX_BYTES)
            .await
    }

    pub async fn set_cloud_sync_enabled(
        &self,
        session: SessionId,
        attachment_id: String,
        enabled: bool,
    ) -> Result<bool, String> {
        set_attachment_cloud_sync_enabled(&self.runtime, session, attachment_id, enabled)
            .await
            .map_err(|error| error.to_string())
    }

    async fn import_source_with_max_bytes(
        &self,
        session: SessionId,
        source: Source,
        max_bytes: u64,
    ) -> Result<AttachmentPreview, String> {
        let vault = self.vault.clone();
        // Run file I/O, SHA-256 hashing, and fsync on a service worker outside the sequential
        // database queue so large imports never stall unrelated note reads or saves.
        self.runtime
            .service(move |services| async move {
                let shutdown = services.shutdown_requested.clone();
                let worker_session = session.clone();
                let worker_vault = vault.clone();
                let (preview, checksum) = tokio::task::spawn_blocking(move || match source {
                    Source::File(source) => save_file_streaming(
                        &worker_vault,
                        &worker_session.0,
                        &source,
                        max_bytes,
                        &shutdown,
                    ),
                    Source::Bytes { name, bytes } => {
                        if shutdown.is_cancelled() {
                            return Err(ServiceError::Cancelled);
                        }
                        if bytes.len() as u64 > max_bytes {
                            return Err(failure("Attachments must be smaller than 512 MB"));
                        }
                        let checksum = Sha256::digest(&bytes)
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>();
                        let mime = mime_guess::from_path(&name)
                            .first_or_octet_stream()
                            .to_string();
                        let saved = FsSyncCore::new((*worker_vault).clone())
                            .attachment_save(&worker_session.0, &bytes, &name)
                            .map_err(failure)?;
                        Ok((
                            AttachmentPreview {
                                id: saved.attachment_id,
                                name,
                                mime,
                                size: bytes.len() as u64,
                                path: Arc::new(saved.path.into()),
                            },
                            checksum,
                        ))
                    }
                })
                .await
                .map_err(failure)??;

                let db_session = session.clone();
                let db_preview = preview.clone();
                let db_result = match services.submit(move |services| async move {
                    let metadata_id = uuid::Uuid::new_v4().to_string();
                    let relative = format!("attachments/{}", db_preview.id);
                    let statement =
                        |sql: &str, params, expected_rows_affected| TransactionStatement {
                            sql: sql.into(),
                            params,
                            expected_rows_affected,
                        };
                    // Matches shipping Tauri (`plugins/session/src/attachments.rs`): desktop note
                    // uploads default `cloud_sync_enabled` to 0 so per-file backup consent stays
                    // separate from the device-wide sync setting.
                    services
                        .executor
                        .execute_transaction(vec![
                            statement(
                                "INSERT INTO session_attachments
                                  (id,workspace_id,session_id,filename,relative_path,content_type,size_bytes,sha256,source_type,source_id)
                                  SELECT ?,workspace_id,id,?,?,?,?,?,'note_upload',? FROM sessions WHERE id=? AND deleted_at IS NULL",
                                vec![
                                    json!(metadata_id),
                                    json!(db_preview.name),
                                    json!(relative),
                                    json!(db_preview.mime),
                                    json!(db_preview.size),
                                    json!(checksum),
                                    json!(db_preview.id),
                                    json!(db_session),
                                ],
                                Some(1),
                            ),
                            statement(
                                "INSERT INTO attachment_local_state (attachment_id,session_id,relative_path,availability)
                                  VALUES (?,?,?,'present')",
                                vec![json!(metadata_id), json!(db_session), json!(relative)],
                                Some(1),
                            ),
                            statement(
                                "INSERT OR IGNORE INTO attachment_transfer_jobs
                                  (id,attachment_id,session_id,workspace_id,direction,expected_sha256,expected_size_bytes)
                                  SELECT ?,id,session_id,workspace_id,'upload',sha256,size_bytes FROM session_attachments
                                  WHERE id=? AND cloud_sync_enabled=1 AND cloud_object_key='' AND deleted_at IS NULL",
                                vec![json!(uuid::Uuid::new_v4().to_string()), json!(metadata_id)],
                                None,
                            ),
                        ])
                        .await
                        .map_err(failure)?;
                    Ok(())
                }) {
                    Ok(reply) => reply.receive().await,
                    Err(error) => Err(error),
                };

                if let Err(error) = db_result {
                    let cleanup_id = preview.id.clone();
                    let cleanup_vault = vault.clone();
                    let cleanup_session = session.clone();
                    if let Err(cleanup_error) = tokio::task::spawn_blocking(move || {
                        FsSyncCore::new((*cleanup_vault).clone())
                            .attachment_remove(&cleanup_session.0, &cleanup_id)
                    })
                    .await
                    .map_err(failure)
                    .and_then(|res| res.map_err(failure))
                    {
                        tracing::warn!(%cleanup_error, "failed to remove staged attachment after DB error");
                    }
                    return Err(error);
                }
                Ok(preview)
            })
            .map_err(|error| error.to_string())?
            .receive()
            .await
            .map_err(|error| error.to_string())
    }

    /// Resolves a catalogued attachment together with its cloud hydration state, enqueueing
    /// background hydration when the attachment exists in the cloud but is absent locally.
    pub async fn resolve_state(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
    ) -> Result<AttachmentResolution, String> {
        if id.is_empty() || id.contains(['/', '\\', '\0']) || matches!(id.as_str(), "." | "..") {
            return Err("Invalid attachment identity".into());
        }
        let vault = self.vault.clone();
        self.runtime
            .read(cancel, move |services| async move {
                let rows = services
                    .executor
                    .execute(
                        "SELECT id, filename, content_type, size_bytes, relative_path, cloud_object_key
                         FROM session_attachments
                         WHERE session_id = ? AND (relative_path = ? OR id = ?) AND deleted_at IS NULL
                         ORDER BY updated_at DESC, id LIMIT 1"
                            .into(),
                        vec![json!(session), json!(format!("attachments/{id}")), json!(id)],
                    )
                    .await
                    .map_err(failure)?;
                let row = rows
                    .first()
                    .ok_or_else(|| failure("Attachment is not catalogued in this session"))?;
                let row_id = row["id"].as_str().unwrap_or_default().to_owned();
                let name = row["filename"].as_str().unwrap_or(&id).to_owned();
                let mime = row["content_type"].as_str().unwrap_or("").to_owned();
                let size = row["size_bytes"].as_u64().unwrap_or(0);
                let cloud_object_key = row["cloud_object_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let local_id = row["relative_path"]
                    .as_str()
                    .and_then(|path| path.strip_prefix("attachments/"))
                    .filter(|id| {
                        !id.is_empty()
                            && !id.contains(['/', '\\', '\0'])
                            && !matches!(*id, "." | "..")
                    })
                    .ok_or_else(|| failure("Attachment has no valid local reference"))?
                    .to_owned();

                let check_session = session.clone();
                let check_vault = vault.clone();
                let local_path = tokio::task::spawn_blocking(move || {
                    let core = FsSyncCore::new((*check_vault).clone());
                    let Some(info) = core
                        .attachment_list(&check_session.0)
                        .map_err(failure)?
                        .into_iter()
                        .find(|info| info.attachment_id == local_id)
                    else {
                        return Ok(None);
                    };
                    let path = PathBuf::from(info.path).canonicalize().map_err(failure)?;
                    let base = check_vault.canonicalize().map_err(failure)?;
                    let session_base = core
                        .resolve_session_dir(&check_session.0)
                        .map_err(failure)?
                        .join("attachments")
                        .canonicalize()
                        .map_err(failure)?;
                    if !path.starts_with(base) || !path.starts_with(session_base) {
                        return Err(failure("Attachment resolves outside this session"));
                    }
                    Ok(Some(path))
                })
                .await
                .map_err(failure)??;

                if let Some(path) = local_path {
                    return Ok(AttachmentResolution {
                        id,
                        name,
                        mime,
                        size,
                        state: AttachmentHydrationState::Ready,
                        path: Some(Arc::new(path)),
                    });
                }

                if cloud_object_key.is_empty() {
                    return Ok(AttachmentResolution {
                        id,
                        name,
                        mime,
                        size,
                        state: AttachmentHydrationState::Missing,
                        path: None,
                    });
                }

                let active_phase: Option<String> = sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND session_id = ?
                       AND direction = 'download'
                       AND phase NOT IN ('completed', 'failed')
                     ORDER BY updated_at DESC, id LIMIT 1",
                )
                .bind(&row_id)
                .bind(session.0.as_ref())
                .fetch_optional(services.db.pool())
                .await
                .map_err(failure)?;

                let state = match active_phase.as_deref() {
                    Some("preparing" | "ready" | "transferring" | "finalizing") => {
                        AttachmentHydrationState::Downloading
                    }
                    _ => {
                        if let Err(error) = enqueue_attachment_hydration(
                            services.db.pool(),
                            session.0.as_ref(),
                            &row_id,
                        )
                        .await
                        {
                            tracing::warn!(%error, attachment_id = %row_id, "failed to enqueue attachment hydration");
                        }
                        AttachmentHydrationState::CloudOnly
                    }
                };
                Ok(AttachmentResolution {
                    id,
                    name,
                    mime,
                    size,
                    state,
                    path: None,
                })
            })
            .map_err(|error| error.to_string())?
            .receive()
            .await
            .map_err(|error| error.to_string())
    }

    /// Resolves a local file preview for an attachment. Only `Ready` results are cached; cloud
    /// hydration states remain uncached so re-resolution succeeds once `AttachmentsSynced` bumps.
    pub async fn resolve(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
    ) -> Result<AttachmentPreview, String> {
        let generation = self.generation();
        let cache_key = (session.clone(), id.clone(), generation);
        if let Some(cached) = self
            .ready_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&cache_key)
            .cloned()
            && cached.path.is_file()
        {
            return Ok(cached);
        }

        let resolution = self.resolve_state(session, id, cancel).await?;
        match (resolution.state, resolution.path) {
            (AttachmentHydrationState::Ready, Some(path)) => {
                let preview = AttachmentPreview {
                    id: resolution.id,
                    name: resolution.name,
                    mime: resolution.mime,
                    size: resolution.size,
                    path,
                };
                let mut cache = self
                    .ready_cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                cache.retain(|(_, _, entry_gen), _| *entry_gen == generation);
                if cache.len() >= CACHE_LIMIT {
                    cache.clear();
                }
                cache.insert(cache_key, preview.clone());
                Ok(preview)
            }
            (AttachmentHydrationState::Downloading, _) => {
                Err("Downloading attachment from cloud…".into())
            }
            (AttachmentHydrationState::CloudOnly, _) => {
                Err("Attachment is stored in the cloud and queued for download".into())
            }
            _ => Err("Attachment is not available locally".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{Profile, RuntimeHandle};

    use super::*;

    #[tokio::test]
    async fn streaming_import_enforces_512mib_limit_and_resolves_cloud_hydration_states() {
        assert_eq!(MAX_BYTES, 512 * 1024 * 1024);

        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("attachments.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Hydration".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let vault = dir.path().join("vault");
        let service = AttachmentService::new(runtime.clone(), vault.clone());

        // Multi-chunk (> 64 KiB) streaming import computes exact size and SHA-256.
        let payload = vec![0x5a_u8; 150_000];
        let source = dir.path().join("large-chunk.bin");
        std::fs::write(&source, &payload).unwrap();
        let imported = service.import(session.clone(), source).await.unwrap();
        assert_eq!(imported.size, 150_000);
        assert_eq!(std::fs::read(imported.path.as_ref()).unwrap(), payload);

        // Insert a cloud-only attachment without a local file and verify hydration states.
        let cloud_id = uuid::Uuid::new_v4().to_string();
        let sha = "a".repeat(64);
        let obj_key = format!("{}/{}.anb1", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let s_id = session.clone();
        let c_id = cloud_id.clone();
        let sha_copy = sha.clone();
        let obj_copy = obj_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO session_attachments (
                       id, workspace_id, session_id, filename, relative_path, content_type,
                       size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                       source_type, source_id
                     )
                     SELECT ?, workspace_id, id, 'remote.pdf', 'attachments/remote.pdf',
                            'application/pdf', 128, ?, 'private_cloud', ?, 1, 'note_upload', 'remote.pdf'
                     FROM sessions WHERE id = ?",
                )
                .bind(&c_id)
                .bind(&sha_copy)
                .bind(&obj_copy)
                .bind(s_id.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let state = service
            .resolve_state(session.clone(), cloud_id.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(state.state, AttachmentHydrationState::CloudOnly);
        assert!(state.path.is_none());

        // `resolve` fails while cloud-only without permanently caching the error.
        assert!(
            service
                .resolve(session.clone(), cloud_id.clone(), CancellationToken::new())
                .await
                .is_err()
        );

        // Transition download job to `transferring` -> state becomes `Downloading`.
        let c_id = cloud_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs SET phase = 'transferring'
                     WHERE attachment_id = ? AND direction = 'download'",
                )
                .bind(&c_id)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let state = service
            .resolve_state(session.clone(), cloud_id.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(state.state, AttachmentHydrationState::Downloading);

        // Once hydrated to disk, the same service (and bumped generation) resolves Ready!
        let restored_path = FsSyncCore::new(vault.clone())
            .resolve_session_dir(session.0.as_ref())
            .unwrap()
            .join("attachments")
            .join("remote.pdf");
        std::fs::create_dir_all(restored_path.parent().unwrap()).unwrap();
        std::fs::write(&restored_path, vec![1_u8; 128]).unwrap();

        let bumped = service.clone().with_generation(1);
        let ready_preview = bumped
            .resolve(session.clone(), cloud_id.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(ready_preview.name, "remote.pdf");
        assert!(ready_preview.path.is_file());

        // `set_cloud_sync_enabled` updates the DB flag via `anlg_db_app::attachment_ops`.
        assert!(
            bumped
                .set_cloud_sync_enabled(session.clone(), cloud_id.clone(), false)
                .await
                .unwrap()
        );
        let enabled: i64 = runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&cloud_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(enabled, 0);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn import_rejects_oversized_files_and_cleans_up_on_db_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("oversized.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Size Limits".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let vault = dir.path().join("vault");
        let service = AttachmentService::new(runtime.clone(), vault.clone());

        // Sparse file exceeding the real 512 MiB limit is rejected without touching vault or DB.
        let sparse_path = dir.path().join("over-512mib.bin");
        let sparse = std::fs::File::create(&sparse_path).unwrap();
        sparse.set_len(MAX_BYTES + 1).unwrap();
        drop(sparse);
        let err = service
            .import(session.clone(), sparse_path)
            .await
            .err()
            .expect("file > 512 MiB must be rejected");
        assert!(err.contains("512 MB"), "unexpected error: {err}");

        // Parameterized limit exercises multi-chunk streaming and bytes size enforcement.
        let chunked_path = dir.path().join("over-custom-limit.bin");
        std::fs::write(&chunked_path, vec![0xab_u8; 150_000]).unwrap();
        assert!(
            service
                .import_source_with_max_bytes(
                    session.clone(),
                    Source::File(chunked_path),
                    128 * 1024,
                )
                .await
                .is_err()
        );
        assert!(
            service
                .import_source_with_max_bytes(
                    session.clone(),
                    Source::Bytes {
                        name: "big.bin".into(),
                        bytes: vec![0xcd_u8; 2048],
                    },
                    1024,
                )
                .await
                .is_err()
        );

        let attachments_dir = FsSyncCore::new(vault.clone())
            .resolve_session_dir(session.0.as_ref())
            .unwrap()
            .join("attachments");
        assert!(
            !attachments_dir.exists()
                || std::fs::read_dir(&attachments_dir)
                    .unwrap()
                    .next()
                    .is_none(),
            "rejected imports must leave no files in vault"
        );

        // Failed DB metadata transaction (missing session) cleans up the copied file on disk.
        let missing_session = SessionId(uuid::Uuid::new_v4().to_string().into());
        let valid_file = dir.path().join("orphan.txt");
        std::fs::write(&valid_file, b"should be cleaned up").unwrap();
        assert!(
            service
                .import(missing_session.clone(), valid_file)
                .await
                .is_err()
        );
        let missing_dir = FsSyncCore::new(vault)
            .resolve_session_dir(missing_session.0.as_ref())
            .unwrap()
            .join("attachments");
        assert!(
            !missing_dir.exists() || std::fs::read_dir(&missing_dir).unwrap().next().is_none(),
            "copied file must be removed when metadata transaction fails"
        );

        let row_count: i64 = runtime
            .read(CancellationToken::new(), move |services| async move {
                Ok(
                    sqlx::query_scalar("SELECT COUNT(*) FROM session_attachments")
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap(),
                )
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(row_count, 0);

        runtime.shutdown().await.unwrap();
    }
}
