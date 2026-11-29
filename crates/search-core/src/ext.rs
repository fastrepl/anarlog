use std::collections::HashSet;
use std::path::Path;

use tantivy::collector::{Count, TopDocs};
use tantivy::directory::error::OpenReadError;
use tantivy::indexer::IndexWriterOptions;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, PhraseQuery, Query, QueryParser,
    TermQuery, TermSetQuery,
};
use tantivy::schema::{Facet, IndexRecordOption, Schema};
use tantivy::snippet::SnippetGenerator;
use tantivy::{DateTime, Index, Order, ReloadPolicy, TantivyDocument, TantivyError, Term};

use crate::query::build_created_at_range_query;
use crate::schema::{SchemaFields, extract_search_document, get_fields, try_get_fields};
use crate::tokenizer::register_tokenizers;
use crate::{
    CollectionConfig, CollectionIndex, CreatedAtFilter, HighlightRange, IndexState, SearchDocument,
    SearchHit, SearchRequest, SearchResult, Snippet,
};

/// Returns `true` only for confirmed on-disk index corruption or schema mismatch, leaving
/// transient lock, permission, and I/O errors to normal retry backoff.
pub fn is_index_corruption(error: &crate::Error) -> bool {
    matches!(
        error,
        crate::Error::Tantivy(
            TantivyError::DataCorruption(_)
                | TantivyError::IncompatibleIndex(_)
                | TantivyError::SchemaError(_)
                | TantivyError::FieldNotFound(_)
                | TantivyError::OpenReadError(
                    OpenReadError::FileDoesNotExist(_) | OpenReadError::IncompatibleIndex(_)
                )
        )
    )
}

/// Encodes each whitespace-delimited token as a quoted Tantivy literal term so punctuation
/// (such as `.` or `:`) and boolean operators (`AND`, `OR`, `NOT`, `IN`, `TO`) match literally
/// without retaining unquoted backslashes in n-gram terms.
pub fn escape_literal_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for (index, token) in input.split_whitespace().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push('"');
        for ch in token.chars() {
            if matches!(ch, '"' | '\\') {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
    }
    out
}

fn create_index_writer(index: &Index) -> tantivy::Result<tantivy::IndexWriter> {
    index.writer_with_options(
        IndexWriterOptions::builder()
            .num_worker_threads(1)
            .num_merge_threads(1)
            .build(),
    )
}

pub fn detect_language(text: &str) -> anlg_language::Language {
    anlg_language::detect(text)
}

pub fn parse_query_parts(query: &str) -> (Vec<&str>, Vec<&str>) {
    let mut phrases = Vec::new();
    let mut regular_terms = Vec::new();
    let mut in_quote = false;
    let mut quote_start = 0;
    let mut current_start = 0;

    for (byte_idx, ch) in query.char_indices() {
        if ch == '"' {
            if in_quote {
                let phrase = &query[quote_start..byte_idx];
                if !phrase.trim().is_empty() {
                    phrases.push(phrase.trim());
                }
                in_quote = false;
                current_start = byte_idx + ch.len_utf8();
            } else {
                let before = &query[current_start..byte_idx];
                for term in before.split_whitespace() {
                    if !term.is_empty() {
                        regular_terms.push(term);
                    }
                }
                in_quote = true;
                quote_start = byte_idx + ch.len_utf8();
            }
        }
    }

    if in_quote {
        let phrase = &query[quote_start..];
        if !phrase.trim().is_empty() {
            phrases.push(phrase.trim());
        }
    } else {
        let remaining = &query[current_start..];
        for term in remaining.split_whitespace() {
            if !term.is_empty() {
                regular_terms.push(term);
            }
        }
    }

    (phrases, regular_terms)
}

/// Truncates `text` to at most `max_bytes` bytes without splitting a UTF-8 code point.
pub fn truncate_utf8_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn build_tantivy_document(fields: &SchemaFields, document: &SearchDocument) -> TantivyDocument {
    let mut doc = TantivyDocument::new();
    doc.add_text(fields.id, &document.id);
    doc.add_text(fields.doc_type, &document.doc_type);
    doc.add_text(fields.language, document.language.as_deref().unwrap_or(""));
    doc.add_text(fields.title, &document.title);
    doc.add_text(fields.content, &document.content);
    doc.add_date(
        fields.created_at,
        DateTime::from_timestamp_millis(document.created_at),
    );

    for facet_path in &document.facets {
        if let Ok(facet) = Facet::from_text(facet_path) {
            doc.add_facet(fields.facets, facet);
        }
    }

    doc
}

fn build_snippet(generator: &SnippetGenerator, doc: &TantivyDocument) -> Snippet {
    let snippet = generator.snippet_from_doc(doc);
    let fragment = snippet.fragment().to_string();
    let highlights = snippet
        .highlighted()
        .iter()
        .filter(|range| {
            range.start <= range.end
                && range.end <= fragment.len()
                && fragment.is_char_boundary(range.start)
                && fragment.is_char_boundary(range.end)
        })
        .map(|range| HighlightRange {
            start: range.start,
            end: range.end,
        })
        .collect();
    Snippet {
        fragment,
        highlights,
    }
}

fn resolve_collection_name(collection: Option<String>) -> String {
    collection.unwrap_or_else(|| crate::DEFAULT_COLLECTION_NAME.to_string())
}

fn escape_field_colons(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 4);
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in query.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            out.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
            continue;
        }
        if ch == ':' && !in_quotes {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn build_text_query(
    index: &Index,
    fields: &SchemaFields,
    query: &str,
    use_fuzzy: bool,
    distance: u8,
    phrase_slop: u32,
    include_content: bool,
) -> crate::Result<Box<dyn Query>> {
    // Title boost factor (3x) to match Orama's title:3, content:1 behavior
    const TITLE_BOOST: f32 = 3.0;

    if use_fuzzy {
        let (phrases, regular_terms) = parse_query_parts(query);
        let mut term_queries: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        for phrase in phrases {
            let words: Vec<&str> = phrase.split_whitespace().collect();
            if words.len() > 1 {
                let title_terms: Vec<Term> = words
                    .iter()
                    .map(|w| Term::from_field_text(fields.title, w))
                    .collect();
                let mut title_phrase = PhraseQuery::new(title_terms);
                title_phrase.set_slop(phrase_slop);
                let boosted_title: Box<dyn Query> =
                    Box::new(BoostQuery::new(Box::new(title_phrase), TITLE_BOOST));

                if include_content {
                    let content_terms: Vec<Term> = words
                        .iter()
                        .map(|w| Term::from_field_text(fields.content, w))
                        .collect();
                    let mut content_phrase = PhraseQuery::new(content_terms);
                    content_phrase.set_slop(phrase_slop);
                    let phrase_field_query = BooleanQuery::new(vec![
                        (Occur::Should, boosted_title),
                        (Occur::Should, Box::new(content_phrase)),
                    ]);
                    term_queries.push((Occur::Must, Box::new(phrase_field_query)));
                } else {
                    term_queries.push((Occur::Must, boosted_title));
                }
            } else if !words.is_empty() {
                let word = words[0];
                let title_fuzzy =
                    FuzzyTermQuery::new(Term::from_field_text(fields.title, word), distance, true);
                let boosted_title: Box<dyn Query> =
                    Box::new(BoostQuery::new(Box::new(title_fuzzy), TITLE_BOOST));

                if include_content {
                    let content_fuzzy = FuzzyTermQuery::new(
                        Term::from_field_text(fields.content, word),
                        distance,
                        true,
                    );
                    let term_field_query = BooleanQuery::new(vec![
                        (Occur::Should, boosted_title),
                        (Occur::Should, Box::new(content_fuzzy)),
                    ]);
                    term_queries.push((Occur::Must, Box::new(term_field_query)));
                } else {
                    term_queries.push((Occur::Must, boosted_title));
                }
            }
        }

        for term in regular_terms {
            let title_fuzzy =
                FuzzyTermQuery::new(Term::from_field_text(fields.title, term), distance, true);
            let boosted_title: Box<dyn Query> =
                Box::new(BoostQuery::new(Box::new(title_fuzzy), TITLE_BOOST));

            if include_content {
                let content_fuzzy = FuzzyTermQuery::new(
                    Term::from_field_text(fields.content, term),
                    distance,
                    true,
                );
                let term_field_query = BooleanQuery::new(vec![
                    (Occur::Should, boosted_title),
                    (Occur::Should, Box::new(content_fuzzy)),
                ]);
                term_queries.push((Occur::Must, Box::new(term_field_query)));
            } else {
                term_queries.push((Occur::Must, boosted_title));
            }
        }

        Ok(Box::new(BooleanQuery::new(term_queries)))
    } else if include_content {
        let query_parser = QueryParser::for_index(index, vec![fields.title, fields.content]);
        Ok(query_parser.parse_query(query)?)
    } else {
        let query_parser = QueryParser::for_index(index, vec![fields.title]);
        let sanitized = escape_field_colons(query);
        Ok(query_parser.parse_query_lenient(&sanitized).0)
    }
}

impl IndexState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register_collection_in(
        &self,
        base_dir: &Path,
        config: CollectionConfig,
    ) -> crate::Result<()> {
        let index_path = base_dir.join(&config.path);
        let version_path = index_path.join("schema_version");

        std::fs::create_dir_all(&index_path)?;

        let mut guard = self.inner.write().await;

        if guard.collections.contains_key(&config.name) {
            tracing::debug!("Collection '{}' already registered", config.name);
            return Ok(());
        }

        let schema = (config.schema_builder)();
        try_get_fields(&schema)?;

        let needs_reindex = if index_path.join("meta.json").exists() {
            let stored_version = std::fs::read_to_string(&version_path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            stored_version != config.schema_version
        } else {
            false
        };

        let index = if index_path.join("meta.json").exists() && !needs_reindex {
            let opened = Index::open_in_dir(&index_path)?;
            try_get_fields(&opened.schema())?;
            opened
        } else {
            if needs_reindex {
                tracing::debug!(
                    "Schema version changed for collection '{}', re-creating index",
                    config.name
                );
                std::fs::remove_dir_all(&index_path)?;
                std::fs::create_dir_all(&index_path)?;
            }
            Index::create_in_dir(&index_path, schema.clone())?
        };

        std::fs::write(&version_path, config.schema_version.to_string())?;

        register_tokenizers(&index);

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;

        let writer = create_index_writer(&index)?;

        let collection_index = CollectionIndex {
            schema,
            index,
            reader,
            writer,
        };

        guard
            .collections
            .insert(config.name.clone(), collection_index);

        tracing::debug!(
            "Tantivy collection '{}' registered at {:?} (version: {})",
            config.name,
            index_path,
            config.schema_version
        );
        Ok(())
    }

    pub async fn register_collection_in_ram(
        &self,
        name: impl Into<String>,
        schema_builder: fn() -> Schema,
    ) -> crate::Result<()> {
        let name = name.into();
        let mut guard = self.inner.write().await;
        if guard.collections.contains_key(&name) {
            return Ok(());
        }
        let schema = schema_builder();
        try_get_fields(&schema)?;
        let index = Index::create_in_ram(schema.clone());
        register_tokenizers(&index);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let writer = create_index_writer(&index)?;
        guard.collections.insert(
            name,
            CollectionIndex {
                schema,
                index,
                reader,
                writer,
            },
        );
        Ok(())
    }

    pub async fn reload(&self, collection: Option<String>) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let guard = self.inner.read().await;
        let collection_index = guard
            .collections
            .get(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;
        collection_index.reader.reload()?;
        Ok(())
    }

    pub async fn search(&self, request: SearchRequest) -> crate::Result<SearchResult> {
        self.search_with_locked_sessions(request, &HashSet::new())
            .await
    }

    pub async fn search_with_locked_sessions(
        &self,
        request: SearchRequest,
        locked_session_ids: &HashSet<String>,
    ) -> crate::Result<SearchResult> {
        let collection_name = resolve_collection_name(request.collection);
        let guard = self.inner.read().await;

        let collection_index = guard
            .collections
            .get(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let schema = &collection_index.schema;
        let index = &collection_index.index;
        let reader = &collection_index.reader;

        let fields = get_fields(schema);
        let searcher = reader.searcher();

        let use_fuzzy = request.options.fuzzy.unwrap_or(false);
        let phrase_slop = request.options.phrase_slop.unwrap_or(0);
        let has_query = !request.query.trim().is_empty();
        let enforce_locked = !locked_session_ids.is_empty()
            && request
                .filters
                .doc_type
                .as_deref()
                .is_none_or(|doc_type| doc_type == "session");

        let mut combined_query: Box<dyn Query> = if !has_query {
            Box::new(AllQuery)
        } else {
            let text_query = build_text_query(
                index,
                &fields,
                &request.query,
                use_fuzzy,
                request.options.distance.unwrap_or(1),
                phrase_slop,
                true,
            )?;

            if enforce_locked {
                let title_only_query = build_text_query(
                    index,
                    &fields,
                    &request.query,
                    use_fuzzy,
                    request.options.distance.unwrap_or(1),
                    phrase_slop,
                    false,
                )?;
                let locked_sessions_query: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
                    (
                        Occur::Must,
                        Box::new(TermQuery::new(
                            Term::from_field_text(fields.doc_type, "session"),
                            IndexRecordOption::Basic,
                        )),
                    ),
                    (
                        Occur::Must,
                        Box::new(TermSetQuery::new(
                            locked_session_ids
                                .iter()
                                .map(|id| Term::from_field_text(fields.id, id)),
                        )),
                    ),
                ]));
                let unlocked_branch = BooleanQuery::new(vec![
                    (Occur::Must, text_query),
                    (Occur::MustNot, locked_sessions_query.box_clone()),
                ]);
                let locked_branch = BooleanQuery::new(vec![
                    (Occur::Must, title_only_query),
                    (Occur::Must, locked_sessions_query),
                ]);
                Box::new(BooleanQuery::new(vec![
                    (Occur::Should, Box::new(unlocked_branch)),
                    (Occur::Should, Box::new(locked_branch)),
                ]))
            } else {
                text_query
            }
        };

        if let Some(ref created_at_filter) = request.filters.created_at {
            let range_query = build_created_at_range_query(fields.created_at, created_at_filter);
            if let Some(rq) = range_query {
                combined_query = Box::new(BooleanQuery::new(vec![
                    (Occur::Must, combined_query),
                    (Occur::Must, rq),
                ]));
            }
        }

        if let Some(ref doc_type) = request.filters.doc_type {
            let doc_type_term = Term::from_field_text(fields.doc_type, doc_type);
            let doc_type_query = TermQuery::new(doc_type_term, IndexRecordOption::Basic);
            combined_query = Box::new(BooleanQuery::new(vec![
                (Occur::Must, combined_query),
                (Occur::Must, Box::new(doc_type_query)),
            ]));
        }

        if let Some(ref facet_path) = request.filters.facet
            && let Ok(facet) = Facet::from_text(facet_path)
        {
            let facet_term = Term::from_facet(fields.facets, &facet);
            let facet_query = TermQuery::new(facet_term, IndexRecordOption::Basic);
            combined_query = Box::new(BooleanQuery::new(vec![
                (Occur::Must, combined_query),
                (Occur::Must, Box::new(facet_query)),
            ]));
        }

        if request.limit == 0 {
            let count = searcher.search(&combined_query, &Count)?;
            return Ok(SearchResult {
                hits: Vec::new(),
                count,
            });
        }

        let generate_snippets = request.options.snippets.unwrap_or(false);
        let snippet_max_chars = request.options.snippet_max_chars.unwrap_or(150);

        let (title_snippet_gen, content_snippet_gen) = if generate_snippets {
            let mut title_gen =
                SnippetGenerator::create(&searcher, &*combined_query, fields.title)?;
            title_gen.set_max_num_chars(snippet_max_chars);

            let mut content_gen =
                SnippetGenerator::create(&searcher, &*combined_query, fields.content)?;
            content_gen.set_max_num_chars(snippet_max_chars);

            (Some(title_gen), Some(content_gen))
        } else {
            (None, None)
        };

        let make_hit = |score: f32, retrieved_doc: &TantivyDocument| -> Option<SearchHit> {
            let mut search_doc = extract_search_document(schema, &fields, retrieved_doc)?;
            let is_locked = enforce_locked
                && search_doc.doc_type == "session"
                && locked_session_ids.contains(&search_doc.id);
            let title_snippet = title_snippet_gen
                .as_ref()
                .map(|generator| build_snippet(generator, retrieved_doc));
            let content_snippet = if is_locked {
                search_doc.content.clear();
                None
            } else {
                content_snippet_gen
                    .as_ref()
                    .map(|generator| build_snippet(generator, retrieved_doc))
            };
            Some(SearchHit {
                score,
                document: search_doc,
                title_snippet,
                content_snippet,
            })
        };

        if !has_query {
            let (top_docs, count) = searcher.search(
                &combined_query,
                &(
                    TopDocs::with_limit(request.limit)
                        .order_by_fast_field::<DateTime>("created_at", Order::Desc),
                    Count,
                ),
            )?;

            let mut hits = Vec::with_capacity(top_docs.len());
            let mut tie_overflow = false;
            if top_docs.len() == request.limit
                && count > request.limit
                && let Some((boundary_ts, _)) = top_docs.last().copied()
            {
                let boundary_in_top = top_docs.iter().filter(|(ts, _)| *ts == boundary_ts).count();
                if let Some(eq_query) = build_created_at_range_query(
                    fields.created_at,
                    &CreatedAtFilter {
                        eq: Some(boundary_ts.into_timestamp_millis()),
                        ..Default::default()
                    },
                ) {
                    let boundary_query: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
                        (Occur::Must, combined_query.box_clone()),
                        (Occur::Must, eq_query),
                    ]));
                    let boundary_total = searcher.search(&boundary_query, &Count)?;
                    if boundary_total > boundary_in_top {
                        tie_overflow = true;
                        for (ts, doc_address) in &top_docs {
                            if *ts > boundary_ts {
                                let retrieved_doc: TantivyDocument = searcher.doc(*doc_address)?;
                                if let Some(hit) = make_hit(1.0, &retrieved_doc) {
                                    hits.push(hit);
                                }
                            }
                        }
                        let boundary_docs = searcher.search(
                            &boundary_query,
                            &TopDocs::with_limit(boundary_total.min(100_000)),
                        )?;
                        let mut boundary_hits = Vec::with_capacity(boundary_docs.len());
                        for (_, doc_address) in boundary_docs {
                            let retrieved_doc: TantivyDocument = searcher.doc(doc_address)?;
                            if let Some(hit) = make_hit(1.0, &retrieved_doc) {
                                boundary_hits.push(hit);
                            }
                        }
                        boundary_hits.sort_by(|a, b| a.document.id.cmp(&b.document.id));
                        let remaining = request.limit.saturating_sub(hits.len());
                        hits.extend(boundary_hits.into_iter().take(remaining));
                    }
                }
            }

            if !tie_overflow {
                for (_, doc_address) in top_docs {
                    let retrieved_doc: TantivyDocument = searcher.doc(doc_address)?;
                    if let Some(hit) = make_hit(1.0, &retrieved_doc) {
                        hits.push(hit);
                    }
                }
            }

            hits.sort_by(|a, b| {
                b.document
                    .created_at
                    .cmp(&a.document.created_at)
                    .then_with(|| a.document.id.cmp(&b.document.id))
            });
            hits.truncate(request.limit);
            return Ok(SearchResult { hits, count });
        }

        let (top_docs, count) = searcher.search(
            &combined_query,
            &(TopDocs::with_limit(request.limit), Count),
        )?;

        let mut hits = Vec::with_capacity(top_docs.len());
        for (score, doc_address) in top_docs {
            let retrieved_doc: TantivyDocument = searcher.doc(doc_address)?;
            if let Some(hit) = make_hit(score, &retrieved_doc) {
                hits.push(hit);
            }
        }

        Ok(SearchResult { hits, count })
    }

    pub async fn reindex(&self, collection: Option<String>) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        collection_index.writer.delete_all_documents()?;
        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            "Reindex completed for collection '{}'. Index cleared and ready for new documents. Fields: {:?}",
            collection_name,
            fields.id
        );

        Ok(())
    }

    pub async fn add_document(
        &self,
        collection: Option<String>,
        document: SearchDocument,
    ) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        let doc = build_tantivy_document(&fields, &document);

        collection_index.writer.add_document(doc)?;
        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            "Added document '{}' to collection '{}'",
            document.id,
            collection_name
        );

        Ok(())
    }

    pub async fn update_document(
        &self,
        collection: Option<String>,
        document: SearchDocument,
    ) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        let id_term = Term::from_field_text(fields.id, &document.id);
        collection_index.writer.delete_term(id_term);

        let doc = build_tantivy_document(&fields, &document);
        collection_index.writer.add_document(doc)?;
        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            "Updated document '{}' in collection '{}'",
            document.id,
            collection_name
        );

        Ok(())
    }

    pub async fn update_documents(
        &self,
        collection: Option<String>,
        documents: Vec<SearchDocument>,
    ) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        let count = documents.len();

        for document in documents {
            let id_term = Term::from_field_text(fields.id, &document.id);
            collection_index.writer.delete_term(id_term);

            let doc = build_tantivy_document(&fields, &document);
            collection_index.writer.add_document(doc)?;
        }

        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            "Updated {} documents in collection '{}'",
            count,
            collection_name
        );

        Ok(())
    }

    pub async fn apply_document_batch(
        &self,
        collection: Option<String>,
        documents: Vec<SearchDocument>,
        removals: Vec<String>,
    ) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        let updated_count = documents.len();
        let removed_count = removals.len();

        for id in removals {
            collection_index
                .writer
                .delete_term(Term::from_field_text(fields.id, &id));
        }

        for document in documents {
            collection_index
                .writer
                .delete_term(Term::from_field_text(fields.id, &document.id));

            let doc = build_tantivy_document(&fields, &document);
            collection_index.writer.add_document(doc)?;
        }

        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            updated_count,
            removed_count,
            collection = collection_name,
            "applied search document batch"
        );

        Ok(())
    }

    pub async fn remove_document(
        &self,
        collection: Option<String>,
        id: String,
    ) -> crate::Result<()> {
        let collection_name = resolve_collection_name(collection);
        let mut guard = self.inner.write().await;

        let collection_index = guard
            .collections
            .get_mut(&collection_name)
            .ok_or_else(|| crate::Error::CollectionNotFound(collection_name.clone()))?;

        let fields = get_fields(&collection_index.schema);
        let id_term = Term::from_field_text(fields.id, &id);
        collection_index.writer.delete_term(id_term);
        collection_index.writer.commit()?;
        collection_index.reader.reload()?;

        tracing::debug!(
            "Removed document '{}' from collection '{}'",
            id,
            collection_name
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::build_schema;
    use crate::tokenizer::get_tokenizer_name_for_language;
    use crate::{CreatedAtFilter, SearchFilters, SearchOptions};
    use tantivy::schema::{STORED, Schema, TEXT};

    fn sample_doc(id: &str, title: &str, content: &str, created_at: i64) -> SearchDocument {
        SearchDocument {
            id: id.to_string(),
            doc_type: "session".to_string(),
            language: Some("en".to_string()),
            title: title.to_string(),
            content: content.to_string(),
            created_at,
            facets: vec!["/workspace/team".to_string()],
        }
    }

    #[test]
    fn test_detect_language_tokenizer_integration() {
        let text = "The quick brown fox jumps over the lazy dog.";
        let lang = detect_language(text);
        let tokenizer_name = get_tokenizer_name_for_language(&lang);
        assert_eq!(tokenizer_name, "lang_en");
    }

    #[test]
    fn creates_a_minimum_budget_single_threaded_writer() {
        let mut schema = Schema::builder();
        schema.add_text_field("content", TEXT | STORED);
        let index = Index::create_in_ram(schema.build());

        create_index_writer(&index).unwrap();
    }

    #[test]
    fn parse_query_parts_handles_multibyte_utf8_boundaries() {
        let (phrases, terms) = parse_query_parts("회의록 \"제품 로드맵\" 🚀 \"café résumé\" 끝");
        assert_eq!(phrases, vec!["제품 로드맵", "café résumé"]);
        assert_eq!(terms, vec!["회의록", "🚀", "끝"]);

        let (unclosed_phrases, unclosed_terms) = parse_query_parts("日本語 \"未閉鎖 フレーズ");
        assert_eq!(unclosed_phrases, vec!["未閉鎖 フレーズ"]);
        assert_eq!(unclosed_terms, vec!["日本語"]);
    }

    #[test]
    fn truncate_utf8_boundary_never_splits_multibyte_chars() {
        let text = "회의록🚀café";
        assert_eq!(truncate_utf8_boundary(text, 0), "");
        assert_eq!(truncate_utf8_boundary(text, 2), "");
        assert_eq!(truncate_utf8_boundary(text, 3), "회");
        assert_eq!(truncate_utf8_boundary(text, 10), "회의록");
        assert_eq!(truncate_utf8_boundary(text, 13), "회의록🚀");
        assert_eq!(truncate_utf8_boundary(text, 100), text);
    }

    #[tokio::test]
    async fn index_query_update_delete_and_batch_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let state = IndexState::new();
        state
            .register_collection_in(dir.path(), CollectionConfig::default_collection())
            .await
            .unwrap();

        state
            .add_document(
                None,
                sample_doc(
                    "s1",
                    "Quarterly Planning",
                    "We aligned on roadmap milestones and launch goals.",
                    1_000,
                ),
            )
            .await
            .unwrap();
        state
            .add_document(
                None,
                sample_doc("s2", "Standup", "Quick bug triage and deployment.", 2_000),
            )
            .await
            .unwrap();

        let result = state
            .search(SearchRequest {
                query: "roadmap".to_string(),
                collection: None,
                filters: SearchFilters {
                    doc_type: Some("session".to_string()),
                    created_at: Some(CreatedAtFilter {
                        gte: Some(500),
                        lte: Some(1_500),
                        ..Default::default()
                    }),
                    facet: Some("/workspace/team".to_string()),
                },
                limit: 10,
                options: SearchOptions {
                    snippets: Some(true),
                    snippet_max_chars: Some(80),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.hits[0].document.id, "s1");
        assert!(result.hits[0].content_snippet.is_some());

        // Update replaces prior content for s1.
        state
            .update_document(
                None,
                sample_doc("s1", "Quarterly Planning", "Budget finalized.", 1_000),
            )
            .await
            .unwrap();
        let old = state
            .search(SearchRequest {
                query: "roadmap".to_string(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(old.count, 0);

        let updated = state
            .search(SearchRequest {
                query: "budget".to_string(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(updated.count, 1);
        assert_eq!(updated.hits[0].document.id, "s1");

        // Batch upsert + removal.
        state
            .apply_document_batch(
                None,
                vec![sample_doc(
                    "s3",
                    "Design Review",
                    "Typography specs.",
                    3_000,
                )],
                vec!["s2".to_string()],
            )
            .await
            .unwrap();
        let all = state
            .search(SearchRequest {
                query: String::new(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(all.count, 2);

        state.remove_document(None, "s1".to_string()).await.unwrap();
        let after_remove = state
            .search(SearchRequest {
                query: "budget".to_string(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(after_remove.count, 0);

        state.reindex(None).await.unwrap();
        let after_reindex = state
            .search(SearchRequest {
                query: String::new(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(after_reindex.count, 0);
    }

    #[tokio::test]
    async fn fuzzy_query_and_snippets_handle_multibyte_utf8_without_panicking() {
        let state = IndexState::new();
        state
            .register_collection_in_ram("default", build_schema)
            .await
            .unwrap();

        state
            .add_document(
                None,
                sample_doc(
                    "ko-1",
                    "제품 회의록 🚀",
                    "오늘 회의에서는 카페 ☕ 론칭 일정과 다국어 검색을 논의했습니다.",
                    1_000,
                ),
            )
            .await
            .unwrap();

        // Fuzzy search with multi-byte UTF-8 before and inside quotes previously panicked in
        // `parse_query_parts` by slicing `&str` with character indices instead of byte indices.
        let fuzzy_result = state
            .search(SearchRequest {
                query: "회의 \"론칭 일정\" 카페".to_string(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions {
                    fuzzy: Some(true),
                    snippets: Some(true),
                    snippet_max_chars: Some(40),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        for hit in &fuzzy_result.hits {
            if let Some(snippet) = &hit.content_snippet {
                for range in &snippet.highlights {
                    assert!(snippet.fragment.is_char_boundary(range.start));
                    assert!(snippet.fragment.is_char_boundary(range.end));
                }
            }
        }

        let standard_result = state
            .search(SearchRequest {
                query: "회의록".to_string(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions {
                    snippets: Some(true),
                    snippet_max_chars: Some(24),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        assert_eq!(standard_result.count, 1);
        let snippet = standard_result.hits[0].title_snippet.as_ref().unwrap();
        assert!(!snippet.highlights.is_empty());
        for range in &snippet.highlights {
            assert!(snippet.fragment.is_char_boundary(range.start));
            assert!(snippet.fragment.is_char_boundary(range.end));
            let _ = &snippet.fragment[range.start..range.end];
        }
    }

    #[tokio::test]
    async fn register_collection_in_ram_rejects_incompatible_schema() {
        fn partial_schema() -> Schema {
            let mut schema = Schema::builder();
            schema.add_text_field("content", TEXT | STORED);
            schema.build()
        }

        let state = IndexState::new();
        let err = state
            .register_collection_in_ram("partial", partial_schema)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::Error::Tantivy(tantivy::TantivyError::FieldNotFound(_))
        ));

        let missing = state
            .search(SearchRequest {
                query: "test".to_string(),
                collection: Some("partial".to_string()),
                filters: SearchFilters::default(),
                limit: 10,
                options: SearchOptions::default(),
            })
            .await
            .unwrap_err();
        assert!(matches!(missing, crate::Error::CollectionNotFound(_)));

        state
            .register_collection_in_ram("default", build_schema)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn empty_query_selects_newest_documents_above_limit_with_stable_id_tie_breaker() {
        let state = IndexState::new();
        state
            .register_collection_in_ram("default", build_schema)
            .await
            .unwrap();

        let mut docs = Vec::with_capacity(125);
        for i in 0..120 {
            docs.push(sample_doc(
                &format!("older-{i:03}"),
                "Meeting",
                "Notes",
                1_000 + i as i64,
            ));
        }
        // Insert newest meetings last (higher doc addresses) including a timestamp tie.
        docs.push(sample_doc("newest-top", "Newest", "Notes", 9_000));
        for id in ["tie-d", "tie-b", "tie-c", "tie-a"] {
            docs.push(sample_doc(id, "Tied", "Notes", 8_000));
        }
        state
            .apply_document_batch(None, docs, Vec::new())
            .await
            .unwrap();

        let result = state
            .search(SearchRequest {
                query: String::new(),
                collection: None,
                filters: SearchFilters::default(),
                limit: 3,
                options: SearchOptions::default(),
            })
            .await
            .unwrap();
        assert_eq!(result.count, 125);
        let ids: Vec<&str> = result
            .hits
            .iter()
            .map(|hit| hit.document.id.as_str())
            .collect();
        assert_eq!(ids, vec!["newest-top", "tie-a", "tie-b"]);
    }

    #[tokio::test]
    async fn escape_literal_query_matches_dots_colons_quotes_and_operators_literally() {
        let state = IndexState::new();
        state
            .register_collection_in_ram("default", build_schema)
            .await
            .unwrap();
        state
            .apply_document_batch(
                None,
                vec![
                    sample_doc("s1", "Client:Roadmap", "Q4 goals", 1_000),
                    sample_doc("s2", "AND gate review", "Hardware", 2_000),
                    sample_doc("s3", "Q4.2026", "Quarterly planning", 3_000),
                    sample_doc("s4", r#"Quote "Alpha" \ Path"#, "Notes", 4_000),
                ],
                Vec::new(),
            )
            .await
            .unwrap();

        for (query, expected_id) in [
            ("Client:Roadmap", "s1"),
            ("AND", "s2"),
            ("Q4.2026", "s3"),
            (r#""Alpha""#, "s4"),
            (r#"\"#, "s4"),
        ] {
            let result = state
                .search(SearchRequest {
                    query: escape_literal_query(query),
                    collection: None,
                    filters: SearchFilters::default(),
                    limit: 10,
                    options: SearchOptions::default(),
                })
                .await
                .unwrap();
            assert_eq!(result.count, 1, "query={query}");
            assert_eq!(result.hits[0].document.id, expected_id, "query={query}");
        }

        // Locked session titles still match dotted literal queries through the title-only branch.
        let locked = HashSet::from(["s3".to_string()]);
        let locked_dot = state
            .search_with_locked_sessions(
                SearchRequest {
                    query: escape_literal_query("Q4.2026"),
                    collection: None,
                    filters: SearchFilters::default(),
                    limit: 10,
                    options: SearchOptions::default(),
                },
                &locked,
            )
            .await
            .unwrap();
        assert_eq!(locked_dot.count, 1);
        assert_eq!(locked_dot.hits[0].document.id, "s3");
        assert!(locked_dot.hits[0].document.content.is_empty());
    }

    #[tokio::test]
    async fn locked_sessions_suppress_stale_body_matches_and_excerpts_while_preserving_titles() {
        let state = IndexState::new();
        state
            .register_collection_in_ram("default", build_schema)
            .await
            .unwrap();
        state
            .apply_document_batch(
                None,
                vec![
                    sample_doc("s1", "Roadmap Review", "TopSecret launch code", 1_000),
                    sample_doc("s2", "Public Sync", "TopSecret launch code", 2_000),
                ],
                Vec::new(),
            )
            .await
            .unwrap();

        let locked = HashSet::from(["s1".to_string()]);

        // Body-only query suppresses s1 (even via content: field syntax) while keeping s2.
        for query in ["TopSecret", "content:TopSecret"] {
            let result = state
                .search_with_locked_sessions(
                    SearchRequest {
                        query: query.to_string(),
                        collection: None,
                        filters: SearchFilters::default(),
                        limit: 10,
                        options: SearchOptions {
                            snippets: Some(true),
                            ..Default::default()
                        },
                    },
                    &locked,
                )
                .await
                .unwrap();
            assert_eq!(result.count, 1, "query={query}");
            assert_eq!(result.hits[0].document.id, "s2");
        }

        // Title match preserves s1, but clears stale content and content snippet.
        let title_hit = state
            .search_with_locked_sessions(
                SearchRequest {
                    query: "Roadmap".to_string(),
                    collection: None,
                    filters: SearchFilters::default(),
                    limit: 10,
                    options: SearchOptions {
                        snippets: Some(true),
                        ..Default::default()
                    },
                },
                &locked,
            )
            .await
            .unwrap();
        assert_eq!(title_hit.count, 1);
        assert_eq!(title_hit.hits[0].document.id, "s1");
        assert!(title_hit.hits[0].document.content.is_empty());
        assert!(title_hit.hits[0].content_snippet.is_none());
    }
}
