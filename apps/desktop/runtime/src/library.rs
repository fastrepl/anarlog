use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::Arc,
};

use anlg_db_execute::TransactionStatement;
use futures::TryStreamExt;
use icu_collator::{Collator, CollatorBorrowed, options::CollatorOptions};
use icu_locale_core::Locale;
use serde_json::json;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use uuid::Uuid;

use crate::{
    CancellationToken, DocumentId, DocumentSnapshot, DocumentWatchEvent, LibraryPage, LibraryQuery,
    MAX_DOCUMENT_BYTES, MeetingKind, OpenSession, RenameSession, Reply, Result, RuntimeHandle,
    SaveDocument, ServiceError, Services, SessionId, SessionSummary, types::failure,
};

const PAGE_STRIDE: u32 = 256;
const CACHE_ROWS: u32 = PAGE_STRIDE + 200;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
const TAG_LINE_BYTES: usize = 4096;
const TAG_WHITESPACE: &str = "\t\n\u{000b}\u{000c}\r \u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

#[derive(Default)]
struct TagNames {
    names: Vec<String>,
    bytes: usize,
}

impl TagNames {
    fn insert(&mut self, name: &str, collator: &CollatorBorrowed<'_>) {
        let name = name.trim_matches(|ch| TAG_WHITESPACE.contains(ch));
        if name.is_empty() {
            return;
        }
        let index = match self.names.binary_search_by(|existing| {
            collator
                .compare(existing, name)
                .then_with(|| existing.as_str().cmp(name))
        }) {
            Ok(_) => return,
            Err(index) => index,
        };
        if index == self.names.len() && self.bytes.saturating_sub(1) >= TAG_LINE_BYTES {
            return;
        }
        self.bytes += name.len() + 2;
        self.names.insert(index, name.into());
        while let Some(last) = self.names.last() {
            let remaining = self.bytes - last.len() - 2;
            if remaining.saturating_sub(1) < TAG_LINE_BYTES {
                break;
            }
            self.bytes = remaining;
            self.names.pop();
        }
    }

    fn line(self) -> Arc<str> {
        let mut line = self
            .names
            .into_iter()
            .map(|name| format!("#{name}"))
            .collect::<Vec<_>>()
            .join(" ");
        line.truncate(line.floor_char_boundary(TAG_LINE_BYTES.min(line.len())));
        line.into()
    }
}

impl Services {
    pub async fn session_tag_lines(
        &self,
        ids: &[&str],
        lossy: bool,
    ) -> Result<HashMap<String, Arc<str>>> {
        if ids.len() > CACHE_ROWS as usize {
            return Err(ServiceError::Unsupported(
                "Too many sessions for tag projection".into(),
            ));
        }
        let locale = tag_locale(sys_locale::get_locale().as_deref());
        let collator =
            Collator::try_new(locale.into(), CollatorOptions::default()).map_err(failure)?;
        let mut rows = sqlx::query_as::<_, (String, Vec<u8>)>(
            "SELECT st.session_id, substr(ltrim(t.name, ?2), 1, 4096)
             FROM session_tags st JOIN tags t ON t.id=st.tag_id AND t.deleted_at IS NULL
             WHERE st.session_id IN (SELECT value FROM json_each(?1)) AND st.deleted_at IS NULL",
        )
        .bind(json!(ids).to_string())
        .bind(TAG_WHITESPACE)
        .fetch(self.db.pool());
        let mut tags: HashMap<String, TagNames> = HashMap::new();
        while let Some((session, name)) = rows.try_next().await.map_err(failure)? {
            let name = match String::from_utf8(name) {
                Ok(name) => name,
                Err(error) if lossy => String::from_utf8_lossy(error.as_bytes()).into_owned(),
                Err(error) => return Err(failure(error)),
            };
            tags.entry(session).or_default().insert(&name, &collator);
        }
        Ok(tags
            .into_iter()
            .map(|(id, tags)| (id, tags.line()))
            .collect())
    }
}

fn tag_locale(name: Option<&str>) -> Locale {
    if matches!(name, Some("C" | "POSIX")) || (name.is_none() && cfg!(target_os = "linux")) {
        return icu_locale_core::locale!("en-US-posix");
    }
    name.and_then(|name| name.parse().ok())
        .unwrap_or(icu_locale_core::locale!("en"))
}

pub(crate) struct Cache {
    observer: Option<SqliteConnection>,
    version: i64,
    pages: VecDeque<(PageKey, LibraryPage)>,
    bytes: usize,
}

type PageKey = (Arc<str>, bool);

impl Cache {
    pub(crate) async fn new(path: &Path) -> Result<Self> {
        let observer = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(path).read_only(true),
        )
        .await
        .map_err(failure)?;
        Ok(Self {
            observer: Some(observer),
            version: -1,
            pages: VecDeque::new(),
            bytes: 0,
        })
    }

    pub(crate) async fn close(&mut self) {
        if let Some(observer) = self.observer.take() {
            let _ = observer.close().await;
        }
    }

    async fn version(&mut self) -> Result<i64> {
        let observer = self.observer.as_mut().ok_or(ServiceError::Closed)?;
        sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(observer)
            .await
            .map_err(failure)
    }

    fn clear(&mut self, version: i64) {
        self.pages.clear();
        self.bytes = 0;
        self.version = version;
    }
}

fn page_slice(page: &LibraryPage, offset: u32, limit: u32) -> LibraryPage {
    let start = (offset - page.offset) as usize;
    let end = (start + limit as usize).min(page.items.len());
    LibraryPage {
        items: page
            .items
            .get(start..end)
            .unwrap_or_default()
            .to_vec()
            .into(),
        offset,
        has_more: end < page.items.len() || page.has_more,
    }
}

const EMPTY_PROSEMIRROR_DOC: &str = "{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}";

pub fn has_note_body_content(body: &str, format: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    if format == "prosemirror_json" {
        if trimmed == EMPTY_PROSEMIRROR_DOC {
            return false;
        }
        return match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(value) => prosemirror_value_has_content(&value),
            Err(_) => true,
        };
    }
    trimmed != "&nbsp;"
}

fn retitle_summary(body: &str, format: &str, previous: &str, title: &str) -> Option<String> {
    use markdown::mdast::Node;
    let (mut document, range) = match format {
        "markdown" => {
            let tree = markdown::to_mdast(body, &markdown::ParseOptions::gfm()).ok()?;
            let first = tree.children()?.first()?;
            if !matches!(first, Node::Paragraph(_) | Node::Heading(_)) {
                return None;
            }
            let position = first.position()?;
            let range = position.start.offset..position.end.offset;
            let block = anlg_tiptap::md_to_tiptap_json(body.get(range.clone())?).ok()?;
            (block, Some(range))
        }
        "prosemirror_json" => (serde_json::from_str(body).ok()?, None),
        _ => return None,
    };
    let first = document.get_mut("content")?.get_mut(0)?;
    if first["type"] != "paragraph" && !(first["type"] == "heading" && first["attrs"]["level"] == 1)
    {
        return None;
    }
    let mut text = String::new();
    for part in first.get("content")?.as_array()? {
        if part["type"] != "text" {
            return None;
        }
        text.push_str(part["text"].as_str()?);
    }
    if text.trim() != previous {
        return None;
    }
    let Some(range) = range else {
        if first["type"] == "paragraph" {
            first["type"] = json!("heading");
            if first["attrs"].is_null() {
                first["attrs"] = json!({});
            }
            first["attrs"]
                .as_object_mut()?
                .insert("level".into(), json!(1));
        }
        first["content"] = if title.is_empty() {
            json!([])
        } else {
            json!([{"type":"text","text":title}])
        };
        return Some(document.to_string());
    };
    let mut replacement = String::from("# ");
    for ch in title.chars() {
        if ch.is_ascii_punctuation() {
            replacement.push('\\');
        }
        replacement.push(ch);
    }
    let mut body = body.to_owned();
    body.replace_range(range, &replacement);
    Some(body)
}

fn prosemirror_task_done(node: &serde_json::Value) -> bool {
    let Some(attrs) = node.get("attrs").and_then(serde_json::Value::as_object) else {
        return false;
    };
    match attrs.get("status") {
        None => false,
        Some(serde_json::Value::Bool(done)) => *done,
        Some(serde_json::Value::String(status))
            if matches!(status.as_str(), "todo" | "in_progress") =>
        {
            false
        }
        Some(serde_json::Value::String(status)) if status == "done" => true,
        Some(_) => attrs.get("checked") == Some(&serde_json::Value::Bool(true)),
    }
}

fn prosemirror_value_has_content(node: &serde_json::Value) -> bool {
    if let Some(text) = node.get("text").and_then(serde_json::Value::as_str) {
        let trimmed = text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{00a0}');
        if !trimmed.is_empty() && trimmed != "&nbsp;" {
            return true;
        }
    }
    if let Some(kind) = node.get("type").and_then(serde_json::Value::as_str) {
        if kind == "taskItem" && prosemirror_task_done(node) {
            return true;
        }
        if !matches!(
            kind,
            "doc"
                | "paragraph"
                | "heading"
                | "blockquote"
                | "bulletList"
                | "orderedList"
                | "listItem"
                | "taskList"
                | "taskItem"
                | "codeBlock"
                | "tableRow"
                | "tableCell"
                | "tableHeader"
                | "text"
                | "hardBreak"
        ) {
            return true;
        }
    }
    node.get("content")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|children| children.iter().any(prosemirror_value_has_content))
}

fn library_sql(filter: &str, oldest: bool) -> String {
    let order = if oldest { "ASC" } else { "DESC" };
    format!(
        "WITH base AS (
            SELECT id, title, created_at, updated_at, folder_path, event_id, owner_user_id, locked,
                CASE WHEN json_valid(event_json) THEN event_json END AS saved,
                CASE WHEN event_id <> '' OR event_json <> '' THEN 1 ELSE 0 END AS has_event
            FROM sessions
            WHERE deleted_at IS NULL AND {filter}
        ), linked AS MATERIALIZED (
            SELECT base.*, COALESCE(
                (SELECT e.id FROM events e WHERE e.id = base.event_id AND e.deleted_at IS NULL),
                (SELECT e.id FROM events e
                    WHERE e.deleted_at IS NULL AND e.tracking_id_event <> ''
                        AND e.calendar_id = COALESCE(json_extract(base.saved, '$.calendar_id'), '')
                        AND e.tracking_id_event = json_extract(base.saved, '$.tracking_id')
                    ORDER BY e.started_at, e.id LIMIT 1)) AS live
            FROM base
        ), timed AS (
            SELECT linked.*,
                CASE WHEN live IS NULL THEN json_extract(saved, '$.started_at')
                    ELSE (SELECT started_at FROM events WHERE id = live) END AS event_start,
                CASE WHEN live IS NULL THEN json_extract(saved, '$.ended_at')
                    ELSE (SELECT ended_at FROM events WHERE id = live) END AS event_end,
                CASE WHEN live IS NULL THEN json_extract(saved, '$.is_all_day')
                    ELSE (SELECT is_all_day FROM events WHERE id = live) END AS event_all_day,
                (SELECT c.color FROM events e JOIN calendars c
                    ON c.id = e.calendar_id AND c.deleted_at IS NULL WHERE e.id = live) AS event_color,
                CASE WHEN locked <> 0
                    OR EXISTS(SELECT 1 FROM session_documents d WHERE d.session_id = linked.id
                        AND d.kind <> 'note' AND d.deleted_at IS NULL)
                    OR EXISTS(SELECT 1 FROM transcripts t WHERE t.session_id = linked.id
                        AND t.deleted_at IS NULL
                        AND (trim(t.memo) <> '' OR (trim(t.words_json) <> '' AND trim(t.words_json) <> '[]')))
                    OR EXISTS(SELECT 1 FROM session_attachments a WHERE a.session_id = linked.id
                        AND a.deleted_at IS NULL)
                    OR EXISTS(SELECT 1 FROM session_participants p WHERE p.session_id = linked.id
                        AND p.source NOT IN ('auto', 'excluded')
                        AND p.human_id <> linked.owner_user_id AND p.deleted_at IS NULL)
                    OR EXISTS(SELECT 1 FROM session_tags st WHERE st.session_id = linked.id
                        AND st.deleted_at IS NULL)
                    OR EXISTS(SELECT 1 FROM app_settings ap
                        WHERE ap.id = 'capture_lifecycle_pending:' || linked.id)
                THEN 1 ELSE 0 END AS has_related_content
            FROM linked
        )
        SELECT id, title, created_at, updated_at, folder_path,
            COALESCE(CAST(event_start AS TEXT), '') AS event_start,
            COALESCE(CAST(event_end AS TEXT), '') AS event_end,
            CASE WHEN event_all_day = 1 THEN 1 ELSE 0 END AS event_all_day,
            COALESCE(CAST(event_color AS TEXT), '') AS event_color,
            has_event,
            has_related_content,
            COALESCE((SELECT kind FROM session_meeting_kinds
                WHERE session_id = timed.id), '') AS meeting_kind,
            CASE WHEN has_related_content = 0 THEN COALESCE(
                (SELECT d.body FROM session_documents d
                    WHERE d.session_id = timed.id AND +d.kind = 'note' AND d.deleted_at IS NULL
                    ORDER BY CASE WHEN d.id = d.session_id THEN 0 ELSE 1 END, d.created_at, d.id LIMIT 1), '')
            ELSE '' END AS note_body,
            CASE WHEN has_related_content = 0 THEN COALESCE(
                (SELECT d.body_format FROM session_documents d
                    WHERE d.session_id = timed.id AND +d.kind = 'note' AND d.deleted_at IS NULL
                    ORDER BY CASE WHEN d.id = d.session_id THEN 0 ELSE 1 END, d.created_at, d.id LIMIT 1), '')
            ELSE '' END AS note_format
        FROM timed
        ORDER BY julianday(COALESCE(NULLIF(event_start, ''), created_at)) {order},
            created_at {order}, id {order}
        LIMIT ?2 OFFSET ?3"
    )
}

const SEARCH_FILTER: &str =
    "(?1 = '' OR instr(lower(title), lower(?1)) > 0 OR instr(lower(id), lower(?1)) > 0)";

#[derive(sqlx::FromRow)]
struct LibraryRow {
    id: String,
    title: Vec<u8>,
    created_at: String,
    updated_at: String,
    folder_path: String,
    event_start: String,
    event_end: String,
    event_all_day: i64,
    event_color: String,
    has_event: i64,
    has_related_content: i64,
    meeting_kind: String,
    note_body: Vec<u8>,
    note_format: String,
}

impl LibraryRow {
    fn has_content(&self) -> bool {
        self.has_related_content != 0
            || std::str::from_utf8(&self.note_body)
                .map_or(true, |body| has_note_body_content(body, &self.note_format))
    }
}

async fn read_rows(
    services: &Services,
    search: &str,
    oldest: bool,
    offset: u32,
    limit: u32,
) -> Result<(Vec<SessionSummary>, bool)> {
    let mut rows =
        sqlx::query_as::<_, LibraryRow>(sqlx::AssertSqlSafe(library_sql(SEARCH_FILTER, oldest)))
            .bind(search.trim())
            .bind(i64::from(limit) + 1)
            .bind(i64::from(offset))
            .fetch_all(services.db.pool())
            .await
            .map_err(failure)?;
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let mut tags = HashMap::new();
    for chunk in rows.chunks(CACHE_ROWS as usize) {
        let ids = chunk.iter().map(|row| row.id.as_str()).collect::<Vec<_>>();
        tags.extend(services.session_tag_lines(&ids, true).await?);
    }
    let items = rows
        .into_iter()
        .map(|row| {
            let has_content = row.has_content();
            SessionSummary {
                tag_line: tags.remove(&row.id).unwrap_or_default(),
                id: row.id.into(),
                title: String::from_utf8_lossy(&row.title).into(),
                updated_at: row.updated_at.into(),
                created_at: row.created_at.into(),
                folder_path: row.folder_path.into(),
                event_start: row.event_start.into(),
                event_end: row.event_end.into(),
                event_all_day: row.event_all_day != 0,
                event_color: row.event_color.into(),
                has_event: row.has_event != 0,
                has_content,
                meeting_kind: MeetingKind::from_key(&row.meeting_kind),
            }
        })
        .collect();
    Ok((items, has_more))
}

impl RuntimeHandle {
    pub fn library(
        &self,
        query: LibraryQuery,
        cancel: CancellationToken,
    ) -> Result<Reply<LibraryPage>> {
        self.read(cancel, move |services| async move {
            if query.limit > 200 {
                let (items, has_more) = read_rows(
                    &services,
                    &query.search,
                    query.oldest,
                    query.offset,
                    query.limit,
                )
                .await?;
                return Ok(LibraryPage {
                    items: items.into(),
                    offset: query.offset,
                    has_more,
                });
            }
            let limit = query.limit.max(1);
            let offset = query.offset / PAGE_STRIDE * PAGE_STRIDE;
            let key: PageKey = (query.search.clone(), query.oldest);
            let mut cache = services.library.lock().await;
            let version = cache.version().await?;
            if version != cache.version {
                cache.clear(version);
            }
            if let Some(index) = cache
                .pages
                .iter()
                .position(|(cached, page)| *cached == key && page.offset == offset)
            {
                let entry = cache.pages.remove(index).expect("cache index exists");
                let result = page_slice(&entry.1, query.offset, limit);
                cache.pages.push_front(entry);
                return Ok(result);
            }
            let (items, has_more) =
                read_rows(&services, &query.search, query.oldest, offset, CACHE_ROWS).await?;
            let page = LibraryPage {
                items: items.into(),
                offset,
                has_more,
            };
            let result = page_slice(&page, query.offset, limit);
            if cache.version().await? == version {
                let bytes = key.0.len()
                    + page
                        .items
                        .iter()
                        .map(|row| {
                            row.id.0.len()
                                + row.title.len()
                                + row.updated_at.len()
                                + row.created_at.len()
                                + row.folder_path.len()
                                + row.tag_line.len()
                                + row.event_start.len()
                                + row.event_end.len()
                                + row.event_color.len()
                                + std::mem::size_of::<SessionSummary>()
                        })
                        .sum::<usize>();
                if cache.pages.len() >= 8 || cache.bytes.saturating_add(bytes) > CACHE_BYTES {
                    cache.clear(version);
                }
                if bytes <= CACHE_BYTES {
                    cache.bytes += bytes;
                    cache.pages.push_front((key, page));
                }
            }
            Ok(result)
        })
    }

    pub fn open_session(
        &self,
        id: SessionId,
        cancel: CancellationToken,
    ) -> Result<Reply<OpenSession>> {
        self.read(cancel, move |services| async move {
            load_session(&services, id).await
        })
    }

    pub fn load_document(
        &self,
        id: DocumentId,
        session_id: Option<SessionId>,
        cancel: CancellationToken,
    ) -> Result<Reply<Option<DocumentSnapshot>>> {
        self.read(cancel, move |services| async move {
            load_document_observation_inner(&services, id, session_id)
                .await
                .map(DocumentWatchEvent::into_snapshot)
        })
    }

    pub fn load_document_observation(
        &self,
        id: DocumentId,
        session_id: Option<SessionId>,
        cancel: CancellationToken,
    ) -> Result<Reply<DocumentWatchEvent>> {
        self.read(cancel, move |services| async move {
            load_document_observation_inner(&services, id, session_id).await
        })
    }

    pub fn create_note(&self, title: Arc<str>) -> Result<Reply<OpenSession>> {
        self.create_note_in(title, "".into())
    }

    pub fn create_note_in(&self, title: Arc<str>, folder: Arc<str>) -> Result<Reply<OpenSession>> {
        let session = OpenSession::unstored(title, folder);
        self.submit(move |services| async move {
            insert_note(&services, &session).await?;
            load_session(&services, session.summary.id).await
        })
    }

    pub fn store_note(&self, session: OpenSession) -> Result<Reply<()>> {
        self.submit(move |services| async move { insert_note(&services, &session).await })
    }

    pub fn rename_session(&self, input: RenameSession) -> Result<Reply<OpenSession>> {
        self.rename_session_with_editor(input, None, CancellationToken::new())
    }

    pub fn rename_session_with_editor(
        &self,
        input: RenameSession,
        active_summary: Option<DocumentId>,
        cancel: CancellationToken,
    ) -> Result<Reply<OpenSession>> {
        self.read(cancel, move |services| async move {
            let mut changes = vec![
                TransactionStatement {
                    sql: "UPDATE sessions SET title = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ? AND title = ? AND deleted_at IS NULL".into(),
                    params: vec![json!(input.title), json!(input.base.id), json!(input.base.title)],
                    expected_rows_affected: Some(1),
                },
            ];
            let previous = input.base.title.trim();
            let title = input.title.trim();
            if !previous.is_empty() && previous != title {
                let rows = services.executor.execute(
                    "SELECT id, body_format, body
                     FROM session_documents WHERE session_id = ? AND id IS NOT ? AND deleted_at IS NULL
                       AND kind IN ('summary', 'template_output') AND body_format IN ('markdown', 'prosemirror_json')".into(),
                    vec![json!(input.base.id), json!(active_summary)],
                ).await.map_err(|error| match error {
                    anlg_db_execute::Error::Sqlx(error @ sqlx::Error::PoolTimedOut) => {
                        ServiceError::NotStarted(error.to_string().into())
                    }
                    error => failure(error),
                })?;
                for row in rows {
                    let Some(body) = row["body"].as_str() else { continue };
                    let Some(format) = row["body_format"].as_str() else { continue };
                    let Some(replacement) = retitle_summary(body, format, previous, title) else {
                        continue;
                    };
                    changes.push(TransactionStatement {
                        sql: "UPDATE session_documents SET body = ?1,
                              updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                              WHERE id = ?2 AND session_id = ?3 AND deleted_at IS NULL
                                AND kind IN ('summary', 'template_output') AND body_format = ?5
                                AND body = ?4".into(),
                        params: vec![json!(replacement), row["id"].clone(), json!(input.base.id), json!(body), json!(format)],
                        expected_rows_affected: Some(1),
                    });
                }
            }
            services.executor.execute_write_transaction(changes).await.map_err(map_write_error)?;
            load_session(&services, input.base.id).await
        })
    }

    pub fn check_writable(&self) -> Result<Reply<()>> {
        self.submit(|services| async move {
            services
                .executor
                .try_execute_write("SELECT 1".into(), vec![])
                .await
                .map(drop)
                .map_err(map_write_error)
        })
    }

    pub fn save_document(&self, input: SaveDocument) -> Result<Reply<DocumentSnapshot>> {
        self.submit_document(input, true)
    }

    pub fn try_save_document(&self, input: SaveDocument) -> Result<Reply<DocumentSnapshot>> {
        self.submit_document(input, false)
    }

    fn submit_document(&self, input: SaveDocument, wait: bool) -> Result<Reply<DocumentSnapshot>> {
        if input.body.len() > MAX_DOCUMENT_BYTES {
            return Err(ServiceError::Unsupported(
                "Document exceeds the 16 MiB save limit; original preserved.".into(),
            ));
        }
        self.submit(move |services| async move {
            if !matches!(input.base.body_format.as_ref(), "prosemirror_json" | "markdown") {
                return Err(ServiceError::Unsupported("Document format is read-only.".into()));
            }
            let body: serde_json::Value = serde_json::from_str(&input.body).map_err(failure)?;
            if body.get("type").and_then(serde_json::Value::as_str) != Some("doc") {
                return Err(ServiceError::Unsupported("Expected a ProseMirror doc root.".into()));
            }
            if input.base.is_unsaved() {
                let row = write_document(
                    &services,
                    wait,
                    "INSERT INTO session_documents (id, workspace_id, session_id, kind, body_format, body, created_by, updated_by) SELECT ?, workspace_id, id, 'note', 'prosemirror_json', ?, owner_user_id, owner_user_id FROM sessions WHERE id = ? AND deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_documents WHERE session_id = sessions.id AND kind = 'note' AND deleted_at IS NULL) ON CONFLICT(id) DO UPDATE SET kind = 'note', body_format = excluded.body_format, body = excluded.body, updated_by = excluded.updated_by, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), deleted_at = NULL WHERE session_documents.deleted_at IS NOT NULL AND session_documents.session_id = excluded.session_id RETURNING id, session_id, body_format, body, updated_at".into(),
                    vec![json!(input.base.id), json!(input.body), json!(input.base.session_id)],
                ).await?.into_iter().next().ok_or(ServiceError::Conflict)?;
                let mut snapshot: DocumentSnapshot =
                    serde_json::from_value(row).map_err(failure)?;
                snapshot.observed_seq =
                    Some(services.observe_document(&snapshot.id, &snapshot.session_id));
                return Ok(snapshot);
            }
            let row = write_document(
                &services,
                wait,
                "UPDATE session_documents SET body = ?, body_format = 'prosemirror_json', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ? AND session_id = ? AND body = ? AND body_format = ? AND updated_at = ? AND deleted_at IS NULL AND EXISTS (SELECT 1 FROM sessions WHERE id = session_documents.session_id AND deleted_at IS NULL) RETURNING id, session_id, body_format, body, updated_at".into(),
                vec![json!(input.body), json!(input.base.id), json!(input.base.session_id), json!(input.base.body), json!(input.base.body_format), json!(input.base.updated_at)],
            ).await?.into_iter().next().ok_or(ServiceError::Conflict)?;
            let mut snapshot: DocumentSnapshot = serde_json::from_value(row).map_err(failure)?;
            snapshot.observed_seq =
                Some(services.observe_document(&snapshot.id, &snapshot.session_id));
            Ok(snapshot)
        })
    }
}

impl OpenSession {
    pub fn unstored(title: Arc<str>, folder: Arc<str>) -> Self {
        let id = SessionId(Uuid::new_v4().to_string().into());
        let now: Arc<str> = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
            .into();
        Self {
            note: Some(DocumentSnapshot {
                updated_at: now.clone(),
                observed_seq: Some(0),
                ..DocumentSnapshot::unsaved_note(id.clone())
            }),
            summary: SessionSummary {
                id,
                title,
                updated_at: now.clone(),
                created_at: now,
                folder_path: folder,
                tag_line: "".into(),
                event_start: "".into(),
                event_end: "".into(),
                event_all_day: false,
                event_color: "".into(),
                has_event: false,
                has_content: false,
                meeting_kind: None,
            },
        }
    }
}

async fn insert_note(services: &Services, session: &OpenSession) -> Result<()> {
    let summary = &session.summary;
    let note = session.note.as_ref().ok_or(ServiceError::Conflict)?;
    services
        .executor
        .execute_transaction(vec![
            TransactionStatement {
                sql: "INSERT INTO sessions (id, title, kind, created_at, updated_at, workspace_id, owner_user_id, folder_path)
                      SELECT ?1, ?2, 'note', ?4, ?4,
                        COALESCE((SELECT workspace_id FROM new_note_folder_homes
                                  WHERE workspace_id IS NOT NULL
                                    AND (folder_path = ?3 OR substr(?3, 1, length(folder_path) + 1) = folder_path || '/')
                                  ORDER BY length(folder_path) DESC LIMIT 1),
                                 (SELECT workspace_id FROM new_note_homes WHERE event_id = ''), ''),
                        COALESCE((SELECT library_workspace_id FROM local_library_connections WHERE active = 1),
                                 NULLIF(binding.workspace_id, ''), ''),
                        CASE WHEN ?3 <> '' AND EXISTS(
                            SELECT 1 FROM (SELECT path AS live FROM folders WHERE deleted_at IS NULL
                                           UNION ALL SELECT folder_path FROM sessions WHERE deleted_at IS NULL
                                           UNION ALL SELECT folder_path FROM folder_attachments WHERE deleted_at IS NULL)
                            WHERE live = ?3 OR substr(live, 1, length(?3) + 1) = ?3 || '/') THEN ?3 ELSE '' END
                      FROM (SELECT (SELECT json_extract(value_json, '$.workspace_id') FROM app_settings
                                    WHERE id = 'cloudsync_workspace_binding') AS workspace_id) AS binding"
                    .into(),
                params: vec![
                    json!(summary.id),
                    json!(summary.title),
                    json!(summary.folder_path),
                    json!(summary.created_at),
                ],
                expected_rows_affected: Some(1),
            },
            TransactionStatement {
                sql: "INSERT INTO session_documents (id, session_id, body, created_at, updated_at, workspace_id)
                      SELECT ?1, id, ?2, ?3, ?3, workspace_id FROM sessions WHERE id = ?1"
                    .into(),
                params: vec![json!(note.id), json!(note.body), json!(note.updated_at)],
                expected_rows_affected: Some(1),
            },
        ])
        .await
        .map_err(failure)?;
    Ok(())
}

async fn load_document_observation_inner(
    services: &Services,
    id: DocumentId,
    session_id: Option<SessionId>,
) -> Result<DocumentWatchEvent> {
    let rows = match &session_id {
        Some(session_id) => services
            .executor
            .execute(
                "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = ? AND session_id = ? AND deleted_at IS NULL".into(),
                vec![json!(id), json!(session_id)],
            )
            .await
            .map_err(failure)?,
        None => services
            .executor
            .execute(
                "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = ? AND deleted_at IS NULL".into(),
                vec![json!(id)],
            )
            .await
            .map_err(failure)?,
    };
    match rows.into_iter().next() {
        Some(row) => {
            let mut snapshot: DocumentSnapshot = serde_json::from_value(row).map_err(failure)?;
            snapshot.observed_seq =
                Some(services.observe_document(&snapshot.id, &snapshot.session_id));
            Ok(DocumentWatchEvent::Present(snapshot))
        }
        None => Ok(DocumentWatchEvent::Absent {
            observed_seq: Some(services.observe_document_absence(&id, session_id.as_ref())),
        }),
    }
}

async fn write_document(
    services: &Services,
    wait: bool,
    sql: String,
    params: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>> {
    if wait {
        services.executor.execute_write(sql, params).await
    } else {
        services.executor.try_execute_write(sql, params).await
    }
    .map_err(map_write_error)
}

fn map_write_error(error: anlg_db_execute::Error) -> ServiceError {
    match error {
        anlg_db_execute::Error::UnexpectedRowsAffected { .. } => ServiceError::Conflict,
        anlg_db_execute::Error::NotStarted(error) => {
            ServiceError::NotStarted(error.to_string().into())
        }
        error => failure(error),
    }
}

async fn load_session(services: &Services, id: SessionId) -> Result<OpenSession> {
    let row = anlg_db_app::get_session(services.db.pool(), &id.0)
        .await
        .map_err(failure)?
        .ok_or(ServiceError::Conflict)?;
    let note = match anlg_db_app::get_session_note(services.db.pool(), &id.0)
        .await
        .map_err(failure)?
    {
        Some(row) => {
            let doc_id: DocumentId = row.id.into();
            let session_id: SessionId = row.session_id.into();
            let observed_seq = Some(services.observe_document(&doc_id, &session_id));
            Some(DocumentSnapshot {
                id: doc_id,
                session_id,
                body_format: row.body_format.into(),
                body: row.body.into(),
                updated_at: row.updated_at.into(),
                observed_seq,
            })
        }
        None => {
            services.observe_session_absence(&id);
            None
        }
    };
    let (event_start, event_end, event_all_day, event_color, has_event, has_content, meeting_kind) =
        sqlx::query_as::<_, LibraryRow>(sqlx::AssertSqlSafe(library_sql("id = ?1", false)))
            .bind(id.0.as_ref())
            .bind(1_i64)
            .bind(0_i64)
            .fetch_optional(services.db.pool())
            .await
            .map_err(failure)?
            .map(|row| {
                let has_content = row.has_content();
                (
                    row.event_start,
                    row.event_end,
                    row.event_all_day != 0,
                    row.event_color,
                    row.has_event != 0,
                    has_content,
                    MeetingKind::from_key(&row.meeting_kind),
                )
            })
            .unwrap_or_default();
    Ok(OpenSession {
        summary: SessionSummary {
            event_start: event_start.into(),
            event_end: event_end.into(),
            event_all_day,
            event_color: event_color.into(),
            has_event,
            has_content,
            meeting_kind,
            tag_line: services
                .session_tag_lines(&[&id.0], false)
                .await?
                .remove(id.0.as_ref())
                .unwrap_or_default(),
            id,
            title: row.title.into(),
            updated_at: row.updated_at.into(),
            created_at: row.created_at.into(),
            folder_path: row.folder_path.into(),
        },
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn note_list_finds_each_note_body_through_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let profile = crate::Profile {
            database: dir.path().join("library.sqlite"),
        };
        let db = crate::startup::open(&profile, |_| {}).await.unwrap();
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {}",
            library_sql(SEARCH_FILTER, false)
        )))
        .bind("")
        .bind(1_i64)
        .bind(0_i64)
        .fetch_all(db.pool())
        .await
        .unwrap()
        .iter()
        .map(|row| sqlx::Row::get(row, "detail"))
        .collect();
        assert!(!plan.is_empty());
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("idx_session_documents_kind")),
            "{plan:#?}"
        );
    }

    #[test]
    fn posix_tags_match_javascriptcore_case_and_accent_order() {
        for locale in ["C", "POSIX", "en-US-posix"] {
            let collator =
                Collator::try_new(tag_locale(Some(locale)).into(), CollatorOptions::default())
                    .unwrap();
            let mut tags = TagNames::default();
            for name in ["é", "e", "É", "E", "日本"] {
                tags.insert(name, &collator);
            }
            assert_eq!(tags.line().as_ref(), "#E #É #e #é #日本");
        }
        assert_eq!(tag_locale(Some("sv-SE")).to_string(), "sv-SE");
        assert_eq!(tag_locale(Some("invalid locale")).to_string(), "en");
    }

    #[test]
    fn tags_trim_deduplicate_and_collate_without_splitting_commas() {
        let collator = Collator::try_new(
            icu_locale_core::locale!("en").into(),
            CollatorOptions::default(),
        )
        .unwrap();
        let mut tags = TagNames::default();
        for tag in [
            "zebra",
            "  alpha ",
            "éclair",
            "\u{feff}日本\u{feff}",
            "alpha",
            "Alpha",
            "launch, prep",
            "\u{a0}",
        ] {
            tags.insert(tag, &collator);
        }
        assert_eq!(
            tags.line().as_ref(),
            "#alpha #Alpha #éclair #launch, prep #zebra #日本"
        );
    }

    #[test]
    fn tag_order_uses_the_system_collators_locale_rules() {
        let collator = Collator::try_new(
            icu_locale_core::locale!("sv").into(),
            CollatorOptions::default(),
        )
        .unwrap();
        let mut tags = TagNames::default();
        for tag in ["öga", "Zebra", "åland", "äpple", "apple"] {
            tags.insert(tag, &collator);
        }
        assert_eq!(tags.line().as_ref(), "#apple #Zebra #åland #äpple #öga");
    }

    #[test]
    fn streamed_tags_keep_the_sorted_visible_prefix_with_bounded_memory() {
        let collator = Collator::try_new(
            icu_locale_core::locale!("en").into(),
            CollatorOptions::default(),
        )
        .unwrap();
        let mut tags = TagNames::default();
        let mut all = Vec::new();
        for index in (0..5000).rev() {
            let name = format!("tag-{index:04}-日本🚀");
            tags.insert(&name, &collator);
            tags.insert(&name, &collator);
            all.push(format!("#{name}"));
            assert!(tags.bytes <= TAG_LINE_BYTES + name.len() + 2);
        }
        all.reverse();
        let expected = all.join(" ");
        assert_eq!(
            tags.line().as_ref(),
            &expected[..expected.floor_char_boundary(TAG_LINE_BYTES)]
        );
    }

    #[test]
    fn prosemirror_content_keeps_blank_tables_and_completed_tasks() {
        let blank_table = r#"{"type":"doc","content":[{"type":"table","content":[{"type":"tableRow","content":[{"type":"tableCell","content":[{"type":"paragraph"}]}]}]}]}"#;
        assert!(has_note_body_content(blank_table, "prosemirror_json"));

        let done_task = r#"{"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"status":"done","checked":true},"content":[{"type":"paragraph"}]}]}]}"#;
        assert!(has_note_body_content(done_task, "prosemirror_json"));

        let bool_done_task = r#"{"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"status":true},"content":[{"type":"paragraph"}]}]}]}"#;
        assert!(has_note_body_content(bool_done_task, "prosemirror_json"));

        let unchecked_task = r#"{"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"status":"todo","checked":true},"content":[{"type":"paragraph"}]}]}]}"#;
        assert!(!has_note_body_content(unchecked_task, "prosemirror_json"));

        let missing_status_task = r#"{"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"checked":true},"content":[{"type":"paragraph"}]}]}]}"#;
        assert!(!has_note_body_content(
            missing_status_task,
            "prosemirror_json"
        ));
    }
}
