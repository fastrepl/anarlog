use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anlg_search_core::{
    CollectionConfig, DEFAULT_COLLECTION_NAME, SearchDocument, SearchEngine, SearchFilters,
    SearchOptions, SearchRequest, SearchResult,
};
use chrono::DateTime;
use serde_json::{Map, Value};
use sqlx::{Connection, Row};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio_util::sync::CancellationToken;

use crate::{Result, ServiceError, Services, types::failure};

// Keep in sync with apps/desktop/src-tauri/src/search_index.rs so Tauri and GPUI share
// `<vault>/search_index` without unnecessary rebuilds.
const PROJECTION_VERSION: i64 = 4;
const BATCH_SIZE: i64 = 64;
const CHUNK_SIZE: usize = 16;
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

pub(crate) struct SearchService {
    engine: SearchEngine,
    vault: Arc<PathBuf>,
    drain_lock: tokio::sync::Mutex<()>,
    initialized: AtomicBool,
}

impl SearchService {
    pub(crate) fn new(vault: Arc<PathBuf>) -> Self {
        Self {
            engine: SearchEngine::new(),
            vault,
            drain_lock: tokio::sync::Mutex::new(()),
            initialized: AtomicBool::new(false),
        }
    }

    pub(crate) async fn try_register(&self) -> Result<()> {
        self.engine
            .register_collection_in(self.vault.as_ref(), CollectionConfig::default_collection())
            .await
            .map_err(failure)
    }

    async fn is_registered(&self) -> bool {
        self.engine
            .inner
            .read()
            .await
            .collections
            .contains_key(DEFAULT_COLLECTION_NAME)
    }

    pub(crate) async fn search(&self, mut request: SearchRequest) -> Result<SearchResult> {
        // Tantivy's `TopDocs::with_limit(0)` panics; fetch one hit for total count and clear it.
        let count_only = request.limit == 0;
        if count_only {
            request.limit = 1;
        }
        let mut result = self.engine.search(request).await.map_err(failure)?;
        if count_only {
            result.hits.clear();
        }
        Ok(result)
    }

    async fn document_count(&self) -> std::result::Result<usize, anlg_search_core::Error> {
        let result = self
            .engine
            .search(SearchRequest {
                query: String::new(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 1,
                options: SearchOptions::default(),
            })
            .await?;
        Ok(result.count)
    }

    async fn reindex(&self) -> Result<()> {
        self.engine.reindex(None).await.map_err(failure)
    }

    async fn apply_document_batch(
        &self,
        documents: Vec<SearchDocument>,
        removals: Vec<String>,
    ) -> Result<()> {
        self.engine
            .apply_document_batch(None, documents, removals)
            .await
            .map_err(failure)
    }

    /// Drops the Tantivy `IndexWriter` and readers so `<vault>/search_index/.tantivy-writer.lock`
    /// is released strictly before `ProfileLease` drops.
    pub(crate) async fn close(&self) {
        self.engine.inner.write().await.collections.clear();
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

/// Brings the Tantivy projection up to date with all already-committed SQLite changes.
pub(crate) async fn sync_now(services: &Services) -> Result<()> {
    let _guard = services.search.drain_lock.lock().await;
    if !services.search.is_registered().await {
        services.search.try_register().await?;
    }
    if !services.search.initialized.load(Ordering::Acquire) {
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

/// Runs a short SQLite step on the runtime's serialized database queue so the indexer never
/// contends with `DATABASE_POOL_SIZE = 1` or holds a connection across Tantivy disk writes.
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

    if projection_version != PROJECTION_VERSION {
        return match rebuild_locked(services).await? {
            DrainOutcome::Complete => {
                services.search.initialized.store(true, Ordering::Release);
                Ok(DrainOutcome::Complete)
            }
            DrainOutcome::Deferred => Ok(DrainOutcome::Deferred),
        };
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
        if rebuild_locked(services).await? == DrainOutcome::Deferred {
            return Ok(DrainOutcome::Deferred);
        }
    }

    services.search.initialized.store(true, Ordering::Release);
    Ok(DrainOutcome::Complete)
}

async fn rebuild_locked(services: &Services) -> Result<DrainOutcome> {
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
        let title: String = session.get("title");
        let created_at: String = session.get("created_at");
        let event_json: String = session.get("event_json");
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

    let raw_body: Option<String> = sqlx::query_scalar(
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

    let enhanced_bodies: Vec<String> = sqlx::query_scalar(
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

    let transcripts: Vec<String> = sqlx::query_scalar(
        "SELECT words_json
         FROM transcripts
         WHERE session_id = ? AND deleted_at IS NULL
         ORDER BY started_at_ms, created_at, id",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;

    let meeting_chat_messages: Vec<String> = sqlx::query_scalar(
        "SELECT body
         FROM session_documents
         WHERE session_id = ? AND kind = 'meeting_chat' AND deleted_at IS NULL
         ORDER BY sort_order, created_at, id",
    )
    .bind(id)
    .fetch_all(&mut *connection)
    .await?;

    let source_apps_json: String = session.get("source_apps_json");

    let mut content_parts = Vec::with_capacity(
        2 + enhanced_bodies.len() + meeting_chat_messages.len() + transcripts.len(),
    );
    if let Some(raw_body) = raw_body {
        content_parts.push(extract_plain_text(&raw_body));
    }
    content_parts.extend(enhanced_bodies.iter().map(|body| extract_plain_text(body)));
    content_parts.extend(
        meeting_chat_messages
            .iter()
            .map(|message| flatten_meeting_chat(message)),
    );
    content_parts.extend(
        transcripts
            .iter()
            .map(|transcript| flatten_transcript(transcript)),
    );
    content_parts.push(flatten_source_apps(&source_apps_json));

    let title: String = session.get("title");
    let created_at: String = session.get("created_at");
    let event_json: String = session.get("event_json");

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

    let name: String = human.get("name");
    let email: String = human.get("email");
    let job_title: String = human.get("job_title");
    let linkedin_username: String = human.get("linkedin_username");
    let created_at: String = human.get("created_at");
    let memo: String = human.get("memo");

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

    let name: String = organization.get("name");
    let created_at: String = organization.get("created_at");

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

        // Wait for the background change_notifier + 250ms debounce loop to index all 4 entities
        // without forcing sync.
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

        // Unlocked session indexes TipTap, transcript, meeting_chat, and source_apps.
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

        // Locked session indexes title only, never body content.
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

        // Filter by doc_type and CreatedAtFilter (uses event started_at for s1: 2026-02-01T10:00:00Z).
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

        // Humans and organizations are searchable.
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

        // Zero limit returns count without panicking.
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

        // Soft-deleting removes the entity from the index.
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

        // Shut down and immediately re-open the same profile; Tantivy's writer lock must already
        // be released before ProfileLease drops, and the persisted index must stay intact.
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
}
