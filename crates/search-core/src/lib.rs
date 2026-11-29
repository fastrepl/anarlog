mod error;
mod ext;
mod query;
mod schema;
mod tokenizer;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tantivy::schema::Schema;
use tantivy::{Index, IndexReader, IndexWriter};
use tokio::sync::RwLock;

pub use error::{Error, Result};
pub use ext::{
    detect_language, escape_literal_query, is_index_corruption, parse_query_parts,
    truncate_utf8_boundary,
};
pub use query::build_created_at_range_query;
pub use schema::{SchemaFields, build_schema, extract_search_document, get_fields, try_get_fields};
pub use tokenizer::{get_tokenizer_name_for_language, register_tokenizers};

pub const SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_COLLECTION_NAME: &str = "default";
pub const DEFAULT_INDEX_PATH: &str = "search_index";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchDocument {
    pub id: String,
    pub doc_type: String,
    pub language: Option<String>,
    pub title: String,
    pub content: String,
    pub created_at: i64,
    #[serde(default)]
    pub facets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct Snippet {
    pub fragment: String,
    pub highlights: Vec<HighlightRange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct HighlightRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchHit {
    pub score: f32,
    pub document: SearchDocument,
    pub title_snippet: Option<Snippet>,
    pub content_snippet: Option<Snippet>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CreatedAtFilter {
    pub gte: Option<i64>,
    pub lte: Option<i64>,
    pub gt: Option<i64>,
    pub lt: Option<i64>,
    pub eq: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchFilters {
    pub created_at: Option<CreatedAtFilter>,
    pub doc_type: Option<String>,
    pub facet: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchOptions {
    pub fuzzy: Option<bool>,
    pub distance: Option<u8>,
    pub snippets: Option<bool>,
    pub snippet_max_chars: Option<usize>,
    pub phrase_slop: Option<u32>,
}

fn default_limit() -> usize {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SearchRequest {
    pub query: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub filters: SearchFilters,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub options: SearchOptions,
}

#[derive(Clone)]
pub struct CollectionConfig {
    pub name: String,
    pub path: String,
    pub schema_builder: fn() -> Schema,
    pub schema_version: u32,
}

impl CollectionConfig {
    pub fn default_collection() -> Self {
        Self {
            name: DEFAULT_COLLECTION_NAME.to_string(),
            path: DEFAULT_INDEX_PATH.to_string(),
            schema_builder: schema::build_schema,
            schema_version: SCHEMA_VERSION,
        }
    }
}

pub struct CollectionIndex {
    pub schema: Schema,
    pub index: Index,
    pub reader: IndexReader,
    pub writer: IndexWriter,
}

#[derive(Default)]
pub struct IndexStateInner {
    pub collections: HashMap<String, CollectionIndex>,
}

pub struct IndexState {
    pub inner: RwLock<IndexStateInner>,
}

impl Default for IndexState {
    fn default() -> Self {
        Self {
            inner: RwLock::new(IndexStateInner::default()),
        }
    }
}

pub type SearchEngine = IndexState;

// Registration can fail transiently (e.g. a stale writer lock from a
// crashed instance); without the collection, search is dead for the whole
// process lifetime, so retry with capped backoff until it lands. Log the
// first failure loudly, then keep retries at debug level.
pub async fn register_with_retry<E, F, Fut>(attempt: F)
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(), E>>,
{
    register_with_retry_delay(attempt, std::time::Duration::from_secs(5)).await
}

pub async fn register_with_retry_delay<E, F, Fut>(
    mut attempt: F,
    initial_delay: std::time::Duration,
) where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(), E>>,
{
    let max_delay = std::time::Duration::from_secs(300);
    let mut delay = initial_delay.min(max_delay);
    let mut logged_error = false;
    loop {
        match attempt().await {
            Ok(()) => return,
            Err(e) => {
                if logged_error {
                    tracing::debug!(
                        "Default collection still unavailable: {}; retrying in {:?}",
                        e,
                        delay
                    );
                } else {
                    tracing::error!(
                        "Failed to register default collection: {}; retrying in {:?}",
                        e,
                        delay
                    );
                    logged_error = true;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(max_delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_retries_until_success() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        register_with_retry_delay(
            {
                let attempts = attempts.clone();
                move || {
                    let attempts = attempts.clone();
                    async move {
                        if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                            Err(Error::IndexNotInitialized)
                        } else {
                            Ok(())
                        }
                    }
                }
            },
            std::time::Duration::from_millis(1),
        )
        .await;

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }
}
