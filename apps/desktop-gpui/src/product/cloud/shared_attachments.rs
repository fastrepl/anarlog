//! Shared-note attachment durable cache runner, preview/durable attachment resolver, and owner
//! shared-attachment upload/publishing pipeline.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anlg_attachment_sync_core::{
    DownloadControl, Error as CoreError, LocalAttachment, SHARED_PREVIEW_SCOPE_PREFIX,
    SharedAttachmentUpload, TransferPaths, TusUploadConfig, cleanup_shared_upload_path,
    clear_shared_attachment_preview_scopes_at, clear_shared_attachment_scope,
    create_shared_upload_cache_root, download_shared_attachment, existing_shared_attachment_path,
    file_matches_cancellable_async, read_range, remove_shared_attachment, shared_upload_cache_path,
    snapshot_verified_file, upload_shared_attachment_with_config,
};
use chrono::{SecondsFormat, Utc};
use desktop_runtime::{CancellationToken, Result, ServiceError, Services, SessionId};
use futures_util::StreamExt;
use gpui::Global;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use super::{
    CloudServices, account,
    attachments::{
        default_transfer_paths, link_cancel_tokens, resolve_local_attachment_path,
        start_controlled_operation,
    },
    auth::{AuthLease, SecureAuthProvider},
    shared_view::{
        SharedNoteAttachment, SharedSnapshot, parse_attachments, validate_shared_attachment,
    },
    sharing::{
        EditorFlush, KeptWebSnapshot, LocalSourceBaseline, Publication, ShareSource, fingerprint,
        validate_document,
    },
    transport::{Transport, failure, first, text, uuid},
};
use crate::product::{
    services::Scope,
    sharing::attachments::{
        SessionShareAttachment, add_shared_attachment_ids, attachment_metadata_matches,
        derive_shared_attachment_refs, hydrate_shared_attachment_attrs, is_attachment_shareable,
        match_shared_attachments_to_local, normalize_shared_content_type,
        restore_local_attachment_ids,
    },
};

pub const SHARED_CACHE_MAX_JOBS_PER_PASS: usize = 4;
pub const SHARED_CACHE_CONCURRENCY: usize = 2;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(11 * 60);
const MAX_RETRY_DELAY_MS: u64 = 15 * 60 * 1000;

/// Generation counter bumped whenever shared-note attachments finish caching or deleting locally.
#[derive(Default)]
pub struct SharedAttachmentsUpdated(pub u64);

impl Global for SharedAttachmentsUpdated {}

#[derive(Clone, Debug, Default)]
pub struct SharedCachePassReport {
    pub processed: usize,
    pub updated: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSharedAttachment {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharedAttachmentDownloadGrant {
    id: String,
    filename: String,
    content_type: String,
    size_bytes: u64,
    sha256: String,
    signed_url: String,
    expires_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReservedSharedAttachment {
    attachment_id: String,
    object_key: String,
    object_state: String,
    filename: String,
    content_type: String,
    size_bytes: u64,
    sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharedAttachmentUploadGrant {
    attachment_id: String,
    object_key: String,
    #[allow(dead_code)]
    object_state: String,
    filename: String,
    content_type: String,
    size_bytes: u64,
    sha256: String,
    upload_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FinalizedSharedAttachment {
    attachment_id: String,
    object_key: String,
    object_state: String,
    #[allow(dead_code)]
    was_finalized: bool,
}

#[derive(Debug, Clone, FromRow)]
struct SharedCacheJobRow {
    viewer_user_id: String,
    share_id: String,
    attachment_id: String,
    filename: String,
    content_type: String,
    size_bytes: i64,
    sha256: String,
    cache_id: String,
    availability: String,
    access_version: i64,
    attempt_count: i64,
}

#[derive(Debug, Clone)]
struct ClaimedSharedCacheJob {
    viewer_user_id: String,
    share_id: String,
    attachment_id: String,
    filename: String,
    content_type: String,
    size_bytes: u64,
    sha256: String,
    cache_id: String,
    claim_token: String,
    deleting: bool,
    access_version: i64,
    attempt_count: i64,
}

#[derive(Debug, Clone, FromRow)]
struct LocalSessionAttachmentRow {
    id: String,
    session_id: String,
    workspace_id: String,
    filename: String,
    relative_path: String,
    content_type: String,
    size_bytes: i64,
    sha256: String,
    source_type: String,
    source_id: String,
    cloud_sync_enabled: i64,
    cloud_object_key: String,
    local_availability: String,
}

impl LocalSessionAttachmentRow {
    fn into_share_attachment(self) -> SessionShareAttachment {
        SessionShareAttachment {
            id: self.id,
            filename: self.filename,
            content_type: self.content_type,
            size_bytes: u64::try_from(self.size_bytes).unwrap_or(0),
            sha256: self.sha256,
            source_type: self.source_type,
            source_id: self.source_id,
            cloud_sync_enabled: self.cloud_sync_enabled == 1,
            cloud_object_key: self.cloud_object_key,
            local_present: self.local_availability == "present",
        }
    }

    fn local_attachment(&self) -> LocalAttachment {
        LocalAttachment {
            attachment_id: self.id.clone(),
            session_id: self.session_id.clone(),
            workspace_id: self.workspace_id.clone(),
            relative_path: self.relative_path.clone(),
            source_type: self.source_type.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
        }
    }
}

/// Cancels in-flight preview attachment downloads and deletes all preview attachment scopes.
pub async fn clear_preview_attachment_scopes(
    control: &DownloadControl,
    paths: &TransferPaths,
) -> anlg_attachment_sync_core::Result<bool> {
    let clear = control.begin_scope_prefix_clear(SHARED_PREVIEW_SCOPE_PREFIX)?;
    clear.wait().await;
    clear_shared_attachment_preview_scopes_at(&paths.shared_preview_cache_root()).await
}

/// Cancels in-flight downloads for one preview lease and removes its disk cache directory.
pub async fn clear_preview_scope(
    control: &DownloadControl,
    paths: &TransferPaths,
    lease_id: &str,
) -> anlg_attachment_sync_core::Result<u64> {
    let scope_id = format!("{SHARED_PREVIEW_SCOPE_PREFIX}{lease_id}");
    let clear = control.begin_scope_clear(&scope_id)?;
    clear.wait().await;
    clear_shared_attachment_scope(paths, &scope_id).await
}

/// Purges cached shared notes and cached shared attachments belonging to viewers other than
/// `active_viewer`, draining any in-flight downloads for those foreign scopes first.
pub(crate) async fn purge_foreign_viewer_caches(
    pool: &SqlitePool,
    control: &DownloadControl,
    paths: &TransferPaths,
    active_viewer: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let unwritable = |_| failure("Cannot purge foreign shared-note caches");
    let foreign_viewers: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT viewer_user_id
         FROM (
           SELECT viewer_user_id FROM shared_session_attachment_cache
           UNION
           SELECT viewer_user_id FROM shared_session_cache
         )
         WHERE viewer_user_id <> ?",
    )
    .bind(active_viewer)
    .fetch_all(pool)
    .await
    .map_err(unwritable)?;

    for viewer in foreign_viewers {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let clear = control
            .begin_scope_clear(&viewer)
            .map_err(|error| failure(&error.to_string()))?;
        clear.wait().await;
        clear_shared_attachment_scope(paths, &viewer)
            .await
            .map_err(|error| failure(&error.to_string()))?;
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(unwritable)?;
        for sql in [
            "DELETE FROM shared_session_attachment_cache WHERE viewer_user_id = ?",
            "DELETE FROM shared_session_cache WHERE viewer_user_id = ?",
            "DELETE FROM session_share_activation WHERE viewer_user_id = ?",
            "DELETE FROM session_share_sync_state WHERE viewer_user_id = ?",
        ] {
            sqlx::query(sql)
                .bind(&viewer)
                .execute(&mut *tx)
                .await
                .map_err(unwritable)?;
        }
        super::shared_view::clear_provisional_web_edit_bases_for_viewer_tx(&mut tx, &viewer)
            .await
            .map_err(unwritable)?;
        tx.commit().await.map_err(unwritable)?;
    }
    Ok(())
}

/// Background cache runner draining `delete_pending` and `pending` rows from
/// `shared_session_attachment_cache` with bounded concurrency (`2`) and exponential backoff.
#[derive(Clone)]
pub struct SharedAttachmentCacheRunner {
    cloud: CloudServices,
    paths: TransferPaths,
    purged_viewer: Arc<Mutex<Option<String>>>,
    job_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl SharedAttachmentCacheRunner {
    pub fn new(cloud: CloudServices, vault: &Path) -> Self {
        Self::with_paths(cloud, default_transfer_paths(vault))
    }

    pub fn with_paths(cloud: CloudServices, paths: TransferPaths) -> Self {
        Self {
            cloud,
            paths,
            purged_viewer: Arc::new(Mutex::new(None)),
            job_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn paths(&self) -> &TransferPaths {
        &self.paths
    }

    pub async fn run_pass(&self, cancel: &CancellationToken) -> Result<SharedCachePassReport> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let Some(viewer_user_id) = self.cloud.identity().account_id else {
            return Ok(SharedCachePassReport::default());
        };
        let this = self.clone();
        let cancel = cancel.clone();
        self.cloud
            .runtime()
            .service(move |services| async move {
                let (cancel, _shutdown_bridge) =
                    link_cancel_tokens(&services.shutdown_requested, &cancel);
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let lease = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
                    lease = this.cloud.core.auth.lease(&viewer_user_id, false) => lease?,
                };
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let access_token = lease.access_token()?.to_owned();
                let pool = services.db.pool().clone();

                let should_purge = {
                    let guard = this
                        .purged_viewer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    guard.as_deref() != Some(viewer_user_id.as_ref())
                };
                if should_purge {
                    purge_foreign_viewer_caches(
                        &pool,
                        this.cloud.download_control(),
                        &this.paths,
                        &viewer_user_id,
                        &cancel,
                    )
                    .await?;
                    *this
                        .purged_viewer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) =
                        Some(viewer_user_id.to_string());
                }
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }

                recover_interrupted_shared_jobs(&pool, &viewer_user_id)
                    .await
                    .map_err(|_| {
                        failure("Cannot recover interrupted shared attachment cache jobs")
                    })?;

                let client = build_http_client()?;
                let processed = Arc::new(AtomicUsize::new(0));
                let updated = Arc::new(AtomicUsize::new(0));

                let mut workers = Vec::with_capacity(SHARED_CACHE_CONCURRENCY);
                for _ in 0..SHARED_CACHE_CONCURRENCY {
                    let runner = this.clone();
                    let pool = pool.clone();
                    let client = client.clone();
                    let viewer = viewer_user_id.to_string();
                    let token = access_token.clone();
                    let cancel = cancel.clone();
                    let processed = processed.clone();
                    let updated = updated.clone();
                    workers.push(async move {
                        while !cancel.is_cancelled() {
                            let Some(slot) = PassSlotGuard::try_reserve(
                                &processed,
                                SHARED_CACHE_MAX_JOBS_PER_PASS,
                            ) else {
                                break;
                            };
                            let Ok(Some(job)) = claim_next_shared_job(&pool, &viewer).await else {
                                break;
                            };
                            slot.commit();
                            match runner.run_job(&pool, &client, &token, &job, &cancel).await {
                                Ok(true) => {
                                    updated.fetch_add(1, Ordering::AcqRel);
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    if !job.deleting
                                        && matches!(
                                            error,
                                            SharedJobError::Gateway {
                                                status: 403 | 404 | 410,
                                                ..
                                            }
                                        )
                                    {
                                        let _ = mark_shared_job_delete_pending(&pool, &job).await;
                                    } else {
                                        let next = shared_retry_at_iso8601(
                                            job.attempt_count,
                                            &error,
                                            cancel.is_cancelled(),
                                        );
                                        let message = if cancel.is_cancelled() {
                                            "Shared attachment transfer paused.".to_owned()
                                        } else {
                                            error.to_string()
                                        };
                                        let _ =
                                            retry_shared_job(&pool, &job, &message, &next).await;
                                    }
                                }
                            }
                        }
                    });
                }
                futures_util::future::join_all(workers).await;

                Ok(SharedCachePassReport {
                    processed: processed.load(Ordering::Acquire),
                    updated: updated.load(Ordering::Acquire),
                })
            })?
            .receive()
            .await
    }

    async fn run_job(
        &self,
        pool: &SqlitePool,
        client: &reqwest::Client,
        access_token: &str,
        job: &ClaimedSharedCacheJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, SharedJobError> {
        let lock_key = format!("{}:{}", job.viewer_user_id, job.attachment_id);
        let entry = JobLockEntry::acquire(self.job_locks.clone(), lock_key);
        let _guard = entry.lock_owned().await;
        self.run_job_locked(pool, client, access_token, job, cancel)
            .await
    }

    async fn run_job_locked(
        &self,
        pool: &SqlitePool,
        client: &reqwest::Client,
        access_token: &str,
        job: &ClaimedSharedCacheJob,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, SharedJobError> {
        if cancel.is_cancelled() {
            return Err(SharedJobError::Core(CoreError::Cancelled));
        }
        if job.deleting {
            remove_shared_attachment(&self.paths, &job.viewer_user_id, &job.attachment_id).await?;
            let removed = complete_shared_delete(pool, job)
                .await
                .map_err(|error| SharedJobError::Transient(error.to_string()))?;
            return Ok(removed);
        }

        let grant_url = self
            .cloud
            .api_url()
            .join(&format!(
                "/shared-notes/access/{}/attachments/{}/download",
                job.share_id, job.attachment_id
            ))
            .map_err(|_| SharedJobError::Permanent("Invalid shared attachment URL".into()))?;
        let grant: SharedAttachmentDownloadGrant = send_json_request(
            client,
            Method::POST,
            grant_url,
            Some(access_token),
            None::<&()>,
            REQUEST_TIMEOUT,
            cancel,
        )
        .await?;
        validate_download_grant(
            &grant,
            &job.attachment_id,
            &job.filename,
            &job.content_type,
            job.size_bytes,
            &job.sha256,
        )?;
        if cancel.is_cancelled() {
            return Err(SharedJobError::Core(CoreError::Cancelled));
        }

        let (operation, _cancel_bridge) = start_controlled_operation(
            self.cloud.download_control(),
            Some(&job.viewer_user_id),
            cancel,
        )?;
        let supabase_url = self.cloud.supabase_url();
        let cached = download_shared_attachment(
            &self.paths,
            Some(supabase_url.as_str()),
            &operation,
            &job.viewer_user_id,
            &job.attachment_id,
            &grant.signed_url,
            &job.sha256,
            job.size_bytes,
        )
        .await?;
        if cancel.is_cancelled() {
            let _ = remove_shared_attachment(&self.paths, &job.viewer_user_id, &job.attachment_id)
                .await;
            return Err(SharedJobError::Core(CoreError::Cancelled));
        }
        if cached.sha256 != job.sha256 || cached.size_bytes != job.size_bytes {
            return Err(SharedJobError::Permanent(
                "The downloaded shared attachment failed integrity verification.".into(),
            ));
        }
        let accepted = complete_shared_download(pool, job, &cached.cache_id)
            .await
            .map_err(|error| SharedJobError::Transient(error.to_string()))?;
        if !accepted {
            let _ = remove_shared_attachment(&self.paths, &job.viewer_user_id, &job.attachment_id)
                .await;
            return Ok(false);
        }
        Ok(true)
    }
}

struct PassSlotGuard<'a> {
    counter: &'a AtomicUsize,
    committed: bool,
}

impl<'a> PassSlotGuard<'a> {
    fn try_reserve(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter,
                        committed: false,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PassSlotGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct JobLockEntry {
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    key: String,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl JobLockEntry {
    fn acquire(
        locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
        key: String,
    ) -> Self {
        let lock = {
            let mut map = locks.lock().unwrap_or_else(|error| error.into_inner());
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        Self {
            locks,
            key,
            lock: Some(lock),
        }
    }

    async fn lock_owned(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.lock
            .as_ref()
            .expect("job lock held until drop")
            .clone()
            .lock_owned()
            .await
    }
}

impl Drop for JobLockEntry {
    fn drop(&mut self) {
        let mut map = self.locks.lock().unwrap_or_else(|error| error.into_inner());
        self.lock.take();
        if map
            .get(&self.key)
            .is_some_and(|entry| Arc::strong_count(entry) == 1)
        {
            map.remove(&self.key);
        }
    }
}

/// Resolves cached durable shared attachments and on-demand handoff preview attachments, and
/// hydrates shared-note document attachment attributes from `attachments_json`.
#[derive(Clone)]
pub struct SharedAttachmentResolver {
    cloud: CloudServices,
    paths: TransferPaths,
}

impl Global for SharedAttachmentResolver {}

impl SharedAttachmentResolver {
    pub fn new(cloud: CloudServices, vault: &Path) -> Self {
        Self::with_paths(cloud, default_transfer_paths(vault))
    }

    pub fn with_paths(cloud: CloudServices, paths: TransferPaths) -> Self {
        Self { cloud, paths }
    }

    pub fn hydrate_document_attrs(body: &Value, attachments: &[SharedNoteAttachment]) -> Value {
        hydrate_shared_attachment_attrs(body, attachments)
    }

    /// Resolves a durable shared attachment from the local cache. If the SQLite row claims
    /// `present` but the verified file is missing from disk, transitions the row back to
    /// `pending` so the background cache runner re-downloads it.
    pub async fn resolve_durable(
        &self,
        viewer_user_id: &str,
        share_id: &str,
        attachment_id: &str,
    ) -> Result<Option<ResolvedSharedAttachment>> {
        let this = self.clone();
        let viewer_user_id = viewer_user_id.to_owned();
        let share_id = share_id.to_owned();
        let attachment_id = attachment_id.to_owned();
        self.cloud
            .runtime()
            .service(move |services| async move {
                let pool = services.db.pool();
                let row: Option<(String, String, i64, String, String, i64)> = sqlx::query_as(
                    "SELECT filename, content_type, size_bytes, sha256, availability, access_version
                     FROM shared_session_attachment_cache
                     WHERE viewer_user_id = ? AND share_id = ? AND attachment_id = ?
                     LIMIT 1",
                )
                .bind(&viewer_user_id)
                .bind(&share_id)
                .bind(&attachment_id)
                .fetch_optional(pool)
                .await
                .map_err(|_| failure("Cannot read shared attachment cache"))?;
                let Some((
                    filename,
                    content_type,
                    size_bytes,
                    sha256,
                    availability,
                    access_version,
                )) = row
                else {
                    return Ok(None);
                };
                if availability != "present" {
                    return Ok(None);
                }
                match existing_shared_attachment_path(&this.paths, &viewer_user_id, &attachment_id)
                    .await
                    .map_err(|error| failure(&error.to_string()))?
                {
                    Some(path) => Ok(Some(ResolvedSharedAttachment {
                        id: attachment_id,
                        filename,
                        content_type,
                        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
                        sha256,
                        path: PathBuf::from(path),
                    })),
                    None => {
                        let _ = mark_shared_attachment_missing(
                            pool,
                            &viewer_user_id,
                            &share_id,
                            &attachment_id,
                            &sha256,
                            access_version,
                        )
                        .await;
                        Ok(None)
                    }
                }
            })?
            .receive()
            .await
    }

    /// Resolves an anonymous handoff preview attachment on demand into `preview:{leaseId}`.
    pub async fn resolve_preview(
        &self,
        snapshot: &SharedSnapshot,
        attachment_id: &str,
        cancel: &CancellationToken,
    ) -> Result<ResolvedSharedAttachment> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let attachment = snapshot
            .attachments
            .iter()
            .find(|entry| entry.id == attachment_id)
            .cloned()
            .ok_or_else(|| failure("Shared preview attachment not found"))?;
        validate_shared_attachment(&attachment)?;
        let this = self.clone();
        let lease_id = snapshot.lease_id.clone();
        let cancel = cancel.clone();
        self.cloud
            .runtime()
            .service(move |_| async move {
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let scope_id = format!("{SHARED_PREVIEW_SCOPE_PREFIX}{lease_id}");
                if let Some(existing) =
                    existing_shared_attachment_path(&this.paths, &scope_id, &attachment.id)
                        .await
                        .map_err(|error| failure(&error.to_string()))?
                {
                    return Ok(ResolvedSharedAttachment {
                        id: attachment.id,
                        filename: attachment.filename,
                        content_type: attachment.content_type,
                        size_bytes: attachment.size_bytes,
                        sha256: attachment.sha256,
                        path: PathBuf::from(existing),
                    });
                }

                let client = build_http_client()?;
                let url = this
                    .cloud
                    .api_url()
                    .join(&format!(
                        "/shared-notes/handoffs/attachments/{}/download",
                        attachment.id
                    ))
                    .map_err(|_| failure("Invalid preview attachment URL"))?;
                let grant: SharedAttachmentDownloadGrant = send_json_request(
                    &client,
                    Method::POST,
                    url,
                    None,
                    Some(&json!({ "leaseId": lease_id })),
                    REQUEST_TIMEOUT,
                    &cancel,
                )
                .await
                .map_err(map_shared_job_error)?;
                validate_download_grant(
                    &grant,
                    &attachment.id,
                    &attachment.filename,
                    &attachment.content_type,
                    attachment.size_bytes,
                    &attachment.sha256,
                )
                .map_err(map_shared_job_error)?;

                let (operation, _cancel_bridge) = start_controlled_operation(
                    this.cloud.download_control(),
                    Some(&scope_id),
                    &cancel,
                )
                .map_err(|error| failure(&error.to_string()))?;
                let supabase_url = this.cloud.supabase_url();
                let cached = download_shared_attachment(
                    &this.paths,
                    Some(supabase_url.as_str()),
                    &operation,
                    &scope_id,
                    &grant.id,
                    &grant.signed_url,
                    &grant.sha256,
                    grant.size_bytes,
                )
                .await
                .map_err(|error| match error {
                    CoreError::Cancelled => ServiceError::Cancelled,
                    other => failure(&other.to_string()),
                })?;
                Ok(ResolvedSharedAttachment {
                    id: attachment.id,
                    filename: attachment.filename,
                    content_type: attachment.content_type,
                    size_bytes: cached.size_bytes,
                    sha256: cached.sha256,
                    path: PathBuf::from(cached.local_path),
                })
            })?
            .receive()
            .await
    }

    pub async fn clear_preview(&self, lease_id: &str) -> Result<u64> {
        let this = self.clone();
        let lease_id = lease_id.to_owned();
        self.cloud
            .runtime()
            .service(move |_| async move {
                clear_preview_scope(this.cloud.download_control(), &this.paths, &lease_id)
                    .await
                    .map_err(|error| failure(&error.to_string()))
            })?
            .receive()
            .await
    }

    /// Schedules asynchronous cleanup of one handoff preview scope without blocking `Drop`.
    pub fn clear_preview_detached(&self, lease_id: String) {
        let this = self.clone();
        let _ = self.cloud.runtime().service(move |_| async move {
            let _ =
                clear_preview_scope(this.cloud.download_control(), &this.paths, &lease_id).await;
            Ok(())
        });
    }
}

/// Loads local session attachments for owner share controls and publishing.
pub async fn load_session_share_attachments(
    pool: &SqlitePool,
    session_id: &str,
) -> std::result::Result<Vec<SessionShareAttachment>, sqlx::Error> {
    let rows = load_session_attachment_rows(pool, session_id).await?;
    Ok(rows
        .into_iter()
        .map(LocalSessionAttachmentRow::into_share_attachment)
        .collect())
}

fn published_audio_setting_key(account_id: &str, session_id: &str) -> String {
    format!("gpui.share.audio.{account_id}.{session_id}")
}

/// Resolves the published attachment ID known to belong to this session's `session_audio`
/// recording, surviving local deletion via either the persisted recording publication marker or a
/// tombstoned `session_audio` row. Never falls back to matching arbitrary `audio/*` attachments.
pub async fn load_published_session_audio_id(
    pool: &SqlitePool,
    account_id: Option<&str>,
    session_id: &str,
    local_attachments: &[SessionShareAttachment],
    shared_attachments: &[SharedNoteAttachment],
) -> std::result::Result<Option<String>, sqlx::Error> {
    let local_to_shared = match_shared_attachments_to_local(local_attachments, shared_attachments);
    if let Some(audio) = local_attachments
        .iter()
        .find(|attachment| attachment.source_type == "session_audio")
        && let Some(shared_id) = local_to_shared.get(&audio.id)
    {
        return Ok(Some(shared_id.clone()));
    }

    let mapped_shared_ids: std::collections::HashSet<&str> =
        local_to_shared.values().map(String::as_str).collect();

    if let Some(account_id) = account_id
        && let Some(raw) =
            sqlx::query_scalar::<_, String>("SELECT value_json FROM app_settings WHERE id = ?")
                .bind(published_audio_setting_key(account_id, session_id))
                .fetch_optional(pool)
                .await?
        && let Ok(stored_id) = serde_json::from_str::<String>(&raw)
        && !mapped_shared_ids.contains(stored_id.as_str())
        && shared_attachments.iter().any(|att| att.id == stored_id)
    {
        return Ok(Some(stored_id));
    }

    let tombstoned_audio_rows = sqlx::query_as::<_, LocalSessionAttachmentRow>(
        "SELECT
           attachment.id,
           attachment.session_id,
           attachment.workspace_id,
           attachment.filename,
           attachment.relative_path,
           attachment.content_type,
           attachment.size_bytes,
           attachment.sha256,
           attachment.source_type,
           attachment.source_id,
           attachment.cloud_sync_enabled,
           attachment.cloud_object_key,
           'absent' AS local_availability
         FROM session_attachments AS attachment
         WHERE attachment.session_id = ?
           AND attachment.source_type = 'session_audio'
           AND attachment.deleted_at IS NOT NULL
         ORDER BY attachment.updated_at DESC, attachment.id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;

    let tombstoned_audio: Vec<SessionShareAttachment> = tombstoned_audio_rows
        .into_iter()
        .map(LocalSessionAttachmentRow::into_share_attachment)
        .collect();
    for shared in shared_attachments {
        if !mapped_shared_ids.contains(shared.id.as_str())
            && tombstoned_audio
                .iter()
                .any(|tombstone| attachment_metadata_matches(tombstone, shared))
        {
            return Ok(Some(shared.id.clone()));
        }
    }

    Ok(None)
}

async fn sync_published_session_audio_id(
    pool: &SqlitePool,
    account_id: &str,
    session_id: &str,
    local_attachments: &[SessionShareAttachment],
    published_attachments: &[SharedNoteAttachment],
) -> std::result::Result<(), sqlx::Error> {
    let key = published_audio_setting_key(account_id, session_id);
    let local_to_shared =
        match_shared_attachments_to_local(local_attachments, published_attachments);
    if let Some(audio) = local_attachments
        .iter()
        .find(|attachment| attachment.source_type == "session_audio")
        && let Some(shared_id) = local_to_shared.get(&audio.id)
    {
        sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES (?, ?)
             ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
        )
        .bind(&key)
        .bind(json!(shared_id).to_string())
        .execute(pool)
        .await?;
        return Ok(());
    }

    if let Some(raw) =
        sqlx::query_scalar::<_, String>("SELECT value_json FROM app_settings WHERE id = ?")
            .bind(&key)
            .fetch_optional(pool)
            .await?
    {
        let still_published = serde_json::from_str::<String>(&raw)
            .ok()
            .is_some_and(|stored_id| published_attachments.iter().any(|att| att.id == stored_id));
        if !still_published {
            sqlx::query("DELETE FROM app_settings WHERE id = ?")
                .bind(&key)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

async fn load_session_attachment_rows(
    pool: &SqlitePool,
    session_id: &str,
) -> std::result::Result<Vec<LocalSessionAttachmentRow>, sqlx::Error> {
    sqlx::query_as::<_, LocalSessionAttachmentRow>(
        "SELECT
           attachment.id,
           attachment.session_id,
           attachment.workspace_id,
           attachment.filename,
           attachment.relative_path,
           attachment.content_type,
           attachment.size_bytes,
           attachment.sha256,
           attachment.source_type,
           attachment.source_id,
           attachment.cloud_sync_enabled,
           attachment.cloud_object_key,
           COALESCE(local.availability, 'absent') AS local_availability
         FROM session_attachments AS attachment
         LEFT JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
         WHERE attachment.session_id = ?
           AND attachment.deleted_at IS NULL
         ORDER BY attachment.source_type = 'session_audio' DESC,
           attachment.filename COLLATE NOCASE,
           attachment.id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
}

/// Uploads one local attachment for a share via `prepare_shared_upload` -> reserve -> upload-grant ->
/// signed TUS -> validate -> 11-minute finalize -> validate -> cleanup.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_session_share_attachment(
    pool: &SqlitePool,
    vault: &Path,
    paths: &TransferPaths,
    api_base: &reqwest::Url,
    supabase_url: &str,
    access_token: &str,
    share_id: &str,
    attachment: &SessionShareAttachment,
    tus_config: &TusUploadConfig,
    cancel: &CancellationToken,
) -> Result<SharedNoteAttachment> {
    if !is_attachment_shareable(attachment) {
        return Err(failure("This attachment is not available on this device."));
    }
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let content_type = normalize_shared_content_type(&attachment.content_type);
    let (attachment_ref, version_ref) = derive_shared_attachment_refs(share_id, attachment);
    let client = build_http_client()?;

    let reserve_url = api_base
        .join(&format!("/sync/shares/{share_id}/attachments/reserve"))
        .map_err(|_| failure("Invalid shared attachment reserve URL"))?;
    let reserved: ReservedSharedAttachment = send_json_request(
        &client,
        Method::POST,
        reserve_url,
        Some(access_token),
        Some(&json!({
            "attachmentRef": attachment_ref,
            "versionRef": version_ref,
            "filename": attachment.filename,
            "contentType": content_type,
            "sizeBytes": attachment.size_bytes,
        })),
        REQUEST_TIMEOUT,
        cancel,
    )
    .await
    .map_err(map_shared_job_error)?;
    validate_reserved_shared_response(&reserved, attachment, &content_type)?;

    if reserved.object_state == "ready" {
        if reserved.sha256.as_deref() != Some(attachment.sha256.as_str()) {
            return Err(failure(
                "The shared attachment version conflicts with the local file.",
            ));
        }
        return Ok(SharedNoteAttachment {
            id: reserved.attachment_id,
            filename: attachment.filename.clone(),
            content_type,
            size_bytes: attachment.size_bytes,
            sha256: attachment.sha256.clone(),
        });
    }

    let local_row = load_and_verify_shared_upload_row(pool, attachment).await?;
    let source_path = resolve_local_attachment_path(vault, &local_row.local_attachment(), true)
        .map_err(|error| failure(&error.to_string()))?;

    let cache_root = paths.shared_upload_cache_root();
    create_shared_upload_cache_root(&cache_root)
        .await
        .map_err(|error| failure(&error.to_string()))?;
    let cache_id = Uuid::new_v4().to_string();
    let cache_path = shared_upload_cache_path(&cache_root, &cache_id)
        .map_err(|error| failure(&error.to_string()))?;

    let snapshot_source = source_path.clone();
    let snapshot_cache = cache_path.clone();
    let expected_size = attachment.size_bytes;
    let expected_sha = attachment.sha256.clone();
    let snapshot_cancel = cancel.clone();
    let guard = tokio::task::spawn_blocking(move || {
        snapshot_verified_file(
            &snapshot_source,
            &snapshot_cache,
            expected_size,
            &expected_sha,
            &snapshot_cancel,
        )
    })
    .await
    .map_err(|_| failure("Shared upload snapshot failed"))?
    .map_err(|error| match error {
        CoreError::Cancelled => ServiceError::Cancelled,
        other => failure(&other.to_string()),
    })?;

    let upload_result: Result<SharedNoteAttachment> = async {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let grant_url = api_base
            .join(&format!("/sync/shares/{share_id}/attachments/upload-grant"))
            .map_err(|_| failure("Invalid shared attachment grant URL"))?;
        let grant: SharedAttachmentUploadGrant = send_json_request(
            &client,
            Method::POST,
            grant_url,
            Some(access_token),
            Some(&json!({
                "objectKey": reserved.object_key,
                "sha256": attachment.sha256,
            })),
            REQUEST_TIMEOUT,
            cancel,
        )
        .await
        .map_err(map_shared_job_error)?;
        if grant.attachment_id != reserved.attachment_id
            || grant.object_key != reserved.object_key
            || grant.filename != attachment.filename
            || grant.content_type != content_type
            || grant.size_bytes != attachment.size_bytes
            || grant.sha256 != attachment.sha256
        {
            return Err(failure("The shared attachment upload grant was invalid."));
        }

        if let Some(upload_token) = grant
            .upload_token
            .as_deref()
            .filter(|token| !token.is_empty())
        {
            let request = SharedAttachmentUpload {
                object_key: &grant.object_key,
                signed_upload_token: upload_token,
                content_type: &content_type,
                sha256: &attachment.sha256,
                size_bytes: attachment.size_bytes,
                supabase_url,
            };
            let read_path = cache_path.clone();
            let size_bytes = attachment.size_bytes;
            upload_shared_attachment_with_config(
                &request,
                tus_config,
                cancel,
                None,
                move |start, end| read_range(read_path.clone(), start, end, size_bytes),
            )
            .await
            .map_err(|error| match error {
                CoreError::Cancelled => ServiceError::Cancelled,
                other => failure(&other.to_string()),
            })?;
        }

        if !validate_shared_upload(pool, vault, &cache_path, attachment, cancel).await? {
            return Err(failure("The local attachment changed during upload."));
        }

        let finalize_url = api_base
            .join(&format!("/sync/shares/{share_id}/attachments/finalize"))
            .map_err(|_| failure("Invalid shared attachment finalize URL"))?;
        let finalized: FinalizedSharedAttachment = send_json_request(
            &client,
            Method::POST,
            finalize_url,
            Some(access_token),
            Some(&json!({ "objectKey": grant.object_key })),
            FINALIZE_TIMEOUT,
            cancel,
        )
        .await
        .map_err(map_shared_job_error)?;
        if finalized.attachment_id != reserved.attachment_id
            || finalized.object_key != reserved.object_key
            || finalized.object_state != "ready"
        {
            return Err(failure("The shared attachment could not be finalized."));
        }

        if !validate_shared_upload(pool, vault, &cache_path, attachment, cancel).await? {
            return Err(failure("The local attachment changed before publication."));
        }

        Ok(SharedNoteAttachment {
            id: reserved.attachment_id,
            filename: attachment.filename.clone(),
            content_type,
            size_bytes: attachment.size_bytes,
            sha256: attachment.sha256.clone(),
        })
    }
    .await;

    guard.disarm();
    let cleanup_path = cache_path.clone();
    let cleanup = tokio::task::spawn_blocking(move || cleanup_shared_upload_path(&cleanup_path))
        .await
        .map_err(|_| failure("Shared upload cleanup failed"));
    match (upload_result, cleanup) {
        (Ok(shared), Ok(Ok(_))) => Ok(shared),
        (Ok(_), _) => Err(failure("Shared upload snapshot could not be cleaned up.")),
        (Err(error), _) => Err(error),
    }
}

async fn load_and_verify_shared_upload_row(
    pool: &SqlitePool,
    expected: &SessionShareAttachment,
) -> Result<LocalSessionAttachmentRow> {
    let row = sqlx::query_as::<_, LocalSessionAttachmentRow>(
        "SELECT
           attachment.id,
           attachment.session_id,
           attachment.workspace_id,
           attachment.filename,
           attachment.relative_path,
           attachment.content_type,
           attachment.size_bytes,
           attachment.sha256,
           attachment.source_type,
           attachment.source_id,
           attachment.cloud_sync_enabled,
           attachment.cloud_object_key,
           COALESCE(local.availability, 'absent') AS local_availability
         FROM session_attachments AS attachment
         JOIN attachment_local_state AS local
           ON local.attachment_id = attachment.id
          AND local.availability = 'present'
         WHERE attachment.id = ?
           AND attachment.deleted_at IS NULL
         LIMIT 1",
    )
    .bind(&expected.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| failure("Cannot read local attachment metadata"))?
    .ok_or_else(|| failure("This attachment is not available on this device."))?;
    let requires_backup = row.source_type != "session_audio";
    if row.sha256 != expected.sha256
        || u64::try_from(row.size_bytes).ok() != Some(expected.size_bytes)
        || row.filename != expected.filename
        || row.content_type != expected.content_type
        || row.cloud_object_key != expected.cloud_object_key
        || (requires_backup && (row.cloud_sync_enabled != 1 || row.cloud_object_key.is_empty()))
    {
        return Err(failure("The local attachment changed before upload."));
    }
    Ok(row)
}

async fn validate_shared_upload(
    pool: &SqlitePool,
    vault: &Path,
    cache_path: &Path,
    expected: &SessionShareAttachment,
    cancel: &CancellationToken,
) -> Result<bool> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let Ok(row) = load_and_verify_shared_upload_row(pool, expected).await else {
        return Ok(false);
    };
    let Ok(source_path) = resolve_local_attachment_path(vault, &row.local_attachment(), true)
    else {
        return Ok(false);
    };
    let cache_ok = file_matches_cancellable_async(
        cache_path.to_path_buf(),
        expected.size_bytes,
        expected.sha256.clone(),
        cancel.clone(),
    )
    .await
    .map_err(|error| match error {
        CoreError::Cancelled => ServiceError::Cancelled,
        other => failure(&other.to_string()),
    })?;
    if !cache_ok {
        return Ok(false);
    }
    let source_ok = file_matches_cancellable_async(
        source_path,
        expected.size_bytes,
        expected.sha256.clone(),
        cancel.clone(),
    )
    .await
    .map_err(|error| match error {
        CoreError::Cancelled => ServiceError::Cancelled,
        other => failure(&other.to_string()),
    })?;
    Ok(source_ok)
}

fn validate_reserved_shared_response(
    reserved: &ReservedSharedAttachment,
    attachment: &SessionShareAttachment,
    content_type: &str,
) -> Result<()> {
    if reserved.attachment_id.is_empty()
        || reserved.object_key.is_empty()
        || reserved.filename != attachment.filename
        || reserved.content_type != content_type
        || reserved.size_bytes != attachment.size_bytes
    {
        return Err(failure("The shared attachment response was invalid."));
    }
    Ok(())
}

impl CloudServices {
    /// Toggles inclusion of a local session attachment (such as meeting audio) in the note's
    /// published share, uploading the attachment first when enabling and republishing the snapshot
    /// with rewritten `sharedAttachmentId` document references.
    pub async fn toggle_shared_attachment(
        &self,
        scope: Scope,
        attachment_id: String,
        included: bool,
        cancel: CancellationToken,
    ) -> Result<Vec<SharedNoteAttachment>> {
        let paths = default_transfer_paths(&self.core.vault);
        self.toggle_shared_attachment_with_paths(
            scope,
            attachment_id,
            included,
            paths,
            TusUploadConfig::default(),
            cancel,
        )
        .await
    }

    pub async fn toggle_shared_attachment_with_paths(
        &self,
        scope: Scope,
        attachment_id: String,
        included: bool,
        paths: TransferPaths,
        tus_config: TusUploadConfig,
        cancel: CancellationToken,
    ) -> Result<Vec<SharedNoteAttachment>> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let this = self.clone();
        this.runtime
            .clone()
            .service(move |services| async move {
                let (cancel, _shutdown_bridge) =
                    link_cancel_tokens(&services.shutdown_requested, &cancel);
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                if this.core.mutations.try_lock().is_err() {
                    return Err(ServiceError::Busy);
                }
                let mut flush = if let Some(session) = &scope.session_id {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
                        flush = EditorFlush::run(this.core.host.as_ref(), session) => flush,
                    }
                } else {
                    EditorFlush::ok()
                };
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let _guard = this
                    .core
                    .mutations
                    .try_lock()
                    .map_err(|_| ServiceError::Busy)?;
                let lease = this.core.lease(&scope).await?;
                this.core
                    .toggle_shared_attachment(
                        &services,
                        &lease,
                        &scope,
                        &attachment_id,
                        included,
                        &paths,
                        &tus_config,
                        &cancel,
                        &mut flush,
                    )
                    .await
            })?
            .receive()
            .await
    }
}

pub(super) async fn rewrite_body_for_published_attachments(
    pool: &SqlitePool,
    session_id: &str,
    body: &Value,
    attachments: &[Value],
) -> Result<Value> {
    let Ok(current_shared) = parse_attachments(&Value::Array(attachments.to_vec())) else {
        return Ok(body.clone());
    };
    let local_attachments = load_session_share_attachments(pool, session_id)
        .await
        .map_err(|_| failure("Cannot load session attachments"))?;
    let local_to_shared = match_shared_attachments_to_local(&local_attachments, &current_shared);
    Ok(add_shared_attachment_ids(
        body,
        &local_attachments,
        &local_to_shared,
    ))
}

pub(super) async fn restore_body_for_local_attachments(
    pool: &SqlitePool,
    session_id: &str,
    remote_body: &Value,
    local_body: &Value,
    attachments: &[Value],
) -> Result<std::result::Result<Value, String>> {
    let Ok(current_shared) = parse_attachments(&Value::Array(attachments.to_vec())) else {
        return Ok(Err("Shared attachment manifest is malformed".to_owned()));
    };
    let local_attachments = load_session_share_attachments(pool, session_id)
        .await
        .map_err(|_| failure("Cannot load session attachments"))?;
    let local_to_shared = match_shared_attachments_to_local(&local_attachments, &current_shared);
    Ok(restore_local_attachment_ids(
        remote_body,
        local_body,
        &local_attachments,
        &local_to_shared,
    ))
}

pub(super) async fn published_source_fingerprint(
    pool: &SqlitePool,
    session_id: &str,
    pending: Option<&Value>,
    pending_local_baseline: Option<&LocalSourceBaseline>,
    published_attachments: &[Value],
) -> Result<Option<String>> {
    if let Some(baseline) = pending_local_baseline {
        let published_ids = published_attachments
            .iter()
            .map(|attachment| text(attachment, "id").and_then(uuid).map(str::to_owned))
            .collect::<Result<Vec<_>>>()?;
        let body = rewrite_body_for_published_attachments(
            pool,
            session_id,
            &baseline.body,
            published_attachments,
        )
        .await?;
        return Ok(Some(fingerprint(&json!({
            "title": baseline.title,
            "body": body,
            "attachmentIds": published_ids,
            "participants": baseline.participants,
            "meetingAt": baseline.meeting_at,
        }))));
    }
    Ok(pending.map(fingerprint))
}

pub(super) async fn sync_audio_marker_best_effort(
    pool: &SqlitePool,
    account_id: &str,
    session_id: &str,
    published_attachments: &[Value],
) {
    let Ok(published) = parse_attachments(&Value::Array(published_attachments.to_vec())) else {
        return;
    };
    let Ok(local_attachments) = load_session_share_attachments(pool, session_id).await else {
        return;
    };
    if let Err(error) = sync_published_session_audio_id(
        pool,
        account_id,
        session_id,
        &local_attachments,
        &published,
    )
    .await
    {
        tracing::warn!(%error, "failed to sync published session audio marker");
    }
}

impl super::Core {
    async fn send_pending_shared_snapshot(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        publication: &mut Publication,
    ) -> Result<Vec<SharedNoteAttachment>> {
        let url = self
            .auth
            .transport
            .config
            .api
            .join(&format!("/sync/shares/{}/snapshot", publication.share_id))
            .map_err(|_| failure("Invalid share route"))?;
        let response = self
            .auth
            .transport
            .send(
                Method::PUT,
                url,
                Some(lease.access_token()?),
                publication.pending.as_ref(),
                &[],
            )
            .await?;
        lease.check()?;
        if response.status == StatusCode::CONFLICT {
            if response.body["code"] != "snapshot_conflict" {
                return Err(failure("Share conflict response is malformed"));
            }
            validate_published_snapshot(&response.body["snapshot"], &publication.share_id)?;
            publication.conflict = Some(response.body["snapshot"].clone());
            self.save_share_state(services, lease, session, publication)
                .await?;
            return Err(ServiceError::Conflict);
        }
        let snapshot = Transport::checked(response)?;
        validate_published_snapshot(&snapshot, &publication.share_id)?;
        let published_attachments = parse_attachments(&snapshot["attachments"])?;

        let mut next_publication = publication.clone();
        let pending = next_publication.pending.take();
        let pending_local_baseline = next_publication.pending_local_baseline.take();
        let pending_summary_id = next_publication.pending_summary_id.take();
        next_publication.conflict = None;
        next_publication.revision = snapshot["contentRevision"]
            .as_u64()
            .ok_or_else(|| failure("Invalid published revision"))?;
        next_publication.attachments = snapshot["attachments"]
            .as_array()
            .cloned()
            .ok_or_else(|| failure("Invalid attachment list"))?;
        if let Some(summary_id) = pending_summary_id {
            next_publication.summary_id = Some(summary_id);
        }
        next_publication.source = published_source_fingerprint(
            services.db.pool(),
            session.0.as_ref(),
            pending.as_ref(),
            pending_local_baseline.as_ref(),
            &next_publication.attachments,
        )
        .await?;
        next_publication.kept_web_snapshot = if pending_local_baseline.is_some() {
            Some(KeptWebSnapshot {
                revision: next_publication.revision,
                title: snapshot["title"].as_str().unwrap_or_default().to_owned(),
                body: snapshot["body"].clone(),
            })
        } else {
            None
        };
        let baseline_hash = match pending_local_baseline.as_ref() {
            Some(baseline) => {
                self.projected_local_hash(
                    services,
                    session,
                    &baseline.title,
                    &baseline.body,
                    &next_publication.attachments,
                )
                .await?
            }
            None => {
                let (baseline_title, baseline_body) = match pending.as_ref() {
                    Some(pending) => (
                        pending["title"].as_str().unwrap_or_default(),
                        &pending["body"],
                    ),
                    None => (
                        snapshot["title"].as_str().unwrap_or_default(),
                        &snapshot["body"],
                    ),
                };
                self.projected_local_hash(
                    services,
                    session,
                    baseline_title,
                    baseline_body,
                    &next_publication.attachments,
                )
                .await?
            }
        };
        self.commit_publication_receipt(
            services,
            lease,
            session,
            &mut next_publication,
            &snapshot,
            &baseline_hash,
            false,
        )
        .await?;
        *publication = next_publication;

        Ok(published_attachments)
    }

    async fn fetch_accepted_remote_snapshot(
        &self,
        services: &Services,
        lease: &AuthLease,
        session: &SessionId,
        publication: &mut Publication,
    ) -> Result<(String, Value)> {
        let share_id = publication.share_id.clone();
        let expected_revision = publication.revision;
        let response = self
            .rpc(
                lease,
                "read_my_session_share_snapshot_v2",
                json!({ "p_share_id": share_id }),
            )
            .await
            .map_err(|_| {
                failure("Cannot verify the published shared snapshot. Retry once reconnected.")
            })?;
        let Some([row]) = response.as_array().map(Vec::as_slice) else {
            return Err(failure(
                "Cannot verify the published shared snapshot. Retry once reconnected.",
            ));
        };
        let snapshot = super::shared_view::conflict_snapshot_from_row(row, &share_id)?;
        let remote_revision = snapshot["contentRevision"]
            .as_u64()
            .ok_or_else(|| failure("Invalid shared-note snapshot"))?;
        let has_web_edits = !row["web_edit_base_content_revision"].is_null();
        if has_web_edits || remote_revision > expected_revision {
            if let Ok(account_id) = account(lease)
                && let Err(error) =
                    super::shared_view::cache_snapshot(services.db.pool(), account_id, row).await
            {
                tracing::warn!(%error, share_id, "failed to cache conflicting shared snapshot during attachment toggle");
            }
            publication.conflict = Some(snapshot);
            self.save_share_state(services, lease, session, publication)
                .await?;
            return Err(ServiceError::Conflict);
        }
        if remote_revision != expected_revision {
            return Err(failure(
                "The shared note changed before updating attachments. Refresh and try again.",
            ));
        }
        if let Ok(account_id) = account(lease)
            && let Err(error) =
                super::shared_view::cache_snapshot(services.db.pool(), account_id, row).await
        {
            tracing::warn!(%error, share_id, "failed to repopulate shared cache during attachment toggle");
        }
        Ok((
            snapshot["title"].as_str().unwrap_or_default().to_owned(),
            snapshot["body"].clone(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn toggle_shared_attachment(
        &self,
        services: &Services,
        lease: &AuthLease,
        scope: &Scope,
        attachment_id: &str,
        included: bool,
        paths: &TransferPaths,
        tus_config: &TusUploadConfig,
        cancel: &CancellationToken,
        flush: &mut EditorFlush,
    ) -> Result<Vec<SharedNoteAttachment>> {
        let session = scope
            .session_id
            .as_ref()
            .ok_or_else(|| failure("Open a meeting to share"))?;
        let pool = services.db.pool();
        let viewer = account(lease)?.to_owned();

        let (mut publication, _share_guard) = match self
            .share_state(services, lease, session)
            .await?
        {
            Some(existing) => {
                let guard = self
                    .share_reconciliation
                    .lock(&viewer, &existing.share_id)
                    .await;
                let fresh = self
                    .share_state(services, lease, session)
                    .await?
                    .unwrap_or(existing);
                (fresh, guard)
            }
            None => {
                let source = self.share_source(services, lease, scope, flush).await?;
                let created = self
                    .rpc(
                        lease,
                        "create_session_share",
                        json!({"p_workspace_id": source.workspace, "p_session_id": session.0.as_ref()}),
                    )
                    .await?;
                let share_id = uuid(text(first(&created)?, "share_id")?)?.to_owned();
                let guard = self.share_reconciliation.lock(&viewer, &share_id).await;
                let state = match self.share_state(services, lease, session).await? {
                    Some(existing) => existing,
                    None => {
                        let mut state = Publication {
                            share_id,
                            workspace_id: source.workspace,
                            revision: 0,
                            pending: None,
                            pending_local_baseline: None,
                            conflict: None,
                            attachments: Vec::new(),
                            source: None,
                            summary_id: None,
                            pending_summary_id: None,
                            kept_web_snapshot: None,
                            journal_version: 0,
                        };
                        self.save_share_state(services, lease, session, &mut state)
                            .await?;
                        state
                    }
                };
                (state, guard)
            }
        };

        if publication.conflict.is_some() {
            return Err(failure(
                "The web copy changed. Resolve the conflict before updating shared attachments.",
            ));
        }

        // Replay any unacknowledged pending mutation unchanged before deciding whether the
        // requested attachment inclusion still requires a new mutation.
        if publication.pending.is_some() {
            self.send_pending_shared_snapshot(services, lease, session, &mut publication)
                .await?;
        }

        let source = self
            .share_source_for_summary(
                services,
                lease,
                scope,
                publication.summary_id.as_deref(),
                flush,
            )
            .await?;
        let local_attachments = load_session_share_attachments(pool, session.0.as_ref())
            .await
            .map_err(|_| failure("Cannot load session attachments"))?;
        let mut current_shared = parse_attachments(&Value::Array(publication.attachments.clone()))?;
        let mut local_to_shared =
            match_shared_attachments_to_local(&local_attachments, &current_shared);
        let prev_attachment_ids: Vec<String> =
            current_shared.iter().map(|att| att.id.clone()).collect();
        let prev_rewritten_body =
            add_shared_attachment_ids(&source.body, &local_attachments, &local_to_shared);
        let local_unchanged = publication.revision > 0
            && (publication.source.as_deref()
                == Some(
                    source_fingerprint(&source, &prev_rewritten_body, &prev_attachment_ids)
                        .as_str(),
                )
                || publication.source.as_deref()
                    == Some(
                        source_fingerprint(&source, &source.body, &prev_attachment_ids).as_str(),
                    ));

        if included {
            let target = local_attachments
                .iter()
                .find(|att| att.id == attachment_id)
                .ok_or_else(|| failure("Attachment not found in this note."))?;
            if !local_to_shared.contains_key(&target.id) {
                let uploaded = prepare_session_share_attachment(
                    pool,
                    services.vault.as_ref(),
                    paths,
                    &self.auth.transport.config.api,
                    self.auth.transport.config.supabase.as_str(),
                    lease.access_token()?,
                    &publication.share_id,
                    target,
                    tus_config,
                    cancel,
                )
                .await?;
                local_to_shared.insert(target.id.clone(), uploaded.id.clone());
                current_shared.retain(|existing| existing.id != uploaded.id);
                current_shared.push(uploaded);
            }
        } else if let Some(removed_shared_id) = local_to_shared.remove(attachment_id) {
            current_shared.retain(|existing| existing.id != removed_shared_id);
        } else {
            // Allow unsharing a published attachment by its shared ID even after its local row
            // has been tombstoned or removed.
            current_shared.retain(|existing| existing.id != attachment_id);
            local_to_shared.retain(|_, shared_id| shared_id != attachment_id);
        }

        let attachment_ids: Vec<String> = current_shared.iter().map(|att| att.id.clone()).collect();
        if local_unchanged && attachment_ids == prev_attachment_ids {
            if let Ok(account_id) = account(lease)
                && let Err(error) = sync_published_session_audio_id(
                    pool,
                    account_id,
                    session.0.as_ref(),
                    &local_attachments,
                    &current_shared,
                )
                .await
            {
                tracing::warn!(%error, "failed to sync published session audio marker");
            }
            return Ok(current_shared);
        }

        let kept_web_snapshot = if local_unchanged {
            let (accepted_title, accepted_body) = if let Some(durable) = publication
                .kept_web_snapshot
                .as_ref()
                .filter(|kept| kept.revision == publication.revision)
            {
                validate_document(&durable.body)?;
                (durable.title.clone(), durable.body.clone())
            } else if let Some(cached) = load_accepted_cached_snapshot(
                pool,
                account(lease)?,
                &publication.share_id,
                publication.revision,
            )
            .await?
            {
                cached
            } else {
                // Recover and validate the accepted snapshot from the server when ephemeral cache
                // rows were evicted (for example after switching accounts) instead of falling back
                // to the rejected desktop draft.
                self.fetch_accepted_remote_snapshot(services, lease, session, &mut publication)
                    .await?
            };
            if accepted_title != source.title
                || (accepted_body != source.body && accepted_body != prev_rewritten_body)
            {
                Some((accepted_title, accepted_body))
            } else {
                None
            }
        } else {
            None
        };

        let (publish_title, publish_body, preserved_local_source) =
            if let Some((accepted_title, accepted_body)) = kept_web_snapshot {
                let included_ids: std::collections::HashSet<&str> =
                    attachment_ids.iter().map(String::as_str).collect();
                (
                    accepted_title,
                    strip_unshared_attachment_ids(&accepted_body, &included_ids),
                    Some(&source),
                )
            } else {
                let rewritten_body =
                    add_shared_attachment_ids(&source.body, &local_attachments, &local_to_shared);
                let draft_fields = json!({
                    "title": source.title,
                    "body": rewritten_body,
                    "attachmentIds": attachment_ids,
                    "participants": source.participants,
                    "meetingAt": source.meeting_at,
                });
                if publication.revision > 0
                    && publication.source.as_deref() == Some(fingerprint(&draft_fields).as_str())
                {
                    if let Ok(account_id) = account(lease)
                        && let Err(error) = sync_published_session_audio_id(
                            pool,
                            account_id,
                            session.0.as_ref(),
                            &local_attachments,
                            &current_shared,
                        )
                        .await
                    {
                        tracing::warn!(%error, "failed to sync published session audio marker");
                    }
                    return Ok(current_shared);
                }
                (source.title.clone(), rewritten_body, None)
            };

        let pending = json!({
            "baseRevision": publication.revision,
            "mutationId": Uuid::new_v4().to_string(),
            "title": publish_title,
            "body": publish_body,
            "attachmentIds": attachment_ids,
            "participants": source.participants,
            "meetingAt": source.meeting_at,
        });
        publication.pending = Some(pending);
        publication.pending_local_baseline = preserved_local_source.map(LocalSourceBaseline::from);
        publication.pending_summary_id = Some(source.summary_id.clone());
        self.save_share_state(services, lease, session, &mut publication)
            .await?;

        let published = self
            .send_pending_shared_snapshot(services, lease, session, &mut publication)
            .await?;
        if let Ok(account_id) = account(lease)
            && let Err(error) = sync_published_session_audio_id(
                pool,
                account_id,
                session.0.as_ref(),
                &local_attachments,
                &published,
            )
            .await
        {
            tracing::warn!(%error, "failed to sync published session audio marker");
        }
        Ok(published)
    }
}

fn source_fingerprint(source: &ShareSource, body: &Value, attachment_ids: &[String]) -> String {
    fingerprint(&json!({
        "title": source.title,
        "body": body,
        "attachmentIds": attachment_ids,
        "participants": source.participants,
        "meetingAt": source.meeting_at,
    }))
}

async fn load_accepted_cached_snapshot(
    pool: &SqlitePool,
    account_id: &str,
    share_id: &str,
    expected_revision: u64,
) -> Result<Option<(String, Value)>> {
    let Ok(expected_i64) = i64::try_from(expected_revision) else {
        return Ok(None);
    };
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT title, body_json
         FROM shared_session_cache
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND content_revision = ?
           AND web_edit_base_content_revision IS NULL
         LIMIT 1",
    )
    .bind(account_id)
    .bind(share_id)
    .bind(expected_i64)
    .fetch_optional(pool)
    .await
    .map_err(|_| failure("Cannot load cached shared snapshot"))?;
    let Some((title, body_json)) = row else {
        return Ok(None);
    };
    let body: Value = serde_json::from_str(&body_json)
        .map_err(|_| failure("Cached shared snapshot is malformed"))?;
    validate_document(&body)?;
    Ok(Some((title, body)))
}

fn strip_unshared_attachment_ids(
    value: &Value,
    included_shared_ids: &std::collections::HashSet<&str>,
) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| strip_unshared_attachment_ids(item, included_shared_ids))
                .collect(),
        ),
        Value::Object(node) => {
            let mut mapped = serde_json::Map::with_capacity(node.len());
            for (key, child) in node {
                if key == "attrs" {
                    mapped.insert(key.clone(), child.clone());
                } else {
                    mapped.insert(
                        key.clone(),
                        strip_unshared_attachment_ids(child, included_shared_ids),
                    );
                }
            }
            if matches!(
                node.get("type").and_then(Value::as_str),
                Some("image" | "fileAttachment")
            ) && let Some(shared_id) = node
                .get("attrs")
                .and_then(|attrs| attrs.get("sharedAttachmentId"))
                .and_then(Value::as_str)
                && !included_shared_ids.contains(shared_id)
            {
                mapped.insert("attrs".into(), json!({}));
            }
            Value::Object(mapped)
        }
        other => other.clone(),
    }
}

fn validate_published_snapshot(value: &Value, share: &str) -> Result<()> {
    if value["shareId"] != share
        || value["schemaVersion"] != 1
        || value["contentRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
        || value["accessVersion"]
            .as_u64()
            .is_none_or(|version| version == 0)
        || value["publishedAt"].as_str().is_none()
        || value["attachments"]
            .as_array()
            .is_none_or(|rows| rows.len() > 64)
        || value["webEditable"].as_bool().is_none()
    {
        return Err(failure("Invalid published snapshot"));
    }
    validate_document(&value["body"])
}

async fn recover_interrupted_shared_jobs(
    pool: &SqlitePool,
    viewer_user_id: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET availability = CASE
               WHEN availability = 'downloading' THEN 'pending'
               ELSE 'delete_pending'
             END,
             claim_token = '',
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND availability IN ('downloading', 'deleting')",
    )
    .bind(viewer_user_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn claim_next_shared_job(
    pool: &SqlitePool,
    viewer_user_id: &str,
) -> std::result::Result<Option<ClaimedSharedCacheJob>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row = sqlx::query_as::<_, SharedCacheJobRow>(
        "SELECT
           viewer_user_id,
           share_id,
           attachment_id,
           filename,
           content_type,
           size_bytes,
           sha256,
           cache_id,
           availability,
           access_version,
           attempt_count
         FROM shared_session_attachment_cache
         WHERE viewer_user_id = ?
           AND availability IN ('pending', 'delete_pending', 'failed')
           AND next_attempt_at <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         ORDER BY
           CASE WHEN availability = 'delete_pending' THEN 0 ELSE 1 END,
           next_attempt_at,
           updated_at,
           attachment_id
         LIMIT 1",
    )
    .bind(viewer_user_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    let deleting = row.availability == "delete_pending";
    let claimed_availability = if deleting { "deleting" } else { "downloading" };
    let claim_token = Uuid::new_v4().to_string();
    let updated = sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET availability = ?,
             claim_token = ?,
             attempt_count = attempt_count + 1,
             last_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = ?",
    )
    .bind(claimed_availability)
    .bind(&claim_token)
    .bind(&row.viewer_user_id)
    .bind(&row.share_id)
    .bind(&row.attachment_id)
    .bind(&row.availability)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if updated != 1 {
        return Ok(None);
    }
    Ok(Some(ClaimedSharedCacheJob {
        viewer_user_id: row.viewer_user_id,
        share_id: row.share_id,
        attachment_id: row.attachment_id,
        filename: row.filename,
        content_type: row.content_type,
        size_bytes: u64::try_from(row.size_bytes).unwrap_or(0),
        sha256: row.sha256,
        cache_id: row.cache_id,
        claim_token,
        deleting,
        access_version: row.access_version,
        attempt_count: row.attempt_count + 1,
    }))
}

async fn complete_shared_download(
    pool: &SqlitePool,
    job: &ClaimedSharedCacheJob,
    cache_id: &str,
) -> std::result::Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET cache_id = ?,
             availability = 'present',
             cache_generation = cache_generation + 1,
             attempt_count = 0,
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             claim_token = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = 'downloading'
           AND sha256 = ?
           AND size_bytes = ?
           AND access_version = ?
           AND claim_token = ?",
    )
    .bind(cache_id)
    .bind(&job.viewer_user_id)
    .bind(&job.share_id)
    .bind(&job.attachment_id)
    .bind(&job.sha256)
    .bind(job.size_bytes as i64)
    .bind(job.access_version)
    .bind(&job.claim_token)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

async fn complete_shared_delete(
    pool: &SqlitePool,
    job: &ClaimedSharedCacheJob,
) -> std::result::Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let deleted = sqlx::query(
        "DELETE FROM shared_session_attachment_cache
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = 'deleting'
           AND claim_token = ?",
    )
    .bind(&job.viewer_user_id)
    .bind(&job.share_id)
    .bind(&job.attachment_id)
    .bind(&job.claim_token)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let invalidated = sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET cache_id = '',
             availability = 'pending',
             cache_generation = cache_generation + 1,
             claim_token = '',
             attempt_count = 0,
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = 'present'
           AND cache_id = ?",
    )
    .bind(&job.viewer_user_id)
    .bind(&job.share_id)
    .bind(&job.attachment_id)
    .bind(&job.cache_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(deleted == 1 || invalidated == 1)
}

async fn mark_shared_job_delete_pending(
    pool: &SqlitePool,
    job: &ClaimedSharedCacheJob,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET availability = 'delete_pending',
             claim_token = '',
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = 'downloading'
           AND claim_token = ?",
    )
    .bind(&job.viewer_user_id)
    .bind(&job.share_id)
    .bind(&job.attachment_id)
    .bind(&job.claim_token)
    .execute(pool)
    .await?;
    Ok(())
}

async fn retry_shared_job(
    pool: &SqlitePool,
    job: &ClaimedSharedCacheJob,
    message: &str,
    next_attempt_at: &str,
) -> std::result::Result<(), sqlx::Error> {
    let next_availability = if job.deleting {
        "delete_pending"
    } else {
        "failed"
    };
    let expected_availability = if job.deleting {
        "deleting"
    } else {
        "downloading"
    };
    let bounded: String = message.chars().take(2048).collect();
    sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET availability = ?,
             claim_token = '',
             next_attempt_at = ?,
             last_error = ?,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = ?
           AND claim_token = ?",
    )
    .bind(next_availability)
    .bind(next_attempt_at)
    .bind(&bounded)
    .bind(&job.viewer_user_id)
    .bind(&job.share_id)
    .bind(&job.attachment_id)
    .bind(expected_availability)
    .bind(&job.claim_token)
    .execute(pool)
    .await?;
    Ok(())
}

async fn mark_shared_attachment_missing(
    pool: &SqlitePool,
    viewer_user_id: &str,
    share_id: &str,
    attachment_id: &str,
    sha256: &str,
    access_version: i64,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shared_session_attachment_cache
         SET cache_id = '',
             availability = 'pending',
             attempt_count = 0,
             next_attempt_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             last_error = '',
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE viewer_user_id = ?
           AND share_id = ?
           AND attachment_id = ?
           AND availability = 'present'
           AND sha256 = ?
           AND access_version = ?",
    )
    .bind(viewer_user_id)
    .bind(share_id)
    .bind(attachment_id)
    .bind(sha256)
    .bind(access_version)
    .execute(pool)
    .await?;
    Ok(())
}

fn validate_download_grant(
    grant: &SharedAttachmentDownloadGrant,
    expected_id: &str,
    expected_filename: &str,
    expected_content_type: &str,
    expected_size_bytes: u64,
    expected_sha256: &str,
) -> std::result::Result<(), SharedJobError> {
    if grant.id != expected_id
        || grant.filename != expected_filename
        || grant.content_type != expected_content_type
        || grant.size_bytes != expected_size_bytes
        || grant.sha256 != expected_sha256
        || grant.signed_url.is_empty()
        || chrono::DateTime::parse_from_rfc3339(&grant.expires_at).is_err()
    {
        return Err(SharedJobError::Permanent(
            "The download grant did not match the shared attachment manifest.".into(),
        ));
    }
    Ok(())
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| failure("Cannot build shared attachment HTTP client"))
}

async fn send_json_request<B: Serialize, T: DeserializeOwned>(
    client: &reqwest::Client,
    method: Method,
    url: reqwest::Url,
    access_token: Option<&str>,
    body: Option<&B>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::result::Result<T, SharedJobError> {
    let mut request = client
        .request(method, url)
        .timeout(timeout)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(token) = access_token {
        request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(body) = body {
        let encoded = serde_json::to_vec(body)
            .map_err(|_| SharedJobError::Permanent("Invalid request payload".into()))?;
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(encoded);
    }

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(SharedJobError::Core(CoreError::Cancelled)),
        result = request.send() => result.map_err(|error| SharedJobError::Transient(error.to_string()))?,
    };
    let status = response.status();
    let bytes = read_bounded_bytes(response, cancel).await?;
    if !status.is_success() {
        return Err(SharedJobError::Gateway {
            status: status.as_u16(),
            message: format!("Shared attachment request failed ({}).", status.as_u16()),
        });
    }
    if bytes.is_empty() {
        return Err(SharedJobError::Gateway {
            status: 502,
            message: "Shared attachment response was empty.".into(),
        });
    }
    serde_json::from_slice(&bytes).map_err(|_| SharedJobError::Gateway {
        status: 502,
        message: "Shared attachment response was malformed.".into(),
    })
}

async fn read_bounded_bytes(
    response: reqwest::Response,
    cancel: &CancellationToken,
) -> std::result::Result<Vec<u8>, SharedJobError> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(SharedJobError::Gateway {
            status: 502,
            message: "Shared attachment response was too large.".into(),
        });
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(next) = tokio::select! {
        _ = cancel.cancelled() => return Err(SharedJobError::Core(CoreError::Cancelled)),
        next = stream.next() => next,
    } {
        let chunk = next.map_err(|error| SharedJobError::Transient(error.to_string()))?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(SharedJobError::Gateway {
                status: 502,
                message: "Shared attachment response was too large.".into(),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn shared_retry_at_iso8601(attempt_count: i64, error: &SharedJobError, aborted: bool) -> String {
    let base_ms: u64 = if aborted
        || matches!(error, SharedJobError::Gateway { status: 401, .. })
        || matches!(error, SharedJobError::Core(CoreError::Cancelled))
    {
        30_000
    } else if is_permanent_shared_failure(error) {
        MAX_RETRY_DELAY_MS
    } else {
        5_000
    };
    let shift = u32::try_from((attempt_count - 1).clamp(0, 8)).unwrap_or(0);
    let delay_ms = base_ms
        .saturating_mul(1_u64 << shift)
        .min(MAX_RETRY_DELAY_MS);
    (Utc::now() + chrono::Duration::milliseconds(delay_ms as i64))
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_permanent_shared_failure(error: &SharedJobError) -> bool {
    match error {
        SharedJobError::Permanent(_) => true,
        SharedJobError::Core(core) => matches!(
            core,
            CoreError::InvalidMetadata
                | CoreError::ChecksumMismatch
                | CoreError::AttachmentTooLarge { .. }
                | CoreError::InvalidDownloadUrl
        ),
        _ => false,
    }
}

#[derive(Debug)]
enum SharedJobError {
    Core(CoreError),
    Gateway { status: u16, message: String },
    Permanent(String),
    Transient(String),
}

impl std::fmt::Display for SharedJobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(error) => error.fmt(f),
            Self::Gateway { message, .. } | Self::Permanent(message) | Self::Transient(message) => {
                f.write_str(message)
            }
        }
    }
}

impl From<CoreError> for SharedJobError {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

fn map_shared_job_error(error: SharedJobError) -> ServiceError {
    match error {
        SharedJobError::Core(CoreError::Cancelled) => ServiceError::Cancelled,
        other => failure(&other.to_string()),
    }
}
