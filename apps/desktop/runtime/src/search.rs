use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use anlg_search_core::{
    CollectionConfig, DEFAULT_COLLECTION_NAME, DEFAULT_INDEX_PATH, SearchDocument, SearchEngine,
    SearchFilters, SearchOptions, SearchRequest, SearchResult, is_index_corruption,
};
use chrono::DateTime;
use serde_json::{Map, Value};
use sqlx::{Connection, Row};
use tokio::sync::{
    Semaphore,
    broadcast::error::{RecvError, TryRecvError},
};
use tokio_util::sync::CancellationToken;

use crate::{Result, ServiceError, Services, types::failure};

const PROJECTION_VERSION: i64 = 4;
const BATCH_SIZE: i64 = 64;
const CHUNK_SIZE: usize = 16;
const MAX_CONCURRENT_SEARCHES: usize = 2;
const MAX_LOCK_RETRIES: usize = 3;
const DIRTY_DEBOUNCE: Duration = Duration::from_millis(250);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_REGISTER_RETRY: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
struct DirtyEntity {
    entity_type: String,
    entity_id: String,
    generation: i64,
}

enum IndexAction {
    Upsert(SearchDocument),
    Remove(String),
    Skip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
enum DrainOutcome {
    Complete,
    Deferred,
}

#[derive(Clone, Copy)]
enum IndexPhase {
    Uninitialized,
    NeedsRebuild,
    Ready,
}

#[cfg(test)]
#[derive(Default)]
struct TestSearchHooks {
    after_tantivy: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    in_blocking:
        std::collections::VecDeque<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    blocking_entries: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

pub(crate) struct SearchService {
    engine: Arc<SearchEngine>,
    vault: Arc<PathBuf>,
    drain_lock: tokio::sync::Mutex<()>,
    search_permits: Arc<Semaphore>,
    phase: AtomicU8,
    #[cfg(test)]
    test_hooks: std::sync::Mutex<TestSearchHooks>,
}

impl SearchService {
    pub(crate) fn new(vault: Arc<PathBuf>) -> Self {
        Self {
            engine: Arc::new(SearchEngine::new()),
            vault,
            drain_lock: tokio::sync::Mutex::new(()),
            search_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SEARCHES)),
            phase: AtomicU8::new(IndexPhase::Uninitialized as u8),
            #[cfg(test)]
            test_hooks: std::sync::Mutex::new(TestSearchHooks::default()),
        }
    }

    fn transition(&self, to: IndexPhase, force: bool) {
        let _ = self
            .phase
            .fetch_update(Ordering::Release, Ordering::Relaxed, |phase| {
                (force || phase == IndexPhase::Uninitialized as u8).then_some(to as u8)
            });
    }

    #[cfg(test)]
    async fn pause_after_tantivy_for_test(&self) {
        let hook = self
            .test_hooks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .after_tantivy
            .take();
        if let Some((entered, release)) = hook {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    async fn run_blocking<T, F, Fut>(
        &self,
        work: F,
    ) -> std::result::Result<T, anlg_search_core::Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<SearchEngine>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = std::result::Result<T, anlg_search_core::Error>>
            + Send
            + 'static,
    {
        let engine = self.engine.clone();
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || handle.block_on(work(engine)))
            .await
            .map_err(|error| {
                anlg_search_core::Error::Io(std::io::Error::other(error.to_string()))
            })?
    }

    pub(crate) async fn try_register(&self) -> Result<()> {
        let vault = self.vault.clone();
        match self
            .run_blocking(move |engine| async move {
                engine
                    .register_collection_in(vault.as_ref(), CollectionConfig::default_collection())
                    .await
            })
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if is_index_corruption(&error) => {
                let index_dir = self.vault.join(DEFAULT_INDEX_PATH);
                tracing::warn!(
                    %error,
                    path = %index_dir.display(),
                    "corrupt search index detected; recreating derived search_index directory"
                );
                let remove_dir = index_dir.clone();
                tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                    if remove_dir.exists() {
                        std::fs::remove_dir_all(&remove_dir)?;
                    }
                    Ok(())
                })
                .await
                .map_err(failure)?
                .map_err(failure)?;

                let vault = self.vault.clone();
                self.run_blocking(move |engine| async move {
                    engine
                        .register_collection_in(
                            vault.as_ref(),
                            CollectionConfig::default_collection(),
                        )
                        .await
                })
                .await
                .map_err(failure)?;
                self.transition(IndexPhase::NeedsRebuild, true);
                Ok(())
            }
            Err(error) => Err(failure(error)),
        }
    }

    async fn is_registered(&self) -> bool {
        self.engine
            .inner
            .read()
            .await
            .collections
            .contains_key(DEFAULT_COLLECTION_NAME)
    }

    async fn search_with_locked_sessions(
        &self,
        request: SearchRequest,
        locked_session_ids: HashSet<String>,
        cancel: &CancellationToken,
    ) -> Result<SearchResult> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ServiceError::Cancelled),
            permit = self.search_permits.clone().acquire_owned() => {
                permit.map_err(|_| ServiceError::Closed)?
            }
        };
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }

        let engine = self.engine.clone();
        let handle = tokio::runtime::Handle::current();
        let cancel_blocking = cancel.clone();
        #[cfg(test)]
        let (test_blocking_hook, test_blocking_entries) = {
            let mut hooks = self
                .test_hooks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (
                hooks.in_blocking.pop_front(),
                hooks.blocking_entries.clone(),
            )
        };
        let blocking = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if cancel_blocking.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            #[cfg(test)]
            {
                if let Some(counter) = test_blocking_entries {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                if let Some((entered, release)) = test_blocking_hook {
                    let _ = entered.send(());
                    let _ = release.recv();
                }
            }
            handle
                .block_on(engine.search_with_locked_sessions(request, &locked_session_ids))
                .map_err(failure)
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ServiceError::Cancelled),
            result = blocking => result.map_err(failure)?,
        }
    }

    async fn document_count(&self) -> std::result::Result<usize, anlg_search_core::Error> {
        let result = self
            .run_blocking(|engine| async move {
                engine
                    .search(SearchRequest {
                        query: String::new(),
                        collection: None,
                        filters: SearchFilters::default(),
                        limit: 0,
                        options: SearchOptions::default(),
                    })
                    .await
            })
            .await?;
        Ok(result.count)
    }

    async fn reindex(&self) -> Result<()> {
        self.run_blocking(|engine| async move { engine.reindex(None).await })
            .await
            .map_err(failure)
    }

    async fn apply_document_batch(
        &self,
        documents: Vec<SearchDocument>,
        removals: Vec<String>,
    ) -> Result<()> {
        self.run_blocking(move |engine| async move {
            engine.apply_document_batch(None, documents, removals).await
        })
        .await
        .map_err(failure)
    }

    pub(crate) async fn close(&self) {
        let _permits = self
            .search_permits
            .acquire_many(MAX_CONCURRENT_SEARCHES as u32)
            .await;
        self.engine.inner.write().await.collections.clear();
    }
}

async fn read_locked_sessions(
    services: &Services,
    cancel: &CancellationToken,
) -> Result<HashSet<String>> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let cancel_job = cancel.clone();
    let reply = services.submit(move |services| async move {
        if cancel_job.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM sessions WHERE locked != 0")
            .fetch_all(services.db.pool())
            .await
            .map_err(failure)?;
        Ok(ids.into_iter().collect::<HashSet<String>>())
    })?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ServiceError::Cancelled),
        result = reply.receive() => result,
    }
}

pub(crate) async fn search(
    services: &Services,
    request: SearchRequest,
    cancel: CancellationToken,
) -> Result<SearchResult> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let includes_sessions = request
        .filters
        .doc_type
        .as_deref()
        .is_none_or(|doc_type| doc_type == "session");
    if !includes_sessions {
        return services
            .search
            .search_with_locked_sessions(request, HashSet::new(), &cancel)
            .await;
    }

    let mut locked_session_ids = read_locked_sessions(services, &cancel).await?;
    for _ in 0..=MAX_LOCK_RETRIES {
        let result = services
            .search
            .search_with_locked_sessions(request.clone(), locked_session_ids.clone(), &cancel)
            .await?;
        #[cfg(test)]
        services.search.pause_after_tantivy_for_test().await;

        let current_locked = read_locked_sessions(services, &cancel).await?;
        if current_locked.is_subset(&locked_session_ids) {
            return Ok(result);
        }
        locked_session_ids = current_locked;
    }

    let cancel_job = cancel.clone();
    let reply = services.submit(move |services| async move {
        if cancel_job.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM sessions WHERE locked != 0")
            .fetch_all(services.db.pool())
            .await
            .map_err(failure)?;
        let locked: HashSet<String> = ids.into_iter().collect();
        services
            .search
            .search_with_locked_sessions(request, locked, &cancel_job)
            .await
    })?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ServiceError::Cancelled),
        result = reply.receive() => result,
    }
}

pub(crate) async fn run_indexer(services: Services) {
    let mut changes = services.db.change_notifier().subscribe();

    if !ensure_registered(&services).await {
        return;
    }

    loop {
        if services.shutdown_requested.is_cancelled() {
            return;
        }
        let outcome = {
            let _guard = services.search.drain_lock.lock().await;
            initialize_locked(&services).await
        };
        match outcome {
            Ok(DrainOutcome::Complete) => break,
            Ok(DrainOutcome::Deferred) => {
                if sleep_or_shutdown(&services.shutdown_requested, RETRY_INTERVAL).await {
                    return;
                }
            }
            Err(ServiceError::Closed) => return,
            Err(error) => {
                tracing::error!(%error, "failed to initialize search index projection");
                if sleep_or_shutdown(&services.shutdown_requested, RETRY_INTERVAL).await {
                    return;
                }
            }
        }
    }

    loop {
        if services.shutdown_requested.is_cancelled() {
            return;
        }
        let outcome = {
            let _guard = services.search.drain_lock.lock().await;
            drain_queue_locked(&services).await
        };
        match outcome {
            Ok(DrainOutcome::Complete | DrainOutcome::Deferred) => {}
            Err(ServiceError::Closed) => return,
            Err(error) => {
                tracing::error!(%error, "failed to update search index projection");
            }
        }

        tokio::select! {
            biased;
            () = services.shutdown_requested.cancelled() => return,
            change = changes.recv() => {
                match change {
                    Ok(change) if change.table == "search_index_dirty" => {
                        if sleep_or_shutdown(&services.shutdown_requested, DIRTY_DEBOUNCE).await {
                            return;
                        }
                        while let Ok(_) | Err(TryRecvError::Lagged(_)) = changes.try_recv() {}
                    }
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
            () = tokio::time::sleep(RETRY_INTERVAL) => {}
        }
    }
}

pub(crate) async fn sync_now(services: &Services) -> Result<()> {
    let _guard = services.search.drain_lock.lock().await;
    if !services.search.is_registered().await {
        services.search.try_register().await?;
    }
    if services.search.phase.load(Ordering::Acquire) != IndexPhase::Ready as u8 {
        while initialize_locked(services).await? == DrainOutcome::Deferred {
            if sleep_or_shutdown(&services.shutdown_requested, Duration::from_millis(25)).await {
                return Err(ServiceError::Closed);
            }
        }
        return Ok(());
    }
    while drain_queue_locked(services).await? == DrainOutcome::Deferred {
        if sleep_or_shutdown(&services.shutdown_requested, Duration::from_millis(25)).await {
            return Err(ServiceError::Closed);
        }
    }
    Ok(())
}

async fn sleep_or_shutdown(shutdown: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => true,
        () = tokio::time::sleep(duration) => false,
    }
}

async fn ensure_registered(services: &Services) -> bool {
    if services.search.is_registered().await {
        return true;
    }
    let mut delay = RETRY_INTERVAL;
    let mut logged_error = false;
    loop {
        if services.shutdown_requested.is_cancelled() {
            return false;
        }
        match services.search.try_register().await {
            Ok(()) => return true,
            Err(error) => {
                if logged_error {
                    tracing::debug!(
                        %error,
                        ?delay,
                        "default search collection still unavailable; retrying"
                    );
                } else {
                    tracing::error!(
                        %error,
                        ?delay,
                        "failed to register default search collection; retrying"
                    );
                    logged_error = true;
                }
                if sleep_or_shutdown(&services.shutdown_requested, delay).await {
                    return false;
                }
                delay = (delay * 2).min(MAX_REGISTER_RETRY);
            }
        }
    }
}

async fn db_step<T, F, Fut>(services: &Services, work: F) -> Result<Option<T>>
where
    T: Send + 'static,
    F: FnOnce(Services) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>> + Send + 'static,
{
    if services.shutdown_requested.is_cancelled() {
        return Err(ServiceError::Closed);
    }
    match services.submit_background(work) {
        Ok(reply) => match reply.receive().await {
            Ok(value) => Ok(Some(value)),
            Err(ServiceError::Busy) => Ok(None),
            Err(error) => Err(error),
        },
        Err(ServiceError::Busy) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn initialize_locked(services: &Services) -> Result<DrainOutcome> {
    let Some(projection_version) = db_step(services, |services| async move {
        let version: i64 = sqlx::query_scalar(
            "SELECT projection_version FROM search_index_state WHERE id = 'default'",
        )
        .fetch_optional(services.db.pool())
        .await
        .map_err(failure)?
        .unwrap_or(0);
        Ok(version)
    })
    .await?
    else {
        return Ok(DrainOutcome::Deferred);
    };

    let phase = services.search.phase.load(Ordering::Acquire);
    if phase == IndexPhase::NeedsRebuild as u8 || projection_version != PROJECTION_VERSION {
        return rebuild_locked(services, true).await;
    }

    if drain_queue_locked(services).await? == DrainOutcome::Deferred {
        return Ok(DrainOutcome::Deferred);
    }

    let Some((database_count, pending_count)) = db_step(services, |services| async move {
        projection_consistency_snapshot(services.db.pool())
            .await
            .map_err(failure)
    })
    .await?
    else {
        return Ok(DrainOutcome::Deferred);
    };

    if pending_count > 0 {
        return Ok(DrainOutcome::Deferred);
    }

    let index_count_matches = wait_for_index_count(services, database_count as usize).await?;
    if services.shutdown_requested.is_cancelled() {
        return Ok(DrainOutcome::Deferred);
    }
    if !index_count_matches {
        let index_count = services.search.document_count().await.map_err(failure)?;
        tracing::info!(
            database_count,
            index_count,
            "search index count does not match SQLite; rebuilding projection"
        );
        return rebuild_locked(services, false).await;
    }

    services.search.transition(IndexPhase::Ready, false);
    Ok(DrainOutcome::Complete)
}

async fn rebuild_locked(services: &Services, force: bool) -> Result<DrainOutcome> {
    if db_step(services, |services| async move {
        sqlx::query(
            "INSERT INTO search_index_state (id, projection_version, updated_at)
             VALUES ('default', 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(id) DO UPDATE SET
               projection_version = 0,
               updated_at = excluded.updated_at",
        )
        .execute(services.db.pool())
        .await
        .map_err(failure)?;
        Ok(())
    })
    .await?
    .is_none()
    {
        return Ok(DrainOutcome::Deferred);
    }

    services.search.reindex().await?;

    if db_step(services, |services| async move {
        enqueue_all_entities(services.db.pool())
            .await
            .map_err(failure)
    })
    .await?
    .is_none()
    {
        return Ok(DrainOutcome::Deferred);
    }

    while drain_queue_locked(services).await? == DrainOutcome::Deferred {
        if sleep_or_shutdown(&services.shutdown_requested, RETRY_INTERVAL).await {
            return Ok(DrainOutcome::Deferred);
        }
    }

    if db_step(services, |services| async move {
        sqlx::query(
            "INSERT INTO search_index_state (id, projection_version, updated_at)
             VALUES ('default', ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(id) DO UPDATE SET
               projection_version = excluded.projection_version,
               updated_at = excluded.updated_at",
        )
        .bind(PROJECTION_VERSION)
        .execute(services.db.pool())
        .await
        .map_err(failure)?;
        Ok(())
    })
    .await?
    .is_none()
    {
        return Ok(DrainOutcome::Deferred);
    }

    tracing::info!("rebuilt search index projection");
    services.search.transition(IndexPhase::Ready, force);
    Ok(DrainOutcome::Complete)
}

async fn enqueue_all_entities(pool: &sqlx::SqlitePool) -> std::result::Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO search_index_dirty (entity_type, entity_id)
         SELECT 'session', id
         FROM sessions
         WHERE deleted_at IS NULL
         ON CONFLICT(entity_type, entity_id) DO UPDATE SET
           generation = search_index_dirty.generation + 1,
           queued_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO search_index_dirty (entity_type, entity_id)
         SELECT 'human', id
         FROM humans
         WHERE deleted_at IS NULL
         ON CONFLICT(entity_type, entity_id) DO UPDATE SET
           generation = search_index_dirty.generation + 1,
           queued_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO search_index_dirty (entity_type, entity_id)
         SELECT 'organization', id
         FROM organizations
         WHERE deleted_at IS NULL
         ON CONFLICT(entity_type, entity_id) DO UPDATE SET
           generation = search_index_dirty.generation + 1,
           queued_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await
}

async fn drain_queue_locked(services: &Services) -> Result<DrainOutcome> {
    loop {
        if services.shutdown_requested.is_cancelled() {
            return Ok(DrainOutcome::Deferred);
        }

        let Some(dirty_entities) = db_step(services, |services| async move {
            let rows = sqlx::query(
                "SELECT entity_type, entity_id, generation
                 FROM search_index_dirty
                 WHERE generation > acknowledged_generation
                 ORDER BY queued_at, entity_type, entity_id
                 LIMIT ?",
            )
            .bind(BATCH_SIZE)
            .fetch_all(services.db.pool())
            .await
            .map_err(failure)?;
            Ok(rows
                .into_iter()
                .map(|row| DirtyEntity {
                    entity_type: row.get("entity_type"),
                    entity_id: row.get("entity_id"),
                    generation: row.get("generation"),
                })
                .collect::<Vec<_>>())
        })
        .await?
        else {
            return Ok(DrainOutcome::Deferred);
        };

        if dirty_entities.is_empty() {
            return Ok(DrainOutcome::Complete);
        }

        let mut documents = Vec::new();
        let mut removals = Vec::new();
        let mut processed_entities = Vec::new();

        for chunk in dirty_entities.chunks(CHUNK_SIZE) {
            if services.shutdown_requested.is_cancelled() {
                break;
            }
            let batch = chunk.to_vec();
            let Some(actions) = db_step(services, move |services| async move {
                let mut connection = services.db.pool().acquire().await.map_err(failure)?;
                let mut results = Vec::with_capacity(batch.len());
                for dirty in batch {
                    let action = build_index_action(&mut connection, &dirty)
                        .await
                        .map_err(failure)?;
                    results.push((dirty, action));
                }
                Ok(results)
            })
            .await?
            else {
                break;
            };
            for (dirty, action) in actions {
                match action {
                    IndexAction::Upsert(document) => documents.push(document),
                    IndexAction::Remove(id) => removals.push(id),
                    IndexAction::Skip => {}
                }
                processed_entities.push(dirty);
            }
        }

        if processed_entities.is_empty() {
            return Ok(DrainOutcome::Deferred);
        }

        if !documents.is_empty() || !removals.is_empty() {
            services
                .search
                .apply_document_batch(documents, removals)
                .await?;
        }

        let acknowledged = db_step(services, move |services| async move {
            acknowledge_dirty_entities(services.db.pool(), &processed_entities)
                .await
                .map_err(failure)
        })
        .await?
        .is_some();
        if !acknowledged {
            return Ok(DrainOutcome::Deferred);
        }

        tokio::task::yield_now().await;
    }
}

async fn acknowledge_dirty_entities(
    pool: &sqlx::SqlitePool,
    dirty_entities: &[DirtyEntity],
) -> std::result::Result<(), sqlx::Error> {
    let mut connection = pool.acquire().await?;
    let mut tx = connection.begin().await?;
    for dirty in dirty_entities {
        sqlx::query(
            "UPDATE search_index_dirty
             SET acknowledged_generation = generation
             WHERE entity_type = ?
               AND entity_id = ?
               AND generation = ?
               AND acknowledged_generation < generation",
        )
        .bind(&dirty.entity_type)
        .bind(&dirty.entity_id)
        .bind(dirty.generation)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn build_index_action(
    connection: &mut sqlx::SqliteConnection,
    dirty: &DirtyEntity,
) -> std::result::Result<IndexAction, sqlx::Error> {
    match dirty.entity_type.as_str() {
        "session" => build_session_document(connection, &dirty.entity_id).await,
        "human" => build_human_document(connection, &dirty.entity_id).await,
        "organization" => build_organization_document(connection, &dirty.entity_id).await,
        entity_type => {
            tracing::warn!(entity_type, "ignoring unknown search index entity type");
            Ok(IndexAction::Skip)
        }
    }
}

async fn build_session_document(
    connection: &mut sqlx::SqliteConnection,
    id: &str,
) -> std::result::Result<IndexAction, sqlx::Error> {
    let Some(session) = sqlx::query(
        "SELECT title, created_at, event_json, source_apps_json, locked
         FROM sessions
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?
    else {
        return Ok(IndexAction::Remove(id.to_string()));
    };

    let locked: i64 = session.get("locked");
    if locked != 0 {
        let title = searchable_text(session.get("title"));
        let created_at = searchable_text(session.get("created_at"));
        let event_json = searchable_text(session.get("event_json"));
        return Ok(IndexAction::Upsert(SearchDocument {
            id: id.to_string(),
            doc_type: "session".to_string(),
            language: None,
            title: fallback_title(&title, "Untitled"),
            content: String::new(),
            created_at: session_search_timestamp(&event_json, &created_at),
            facets: Vec::new(),
        }));
    }

    let raw_body: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT body
         FROM session_documents
         WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL
         ORDER BY CASE WHEN id = ? THEN 0 ELSE 1 END, created_at, id
         LIMIT 1",
    )
    .bind(id)
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?;

    let enhanced_bodies: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT body
         FROM session_documents
         WHERE session_id = ?
           AND kind IN ('summary', 'template_output')
           AND deleted_at IS NULL
         ORDER BY sort_order, created_at, id",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;

    let transcripts: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT words_json
         FROM transcripts
         WHERE session_id = ? AND deleted_at IS NULL
         ORDER BY started_at_ms, created_at, id",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;

    let meeting_chat_messages: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT body
         FROM session_documents
         WHERE session_id = ? AND kind = 'meeting_chat' AND deleted_at IS NULL
         ORDER BY sort_order, created_at, id",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;

    let source_apps_json = searchable_text(session.get("source_apps_json"));

    let mut content_parts = Vec::with_capacity(
        2 + enhanced_bodies.len() + meeting_chat_messages.len() + transcripts.len(),
    );
    if let Some(raw_body) = raw_body {
        content_parts.push(extract_plain_text(&searchable_text(raw_body)));
    }
    content_parts.extend(
        enhanced_bodies
            .into_iter()
            .map(|body| extract_plain_text(&searchable_text(body))),
    );
    content_parts.extend(
        meeting_chat_messages
            .into_iter()
            .map(|message| flatten_meeting_chat(&searchable_text(message))),
    );
    content_parts.extend(
        transcripts
            .into_iter()
            .map(|transcript| flatten_transcript(&searchable_text(transcript))),
    );
    content_parts.push(flatten_source_apps(&source_apps_json));

    let title = searchable_text(session.get("title"));
    let created_at = searchable_text(session.get("created_at"));
    let event_json = searchable_text(session.get("event_json"));

    Ok(IndexAction::Upsert(SearchDocument {
        id: id.to_string(),
        doc_type: "session".to_string(),
        language: None,
        title: fallback_title(&title, "Untitled"),
        content: merge_content(content_parts.iter().map(String::as_str)),
        created_at: session_search_timestamp(&event_json, &created_at),
        facets: Vec::new(),
    }))
}

async fn build_human_document(
    connection: &mut sqlx::SqliteConnection,
    id: &str,
) -> std::result::Result<IndexAction, sqlx::Error> {
    let Some(human) = sqlx::query(
        "SELECT name, email, job_title, linkedin_username, created_at, memo
         FROM humans
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?
    else {
        return Ok(IndexAction::Remove(id.to_string()));
    };

    let name = searchable_text(human.get("name"));
    let email = searchable_text(human.get("email"));
    let job_title = searchable_text(human.get("job_title"));
    let linkedin_username = searchable_text(human.get("linkedin_username"));
    let created_at = searchable_text(human.get("created_at"));
    let memo = searchable_text(human.get("memo"));

    Ok(IndexAction::Upsert(SearchDocument {
        id: id.to_string(),
        doc_type: "human".to_string(),
        language: None,
        title: fallback_title(&name, "Unknown"),
        content: merge_content(
            [email, job_title, linkedin_username, memo]
                .iter()
                .map(String::as_str),
        ),
        created_at: to_epoch_ms(&Value::String(created_at)),
        facets: Vec::new(),
    }))
}

async fn build_organization_document(
    connection: &mut sqlx::SqliteConnection,
    id: &str,
) -> std::result::Result<IndexAction, sqlx::Error> {
    let Some(organization) = sqlx::query(
        "SELECT name, created_at
         FROM organizations
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?
    else {
        return Ok(IndexAction::Remove(id.to_string()));
    };

    let name = searchable_text(organization.get("name"));
    let created_at = searchable_text(organization.get("created_at"));

    Ok(IndexAction::Upsert(SearchDocument {
        id: id.to_string(),
        doc_type: "organization".to_string(),
        language: None,
        title: fallback_title(&name, "Unknown Organization"),
        content: String::new(),
        created_at: to_epoch_ms(&Value::String(created_at)),
        facets: Vec::new(),
    }))
}

async fn projection_consistency_snapshot(
    pool: &sqlx::SqlitePool,
) -> std::result::Result<(i64, i64), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let active_count = sqlx::query_scalar(
        "SELECT
           (SELECT COUNT(*) FROM sessions WHERE deleted_at IS NULL) +
           (SELECT COUNT(*) FROM humans WHERE deleted_at IS NULL) +
           (SELECT COUNT(*) FROM organizations WHERE deleted_at IS NULL)",
    )
    .fetch_one(&mut *tx)
    .await?;
    let pending_count = sqlx::query_scalar(
        "SELECT COUNT(*) FROM search_index_dirty
         WHERE generation > acknowledged_generation",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((active_count, pending_count))
}

async fn wait_for_index_count(services: &Services, expected: usize) -> Result<bool> {
    for _ in 0..40 {
        if services.shutdown_requested.is_cancelled() {
            return Ok(false);
        }
        if services.search.document_count().await.map_err(failure)? == expected {
            return Ok(true);
        }
        if sleep_or_shutdown(&services.shutdown_requested, Duration::from_millis(50)).await {
            return Ok(false);
        }
    }
    Ok(false)
}

fn searchable_text(stored: Vec<u8>) -> String {
    String::from_utf8(stored).unwrap_or_else(|error| {
        tracing::warn!("indexing stored text that is not valid UTF-8");
        String::from_utf8_lossy(error.as_bytes()).into_owned()
    })
}

fn fallback_title(value: &str, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

fn merge_content<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_plain_text(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return trimmed.to_string();
    }

    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return trimmed.to_string();
    };
    let Some(object) = parsed.as_object() else {
        return trimmed.to_string();
    };
    if object.get("type").and_then(Value::as_str) != Some("doc")
        || !object.get("content").is_some_and(Value::is_array)
    {
        return trimmed.to_string();
    }

    normalize_whitespace(&extract_tiptap_text(&parsed))
}

fn extract_tiptap_text(node: &Value) -> String {
    if let Some(text) = node.get("text").and_then(Value::as_str)
        && !text.is_empty()
    {
        return text.to_string();
    }

    node.get("content")
        .and_then(Value::as_array)
        .map(|children| {
            children
                .iter()
                .map(extract_tiptap_text)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn normalize_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn flatten_transcript(value: &str) -> String {
    let parsed =
        serde_json::from_str::<Value>(value).unwrap_or_else(|_| Value::String(value.to_string()));
    flatten_transcript_value(&parsed)
}

fn flatten_meeting_chat(value: &str) -> String {
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(value) else {
        return extract_plain_text(value);
    };

    let mut parts = ["platform", "sender", "timestamp", "text"]
        .into_iter()
        .filter_map(|key| record.get(key).and_then(Value::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>();
    parts.extend(
        record
            .get("links")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string),
    );

    merge_content(parts.iter().map(String::as_str))
}

fn flatten_source_apps(value: &str) -> String {
    let Ok(Value::Array(source_apps)) = serde_json::from_str::<Value>(value) else {
        return String::new();
    };

    let parts = source_apps
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|source| {
            ["app", "name", "platform"]
                .into_iter()
                .filter_map(|key| source.get(key).and_then(Value::as_str))
        })
        .collect::<Vec<_>>();
    merge_content(parts)
}

fn flatten_transcript_value(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Array(segments) => {
            let parts = segments
                .iter()
                .filter_map(|segment| match segment {
                    Value::String(value) => Some(value.clone()),
                    Value::Object(record) => Some(flatten_transcript_record(record)),
                    Value::Array(_) => Some(flatten_transcript_value(segment)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            merge_content(parts.iter().map(String::as_str))
        }
        Value::Object(record) => flatten_transcript_record_values(record),
        _ => String::new(),
    }
}

fn flatten_transcript_record(record: &Map<String, Value>) -> String {
    let preferred = record
        .get("text")
        .filter(|value| !value.is_null())
        .or_else(|| record.get("content"));
    if let Some(value) = preferred.and_then(Value::as_str) {
        return value.to_string();
    }

    flatten_transcript_record_values(record)
}

fn flatten_transcript_record_values(record: &Map<String, Value>) -> String {
    let parts = record
        .values()
        .map(flatten_nested_transcript_value)
        .collect::<Vec<_>>();
    merge_content(parts.iter().map(String::as_str))
}

fn flatten_nested_transcript_value(value: &Value) -> String {
    if let Value::String(value) = value {
        let parsed =
            serde_json::from_str::<Value>(value).unwrap_or_else(|_| Value::String(value.clone()));
        return flatten_transcript_value(&parsed);
    }

    flatten_transcript_value(value)
}

fn session_search_timestamp(event_json: &str, created_at: &str) -> i64 {
    if let Ok(event) = serde_json::from_str::<Value>(event_json)
        && let Some(started_at) = event.get("started_at")
    {
        let timestamp = to_epoch_ms(started_at);
        if timestamp > 0 {
            return timestamp;
        }
    }

    to_epoch_ms(&Value::String(created_at.to_string()))
}

fn to_epoch_ms(value: &Value) -> i64 {
    match value {
        Value::Number(value) => value.as_f64().unwrap_or(0.0) as i64,
        Value::String(value) => DateTime::parse_from_rfc3339(value)
            .map(|date| date.timestamp_millis())
            .ok()
            .or_else(|| value.parse::<f64>().ok().map(|value| value as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CreatedAtFilter, Profile, RuntimeHandle, Startup};

    fn search_req(query: &str) -> SearchRequest {
        SearchRequest {
            query: query.to_string(),
            collection: None,
            filters: SearchFilters::default(),
            limit: 20,
            options: SearchOptions::default(),
        }
    }

    async fn exec(runtime: &RuntimeHandle, sql: &'static str) {
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn projects_sessions_humans_orgs_respects_locks_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let profile = Profile {
            database: dir.path().join("app.sqlite"),
        };
        let (runtime, ready) = RuntimeHandle::start_with(
            profile.clone(),
            Startup {
                vault: Some(vault.clone()),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        assert!(vault.join("search_index").join("meta.json").exists());

        exec(
            &runtime,
            "INSERT INTO sessions (id, title, created_at, event_json, source_apps_json, locked) VALUES \
             ('s1', 'Roadmap Review', '2026-01-10T00:00:00.000Z', '{\"started_at\":\"2026-02-01T10:00:00Z\"}', '[{\"app\":\"Zoom\",\"platform\":\"mac\"}]', 0), \
             ('s2', 'Confidential Plan', '2026-01-15T00:00:00.000Z', '{}', '[]', 1)",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES \
             ('s1', 's1', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Quarterly budget approved\"}]}]}'), \
             ('s1-chat', 's1', 'meeting_chat', 'json', '{\"platform\":\"Zoom\",\"sender\":\"Ada\",\"text\":\"Check launch checklist\",\"links\":[\"https://example.test/plan\"]}'), \
             ('s2', 's2', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Secret launch token\"}]}]}')",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO transcripts (id, session_id, words_json) VALUES \
             ('t1', 's1', '[{\"text\":\"velocity\"},{\"text\":\"metrics\"}]')",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO humans (id, name, email, job_title) VALUES ('h1', 'Maya Chen', 'maya@acme.test', 'Staff Engineer')",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO organizations (id, name) VALUES ('o1', 'Acme Labs')",
        )
        .await;

        let mut indexed = false;
        for _ in 0..40 {
            let res = runtime
                .search(search_req(""), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            if res.count == 4 {
                indexed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(indexed, "background indexer did not project dirty rows");

        for term in ["budget", "velocity", "checklist", "zoom"] {
            let res = runtime
                .search(search_req(term), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(res.count, 1, "expected hit for {term}");
            assert_eq!(res.hits[0].document.id, "s1");
        }

        let secret = runtime
            .search(search_req("Secret"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(secret.count, 0);
        let locked_title = runtime
            .search(search_req("Confidential"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(locked_title.count, 1);
        assert_eq!(locked_title.hits[0].document.id, "s2");

        let feb_start = DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        let filtered = runtime
            .search(
                SearchRequest {
                    query: String::new(),
                    collection: None,
                    filters: SearchFilters {
                        doc_type: Some("session".into()),
                        created_at: Some(CreatedAtFilter {
                            gte: Some(feb_start),
                            ..Default::default()
                        }),
                        facet: None,
                    },
                    limit: 10,
                    options: SearchOptions::default(),
                },
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(filtered.count, 1);
        assert_eq!(filtered.hits[0].document.id, "s1");

        let human = runtime
            .search(search_req("Staff"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(human.hits[0].document.id, "h1");
        assert_eq!(human.hits[0].document.doc_type, "human");

        let org = runtime
            .search(search_req("Acme Labs"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(org.hits[0].document.id, "o1");
        assert_eq!(org.hits[0].document.doc_type, "organization");

        let zero = runtime
            .search(
                SearchRequest {
                    limit: 0,
                    ..search_req("budget")
                },
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(zero.count, 1);
        assert!(zero.hits.is_empty());

        exec(
            &runtime,
            "UPDATE humans SET deleted_at = '2026-03-01T00:00:00.000Z' WHERE id = 'h1'",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();
        let gone = runtime
            .search(search_req("Maya"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(gone.count, 0);

        runtime.shutdown().await.unwrap();

        let (reopened, ready) = RuntimeHandle::start_with(
            profile,
            Startup {
                vault: Some(vault),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();
        let persisted = reopened
            .search(search_req("budget"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(persisted.count, 1);
        assert_eq!(persisted.hits[0].document.id, "s1");
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_stored_text_does_not_stop_other_notes_from_indexing() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            database: dir.path().join("app.sqlite"),
        };
        let startup = || Startup {
            vault: Some(dir.path().join("vault")),
            ..Startup::default()
        };
        async fn hits(runtime: &RuntimeHandle, query: &str) -> Vec<String> {
            runtime
                .search(search_req(query), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .hits
                .into_iter()
                .map(|hit| hit.document.id)
                .collect()
        }

        let (runtime, ready) = RuntimeHandle::start_with(profile.clone(), startup()).unwrap();
        ready.receive().await.unwrap();
        exec(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('damaged', 'Original'), ('healthy', 'Before'), ('deleted', 'Removed')",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        exec(
            &runtime,
            "UPDATE sessions SET title = CAST(x'526f61646d617020ff' AS TEXT) WHERE id = 'damaged'",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES \
             ('damaged', 'damaged', 'note', 'markdown', CAST(x'62756467657420ff' AS TEXT))",
        )
        .await;
        exec(
            &runtime,
            "UPDATE sessions SET title = 'After' WHERE id = 'healthy'",
        )
        .await;
        exec(
            &runtime,
            "UPDATE sessions SET deleted_at = '2026-03-01T00:00:00.000Z' WHERE id = 'deleted'",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        assert_eq!(hits(&runtime, "Roadmap").await, ["damaged"]);
        assert_eq!(hits(&runtime, "budget").await, ["damaged"]);
        assert_eq!(hits(&runtime, "After").await, ["healthy"]);
        assert!(hits(&runtime, "Before").await.is_empty());
        assert!(hits(&runtime, "Removed").await.is_empty());
        let stored: Vec<u8> = runtime
            .submit(|services| async move {
                sqlx::query_scalar("SELECT title FROM sessions WHERE id = 'damaged'")
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(stored, b"Roadmap \xff");
        runtime.shutdown().await.unwrap();

        let (reopened, ready) = RuntimeHandle::start_with(profile, startup()).unwrap();
        ready.receive().await.unwrap();
        exec(
            &reopened,
            "UPDATE sessions SET title = 'Repaired' WHERE id = 'damaged'",
        )
        .await;
        reopened.sync_search().unwrap().receive().await.unwrap();
        assert_eq!(hits(&reopened, "Repaired").await, ["damaged"]);
        assert!(hits(&reopened, "Roadmap").await.is_empty());
        assert_eq!(hits(&reopened, "After").await, ["healthy"]);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn acknowledgement_preserves_concurrent_generation_bump() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, title) VALUES ('s1', 'Initial')")
            .execute(db.pool())
            .await
            .unwrap();

        let queued_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM search_index_dirty
             WHERE entity_type = 'session' AND entity_id = 's1'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();

        sqlx::query("UPDATE sessions SET title = 'Updated' WHERE id = 's1'")
            .execute(db.pool())
            .await
            .unwrap();

        acknowledge_dirty_entities(
            db.pool(),
            &[DirtyEntity {
                entity_type: "session".to_string(),
                entity_id: "s1".to_string(),
                generation: queued_generation,
            }],
        )
        .await
        .unwrap();

        let (current_generation, acknowledged_generation): (i64, i64) = sqlx::query_as(
            "SELECT generation, acknowledged_generation FROM search_index_dirty
             WHERE entity_type = 'session' AND entity_id = 's1'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(current_generation, queued_generation + 1);
        assert_eq!(acknowledged_generation, 0);
    }

    #[tokio::test]
    async fn locking_indexed_session_immediately_hides_body_without_sync() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let (runtime, ready) = RuntimeHandle::start_with(
            Profile {
                database: dir.path().join("lock.sqlite"),
            },
            Startup {
                vault: Some(vault),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        exec(
            &runtime,
            "INSERT INTO sessions (id, title, created_at, locked) VALUES ('s1', 'Board Prep', '2026-04-01T10:00:00.000Z', 0)",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES \
             ('s1', 's1', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Confidential merger figure\"}]}]}')",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        let before_lock = runtime
            .search(search_req("merger"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(before_lock.count, 1);

        exec(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's1'").await;

        let pending_dirty: i64 = runtime
            .submit(|services| async move {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM search_index_dirty
                     WHERE entity_type = 'session' AND entity_id = 's1'
                       AND generation > acknowledged_generation",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(pending_dirty, 1, "index sync must still be pending");

        let body_match = runtime
            .search(search_req("merger"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(body_match.count, 0);
        assert!(body_match.hits.is_empty());

        let title_match = runtime
            .search(
                SearchRequest {
                    options: SearchOptions {
                        snippets: Some(true),
                        ..SearchOptions::default()
                    },
                    ..search_req("Board")
                },
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(title_match.count, 1);
        assert_eq!(title_match.hits[0].document.id, "s1");
        assert!(title_match.hits[0].document.content.is_empty());
        assert!(title_match.hits[0].content_snippet.is_none());

        let empty_match = runtime
            .search(search_req(""), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(empty_match.count, 1);
        assert!(empty_match.hits[0].document.content.is_empty());

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recovers_from_corrupt_meta_json_by_rebuilding_derived_index_only() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let profile = Profile {
            database: dir.path().join("corrupt.sqlite"),
        };
        let (runtime, ready) = RuntimeHandle::start_with(
            profile.clone(),
            Startup {
                vault: Some(vault.clone()),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        exec(
            &runtime,
            "INSERT INTO sessions (id, title, created_at) VALUES ('s1', 'Recovery Plan', '2026-04-02T10:00:00.000Z')",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES \
             ('s1', 's1', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Phoenix rebuild succeeded\"}]}]}')",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();
        runtime.shutdown().await.unwrap();

        let keep_file = vault.join("keep.txt");
        std::fs::write(&keep_file, "preserve me").unwrap();
        let index_dir = vault.join(DEFAULT_INDEX_PATH);
        assert!(index_dir.join("schema_version").exists());
        std::fs::write(index_dir.join("meta.json"), b"{corrupt tantivy metadata").unwrap();

        let (reopened, ready) = RuntimeHandle::start_with(
            profile,
            Startup {
                vault: Some(vault.clone()),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();
        reopened.sync_search().unwrap().receive().await.unwrap();

        let found = reopened
            .search(search_req("Phoenix"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(found.count, 1);
        assert_eq!(found.hits[0].document.id, "s1");
        assert_eq!(std::fs::read_to_string(&keep_file).unwrap(), "preserve me");
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn locking_session_during_tantivy_search_reruns_without_leaking_body_and_preserves_title()
    {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let (runtime, ready) = RuntimeHandle::start_with(
            Profile {
                database: dir.path().join("lock-race.sqlite"),
            },
            Startup {
                vault: Some(vault),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        exec(
            &runtime,
            "INSERT INTO sessions (id, title, created_at, locked) VALUES \
             ('s1', 'Board Prep', '2026-04-01T10:00:00.000Z', 0), \
             ('s2', 'Public Sync', '2026-04-02T10:00:00.000Z', 0)",
        )
        .await;
        exec(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES \
             ('s1', 's1', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Confidential merger figure\"}]}]}'), \
             ('s2', 's2', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Confidential merger figure\"}]}]}')",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        runtime
            .service(move |services| async move {
                services.search.test_hooks.lock().unwrap().after_tantivy =
                    Some((entered_tx, release_rx));
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let body_reply = runtime
            .search(
                SearchRequest {
                    options: SearchOptions {
                        snippets: Some(true),
                        ..SearchOptions::default()
                    },
                    ..search_req("merger")
                },
                CancellationToken::new(),
            )
            .unwrap();
        entered_rx.await.unwrap();
        exec(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's1'").await;
        let _ = release_tx.send(());

        let body_result = body_reply.receive().await.unwrap();
        assert_eq!(body_result.count, 1);
        assert_eq!(body_result.hits.len(), 1);
        assert_eq!(body_result.hits[0].document.id, "s2");

        exec(&runtime, "UPDATE sessions SET locked = 0 WHERE id = 's1'").await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        runtime
            .service(move |services| async move {
                services.search.test_hooks.lock().unwrap().after_tantivy =
                    Some((entered_tx, release_rx));
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let title_reply = runtime
            .search(
                SearchRequest {
                    options: SearchOptions {
                        snippets: Some(true),
                        ..SearchOptions::default()
                    },
                    ..search_req("Board")
                },
                CancellationToken::new(),
            )
            .unwrap();
        entered_rx.await.unwrap();
        exec(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's1'").await;
        let _ = release_tx.send(());

        let title_result = title_reply.receive().await.unwrap();
        assert_eq!(title_result.count, 1);
        assert_eq!(title_result.hits[0].document.id, "s1");
        assert!(title_result.hits[0].document.content.is_empty());
        assert!(title_result.hits[0].content_snippet.is_none());

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_searches_keep_blocking_concurrency_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let (runtime, ready) = RuntimeHandle::start_with(
            Profile {
                database: dir.path().join("cancel-bound.sqlite"),
            },
            Startup {
                vault: Some(vault),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        exec(
            &runtime,
            "INSERT INTO sessions (id, title, created_at) VALUES ('s1', 'Search Latency', '2026-04-03T10:00:00.000Z')",
        )
        .await;
        runtime.sync_search().unwrap().receive().await.unwrap();

        let entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut entered = Vec::new();
        let mut releases = Vec::new();
        let mut hook_pairs = Vec::new();
        for _ in 0..MAX_CONCURRENT_SEARCHES {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            entered.push(entered_rx);
            releases.push(release_tx);
            hook_pairs.push((entered_tx, release_rx));
        }

        let entries_for_service = entries.clone();
        runtime
            .service(move |services| async move {
                let mut hooks = services.search.test_hooks.lock().unwrap();
                hooks.blocking_entries = Some(entries_for_service);
                hooks.in_blocking.extend(hook_pairs);
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let mut cancelled_replies = Vec::new();
        let mut tokens = Vec::new();
        for _ in 0..MAX_CONCURRENT_SEARCHES {
            let token = CancellationToken::new();
            let reply = runtime
                .search(search_req("Latency"), token.clone())
                .unwrap();
            tokens.push(token);
            cancelled_replies.push(reply);
        }
        for rx in entered {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert_eq!(entries.load(Ordering::SeqCst), MAX_CONCURRENT_SEARCHES);

        for token in tokens {
            token.cancel();
        }
        for reply in cancelled_replies {
            assert!(matches!(
                reply.receive().await,
                Err(ServiceError::Cancelled)
            ));
        }

        let queued_token = CancellationToken::new();
        let queued_reply = runtime
            .search(search_req("Latency"), queued_token.clone())
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(entries.load(Ordering::SeqCst), MAX_CONCURRENT_SEARCHES);
        queued_token.cancel();
        assert!(matches!(
            queued_reply.receive().await,
            Err(ServiceError::Cancelled)
        ));
        assert_eq!(entries.load(Ordering::SeqCst), MAX_CONCURRENT_SEARCHES);

        for tx in releases {
            let _ = tx.send(());
        }
        let next = runtime
            .search(search_req("Latency"), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(next.count, 1);
        assert_eq!(entries.load(Ordering::SeqCst), MAX_CONCURRENT_SEARCHES + 1);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn verification_does_not_clear_rebuild_pending_after_corrupt_index_recreation() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(dir.path().join("vault"));
        let phase = |search: &SearchService| search.phase.load(Ordering::Acquire);

        let search = SearchService::new(vault.clone());
        search.try_register().await.unwrap();
        assert_eq!(phase(&search), IndexPhase::Uninitialized as u8);
        search.transition(IndexPhase::Ready, false);
        assert_eq!(phase(&search), IndexPhase::Ready as u8);
        search.close().await;

        let meta = vault.join(DEFAULT_INDEX_PATH).join("meta.json");
        std::fs::write(&meta, b"{corrupt tantivy metadata").unwrap();
        let reopened = SearchService::new(vault.clone());
        reopened.try_register().await.unwrap();
        assert_eq!(phase(&reopened), IndexPhase::NeedsRebuild as u8);
        reopened.transition(IndexPhase::Ready, false);
        assert_eq!(phase(&reopened), IndexPhase::NeedsRebuild as u8);
        reopened.close().await;

        std::fs::write(&meta, b"{corrupt tantivy metadata").unwrap();
        let (runtime, ready) = RuntimeHandle::start_with(
            Profile {
                database: dir.path().join("phase.sqlite"),
            },
            Startup {
                vault: Some(vault.as_ref().clone()),
                ..Startup::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();
        runtime.sync_search().unwrap().receive().await.unwrap();
        let synced = runtime
            .submit(move |services| async move { Ok(phase(&services.search)) })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(synced, IndexPhase::Ready as u8);
        runtime.shutdown().await.unwrap();
    }
}
