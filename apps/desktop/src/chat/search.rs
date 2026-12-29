use std::collections::{BTreeSet, HashSet};

use chrono::DateTime;
use desktop_runtime::{
    CancellationToken, Result, RuntimeHandle, SearchFilters, SearchHit, SearchOptions,
    SearchRequest, SearchResult, ServiceError, Services,
};
use futures::TryStreamExt;
use serde_json::{Value, json};

use crate::meeting::model::failure;

pub(crate) const LIMIT: usize = 100;
const MENTIONS: usize = 5;
const SAVED_MENTIONS: [&str; 3] = [
    "SELECT id, title, 'session' FROM sessions WHERE deleted_at IS NULL AND title != '' ORDER BY created_at, id LIMIT ?1",
    "SELECT id, name, 'human' FROM humans WHERE deleted_at IS NULL AND name != '' ORDER BY name, email, id LIMIT ?1",
    "SELECT id, name, 'organization' FROM organizations WHERE deleted_at IS NULL AND name != '' ORDER BY name, id LIMIT ?1",
];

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
    pub unnamed: bool,
}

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

pub(crate) async fn readable_mentions(
    services: &Services,
    sql: &'static str,
    query: Option<&str>,
) -> Result<Vec<(String, String, String)>> {
    let mut found = Vec::new();
    for limit in [MENTIONS as i64, -1] {
        found.clear();
        let mut saved = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, String)>(sql).bind(limit);
        if let Some(query) = query {
            saved = saved.bind(query);
        }
        let mut rows = saved.fetch(services.db.pool());
        let mut read = 0;
        while let Some((id, label, kind)) = rows.try_next().await.map_err(failure)? {
            read += 1;
            if let (Ok(id), Ok(label)) = (String::from_utf8(id), String::from_utf8(label))
                && !label.trim().is_empty()
            {
                found.push((id, label, kind));
            }
            if found.len() == MENTIONS {
                return Ok(found);
            }
        }
        if read < MENTIONS {
            break;
        }
    }
    Ok(found)
}

async fn readable_hits(
    runtime: &RuntimeHandle,
    mut request: SearchRequest,
    cancel: CancellationToken,
) -> Result<Vec<SearchHit>> {
    let mut hits = query(runtime, request.clone(), cancel.clone()).await?.hits;
    let mut stored = HashSet::new();
    loop {
        let exhausted = hits.len() < request.limit;
        retain_stored_titles(runtime, &mut hits, &mut stored, cancel.clone()).await?;
        if exhausted || hits.len() >= LIMIT {
            break;
        }
        request.limit *= 2;
        let wider = match runtime.search(request.clone(), cancel.clone()) {
            Ok(reply) => reply.receive().await,
            Err(error) => Err(error),
        };
        match wider {
            Ok(wider) => hits = wider.hits,
            Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
            Err(error) => {
                tracing::debug!(%error, "wider mention search failed; keeping the matches already checked");
                break;
            }
        }
    }
    hits.truncate(LIMIT);
    Ok(hits)
}

async fn retain_stored_titles(
    runtime: &RuntimeHandle,
    hits: &mut Vec<SearchHit>,
    stored: &mut HashSet<(String, String, String)>,
    cancel: CancellationToken,
) -> Result<()> {
    let replaced = |hit: &SearchHit| hit.document.title.contains(char::REPLACEMENT_CHARACTER);
    let ids = hits
        .iter()
        .filter(|hit| replaced(hit))
        .map(|hit| hit.document.id.as_str())
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(());
    }
    match stored_titles(runtime, json!(ids).to_string(), cancel).await {
        Ok(titles) => *stored = titles,
        Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
        Err(error) => {
            tracing::debug!(%error, "mention titles could not be checked; leaving out the unchecked ones");
        }
    }
    hits.retain(|hit| {
        let document = &hit.document;
        !replaced(hit)
            || stored.contains(&(
                document.doc_type.clone(),
                document.id.clone(),
                document.title.clone(),
            ))
    });
    Ok(())
}

async fn stored_titles(
    runtime: &RuntimeHandle,
    ids: String,
    cancel: CancellationToken,
) -> Result<HashSet<(String, String, String)>> {
    let titles = runtime
        .read(cancel, |services| async move {
            sqlx::query_as::<_, (String, String, Vec<u8>)>(
                "SELECT 'session', id, title FROM sessions WHERE id IN (SELECT value FROM json_each(?1))
                 UNION ALL SELECT 'human', id, name FROM humans WHERE id IN (SELECT value FROM json_each(?1))
                 UNION ALL SELECT 'organization', id, name FROM organizations WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .bind(ids)
            .fetch_all(services.db.pool())
            .await
            .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(titles
        .into_iter()
        .filter_map(|(kind, id, title)| {
            Some((kind, id, String::from_utf8(title).ok()?.trim().to_owned()))
        })
        .collect())
}

async fn mark_unnamed(
    runtime: &RuntimeHandle,
    items: &mut [MentionItem],
    cancel: CancellationToken,
) -> Result<()> {
    let placeholder = |item: &MentionItem| match item.kind {
        MentionKind::Session => item.label == "Untitled",
        MentionKind::Human => item.label == "Unknown",
        MentionKind::Organization => item.label == "Unknown Organization",
        MentionKind::Folder => false,
    };
    let ids = items
        .iter()
        .filter(|item| placeholder(item))
        .map(|item| item.id.as_str())
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(());
    }
    let stored = match stored_titles(runtime, json!(ids).to_string(), cancel).await {
        Ok(stored) => stored,
        Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
        Err(error) => {
            tracing::debug!(%error, "unnamed mentions could not be checked; showing them as indexed");
            return Ok(());
        }
    };
    for item in items {
        item.unnamed = placeholder(item)
            && stored.contains(&(item.kind.key().into(), item.id.clone(), String::new()));
    }
    Ok(())
}

pub fn mentions(
    runtime: &RuntimeHandle,
    search_query: String,
    cancel: CancellationToken,
) -> futures::future::BoxFuture<'static, Result<Vec<MentionItem>>> {
    let runtime = runtime.clone();
    Box::pin(async move {
        let folders = runtime
            .read(cancel.clone(), |services| async move {
                sqlx::query_scalar::<_, Vec<u8>>("SELECT folder_path FROM sessions WHERE deleted_at IS NULL AND folder_path != '' UNION SELECT folder_path FROM folder_attachments WHERE deleted_at IS NULL AND folder_path != '' UNION SELECT path FROM folders WHERE deleted_at IS NULL AND path != ''").fetch_all(services.db.pool()).await.map_err(failure)
            })?
            .receive()
            .await?;
        let folders = folder_paths(folders.iter().map(|path| readable_folder(path)));
        let needle = search_query.trim().to_lowercase();
        if !needle.is_empty() {
            let folders = folders
                .into_iter()
                .filter(|path| path.to_lowercase().contains(&needle))
                .map(|path| MentionItem {
                    id: path.clone(),
                    kind: MentionKind::Folder,
                    label: path,
                    unnamed: false,
                })
                .collect();
            let hits = match readable_hits(
                &runtime,
                SearchRequest {
                    query: desktop_runtime::escape_literal_query(&normalize(&search_query)),
                    collection: None,
                    filters: SearchFilters::default(),
                    limit: LIMIT,
                    options: SearchOptions {
                        titles_only: Some(true),
                        ..SearchOptions::default()
                    },
                },
                cancel.clone(),
            )
            .await
            {
                Ok(hits) => hits,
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
                    unnamed: false,
                });
            }
            let mut lists = vec![folders];
            lists.extend(groups);
            let mut items = interleave(lists);
            items.truncate(MENTIONS);
            mark_unnamed(&runtime, &mut items, cancel).await?;
            return Ok(items);
        }
        let mut lists = runtime
            .read(cancel, |services| async move {
                let mut lists = Vec::new();
                for sql in SAVED_MENTIONS {
                    let saved = readable_mentions(&services, sql, None).await?;
                    lists.push(
                        saved
                            .into_iter()
                            .filter_map(|(id, label, kind)| {
                                let kind = MentionKind::parse(&kind)?;
                                Some(MentionItem {
                                    id,
                                    kind,
                                    label,
                                    unnamed: false,
                                })
                            })
                            .collect(),
                    );
                }
                Ok(lists)
            })?
            .receive()
            .await?;
        lists.push(
            folders
                .into_iter()
                .map(|path| MentionItem {
                    id: path.clone(),
                    kind: MentionKind::Folder,
                    label: path,
                    unnamed: false,
                })
                .collect(),
        );
        let mut items = interleave(lists);
        items.truncate(MENTIONS);
        Ok(items)
    })
}

pub fn normalize(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn readable_folder(path: &[u8]) -> &str {
    match std::str::from_utf8(path) {
        Ok(path) => path,
        Err(error) => std::str::from_utf8(&path[..error.valid_up_to()])
            .ok()
            .and_then(|readable| readable.rsplit_once('/'))
            .map_or("", |(parents, _)| parents),
    }
}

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
            unnamed: false,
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

            let cancelled = CancellationToken::new();
            cancelled.cancel();
            let err = mentions(&runtime, "Client:Roadmap".into(), cancelled)
                .await
                .unwrap_err();
            assert!(matches!(err, ServiceError::Cancelled));

            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn blank_titles_and_names_never_crowd_named_entries_out_of_bare_chat_mentions() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let offered = async |script: &'static str| {
                runtime
                    .submit(move |services| async move {
                        sqlx::raw_sql(script)
                            .execute(services.db.pool())
                            .await
                            .map_err(failure)?;
                        Ok(())
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                mentions(&runtime, String::new(), CancellationToken::new())
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|item| item.label)
                    .collect::<Vec<_>>()
            };
            let blank = offered(
                "INSERT INTO sessions(id,title,created_at) VALUES
                 ('s1',' ','2026-01-01T00:00:00Z'),('s2','  ','2026-01-02T00:00:00Z'),
                 ('s3','\u{a0}\u{3000}','2026-01-03T00:00:00Z'),('s4',' ','2026-01-04T00:00:00Z'),
                 ('s5',' ','2026-01-05T00:00:00Z');
                 INSERT INTO humans(id,name,email) VALUES ('h1',' ','kim@example.com');
                 INSERT INTO organizations(id,name) VALUES ('o1',' ')",
            )
            .await;
            assert!(blank.is_empty(), "{blank:?}");
            let named = offered(
                "INSERT INTO sessions(id,title,created_at) VALUES
                 ('s6','Weekly','2026-01-06T00:00:00Z'),('s7',' Agenda','2026-01-07T00:00:00Z'),
                 ('s8','Budget','2026-01-08T00:00:00Z'),('s9','Zeta','2026-01-09T00:00:00Z');
                 INSERT INTO humans(id,name) VALUES ('h2','Ana Lima');
                 INSERT INTO organizations(id,name) VALUES ('o2','Acme')",
            )
            .await;
            assert_eq!(named, ["Weekly", "Ana Lima", "Acme", " Agenda", "Budget"]);
            runtime.shutdown().await.unwrap();
        });
    }
}
