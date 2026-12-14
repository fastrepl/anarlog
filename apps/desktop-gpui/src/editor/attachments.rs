use std::{
    collections::HashMap,
    fs::OpenOptions,
    future::Future,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use anlg_attachment_sync_core::{enqueue_attachment_hydration, valid_sha256};
use anlg_db_execute::TransactionStatement;
use anlg_fs_sync_core::FsSyncCore;
use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError, SessionId};
use serde_json::json;
use sha2::{Digest, Sha256};

pub use crate::product::cloud::attachments::{
    AttachmentBackupStatus, AttachmentCloudBackup, AttachmentHydrationState, AttachmentResolution,
    set_attachment_cloud_sync_enabled,
};

pub const MAX_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const CACHE_LIMIT: usize = 128;
const MAX_CONCURRENT_RESOLVES: usize = 3;

static GLOBAL_SYNC_GENERATION: AtomicU64 = AtomicU64::new(0);
static IMPORT_GATES: OnceLock<Mutex<HashMap<PathBuf, GateEntry>>> = OnceLock::new();

enum GateEntry {
    Paused(Arc<ImportGate>),
    Unpaused(Weak<ImportGate>),
}

struct ImportGateState {
    paused: bool,
    active: usize,
    cancel: CancellationToken,
}

struct ImportGate {
    state: Mutex<ImportGateState>,
    drained: tokio::sync::Notify,
    resolve_slots: Arc<tokio::sync::Semaphore>,
}

impl ImportGate {
    fn new(paused: bool) -> Self {
        let cancel = CancellationToken::new();
        if paused {
            cancel.cancel();
        }
        Self {
            state: Mutex::new(ImportGateState {
                paused,
                active: 0,
                cancel,
            }),
            drained: tokio::sync::Notify::new(),
            resolve_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RESOLVES)),
        }
    }

    fn admit(self: &Arc<Self>) -> Option<ImportReservation> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.paused {
            return None;
        }
        Some(ImportReservation {
            gate: Arc::clone(self),
            cancel: state.cancel.clone(),
        })
    }

    fn pause(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.paused = true;
        state.cancel.cancel();
    }

    fn resume(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.paused = false;
        state.cancel = CancellationToken::new();
    }

    async fn wait_drained(&self) {
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                == 0
            {
                return;
            }
            notified.await;
        }
    }
}

/// An import waiting for a service slot. It counts as active only once it starts, so a pause never
/// waits on queued imports, and one queued before a pause never starts, even after a resume.
struct ImportReservation {
    gate: Arc<ImportGate>,
    cancel: CancellationToken,
}

impl ImportReservation {
    fn start(self) -> Option<(ImportGuard, CancellationToken)> {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.paused || self.cancel.is_cancelled() {
            return None;
        }
        state.active += 1;
        drop(state);
        Some((ImportGuard { gate: self.gate }, self.cancel))
    }
}

struct ImportGuard {
    gate: Arc<ImportGate>,
}

impl Drop for ImportGuard {
    fn drop(&mut self) {
        let drained = {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.active = state.active.saturating_sub(1);
            state.active == 0
        };
        if drained {
            self.gate.drained.notify_waiters();
        }
    }
}

#[derive(Clone)]
struct CombinedCancel {
    primary: CancellationToken,
    secondary: CancellationToken,
}

impl CombinedCancel {
    fn is_cancelled(&self) -> bool {
        self.primary.is_cancelled() || self.secondary.is_cancelled()
    }

    async fn cancelled(&self) {
        tokio::select! {
            _ = self.primary.cancelled() => {}
            _ = self.secondary.cancelled() => {}
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CatalogAttachment {
    row_id: String,
    name: String,
    mime: String,
    size: u64,
    sha256: String,
    relative_path: String,
    local_id: String,
    cloud_object_key: String,
    cloud_sync_enabled: bool,
    active_upload: bool,
    failed_upload: bool,
    active_removal: bool,
    failed_removal: bool,
    updated_at: String,
    local_availability: String,
    other_live_present: bool,
}

impl CatalogAttachment {
    fn cloud_backup(&self) -> AttachmentCloudBackup {
        AttachmentCloudBackup {
            catalog_id: self.row_id.clone(),
            enabled: self.cloud_sync_enabled,
            backed_up: !self.cloud_object_key.is_empty(),
            uploading: self.active_upload,
            upload_failed: self.failed_upload,
            removing: self.active_removal,
            delete_failed: self.failed_removal,
        }
    }
}

enum ResolveStep {
    Resolved(AttachmentResolution),
    NeedsDiskCheck(CatalogAttachment),
}

enum RecheckStep {
    Resolved(AttachmentResolution),
    Retry,
}

#[cfg(test)]
type StageBarrier = (
    std::sync::mpsc::Sender<PathBuf>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
type ResolveHook = Box<dyn FnMut() -> futures::future::BoxFuture<'static, ()> + Send>;

fn import_gates() -> &'static Mutex<HashMap<PathBuf, GateEntry>> {
    IMPORT_GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_vault_key(vault: &Path) -> PathBuf {
    let mut existing = vault;
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return vault.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return vault.to_path_buf();
        };
        existing = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
    }
    let mut canonical = existing
        .canonicalize()
        .unwrap_or_else(|_| existing.to_path_buf());
    for component in tail.into_iter().rev() {
        canonical.push(component);
    }
    canonical
}

fn gate_for_vault(vault: &Path) -> Arc<ImportGate> {
    let key = normalize_vault_key(vault);
    let mut map = import_gates()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    map.retain(|_, entry| match entry {
        GateEntry::Paused(_) => true,
        GateEntry::Unpaused(weak) => weak.strong_count() > 0,
    });
    match map.get(&key) {
        Some(GateEntry::Paused(gate)) => Arc::clone(gate),
        Some(GateEntry::Unpaused(weak)) => {
            if let Some(gate) = weak.upgrade() {
                return gate;
            }
            let gate = Arc::new(ImportGate::new(false));
            map.insert(key, GateEntry::Unpaused(Arc::downgrade(&gate)));
            gate
        }
        None => {
            let gate = Arc::new(ImportGate::new(false));
            map.insert(key, GateEntry::Unpaused(Arc::downgrade(&gate)));
            gate
        }
    }
}

enum Source {
    File(PathBuf),
    Bytes {
        name: String,
        bytes: Vec<u8>,
    },
    #[cfg(test)]
    Reader {
        name: String,
        open: Box<dyn FnOnce() -> std::io::Result<Box<dyn Read + Send>> + Send>,
    },
}

type ReadyAttachmentCache = Arc<Mutex<HashMap<(SessionId, String, u64), AttachmentPreview>>>;

#[derive(Clone)]
pub struct AttachmentService {
    runtime: RuntimeHandle,
    vault: Arc<PathBuf>,
    generation: u64,
    ready_cache: ReadyAttachmentCache,
    import_gate: Arc<ImportGate>,
    resolve_slots: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
pub struct AttachmentPreview {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub path: Arc<PathBuf>,
    pub backup: Option<AttachmentCloudBackup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentPreviewError {
    pub message: String,
    pub backup: Option<AttachmentCloudBackup>,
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

fn save_reader_streaming(
    vault: &Path,
    session_id: &str,
    name: String,
    input: &mut dyn Read,
    max_bytes: u64,
    cancel: &CombinedCancel,
) -> Result<(AttachmentPreview, String), ServiceError> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let safe_name = sanitize_filename(&name)?;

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
            backup: None,
        },
        checksum,
    ))
}

fn save_file_streaming(
    vault: &Path,
    session_id: &str,
    source: &Path,
    max_bytes: u64,
    cancel: &CombinedCancel,
) -> Result<(AttachmentPreview, String), ServiceError> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failure("Invalid filename"))?
        .to_owned();
    let mut input = std::fs::File::open(source).map_err(failure)?;
    let metadata = input.metadata().map_err(failure)?;
    if !metadata.is_file() {
        return Err(failure("Attachment source must be a regular file"));
    }
    if metadata.len() > max_bytes {
        return Err(failure("Attachments must be smaller than 512 MB"));
    }
    save_reader_streaming(vault, session_id, name, &mut input, max_bytes, cancel)
}

fn verify_local_file_matches(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &CombinedCancel,
) -> Result<bool, ServiceError> {
    if !valid_sha256(expected_sha256) {
        return Ok(false);
    }
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failure(error)),
    };
    let metadata = file.metadata().map_err(failure)?;
    if !metadata.is_file() || metadata.len() != expected_size {
        return Ok(false);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut total = 0_u64;
    loop {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let read = file.read(&mut buffer).map_err(failure)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size {
            return Ok(false);
        }
        hasher.update(&buffer[..read]);
    }
    if total != expected_size {
        return Ok(false);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(digest == expected_sha256)
}

impl AttachmentService {
    pub fn new(runtime: RuntimeHandle, vault: PathBuf) -> Self {
        let import_gate = gate_for_vault(&vault);
        Self {
            runtime,
            vault: Arc::new(vault),
            generation: GLOBAL_SYNC_GENERATION.load(Ordering::Acquire),
            ready_cache: Arc::new(Mutex::new(HashMap::new())),
            resolve_slots: Arc::clone(&import_gate.resolve_slots),
            import_gate,
        }
    }

    /// Blocks new attachment imports for `vault`, cancels already-admitted imports, and returns a
    /// barrier that resolves only after every in-flight import worker and its DB write/cleanup
    /// have completely drained.
    pub fn pause_imports(vault: &Path) -> impl Future<Output = ()> + Send + 'static {
        let key = normalize_vault_key(vault);
        let gate = {
            let mut map = import_gates()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let gate = match map.get(&key) {
                Some(GateEntry::Paused(gate)) => Arc::clone(gate),
                Some(GateEntry::Unpaused(weak)) => weak
                    .upgrade()
                    .unwrap_or_else(|| Arc::new(ImportGate::new(true))),
                None => Arc::new(ImportGate::new(true)),
            };
            gate.pause();
            map.insert(key, GateEntry::Paused(Arc::clone(&gate)));
            gate
        };
        async move {
            gate.wait_drained().await;
        }
    }

    /// Re-enables attachment imports for `vault` after `pause_imports`.
    pub fn resume_imports(vault: &Path) {
        let key = normalize_vault_key(vault);
        let mut map = import_gates()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(entry) = map.get(&key) else {
            return;
        };
        let gate = match entry {
            GateEntry::Paused(gate) => Arc::clone(gate),
            GateEntry::Unpaused(weak) => match weak.upgrade() {
                Some(gate) => gate,
                None => {
                    map.remove(&key);
                    return;
                }
            },
        };
        gate.resume();
        let weak = Arc::downgrade(&gate);
        map.remove(&key);
        drop(gate);
        if weak.strong_count() > 0 {
            map.insert(key, GateEntry::Unpaused(weak));
        }
    }

    #[cfg(test)]
    pub(crate) async fn import_reader_for_test(
        &self,
        session: SessionId,
        name: String,
        open: Box<dyn FnOnce() -> std::io::Result<Box<dyn Read + Send>> + Send>,
    ) -> Result<AttachmentPreview, String> {
        self.import_source_with_max_bytes_inner(
            session,
            Source::Reader { name, open },
            MAX_BYTES,
            None,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn import_bytes_with_stage_barrier_for_test(
        &self,
        session: SessionId,
        name: String,
        bytes: Vec<u8>,
        staged_tx: std::sync::mpsc::Sender<PathBuf>,
        release_rx: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<AttachmentPreview, String> {
        self.import_source_with_max_bytes_inner(
            session,
            Source::Bytes { name, bytes },
            MAX_BYTES,
            Some((staged_tx, release_rx)),
        )
        .await
    }

    /// Advances the process-wide hydration generation so every live `AttachmentService` instance
    /// bypasses stale entries after `AttachmentsSynced` bumps.
    pub fn notify_synced(generation: u64) {
        GLOBAL_SYNC_GENERATION.fetch_max(generation, Ordering::AcqRel);
    }

    /// Atomically advances the process-wide sync generation strictly past both the current global
    /// generation and `min_prev` so `AttachmentsSynced` bumps always invalidate cached previews.
    pub fn bump_sync_generation(min_prev: u64) -> u64 {
        let mut current = GLOBAL_SYNC_GENERATION.load(Ordering::Acquire);
        loop {
            let next = current.max(min_prev).saturating_add(1);
            match GLOBAL_SYNC_GENERATION.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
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

    pub(crate) fn vault(&self) -> &Path {
        self.vault.as_ref()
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
        let updated = set_attachment_cloud_sync_enabled(
            &self.runtime,
            session.clone(),
            attachment_id,
            enabled,
        )
        .await
        .map_err(|error| error.to_string())?;
        if updated {
            self.forget_backup_states(&session);
        }
        Ok(updated)
    }

    /// Starts the backup of an attachment just added to the note when it qualifies for
    /// automatic backup; returns whether one was queued.
    pub async fn back_up_new_attachment(
        &self,
        session: SessionId,
        attachment_id: String,
    ) -> Result<bool, String> {
        let queued = crate::product::cloud::attachments::start_note_attachment_backup(
            &self.runtime,
            attachment_id,
        )
        .await
        .map_err(|error| error.to_string())?;
        if queued {
            self.forget_backup_states(&session);
        }
        Ok(queued)
    }

    fn forget_backup_states(&self, session: &SessionId) {
        let next = GLOBAL_SYNC_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        self.ready_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|(cached_session, _, entry_gen), _| {
                cached_session != session && *entry_gen >= next
            });
    }

    async fn import_source_with_max_bytes(
        &self,
        session: SessionId,
        source: Source,
        max_bytes: u64,
    ) -> Result<AttachmentPreview, String> {
        #[cfg(test)]
        {
            self.import_source_with_max_bytes_inner(session, source, max_bytes, None)
                .await
        }
        #[cfg(not(test))]
        {
            self.import_source_with_max_bytes_inner(session, source, max_bytes)
                .await
        }
    }

    async fn import_source_with_max_bytes_inner(
        &self,
        session: SessionId,
        source: Source,
        max_bytes: u64,
        #[cfg(test)] stage_barrier: Option<StageBarrier>,
    ) -> Result<AttachmentPreview, String> {
        let Some(reservation) = self.import_gate.admit() else {
            return Err(ServiceError::Busy.to_string());
        };
        let vault = self.vault.clone();
        // Run file I/O, SHA-256 hashing, and fsync on a service worker outside the sequential
        // database queue so large imports never stall unrelated note reads or saves.
        self.runtime
            .service(move |services| async move {
                let Some((_import_guard, pause_cancel)) = reservation.start() else {
                    return Err(ServiceError::Cancelled);
                };
                let cancel = CombinedCancel {
                    primary: services.shutdown_requested.clone(),
                    secondary: pause_cancel,
                };
                let worker_session = session.clone();
                let worker_vault = vault.clone();
                let worker_cancel = cancel.clone();
                let (mut preview, checksum) = tokio::task::spawn_blocking(move || match source {
                    Source::File(source) => save_file_streaming(
                        &worker_vault,
                        &worker_session.0,
                        &source,
                        max_bytes,
                        &worker_cancel,
                    ),
                    Source::Bytes { name, bytes } => {
                        if worker_cancel.is_cancelled() {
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
                                backup: None,
                            },
                            checksum,
                        ))
                    }
                    #[cfg(test)]
                    Source::Reader { name, open } => {
                        let mut reader = open().map_err(failure)?;
                        save_reader_streaming(
                            &worker_vault,
                            &worker_session.0,
                            name,
                            reader.as_mut(),
                            max_bytes,
                            &worker_cancel,
                        )
                    }
                })
                .await
                .map_err(failure)??;

                #[cfg(test)]
                if let Some((staged_tx, release_rx)) = stage_barrier {
                    let _ = staged_tx.send(preview.path.as_ref().clone());
                    let _ = release_rx.await;
                }

                let metadata_id = uuid::Uuid::new_v4().to_string();
                let db_result = if cancel.is_cancelled() {
                    Err(ServiceError::Cancelled)
                } else {
                    let db_session = session.clone();
                    let db_preview = preview.clone();
                    let db_metadata_id = metadata_id.clone();
                    match services.submit(move |services| async move {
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
                                        json!(db_metadata_id),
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
                                    vec![json!(db_metadata_id), json!(db_session), json!(relative)],
                                    Some(1),
                                ),
                                statement(
                                    "INSERT OR IGNORE INTO attachment_transfer_jobs
                                      (id,attachment_id,session_id,workspace_id,direction,expected_sha256,expected_size_bytes)
                                      SELECT ?,id,session_id,workspace_id,'upload',sha256,size_bytes FROM session_attachments
                                      WHERE id=? AND cloud_sync_enabled=1 AND cloud_object_key='' AND deleted_at IS NULL",
                                    vec![json!(uuid::Uuid::new_v4().to_string()), json!(db_metadata_id)],
                                    None,
                                ),
                            ])
                            .await
                            .map_err(failure)?;
                        Ok(())
                    }) {
                        Ok(reply) => reply.receive().await,
                        Err(error) => Err(error),
                    }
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
                preview.backup = Some(AttachmentCloudBackup {
                    catalog_id: metadata_id,
                    enabled: false,
                    backed_up: false,
                    uploading: false,
                    upload_failed: false,
                    removing: false,
                    delete_failed: false,
                });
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
        #[cfg(test)]
        {
            self.resolve_state_inner(session, id, cancel, None).await
        }
        #[cfg(not(test))]
        {
            self.resolve_state_inner(session, id, cancel).await
        }
    }

    #[cfg(test)]
    async fn resolve_state_with_hook_for_test(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
        hook: ResolveHook,
    ) -> Result<AttachmentResolution, String> {
        self.resolve_state_inner(session, id, cancel, Some(hook))
            .await
    }

    async fn resolve_state_inner(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
        #[cfg(test)] mut off_queue_hook: Option<ResolveHook>,
    ) -> Result<AttachmentResolution, String> {
        if id.is_empty() || id.contains(['/', '\\', '\0']) || matches!(id.as_str(), "." | "..") {
            return Err("Invalid attachment identity".into());
        }
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled.to_string());
        }
        let _resolve_permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ServiceError::Cancelled.to_string()),
            permit = self.resolve_slots.clone().acquire_owned() => {
                permit.map_err(|_| ServiceError::Closed.to_string())?
            }
        };
        let vault = self.vault.clone();
        // Run filesystem lookups and SHA-256 verification on a service worker outside the
        // sequential database queue, using only short DB reads before and after verification.
        self.runtime
            .service(move |services| async move {
                let cancel = CombinedCancel {
                    primary: cancel,
                    secondary: services.shutdown_requested.clone(),
                };
                for _ in 0..3 {
                    let query_session = session.clone();
                    let query_id = id.clone();
                    let step = run_db_step(&services, &cancel, move |services| async move {
                        let record =
                            load_catalog_attachment(&services, &query_session, &query_id).await?;
                        let is_cloud_backed = !record.cloud_object_key.is_empty();
                        let skip_disk = record.local_availability == "absent"
                            || (is_cloud_backed
                                && record.local_availability != "present"
                                && record.other_live_present);
                        if skip_disk {
                            let resolution = resolve_missing_local_attachment(
                                &services,
                                &query_session,
                                &query_id,
                                &record,
                            )
                            .await?;
                            return Ok(ResolveStep::Resolved(resolution));
                        }
                        Ok(ResolveStep::NeedsDiskCheck(record))
                    })
                    .await?;

                    let record = match step {
                        ResolveStep::Resolved(resolution) => return Ok(resolution),
                        ResolveStep::NeedsDiskCheck(record) => record,
                    };

                    #[cfg(test)]
                    if let Some(hook) = off_queue_hook.as_mut() {
                        hook().await;
                    }

                    let is_cloud_backed = !record.cloud_object_key.is_empty();
                    let needs_hash_verification = is_cloud_backed
                        && (record.local_availability != "present" || record.other_live_present);
                    let check_session = session.clone();
                    let check_vault = vault.clone();
                    let check_local_id = record.local_id.clone();
                    let check_size = record.size;
                    let check_sha256 = record.sha256.clone();
                    let verify_cancel = cancel.clone();
                    let local_path = tokio::task::spawn_blocking(move || {
                        if verify_cancel.is_cancelled() {
                            return Err(ServiceError::Cancelled);
                        }
                        let core = FsSyncCore::new((*check_vault).clone());
                        let Some(info) = core
                            .attachment_list(&check_session.0)
                            .map_err(failure)?
                            .into_iter()
                            .find(|info| info.attachment_id == check_local_id)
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
                        if !path.is_file() {
                            return Ok(None);
                        }
                        if needs_hash_verification
                            && !verify_local_file_matches(
                                &path,
                                check_size,
                                &check_sha256,
                                &verify_cancel,
                            )?
                        {
                            return Ok(None);
                        }
                        Ok(Some(path))
                    })
                    .await
                    .map_err(failure)??;

                    if cancel.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }

                    let recheck_session = session.clone();
                    let recheck_id = id.clone();
                    let expected = record;
                    let outcome = run_db_step(&services, &cancel, move |services| async move {
                        let current =
                            load_catalog_attachment(&services, &recheck_session, &recheck_id)
                                .await?;
                        if current != expected {
                            return Ok(RecheckStep::Retry);
                        }
                        if let Some(path) = local_path {
                            let backup = current.cloud_backup();
                            return Ok(RecheckStep::Resolved(AttachmentResolution {
                                id: recheck_id,
                                name: current.name,
                                mime: current.mime,
                                size: current.size,
                                state: AttachmentHydrationState::Ready,
                                path: Some(Arc::new(path)),
                                backup: Some(backup),
                            }));
                        }
                        let resolution = resolve_missing_local_attachment(
                            &services,
                            &recheck_session,
                            &recheck_id,
                            &current,
                        )
                        .await?;
                        Ok(RecheckStep::Resolved(resolution))
                    })
                    .await?;

                    if let RecheckStep::Resolved(resolution) = outcome {
                        return Ok(resolution);
                    }
                }
                Err(failure("Attachment metadata changed during resolution"))
            })
            .map_err(|error| error.to_string())?
            .receive()
            .await
            .map_err(|error| error.to_string())
    }

    /// Resolves a local file preview for an attachment while preserving catalogued cloud backup
    /// state on pathless results so the editor can keep backup status and removal-retry controls
    /// visible when a local file is missing. Only `Ready` results are cached.
    pub async fn resolve_preview(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
    ) -> Result<AttachmentPreview, AttachmentPreviewError> {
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

        let resolution = self
            .resolve_state(session, id, cancel)
            .await
            .map_err(|message| AttachmentPreviewError {
                message,
                backup: None,
            })?;
        match (resolution.state, resolution.path) {
            (AttachmentHydrationState::Ready, Some(path)) => {
                let preview = AttachmentPreview {
                    id: resolution.id,
                    name: resolution.name,
                    mime: resolution.mime,
                    size: resolution.size,
                    path,
                    backup: resolution.backup,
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
            (AttachmentHydrationState::Downloading, _) => Err(AttachmentPreviewError {
                message: "Downloading attachment from cloud…".into(),
                backup: resolution.backup,
            }),
            (AttachmentHydrationState::CloudOnly, _) => Err(AttachmentPreviewError {
                message: "Attachment is stored in the cloud and queued for download".into(),
                backup: resolution.backup,
            }),
            _ => Err(AttachmentPreviewError {
                message: "Attachment is not available locally".into(),
                backup: resolution.backup,
            }),
        }
    }

    /// Resolves a local file preview for an attachment. Only `Ready` results are cached; cloud
    /// hydration states remain uncached so re-resolution succeeds once `AttachmentsSynced` bumps.
    pub async fn resolve(
        &self,
        session: SessionId,
        id: String,
        cancel: CancellationToken,
    ) -> Result<AttachmentPreview, String> {
        self.resolve_preview(session, id, cancel)
            .await
            .map_err(|error| error.message)
    }
}

async fn run_db_step<T, F, Fut>(
    services: &desktop_runtime::Services,
    cancel: &CombinedCancel,
    work: F,
) -> Result<T, ServiceError>
where
    T: Send + 'static,
    F: FnOnce(desktop_runtime::Services) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, ServiceError>> + Send + 'static,
{
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let step_cancel = cancel.clone();
    let reply = services.submit(move |services| async move {
        tokio::select! {
            biased;
            _ = step_cancel.cancelled() => Err(ServiceError::Cancelled),
            result = work(services) => result,
        }
    })?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ServiceError::Cancelled),
        result = reply.receive() => result,
    }
}

async fn load_catalog_attachment(
    services: &desktop_runtime::Services,
    session: &SessionId,
    id: &str,
) -> Result<CatalogAttachment, ServiceError> {
    let rows = services
        .executor
        .execute(
            "SELECT a.id, a.filename, a.content_type, a.size_bytes, a.sha256,
                    a.relative_path, a.cloud_object_key, a.cloud_sync_enabled, a.updated_at,
                    COALESCE(l.availability, '') AS local_availability,
                    EXISTS(
                      SELECT 1
                      FROM attachment_transfer_jobs AS job
                      WHERE job.attachment_id = a.id
                        AND job.session_id = a.session_id
                        AND job.direction = 'upload'
                        AND job.expected_sha256 = a.sha256
                        AND job.expected_size_bytes = a.size_bytes
                        AND job.phase NOT IN ('completed', 'failed')
                    ) AS active_upload,
                    EXISTS(
                      SELECT 1
                      FROM attachment_transfer_jobs AS job
                      WHERE job.attachment_id = a.id
                        AND job.session_id = a.session_id
                        AND job.direction = 'upload'
                        AND job.expected_sha256 = a.sha256
                        AND job.expected_size_bytes = a.size_bytes
                        AND job.phase = 'failed'
                    ) AS failed_upload,
                    EXISTS(
                      SELECT 1
                      FROM attachment_transfer_jobs AS job
                      WHERE job.attachment_id = a.id
                        AND job.session_id = a.session_id
                        AND (
                          job.direction = 'delete'
                          OR (a.cloud_sync_enabled = 0 AND job.direction = 'download')
                        )
                        AND a.cloud_object_key <> ''
                        AND job.object_key = a.cloud_object_key
                        AND job.expected_sha256 = a.sha256
                        AND job.expected_size_bytes = a.size_bytes
                        AND job.phase NOT IN ('completed', 'failed')
                    ) AS active_removal,
                    EXISTS(
                      SELECT 1
                      FROM attachment_transfer_jobs AS job
                      WHERE job.attachment_id = a.id
                        AND job.session_id = a.session_id
                        AND (
                          job.direction = 'delete'
                          OR (a.cloud_sync_enabled = 0 AND job.direction = 'download')
                        )
                        AND a.cloud_object_key <> ''
                        AND job.object_key = a.cloud_object_key
                        AND job.expected_sha256 = a.sha256
                        AND job.expected_size_bytes = a.size_bytes
                        AND job.phase = 'failed'
                    ) AS failed_removal,
                    EXISTS(
                      SELECT 1
                      FROM session_attachments AS other
                      LEFT JOIN attachment_local_state AS other_local
                        ON other_local.attachment_id = other.id
                      WHERE other.session_id = a.session_id
                        AND other.relative_path = a.relative_path
                        AND other.id <> a.id
                        AND other.deleted_at IS NULL
                        AND COALESCE(
                          other_local.availability,
                          CASE WHEN other.cloud_object_key = '' THEN 'present' ELSE 'absent' END
                        ) = 'present'
                    ) AS other_live_present
             FROM session_attachments AS a
             LEFT JOIN attachment_local_state AS l
               ON l.attachment_id = a.id
             WHERE a.session_id = ? AND (a.relative_path = ? OR a.id = ?) AND a.deleted_at IS NULL
             ORDER BY a.updated_at DESC, a.id LIMIT 1"
                .into(),
            vec![
                json!(session),
                json!(format!("attachments/{id}")),
                json!(id),
            ],
        )
        .await
        .map_err(failure)?;
    let row = rows
        .first()
        .ok_or_else(|| failure("Attachment is not catalogued in this session"))?;
    let relative_path = row["relative_path"].as_str().unwrap_or_default().to_owned();
    let local_id = relative_path
        .strip_prefix("attachments/")
        .filter(|local_id| {
            !local_id.is_empty()
                && !local_id.contains(['/', '\\', '\0'])
                && !matches!(*local_id, "." | "..")
        })
        .ok_or_else(|| failure("Attachment has no valid local reference"))?
        .to_owned();
    let cloud_sync_enabled = row["cloud_sync_enabled"].as_i64().unwrap_or(0) != 0
        || row["cloud_sync_enabled"].as_bool().unwrap_or(false);
    let active_upload = row["active_upload"].as_i64().unwrap_or(0) != 0
        || row["active_upload"].as_bool().unwrap_or(false);
    let failed_upload = row["failed_upload"].as_i64().unwrap_or(0) != 0
        || row["failed_upload"].as_bool().unwrap_or(false);
    let active_removal = row["active_removal"].as_i64().unwrap_or(0) != 0
        || row["active_removal"].as_bool().unwrap_or(false);
    let failed_removal = row["failed_removal"].as_i64().unwrap_or(0) != 0
        || row["failed_removal"].as_bool().unwrap_or(false);
    let other_live_present = row["other_live_present"].as_i64().unwrap_or(0) != 0
        || row["other_live_present"].as_bool().unwrap_or(false);
    Ok(CatalogAttachment {
        row_id: row["id"].as_str().unwrap_or_default().to_owned(),
        name: row["filename"].as_str().unwrap_or(id).to_owned(),
        mime: row["content_type"].as_str().unwrap_or("").to_owned(),
        size: row["size_bytes"].as_u64().unwrap_or(0),
        sha256: row["sha256"].as_str().unwrap_or_default().to_owned(),
        relative_path,
        local_id,
        cloud_object_key: row["cloud_object_key"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        cloud_sync_enabled,
        active_upload,
        failed_upload,
        active_removal,
        failed_removal,
        updated_at: row["updated_at"].as_str().unwrap_or_default().to_owned(),
        local_availability: row["local_availability"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        other_live_present,
    })
}

async fn resolve_missing_local_attachment(
    services: &desktop_runtime::Services,
    session: &SessionId,
    id: &str,
    record: &CatalogAttachment,
) -> Result<AttachmentResolution, ServiceError> {
    let backup = Some(record.cloud_backup());
    if record.cloud_object_key.is_empty() {
        return Ok(AttachmentResolution {
            id: id.to_owned(),
            name: record.name.clone(),
            mime: record.mime.clone(),
            size: record.size,
            state: AttachmentHydrationState::Missing,
            path: None,
            backup,
        });
    }

    let active_phase: Option<String> = sqlx::query_scalar(
        "SELECT phase FROM attachment_transfer_jobs
         WHERE attachment_id = ? AND session_id = ?
           AND direction = 'download'
           AND phase NOT IN ('completed', 'failed')
         ORDER BY updated_at DESC, id LIMIT 1",
    )
    .bind(&record.row_id)
    .bind(session.0.as_ref())
    .fetch_optional(services.db.pool())
    .await
    .map_err(failure)?;

    let state = match active_phase.as_deref() {
        Some("preparing" | "ready" | "transferring" | "finalizing") => {
            AttachmentHydrationState::Downloading
        }
        _ if record.local_availability == "present" && !record.other_live_present => {
            AttachmentHydrationState::Missing
        }
        // Keep terminally failed opt-out preservation downloads or deletes in `failed` instead of
        // silently re-queueing hydration during editor reads; the owner retries explicitly.
        _ if !record.cloud_sync_enabled && record.failed_removal => {
            AttachmentHydrationState::Missing
        }
        _ => {
            if let Err(error) =
                enqueue_attachment_hydration(services.db.pool(), session.0.as_ref(), &record.row_id)
                    .await
            {
                tracing::warn!(%error, attachment_id = %record.row_id, "failed to enqueue attachment hydration");
            }
            AttachmentHydrationState::CloudOnly
        }
    };
    Ok(AttachmentResolution {
        id: id.to_owned(),
        name: record.name.clone(),
        mime: record.mime.clone(),
        size: record.size,
        state,
        path: None,
        backup,
    })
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
        let remote_bytes = vec![1_u8; 128];
        let sha: String = Sha256::digest(&remote_bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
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
        std::fs::write(&restored_path, &remote_bytes).unwrap();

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

        // Parameterized limit exercises mid-stream chunk-reading enforcement (no pre-known file
        // metadata length) as well as bytes size enforcement.
        struct CountingReader {
            remaining: usize,
            reads: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let take = buf.len().min(self.remaining);
                buf[..take].fill(0xab);
                self.remaining -= take;
                self.reads.fetch_add(1, Ordering::AcqRel);
                Ok(take)
            }
        }
        let chunk_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader_counter = chunk_reads.clone();
        let stream_err = service
            .import_source_with_max_bytes(
                session.clone(),
                Source::Reader {
                    name: "over-custom-limit.bin".into(),
                    open: Box::new(move || {
                        Ok(Box::new(CountingReader {
                            remaining: 150_000,
                            reads: reader_counter,
                        }))
                    }),
                },
                128 * 1024,
            )
            .await
            .err()
            .expect("streaming reader > limit must be rejected mid-stream");
        assert!(
            stream_err.contains("512 MB"),
            "unexpected error: {stream_err}"
        );
        assert!(
            chunk_reads.load(Ordering::Acquire) >= 3,
            "expected multi-chunk streaming read before exceeding 128 KiB limit"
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

    #[tokio::test]
    async fn externally_edited_present_cloud_attachment_remains_ready_and_verification_stays_off_db_queue()
     {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("present-edit-and-offqueue.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Cloud Attachment Resolution".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let vault = dir.path().join("vault");
        let service = AttachmentService::new(runtime.clone(), vault.clone());

        // 1. Externally editing a locally `present` cloud-backed attachment in place must remain
        // `Ready` instead of trapping the file in `CloudOnly`.
        let imported = service
            .import_bytes(session.clone(), "budget.csv".into(), b"v1,100\n".to_vec())
            .await
            .unwrap();
        let obj_key = format!("{}/{}.anb1", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        {
            let sess = session.clone();
            let rel = format!("attachments/{}", imported.id);
            let obj_key = obj_key.clone();
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "UPDATE session_attachments
                         SET storage_kind = 'private_cloud', cloud_object_key = ?, cloud_sync_enabled = 1
                         WHERE session_id = ? AND relative_path = ?",
                    )
                    .bind(&obj_key)
                    .bind(sess.0.as_ref())
                    .bind(&rel)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        std::fs::write(imported.path.as_ref(), b"v2,250,edited-in-external-app\n").unwrap();

        let fresh_service = AttachmentService::new(runtime.clone(), vault.clone());
        let edited_resolution = fresh_service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(edited_resolution.state, AttachmentHydrationState::Ready);
        assert_eq!(
            edited_resolution.path.as_deref(),
            Some(&imported.path.canonicalize().unwrap())
        );
        let edited_preview = fresh_service
            .resolve(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(edited_preview.path.as_ref()).unwrap(),
            b"v2,250,edited-in-external-app\n"
        );

        // 2. Unrecorded cloud-backed copy runs verification outside the sequential DB queue and
        // rechecks catalog state before returning `Ready`.
        let unrecorded_id = uuid::Uuid::new_v4().to_string();
        let remote_bytes = b"verified-remote-payload".to_vec();
        let remote_sha: String = Sha256::digest(&remote_bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let unrecorded_path = FsSyncCore::new(vault.clone())
            .resolve_session_dir(session.0.as_ref())
            .unwrap()
            .join("attachments")
            .join("unrecorded.pdf");
        std::fs::create_dir_all(unrecorded_path.parent().unwrap()).unwrap();
        std::fs::write(&unrecorded_path, &remote_bytes).unwrap();
        {
            let sess = session.clone();
            let row_id = unrecorded_id.clone();
            let sha = remote_sha.clone();
            let len = remote_bytes.len() as i64;
            let obj_key = format!("{}/{}.anb1", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_attachments (
                           id, workspace_id, session_id, filename, relative_path, content_type,
                           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
                           source_type, source_id
                         )
                         SELECT ?, workspace_id, id, 'unrecorded.pdf', 'attachments/unrecorded.pdf',
                                'application/pdf', ?, ?, 'private_cloud', ?, 1, 'note_upload', 'unrecorded.pdf'
                         FROM sessions WHERE id = ?",
                    )
                    .bind(&row_id)
                    .bind(len)
                    .bind(&sha)
                    .bind(&obj_key)
                    .bind(sess.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut entered_tx = Some(entered_tx);
        let mut release_rx = Some(release_rx);
        let resolve_service = fresh_service.clone();
        let resolve_session = session.clone();
        let resolve_id = unrecorded_id.clone();
        let resolve_task = tokio::spawn(async move {
            resolve_service
                .resolve_state_with_hook_for_test(
                    resolve_session,
                    resolve_id,
                    CancellationToken::new(),
                    Box::new(move || {
                        let tx = entered_tx.take();
                        let rx = release_rx.take();
                        Box::pin(async move {
                            if let Some(tx) = tx {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                        })
                    }),
                )
                .await
        });

        entered_rx.await.unwrap();

        // Unrelated database reads and catalog updates must NOT block behind off-queue file
        // verification; flipping the row to `absent` mid-check is caught by the post-check re-read.
        let note_count: i64 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            runtime
                .read(CancellationToken::new(), |services| async move {
                    Ok(sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .await
        .expect("unrelated DB read timed out behind attachment verification")
        .unwrap();
        assert!(note_count >= 1);

        {
            let sess = session.clone();
            let row_id = unrecorded_id.clone();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                runtime
                    .submit(move |services| async move {
                        sqlx::query(
                            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
                             VALUES (?, ?, 'attachments/unrecorded.pdf', 'absent')",
                        )
                        .bind(&row_id)
                        .bind(sess.0.as_ref())
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .await
            .expect("catalog update timed out behind attachment verification")
            .unwrap();
        }

        release_tx.send(()).unwrap();
        let rechecked = resolve_task.await.unwrap().unwrap();
        assert_eq!(rechecked.state, AttachmentHydrationState::CloudOnly);
        assert!(rechecked.path.is_none());

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_gallery_resolve_handles_more_captures_than_service_queue() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("db.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let session = runtime
            .submit(|services| async move {
                let id = SessionId(Arc::from(uuid::Uuid::new_v4().to_string()));
                sqlx::query(
                    "INSERT INTO sessions (id, workspace_id, title) VALUES (?, '', 'Gallery')",
                )
                .bind(id.0.as_ref())
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(id)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let service = AttachmentService::new(runtime.clone(), vault.clone());
        let mut ids = Vec::with_capacity(32);
        for index in 0..32 {
            let imported = service
                .import_bytes(
                    session.clone(),
                    format!("screen-{index:02}.png"),
                    format!("png-bytes-{index}").into_bytes(),
                )
                .await
                .unwrap();
            ids.push(imported.id);
        }

        // Fresh service has an empty ready cache, mirroring opening a completed meeting gallery
        // with more captures than `RuntimeHandle::service`'s 16-slot queue + 4 workers.
        let gallery_service = AttachmentService::new(runtime.clone(), vault);
        let results = futures::future::join_all(ids.iter().map(|id| {
            gallery_service.resolve(session.clone(), id.clone(), CancellationToken::new())
        }))
        .await;

        assert_eq!(results.len(), 32);
        for (index, result) in results.into_iter().enumerate() {
            let preview = result.unwrap_or_else(|error| {
                panic!("capture {index} dropped during burst gallery resolve: {error}")
            });
            assert_eq!(preview.id, ids[index]);
            assert!(preview.path.is_file());
        }

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn resolve_state_distinguishes_terminal_failed_upload_from_retrying_sync() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("failed-status.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let note = runtime
            .create_note("Failed Upload".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let session = note.summary.id;
        let service = AttachmentService::new(runtime.clone(), vault);

        let imported = service
            .import_bytes(
                session.clone(),
                "slides.pdf".into(),
                b"%PDF-1.7-fail".to_vec(),
            )
            .await
            .unwrap();
        let catalog_id = imported.backup.as_ref().unwrap().catalog_id.clone();

        assert!(
            service
                .set_cloud_sync_enabled(session.clone(), catalog_id.clone(), true)
                .await
                .unwrap()
        );

        // Retrying upload job still reports `Syncing`.
        let job_att = catalog_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs
                     SET phase = 'retry_wait', last_error = 'temporary network timeout'
                     WHERE attachment_id = ? AND direction = 'upload'",
                )
                .bind(&job_att)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let retrying = service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            retrying.backup.as_ref().unwrap().status(),
            AttachmentBackupStatus::Syncing
        );

        // Terminal failed upload job (e.g. HTTP 507) reports `Failed`.
        let job_att = catalog_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs
                     SET phase = 'failed', last_error = 'HTTP 507 insufficient storage'
                     WHERE attachment_id = ? AND direction = 'upload'",
                )
                .bind(&job_att)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let failed = service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            failed.backup.as_ref().unwrap().status(),
            AttachmentBackupStatus::Failed
        );

        // Simulate a backed-up attachment opted out (`enabled = false`, `backed_up = true`):
        // retrying delete stays `Removing`, terminal failed delete surfaces `Failed`
        // (`removal_failed() == true`), and retrying via `set_cloud_sync_enabled(..., false)`
        // replaces the failed job without re-enabling backup.
        let obj_key = format!("ws/{}.anb1", uuid::Uuid::new_v4());
        let att_for_backup = catalog_id.clone();
        let key_for_backup = obj_key.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE session_attachments
                     SET storage_kind = 'private_cloud', cloud_object_key = ?
                     WHERE id = ?",
                )
                .bind(&key_for_backup)
                .bind(&att_for_backup)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            service
                .set_cloud_sync_enabled(session.clone(), catalog_id.clone(), false)
                .await
                .unwrap()
        );

        let att_for_retry = catalog_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs
                     SET phase = 'retry_wait', last_error = 'temporary timeout'
                     WHERE attachment_id = ? AND direction = 'delete'",
                )
                .bind(&att_for_retry)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let retrying_delete = service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let retrying_backup = retrying_delete.backup.as_ref().unwrap();
        assert_eq!(retrying_backup.status(), AttachmentBackupStatus::Removing);
        assert!(!retrying_backup.removal_failed());

        let att_for_fail = catalog_id.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query(
                    "UPDATE attachment_transfer_jobs
                     SET phase = 'failed', last_error = 'HTTP 400 delete rejected'
                     WHERE attachment_id = ? AND direction = 'delete'",
                )
                .bind(&att_for_fail)
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let failed_delete = service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let failed_backup = failed_delete.backup.as_ref().unwrap();
        assert_eq!(failed_backup.status(), AttachmentBackupStatus::Failed);
        assert!(failed_backup.removal_failed());
        assert!(!failed_backup.enabled);
        assert!(failed_backup.backed_up);

        // Retrying removal without re-enabling completes the failed delete job and queues a new one.
        assert!(
            service
                .set_cloud_sync_enabled(session.clone(), catalog_id.clone(), false)
                .await
                .unwrap()
        );
        let retried_delete = service
            .resolve_state(
                session.clone(),
                imported.id.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let retried_backup = retried_delete.backup.as_ref().unwrap();
        assert_eq!(retried_backup.status(), AttachmentBackupStatus::Removing);
        assert!(!retried_backup.removal_failed());
        assert!(!retried_backup.enabled);

        runtime.shutdown().await.unwrap();
    }
}
