//! Full-text search for the chat's `@` mentions and `search_meetings`, backed by
//! `desktop_runtime`'s Tantivy projection (`<vault>/search_index`).

use std::collections::BTreeSet;

use chrono::DateTime;
use desktop_runtime::{
    CancellationToken, Result, RuntimeHandle, SearchFilters, SearchOptions, SearchRequest,
    SearchResult, ServiceError,
};
use serde_json::{Value, json};

use crate::meeting::model::failure;

/// Shipping's default search request limit.
pub(crate) const LIMIT: usize = 100;

/// Runs a Tantivy search through `desktop_runtime` and records shipping's search telemetry.
pub async fn query(
    runtime: &RuntimeHandle,
    request: SearchRequest,
    cancel: CancellationToken,
) -> Result<SearchResult> {
    let started = std::time::Instant::now();
    let filter_count = usize::from(request.filters.created_at.is_some())
        + usize::from(request.filters.doc_type.is_some())
        + usize::from(request.filters.facet.is_some());
    let result = match runtime.search(request, cancel) {
        Ok(reply) => reply.receive().await,
        Err(error) => Err(error),
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(found) => {
            let entity_types = found
                .hits
                .iter()
                .map(|hit| hit.document.doc_type.as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            crate::telemetry::track(
                "search_performed",
                &[
                    ("outcome", json!("succeeded")),
                    ("latency_ms", json!(latency_ms)),
                    ("filter_count", json!(filter_count)),
                    ("result_count", json!(found.hits.len())),
                    ("entity_types", json!(entity_types)),
                ],
            );
        }
        Err(error) if !matches!(error, ServiceError::Cancelled) => {
            let [failure_stage, error_code, retryable, attempt] =
                crate::telemetry::failure_properties(error, "query");
            crate::telemetry::track(
                "search_performed",
                &[
                    ("outcome", json!("failed")),
                    ("latency_ms", json!(latency_ms)),
                    ("filter_count", json!(filter_count)),
                    failure_stage,
                    error_code,
                    retryable,
                    attempt,
                ],
            );
            crate::telemetry::capture_operational_error(
                "search",
                Some("query"),
                &error.to_string(),
                None,
                None,
            );
        }
        Err(_) => {}
    }
    result
}

fn timestamp(value: &str) -> i64 {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.timestamp_millis())
        .or_else(|_| value.parse::<f64>().map(|ms| ms as i64))
        .unwrap_or(0)
}

/// An event's start, else the session's creation, like shipping's `sessionSearchTimestamp`.
pub(crate) fn session_timestamp(event_json: &str, created_at: &str) -> i64 {
    serde_json::from_str::<Value>(event_json)
        .ok()
        .and_then(|event| match &event["started_at"] {
            Value::Number(ms) => ms.as_f64().map(|ms| ms as i64),
            Value::String(at) => Some(timestamp(at)),
            _ => None,
        })
        .filter(|ms| *ms > 0)
        .unwrap_or_else(|| timestamp(created_at))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MentionKind {
    Session,
    Human,
    Organization,
    Folder,
}

impl MentionKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Human => "human",
            Self::Organization => "organization",
            Self::Folder => "folder",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        Some(match key {
            "session" => Self::Session,
            "human" => Self::Human,
            "organization" => Self::Organization,
            "folder" => Self::Folder,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MentionItem {
    pub id: String,
    pub kind: MentionKind,
    pub label: String,
}

/// Round-robin over the lists, like shipping's `interleave`.
fn interleave(lists: Vec<Vec<MentionItem>>) -> Vec<MentionItem> {
    let mut items = Vec::new();
    for index in 0.. {
        let before = items.len();
        items.extend(lists.iter().filter_map(|list| list.get(index).cloned()));
        if items.len() == before {
            break;
        }
    }
    items
}

/// Shipping's `useMentionConfig().handleSearch`: with a query, matching folder paths then the
/// Tantivy hits grouped by type in first-seen order; without one, the first notes, people,
/// organizations and folders. Five at most.
pub fn mentions(
    runtime: &RuntimeHandle,
    search_query: String,
    cancel: CancellationToken,
) -> futures::future::BoxFuture<'static, Result<Vec<MentionItem>>> {
    let runtime = runtime.clone();
    Box::pin(async move {
        let folders = runtime
            .read(cancel.clone(), |services| async move {
                services.executor.execute("SELECT folder_path FROM sessions WHERE deleted_at IS NULL AND folder_path != '' UNION SELECT folder_path FROM folder_attachments WHERE deleted_at IS NULL AND folder_path != '' UNION SELECT path FROM folders WHERE deleted_at IS NULL AND path != ''".into(), vec![]).await.map_err(failure)
            })?
            .receive()
            .await?;
        let folders = folder_paths(
            folders
                .iter()
                .filter_map(|row| row.as_object()?.values().next()?.as_str()),
        );
        let needle = search_query.trim().to_lowercase();
        if !needle.is_empty() {
            let folders = folders
                .into_iter()
                .filter(|path| path.to_lowercase().contains(&needle))
                .map(|path| MentionItem {
                    id: path.clone(),
                    kind: MentionKind::Folder,
                    label: path,
                })
                .collect();
            let hits = match query(
                &runtime,
                SearchRequest {
                    query: desktop_runtime::escape_literal_query(&normalize(&search_query)),
                    collection: None,
                    filters: SearchFilters::default(),
                    limit: LIMIT,
                    options: SearchOptions::default(),
                },
                cancel,
            )
            .await
            {
                Ok(result) => result.hits,
                Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                Err(error) => {
                    tracing::debug!(
                        %error,
                        "mention search query failed; returning folder matches only"
                    );
                    Vec::new()
                }
            };
            let mut groups: Vec<Vec<MentionItem>> = Vec::new();
            let mut order: Vec<MentionKind> = Vec::new();
            for hit in hits {
                let Some(kind) = MentionKind::parse(&hit.document.doc_type) else {
                    continue;
                };
                let position = order
                    .iter()
                    .position(|seen| *seen == kind)
                    .unwrap_or_else(|| {
                        order.push(kind);
                        groups.push(Vec::new());
                        order.len() - 1
                    });
                groups[position].push(MentionItem {
                    id: hit.document.id,
                    kind,
                    label: hit.document.title,
                });
            }
            let mut lists = vec![folders];
            lists.extend(groups);
            let mut items = interleave(lists);
            items.truncate(5);
            return Ok(items);
        }
        let rows = runtime
            .read(cancel, |services| async move {
                services.executor.execute("SELECT * FROM (SELECT 'session' AS kind, id, title AS label FROM sessions WHERE deleted_at IS NULL AND title != '' ORDER BY created_at, id LIMIT 5) UNION ALL SELECT * FROM (SELECT 'human', id, name FROM humans WHERE deleted_at IS NULL AND name != '' ORDER BY name, email, id LIMIT 5) UNION ALL SELECT * FROM (SELECT 'organization', id, name FROM organizations WHERE deleted_at IS NULL AND name != '' ORDER BY name, id LIMIT 5)".into(), vec![]).await.map_err(failure)
            })?
            .receive()
            .await?;
        let mut lists = vec![Vec::new(), Vec::new(), Vec::new()];
        for row in &rows {
            let Some(kind) = row["kind"].as_str().and_then(MentionKind::parse) else {
                continue;
            };
            lists[kind as usize].push(MentionItem {
                id: row["id"].as_str().unwrap_or_default().into(),
                kind,
                label: row["label"].as_str().unwrap_or_default().into(),
            });
        }
        lists.push(
            folders
                .into_iter()
                .map(|path| MentionItem {
                    id: path.clone(),
                    kind: MentionKind::Folder,
                    label: path,
                })
                .collect(),
        );
        let mut items = interleave(lists);
        items.truncate(5);
        Ok(items)
    })
}

/// `normalizeQuery`: trimmed, whitespace runs collapsed.
pub fn normalize(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `collectFolderPaths`: every path and its ancestors, sorted.
fn folder_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut collected = BTreeSet::new();
    for path in paths {
        let segments = path
            .split('/')
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        for count in 1..=segments.len() {
            collected.insert(segments[..count].join("/"));
        }
    }
    collected.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_interleave_groups_and_folder_paths_include_ancestors() {
        let item = |id: &str, kind| MentionItem {
            id: id.into(),
            kind,
            label: id.into(),
        };
        let items = interleave(vec![
            vec![
                item("s1", MentionKind::Session),
                item("s2", MentionKind::Session),
            ],
            vec![item("h1", MentionKind::Human)],
            vec![],
        ]);
        assert_eq!(
            items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["s1", "h1", "s2"]
        );
        assert_eq!(
            folder_paths(["CS 101/Week 1", "Research", "CS 101"].into_iter()),
            ["CS 101", "CS 101/Week 1", "Research"]
        );
        assert_eq!(
            session_timestamp(
                r#"{"started_at":"2026-01-01T00:00:00Z"}"#,
                "2025-01-01T00:00:00Z"
            ),
            1_767_225_600_000
        );
    }

    #[test]
    fn mentions_query_uses_runtime_tantivy_index_and_reflects_updates() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("search.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let run = |sql: &'static str| {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
            };
            run("INSERT INTO sessions (id, title, folder_path, created_at, updated_at) VALUES ('s', 'Budget sync', 'Finance/Budget', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')").await.unwrap();
            run("INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('s', 's', 'note', 'prosemirror_json', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Budget approved\"}]}]}')").await.unwrap();
            run("INSERT INTO humans (id, name, email) VALUES ('h', 'Maya Chen', 'maya@budget.example')").await.unwrap();
            runtime.sync_search().unwrap().receive().await.unwrap();

            let items = mentions(&runtime, "budget".into(), CancellationToken::new())
                .await
                .unwrap();
            assert!(
                items
                    .iter()
                    .any(|item| item.kind == MentionKind::Folder && item.id == "Finance/Budget")
            );
            assert!(
                items
                    .iter()
                    .any(|item| item.kind == MentionKind::Session && item.id == "s")
            );
            assert!(
                items
                    .iter()
                    .any(|item| item.kind == MentionKind::Human && item.id == "h")
            );

            run("UPDATE humans SET deleted_at = '2027-01-01T00:00:00.000Z' WHERE id = 'h'")
                .await
                .unwrap();
            runtime.sync_search().unwrap().receive().await.unwrap();
            let after_delete = mentions(&runtime, "maya".into(), CancellationToken::new())
                .await
                .unwrap();
            assert!(after_delete.is_empty());

            // Dots, colons, and query-parser operators in mention text stay literal and keep folder hits.
            run("INSERT INTO sessions (id, title, folder_path, created_at, updated_at) VALUES \
                 ('s-colon', 'Client:Roadmap', 'Client:Roadmap/Q4', '2026-02-01T00:00:00.000Z', '2026-02-01T00:00:00.000Z'), \
                 ('s-dot', 'Q4.2026', '', '2026-02-02T00:00:00.000Z', '2026-02-02T00:00:00.000Z'), \
                 ('s-op', 'AND gate review', '', '2026-02-03T00:00:00.000Z', '2026-02-03T00:00:00.000Z')").await.unwrap();
            runtime.sync_search().unwrap().receive().await.unwrap();
            let colon_items = mentions(&runtime, "Client:Roadmap".into(), CancellationToken::new())
                .await
                .unwrap();
            assert!(
                colon_items
                    .iter()
                    .any(|item| item.kind == MentionKind::Session && item.id == "s-colon")
            );
            assert!(
                colon_items
                    .iter()
                    .any(|item| item.kind == MentionKind::Folder && item.id == "Client:Roadmap")
            );
            let dot_items = mentions(&runtime, "Q4.2026".into(), CancellationToken::new())
                .await
                .unwrap();
            assert!(
                dot_items
                    .iter()
                    .any(|item| item.kind == MentionKind::Session && item.id == "s-dot")
            );
            let op_items = mentions(&runtime, "AND".into(), CancellationToken::new())
                .await
                .unwrap();
            assert!(
                op_items
                    .iter()
                    .any(|item| item.kind == MentionKind::Session && item.id == "s-op")
            );

            // Cancellation must not be swallowed into folder-only results.
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            let err = mentions(&runtime, "Client:Roadmap".into(), cancelled)
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceError::Cancelled));

            runtime.shutdown().await.unwrap();
        });
    }
}
