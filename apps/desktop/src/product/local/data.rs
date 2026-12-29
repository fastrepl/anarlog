use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{
    CancellationToken, Result, RuntimeHandle, ServiceError, Services, SessionId,
    has_note_body_content,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::failure;
use crate::editor::document::{self, Refusal};

const SPEAKER_ONLY_IMPORTED_HUMANS_KEY: &str = "speaker_only_imported_humans";
const WELCOME: &str = "Welcome to Anarlog 👋\n\nThis note is a quick way to see how Anarlog works.\n\nClick **Join & record** in the top-right corner. It will open a private, prerecorded demo meeting, so you don't have to worry about your camera or microphone. Anarlog will save the audio. To create a transcript and notes, choose a provider in **Settings → Voice**; if one is not ready, Anarlog will show you a setup shortcut.\n\nWhen the video ends, Anarlog will stop listening. If transcription and intelligence are configured, it will start creating your summary automatically.";

pub async fn complete_onboarding(runtime: &RuntimeHandle) -> Result<SessionId> {
    runtime.submit(|services| async move {
        let existing = services.executor.execute(
            "SELECT id FROM sessions WHERE deleted_at IS NULL AND CASE WHEN json_valid(event_json) THEN json_extract(event_json, '$.tracking_id') END = ? ORDER BY created_at, id LIMIT 1".into(),
            vec![json!(crate::product::onboarding::demo::TRACKING_ID)],
        ).await.map_err(failure)?;
        let id = existing.first().and_then(|row| row["id"].as_str())
            .map(str::to_owned).unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut statements = Vec::new();
        if existing.is_empty() {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            statements.push(statement(
                "INSERT INTO sessions (id,title,kind,event_json) VALUES (?,'Welcome to Anarlog','meeting',?)",
                vec![json!(id), json!(json!({
                    "tracking_id": crate::product::onboarding::demo::TRACKING_ID, "calendar_id": "", "title": "Welcome to Anarlog",
                    "started_at": now, "ended_at": "", "is_all_day": false,
                    "has_recurrence_rules": false, "meeting_link": crate::product::onboarding::demo::URL,
                    "description": "A private, prerecorded introduction to Anarlog."
                }).to_string())],
            ));
            statements.push(statement(
                "INSERT INTO session_documents (id,session_id,body) VALUES (?,?,?)",
                vec![json!(id), json!(id), json!(anlg_tiptap::md_to_tiptap_json(WELCOME).map_err(failure)?.to_string())],
            ));
        }
        statements.push(setting(crate::product::onboarding::NEEDED_KEY, Value::Bool(false)));
        services.executor.execute_transaction(statements).await.map_err(failure)?;
        Ok(id.into())
    })?.receive().await
}

pub fn statement(sql: &str, params: Vec<Value>) -> TransactionStatement {
    TransactionStatement {
        sql: sql.into(),
        params,
        expected_rows_affected: Some(1),
    }
}

pub fn setting(key: &str, value: Value) -> TransactionStatement {
    statement(
        "INSERT INTO app_settings (id,value_json) VALUES (?,?) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        vec![json!(key), json!(value.to_string())],
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalMeeting {
    pub version: u32,
    pub session: Value,
    pub documents: Vec<Value>,
    pub transcripts: Vec<Value>,
    #[serde(default)]
    pub participants: Vec<Value>,
    #[serde(default)]
    pub humans: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_human_id: Option<String>,
}

impl CanonicalMeeting {
    pub fn title(&self) -> &str {
        self.session["title"].as_str().unwrap_or("Untitled")
    }
}

pub async fn snapshot(runtime: &RuntimeHandle, id: SessionId) -> Result<CanonicalMeeting> {
    runtime.submit(move |services| async move {
        let mut session = services.executor.execute(
            "SELECT * FROM sessions WHERE id=? AND deleted_at IS NULL".into(), vec![json!(id)]
        ).await.map_err(failure)?.into_iter().next().ok_or(ServiceError::Conflict)?;
        let documents = services.executor.execute(
            "SELECT * FROM session_documents WHERE session_id=? AND deleted_at IS NULL ORDER BY sort_order,id".into(), vec![json!(id)]
        ).await.map_err(failure)?;
        let transcripts = services.executor.execute(
            "SELECT * FROM transcripts WHERE session_id=? AND deleted_at IS NULL ORDER BY started_at_ms,id".into(), vec![json!(id)]
        ).await.map_err(failure)?;
        let participants = services.executor.execute("SELECT * FROM session_participants WHERE session_id=? AND deleted_at IS NULL ORDER BY created_at,id".into(),vec![json!(id)]).await.map_err(failure)?;
        let has_local_transcript = transcripts.iter().any(|transcript| {
            !crate::meeting::speaker::is_imported_source(transcript["source"].as_str())
                && crate::meeting::speaker::parse_metadata_self_override(
                    transcript["metadata_json"].as_str(),
                ) == crate::meeting::speaker::TranscriptSelfOverride::Inherit
        });
        let self_human_id = if has_local_transcript {
            crate::meeting::speaker::load_self_identity(&services)
                .await?
                .human_id
        } else {
            let mut transcript_self_overrides = transcripts
                .iter()
                .filter(|transcript| {
                    !crate::meeting::speaker::is_imported_source(transcript["source"].as_str())
                })
                .map(|transcript| {
                    crate::meeting::speaker::parse_metadata_self_override(
                        transcript["metadata_json"].as_str(),
                    )
                });
            match transcript_self_overrides.next() {
                Some(crate::meeting::speaker::TranscriptSelfOverride::Human(first))
                    if transcript_self_overrides.all(|other| {
                        matches!(
                            other,
                            crate::meeting::speaker::TranscriptSelfOverride::Human(ref id)
                                if id == &first
                        )
                    }) =>
                {
                    crate::meeting::speaker::load_human_identity(&services, first)
                        .await?
                        .human_id
                }
                _ => None,
            }
        };
        if let Some(cleaned_metadata) =
            crate::meeting::speaker::without_metadata_self_human_id(
                session["metadata_json"].as_str(),
            )?
            && let Some(obj) = session.as_object_mut()
        {
            obj.insert("metadata_json".into(), json!(cleaned_metadata));
        }
        let humans = services.executor.execute(
            "SELECT * FROM humans WHERE deleted_at IS NULL AND (
                id IN (SELECT human_id FROM session_participants WHERE session_id=? AND deleted_at IS NULL)
                OR (? IS NOT NULL AND id = ?)
                OR EXISTS (
                    SELECT 1 FROM transcripts t
                    WHERE t.session_id = ? AND t.deleted_at IS NULL
                      AND json_valid(t.metadata_json)
                      AND json_extract(t.metadata_json, '$.self_human_id') = humans.id
                )
                OR EXISTS (
                    SELECT 1 FROM transcripts t, json_each(t.speaker_hints_json) j
                    WHERE t.session_id = ? AND t.deleted_at IS NULL
                      AND json_valid(j.value)
                      AND CASE
                          WHEN json_type(j.value, '$.value') = 'text' AND json_valid(json_extract(j.value, '$.value'))
                              THEN json_extract(json_extract(j.value, '$.value'), '$.human_id')
                          ELSE json_extract(j.value, '$.value.human_id')
                      END = humans.id
                )
            ) ORDER BY id".into(),
            vec![json!(id), json!(self_human_id), json!(self_human_id), json!(id), json!(id)],
        ).await.map_err(failure)?;
        Ok(CanonicalMeeting { version: 1, session, documents, transcripts, participants, humans, self_human_id })
    })?.receive().await
}

pub async fn import_files(
    runtime: &RuntimeHandle,
    paths: Vec<PathBuf>,
    cancel: CancellationToken,
) -> Result<Vec<SessionId>> {
    if paths.is_empty() || paths.len() > 1000 {
        return Err(failure("Select between 1 and 1,000 files"));
    }
    let worker_cancel = cancel.clone();
    let meetings = runtime
        .service(move |_| async move {
            tokio::task::spawn_blocking(move || {
                let cancel = worker_cancel;
                let mut bytes = 0;
                let mut meetings = Vec::new();
                for path in paths {
                    if cancel.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    let metadata = std::fs::metadata(&path).map_err(failure)?;
                    bytes += metadata.len();
                    if !metadata.is_file()
                        || metadata.len() > 20 * 1024 * 1024
                        || bytes > 100 * 1024 * 1024
                    {
                        return Err(failure("Import exceeds 20 MB per file or 100 MB total"));
                    }
                    let mut content = String::new();
                    std::fs::File::open(&path)
                        .map_err(failure)?
                        .take(20 * 1024 * 1024 + 1)
                        .read_to_string(&mut content)
                        .map_err(failure)?;
                    if content.len() > 20 * 1024 * 1024 {
                        return Err(failure("File grew beyond import limit"));
                    }
                    let extension = path
                        .extension()
                        .and_then(|v| v.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    let title = path
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .unwrap_or("Imported meeting");
                    let parsed = parse_file(&extension, title, &content, &cancel)?;
                    if let Some(refusal) = markdown_refusal(&extension, &parsed) {
                        return Err(failure(crate::i18n::source_message(
                            match refusal {
                                Refusal::TooLarge => crate::i18n::IMPORT_STOPPED_BY_LARGE_NOTE,
                                Refusal::TooNested => crate::i18n::IMPORT_STOPPED_BY_NESTED_NOTE,
                            },
                            &[("file", &file_name(&path))],
                        )));
                    }
                    meetings.extend(parsed);
                }
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                Ok(meetings)
            })
            .await
            .map_err(failure)?
        })?
        .receive()
        .await?;
    import_meetings(runtime, meetings, cancel).await
}

pub async fn import_meetings(
    runtime: &RuntimeHandle,
    meetings: Vec<CanonicalMeeting>,
    cancel: CancellationToken,
) -> Result<Vec<SessionId>> {
    if meetings.is_empty() || meetings.len() > 20_000 {
        return Err(failure("Import needs between 1 and 20,000 meetings"));
    }
    runtime
        .submit(move |services| async move {
            let library = Library::current(&services).await?;
            let mut tracked_speaker_only = load_tracked_speaker_only_humans(&services).await?;
            let mut statements = Vec::new();
            let mut ids = Vec::new();
            let mut humans: std::collections::BTreeMap<String, ImportedHuman> =
                std::collections::BTreeMap::new();
            for meeting in meetings {
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                if meeting.version != 1 {
                    return Err(failure("Unknown canonical export version"));
                }
                let id = meeting.session["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| failure("Missing session id"))?
                    .to_owned();
                let mut session_row = meeting.session;
                let imported_self_id = meeting
                    .self_human_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        crate::meeting::speaker::parse_metadata_self_human_id(
                            session_row["metadata_json"].as_str(),
                        )
                    });
                if let Some(cleaned_metadata) =
                    crate::meeting::speaker::without_metadata_self_human_id(
                        session_row["metadata_json"].as_str(),
                    )?
                    && let Some(obj) = session_row.as_object_mut()
                {
                    obj.insert("metadata_json".into(), json!(cleaned_metadata));
                }
                statements
                    .push(insert_row(&services, "sessions", session_row, Some(&library)).await?);
                for doc in meeting.documents {
                    if doc["session_id"].as_str() != Some(&id) {
                        return Err(failure("Mismatched document session"));
                    }
                    if doc["body_format"].as_str() == Some("prosemirror_json") {
                        let value: Value = serde_json::from_str(
                            doc["body"]
                                .as_str()
                                .ok_or_else(|| failure("Invalid document body"))?,
                        )
                        .map_err(failure)?;
                        if value["type"] != "doc" {
                            return Err(failure("Invalid document root"));
                        }
                    }
                    statements.push(
                        insert_row(&services, "session_documents", doc, Some(&library)).await?,
                    );
                }
                for mut transcript in meeting.transcripts {
                    if transcript["session_id"].as_str() != Some(&id) {
                        return Err(failure("Mismatched transcript session"));
                    }
                    if !crate::meeting::speaker::is_imported_source(transcript["source"].as_str())
                        && crate::meeting::speaker::parse_metadata_self_override(
                            transcript["metadata_json"].as_str(),
                        ) == crate::meeting::speaker::TranscriptSelfOverride::Inherit
                    {
                        let updated_metadata =
                            crate::meeting::speaker::with_metadata_self_human_id(
                                transcript["metadata_json"].as_str(),
                                imported_self_id.as_deref(),
                            )?;
                        if let Some(obj) = transcript.as_object_mut() {
                            obj.insert("metadata_json".into(), json!(updated_metadata));
                        }
                    }
                    statements.push(
                        insert_row(&services, "transcripts", transcript, Some(&library)).await?,
                    );
                }
                let mut participant_human_ids = std::collections::HashSet::new();
                for participant in meeting.participants {
                    if participant["session_id"].as_str() != Some(&id) {
                        return Err(failure("Mismatched participant session"));
                    }
                    if let Some(human_id) = participant["human_id"]
                        .as_str()
                        .filter(|human_id| !human_id.is_empty())
                    {
                        participant_human_ids.insert(human_id.to_owned());
                    }
                    statements.push(
                        insert_row(
                            &services,
                            "session_participants",
                            participant,
                            Some(&library),
                        )
                        .await?,
                    );
                }
                for human in meeting.humans {
                    let id = human["id"]
                        .as_str()
                        .ok_or_else(|| failure("Human lacks id"))?
                        .to_owned();
                    let strict = participant_human_ids.contains(&id);
                    if let Some(entry) = humans.get_mut(&id) {
                        if strict {
                            if entry.strict {
                                if entry.row != human {
                                    return Err(ServiceError::Conflict);
                                }
                            } else if entry.write == HumanWrite::Insert {
                                if matches!(
                                    resolve_speaker_only_upgrade(&entry.row, &human)?,
                                    SpeakerOnlyUpgrade::ReplaceWithIncoming
                                ) {
                                    entry.row = human;
                                }
                                entry.strict = true;
                            } else if entry.upgradeable_existing {
                                if matches!(
                                    resolve_speaker_only_upgrade(&entry.row, &human)?,
                                    SpeakerOnlyUpgrade::ReplaceWithIncoming
                                ) {
                                    entry.row = human;
                                    entry.write = HumanWrite::Update;
                                }
                                entry.strict = true;
                                entry.upgradeable_existing = false;
                            } else {
                                if entry.row != human {
                                    return Err(ServiceError::Conflict);
                                }
                                entry.strict = true;
                            }
                        } else if entry.write == HumanWrite::Insert
                            && !entry.strict
                            && is_newer_speaker_only_revision(&human, &entry.row)
                        {
                            entry.row = human;
                        }
                        continue;
                    }
                    let existing = services
                        .executor
                        .execute("SELECT * FROM humans WHERE id=?".into(), vec![json!(id)])
                        .await
                        .map_err(failure)?;
                    if let Some(existing) = existing.into_iter().next() {
                        if !existing["deleted_at"].is_null() {
                            return Err(ServiceError::Conflict);
                        }
                        let is_untouched_speaker_only = tracked_speaker_only
                            .get(&id)
                            .is_some_and(|recorded| recorded == &existing);
                        if strict {
                            if existing == human {
                                humans.insert(
                                    id,
                                    ImportedHuman {
                                        row: existing,
                                        strict: true,
                                        write: HumanWrite::Reuse,
                                        upgradeable_existing: false,
                                    },
                                );
                            } else if is_untouched_speaker_only {
                                let (row, write) =
                                    match resolve_speaker_only_upgrade(&existing, &human)? {
                                        SpeakerOnlyUpgrade::ReplaceWithIncoming => {
                                            (human, HumanWrite::Update)
                                        }
                                        SpeakerOnlyUpgrade::KeepCurrent => {
                                            (existing, HumanWrite::Reuse)
                                        }
                                    };
                                humans.insert(
                                    id,
                                    ImportedHuman {
                                        row,
                                        strict: true,
                                        write,
                                        upgradeable_existing: false,
                                    },
                                );
                            } else {
                                return Err(ServiceError::Conflict);
                            }
                        } else {
                            humans.insert(
                                id,
                                ImportedHuman {
                                    row: existing,
                                    strict: false,
                                    write: HumanWrite::Reuse,
                                    upgradeable_existing: is_untouched_speaker_only,
                                },
                            );
                        }
                    } else {
                        humans.insert(
                            id,
                            ImportedHuman {
                                row: human,
                                strict,
                                write: HumanWrite::Insert,
                                upgradeable_existing: false,
                            },
                        );
                    }
                }
                ids.push(SessionId(id.into()));
            }
            let needs_human_columns = humans.values().any(|entry| {
                entry.write == HumanWrite::Update
                    || (entry.write == HumanWrite::Insert && !entry.strict)
            });
            let human_columns = if needs_human_columns {
                table_columns(&services, "humans").await?
            } else {
                Vec::new()
            };
            let mut new_speaker_only_ids = Vec::new();
            let mut tracked_dirty = false;
            for (id, entry) in humans {
                match entry.write {
                    HumanWrite::Insert => {
                        statements.push(insert_row(&services, "humans", entry.row, None).await?);
                        if entry.strict {
                            tracked_dirty |= tracked_speaker_only.remove(&id).is_some();
                        } else {
                            tracked_speaker_only.remove(&id);
                            new_speaker_only_ids.push(id);
                            tracked_dirty = true;
                        }
                    }
                    HumanWrite::Update => {
                        if let Some(stmt) = update_human_statement(&human_columns, &entry.row)? {
                            statements.push(stmt);
                        }
                        tracked_dirty |= tracked_speaker_only.remove(&id).is_some();
                    }
                    HumanWrite::Reuse => {
                        if entry.strict || !entry.upgradeable_existing {
                            tracked_dirty |= tracked_speaker_only.remove(&id).is_some();
                        }
                    }
                }
            }
            if tracked_dirty {
                statements.push(tracked_speaker_only_statement(
                    &human_columns,
                    &tracked_speaker_only,
                    &new_speaker_only_ids,
                )?);
            }
            if statements.len() > 20_000 {
                return Err(failure("Import exceeds transaction limit"));
            }
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            services
                .executor
                .execute_transaction(statements)
                .await
                .map_err(failure)?;
            Ok(ids)
        })?
        .receive()
        .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HumanWrite {
    Reuse,
    Insert,
    Update,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpeakerOnlyUpgrade {
    KeepCurrent,
    ReplaceWithIncoming,
}

struct ImportedHuman {
    row: Value,
    strict: bool,
    write: HumanWrite,
    upgradeable_existing: bool,
}

fn parse_human_updated_at(row: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = row.get("updated_at")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
}

fn compare_human_revision(incoming: &Value, current: &Value) -> Option<std::cmp::Ordering> {
    Some(parse_human_updated_at(incoming)?.cmp(&parse_human_updated_at(current)?))
}

fn is_newer_speaker_only_revision(incoming: &Value, current: &Value) -> bool {
    if incoming.get("deleted_at").is_some_and(|v| !v.is_null()) {
        return false;
    }
    match (
        parse_human_updated_at(incoming),
        parse_human_updated_at(current),
    ) {
        (Some(incoming_ts), Some(current_ts)) => incoming_ts > current_ts,
        (Some(_), None) => true,
        _ => false,
    }
}

fn resolve_speaker_only_upgrade(current: &Value, incoming: &Value) -> Result<SpeakerOnlyUpgrade> {
    if current == incoming {
        return Ok(SpeakerOnlyUpgrade::KeepCurrent);
    }
    if current.get("deleted_at").is_some_and(|v| !v.is_null())
        || incoming.get("deleted_at").is_some_and(|v| !v.is_null())
    {
        return Err(ServiceError::Conflict);
    }
    match compare_human_revision(incoming, current) {
        Some(std::cmp::Ordering::Greater) => Ok(SpeakerOnlyUpgrade::ReplaceWithIncoming),
        Some(std::cmp::Ordering::Less) => Ok(SpeakerOnlyUpgrade::KeepCurrent),
        Some(std::cmp::Ordering::Equal) | None => Err(ServiceError::Conflict),
    }
}

async fn load_tracked_speaker_only_humans(
    services: &Services,
) -> Result<std::collections::BTreeMap<String, Value>> {
    let rows = services
        .executor
        .execute(
            "SELECT value_json FROM app_settings WHERE id=?".into(),
            vec![json!(SPEAKER_ONLY_IMPORTED_HUMANS_KEY)],
        )
        .await
        .map_err(failure)?;
    Ok(rows
        .first()
        .and_then(|row| row["value_json"].as_str())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map.into_iter().collect()),
            _ => None,
        })
        .unwrap_or_default())
}

async fn table_columns(services: &Services, table: &str) -> Result<Vec<String>> {
    let columns = services
        .executor
        .execute(format!("PRAGMA table_info(\"{table}\")"), vec![])
        .await
        .map_err(failure)?;
    columns
        .into_iter()
        .map(|column| {
            column["name"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| failure("Table column lacks name"))
        })
        .collect()
}

fn update_human_statement(columns: &[String], row: &Value) -> Result<Option<TransactionStatement>> {
    let row = row
        .as_object()
        .ok_or_else(|| failure("Expected canonical row object"))?;
    if row.is_empty()
        || row
            .keys()
            .any(|key| !columns.iter().any(|column| column == key))
    {
        return Err(failure(
            "Export contains unknown database columns; update the app before importing",
        ));
    }
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| failure("Missing canonical row id"))?;
    let mut assignments = Vec::with_capacity(row.len());
    let mut params = Vec::with_capacity(row.len());
    for (key, value) in row {
        if key == "id" {
            continue;
        }
        assignments.push(format!("\"{}\"=?", key.replace('"', "\"\"")));
        params.push(value.clone());
    }
    if assignments.is_empty() {
        return Ok(None);
    }
    params.push(json!(id));
    Ok(Some(statement(
        &format!(
            "UPDATE humans SET {} WHERE id=? AND deleted_at IS NULL",
            assignments.join(",")
        ),
        params,
    )))
}

fn tracked_speaker_only_statement(
    columns: &[String],
    retained: &std::collections::BTreeMap<String, Value>,
    newly_inserted_ids: &[String],
) -> Result<TransactionStatement> {
    if retained.is_empty() && newly_inserted_ids.is_empty() {
        return Ok(TransactionStatement {
            sql: "DELETE FROM app_settings WHERE id=?".into(),
            params: vec![json!(SPEAKER_ONLY_IMPORTED_HUMANS_KEY)],
            expected_rows_affected: None,
        });
    }
    if newly_inserted_ids.is_empty() {
        return Ok(setting(
            SPEAKER_ONLY_IMPORTED_HUMANS_KEY,
            Value::Object(
                retained
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
        ));
    }
    let retained_json = serde_json::to_string(retained).map_err(failure)?;
    let new_ids_json = serde_json::to_string(newly_inserted_ids).map_err(failure)?;
    let row_json_fields = columns
        .iter()
        .map(|col| {
            format!(
                "'{}',\"{}\"",
                col.replace('\'', "''"),
                col.replace('"', "\"\"")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    Ok(statement(
        &format!(
            "INSERT INTO app_settings (id,value_json) VALUES (?,COALESCE((SELECT json_group_object(k,json(v)) FROM (SELECT key AS k, value AS v FROM json_each(?) UNION ALL SELECT id AS k, json_object({row_json_fields}) AS v FROM humans WHERE id IN (SELECT value FROM json_each(?)))),'{{}}')) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')"
        ),
        vec![
            json!(SPEAKER_ONLY_IMPORTED_HUMANS_KEY),
            json!(retained_json),
            json!(new_ids_json),
        ],
    ))
}

struct Library {
    workspace: Value,
    owner: Value,
}

impl Library {
    async fn current(services: &Services) -> Result<Self> {
        let rows = services.executor.execute(
            "SELECT COALESCE((SELECT json_extract(value_json, '$.workspace_id') FROM app_settings WHERE id = 'cloudsync_workspace_binding'), '') AS workspace, COALESCE((SELECT library_workspace_id FROM local_library_connections WHERE active = 1), NULLIF((SELECT json_extract(value_json, '$.workspace_id') FROM app_settings WHERE id = 'cloudsync_workspace_binding'), ''), '') AS owner".into(),
            vec![],
        ).await.map_err(failure)?;
        let row = rows
            .first()
            .ok_or_else(|| failure("Library lookup returned no row"))?;
        Ok(Self {
            workspace: row["workspace"].clone(),
            owner: row["owner"].clone(),
        })
    }
}

async fn insert_row(
    services: &Services,
    table: &str,
    mut row: Value,
    library: Option<&Library>,
) -> Result<TransactionStatement> {
    let columns = services
        .executor
        .execute(format!("PRAGMA table_info(\"{table}\")"), vec![])
        .await
        .map_err(failure)?;
    let row = row
        .as_object_mut()
        .ok_or_else(|| failure("Expected canonical row object"))?;
    if let Some(library) = library {
        let has = |name: &str| columns.iter().any(|column| column["name"] == name);
        for (column, value) in [
            ("workspace_id", &library.workspace),
            ("owner_user_id", &library.owner),
        ] {
            if has(column) {
                row.insert(column.into(), value.clone());
            }
        }
        for column in ["created_by", "updated_by"] {
            if has(column)
                && row
                    .get(column)
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                row.insert(column.into(), library.owner.clone());
            }
        }
    }
    if row.is_empty()
        || row.keys().any(|key| {
            !columns
                .iter()
                .any(|column| column["name"].as_str() == Some(key))
        })
    {
        return Err(failure(
            "Export contains unknown database columns; update the app before importing",
        ));
    }
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| failure("Missing canonical row id"))?;
    if !services
        .executor
        .execute(
            format!("SELECT id FROM {table} WHERE id=?"),
            vec![json!(id)],
        )
        .await
        .map_err(failure)?
        .is_empty()
    {
        return Err(ServiceError::Conflict);
    }
    let names = row
        .keys()
        .map(|key| format!("\"{}\"", key.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; row.len()].join(",");
    Ok(statement(
        &format!("INSERT INTO {table} ({names}) VALUES ({placeholders})"),
        row.values().cloned().collect(),
    ))
}

pub fn markdown_refusal(extension: &str, meetings: &[CanonicalMeeting]) -> Option<Refusal> {
    if !matches!(extension, "md" | "markdown") {
        return None;
    }
    meetings
        .iter()
        .flat_map(|meeting| &meeting.documents)
        .filter_map(|document| document["body"].as_str())
        .find_map(document::refusal)
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub fn parse(extension: &str, title: &str, content: &str) -> Result<Vec<CanonicalMeeting>> {
    parse_cancellable(extension, title, content, &CancellationToken::new())
}

pub fn parse_file(
    extension: &str,
    title: &str,
    content: &str,
    cancel: &CancellationToken,
) -> Result<Vec<CanonicalMeeting>> {
    if !matches!(extension, "md" | "markdown") {
        return parse_cancellable(extension, title, content, cancel);
    }
    let mut body = anlg_tiptap::md_to_tiptap_json(content).map_err(failure)?;
    if has_note_body_content(&body.to_string(), "prosemirror_json") {
        finish_checked_tasks(&mut body);
    }
    Ok(vec![from_body(title, body)])
}

fn finish_checked_tasks(node: &mut Value) {
    if node["type"] == "taskItem"
        && node["attrs"]["checked"] == true
        && node["attrs"].get("status").is_none()
    {
        node["attrs"]["status"] = json!("done");
    }
    let children = node.get_mut("content").and_then(Value::as_array_mut);
    for child in children.into_iter().flatten() {
        finish_checked_tasks(child);
    }
}

fn parse_cancellable(
    extension: &str,
    title: &str,
    content: &str,
    cancel: &CancellationToken,
) -> Result<Vec<CanonicalMeeting>> {
    if cancel.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    if extension == "json" {
        let value: Value = serde_json::from_str(content).map_err(failure)?;
        if value.get("version").is_some() && value.get("session").is_some() {
            return Ok(vec![serde_json::from_value(value).map_err(failure)?]);
        }
        let values = if let Value::Array(items) = value {
            items
        } else {
            [
                "meetings",
                "conversations",
                "documents",
                "notes",
                "recordings",
                "results",
                "items",
                "data",
            ]
            .iter()
            .find_map(|key| value[*key].as_array().cloned())
            .unwrap_or_else(|| vec![value])
        };
        return values.into_iter().map(|value| {
            if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
            if value.get("version").is_some() && value.get("session").is_some() {return serde_json::from_value(value).map_err(failure);}
            let title = first_text(&value,&["title","name","subject","meeting_title","meetingTitle","topic"]).unwrap_or(title);
            let notes = first_text(&value,&["notes","note","content","markdown","private_notes","enhanced_notes","meeting_notes"]);
            let summary = first_text(&value,&["summary","ai_summary","aiSummary","overview","synopsis"]);
            let mut meeting = from_markdown(title, notes.unwrap_or(""))?;
            if let Some(summary) = summary {
                meeting.documents.push(json!({"id":Uuid::new_v4().to_string(),"session_id":meeting.session["id"],"kind":"summary","body_format":"prosemirror_json","body":anlg_tiptap::md_to_tiptap_json(summary).map_err(failure)?.to_string()}));
            }
            let transcript = ["transcript","transcription","transcriptSegments","utterances","segments","sentences","dialogue"].iter().find_map(|key|value.get(*key));
            if let Some(transcript) = transcript {
                let segments = match transcript {
                    Value::String(text) => text_segments(text),
                    Value::Array(segments) => segments.clone(),
                    _ => return Err(failure("Transcript must be text or segments; original file is unchanged")),
                };
                let mut words = Vec::new();
                for (index,segment) in segments.iter().enumerate() {
                    if cancel.is_cancelled() {return Err(ServiceError::Cancelled);}
                    let text = first_text(segment,&["text","content","sentence"]).ok_or_else(|| failure("Transcript segment lacks text"))?;
                    let start = segment["start_ms"].as_u64().or(segment["startMs"].as_u64()).unwrap_or(index as u64);
                    let end = segment["end_ms"].as_u64().or(segment["endMs"].as_u64()).unwrap_or(start + 1);
                    words.push(json!({"id":Uuid::new_v4().to_string(),"text":text,"start_ms":start,"end_ms":end,"channel":0,"speaker":segment["speaker"]}));
                }
                let ended_at=words.iter().filter_map(|word|word["end_ms"].as_u64()).max().unwrap_or(0);
                meeting.transcripts.push(json!({"id":Uuid::new_v4().to_string(),"session_id":meeting.session["id"],"source":"import","started_at_ms":0,"ended_at_ms":ended_at,"words_json":serde_json::to_string(&words).map_err(failure)?,"metadata_json":value.to_string()}));
            }
            if notes.is_none() && summary.is_none() && transcript.is_none() {
                meeting = from_markdown(title,&format!("```json\n{}\n```",serde_json::to_string_pretty(&value).map_err(failure)?))?;
            }
            if let Some(attendees) = value["attendees"].as_array().or(value["participants"].as_array()) {
                for person in attendees { meeting.participants.push(json!({"id":Uuid::new_v4().to_string(),"session_id":meeting.session["id"],"display_name":person["name"].as_str().or(person.as_str()).unwrap_or(""),"email":person["email"].as_str().unwrap_or(""),"source":"auto"})); }
            }
            let date = |keys: &[&str]| keys.iter().find_map(|key| iso_date(&value[*key]));
            if let Some(started) = date(&["started_at","startedAt","start_time","startTime","meeting_date","meetingDate","recording_date","recordingDate","date","created_at","createdAt"]) {
                meeting.session["created_at"] = json!(started);
                meeting.session["started_at"] = json!(started);
                for row in meeting.documents.iter_mut().chain(&mut meeting.transcripts).chain(&mut meeting.participants) {
                    row["created_at"] = json!(started);
                }
            }
            if let Some(ended) = date(&["ended_at","endedAt","end_time","endTime"]) {
                meeting.session["ended_at"] = json!(ended);
            }
            meeting.session["metadata_json"] = json!(json!({"import_original":value}).to_string());
            Ok(meeting)
        }).collect();
    }
    match extension {
        "md" | "markdown" => Ok(vec![from_markdown(title, content)?]),
        "txt" => parse(
            "json",
            title,
            &json!({"title":title,"transcript":text_segments(content),"import_original":content})
                .to_string(),
        ),
        "csv" => {
            let mut reader = csv::Reader::from_reader(content.as_bytes());
            let headers = reader.headers().map_err(failure)?.clone();
            let values = reader
                .records()
                .map(|record| {
                    let record = record.map_err(failure)?;
                    Ok(Value::Object(
                        headers
                            .iter()
                            .zip(record.iter())
                            .map(|(key, value)| (key.to_string(), json!(value)))
                            .collect(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            parse(
                "json",
                title,
                &serde_json::to_string(&values).map_err(failure)?,
            )
        }
        "vtt" | "srt" => {
            let segments = anlg_meeting_import::parse_vtt(content);
            if segments.is_empty() {
                return Err(failure("No valid caption segments found"));
            }
            let value = json!({"title":title,"transcript":segments,"import_original":content});
            parse("json", title, &value.to_string())
        }
        _ => Err(failure(
            "Choose CSV, Markdown, text, SRT, VTT or meeting JSON",
        )),
    }
}

fn from_markdown(title: &str, content: &str) -> Result<CanonicalMeeting> {
    let body = anlg_tiptap::md_to_tiptap_json(content).map_err(failure)?;
    Ok(from_body(title, body))
}

fn from_body(title: &str, mut body: Value) -> CanonicalMeeting {
    let id = Uuid::new_v4().to_string();
    if body["content"].as_array().is_some_and(Vec::is_empty) {
        body["content"] = json!([{"type": "paragraph"}]);
    }
    CanonicalMeeting {
        version: 1,
        session: json!({"id":id,"title":title,"kind":"meeting"}),
        documents: vec![
            json!({"id":id,"session_id":id,"body_format":"prosemirror_json","body":body.to_string()}),
        ],
        transcripts: vec![],
        participants: vec![],
        humans: vec![],
        self_human_id: None,
    }
}

fn iso_date(value: &Value) -> Option<String> {
    use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
    let date = match value {
        Value::Number(number) => {
            let number = number.as_f64()?;
            let millis = if number < 10_000_000_000. {
                number * 1000.
            } else {
                number
            };
            DateTime::from_timestamp_millis(millis as i64)?
        }
        Value::String(text) => {
            let text = text.trim();
            DateTime::parse_from_rfc3339(text)
                .map(|date| date.with_timezone(&Utc))
                .ok()
                .or_else(|| {
                    [
                        "%Y-%m-%dT%H:%M:%S%.f",
                        "%Y-%m-%d %H:%M:%S%.f",
                        "%Y-%m-%dT%H:%M",
                        "%Y-%m-%d %H:%M",
                    ]
                    .iter()
                    .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
                    .and_then(|date| Local.from_local_datetime(&date).earliest())
                    .map(|date| date.with_timezone(&Utc))
                })
                .or_else(|| {
                    NaiveDate::parse_from_str(text, "%Y-%m-%d")
                        .ok()?
                        .and_hms_opt(0, 0, 0)
                        .map(|date| date.and_utc())
                })?
        }
        _ => return None,
    };
    Some(date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn first_text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| value[*key].as_str())
}

fn text_segments(content: &str) -> Vec<Value> {
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .map(|(index, line)| {
            let (speaker, text) = line
                .split_once(": ")
                .filter(|(speaker, _)| speaker.len() < 60)
                .unwrap_or(("", line));
            json!({"speaker":speaker,"text":text,"start_ms":index,"end_ms":index+1})
        })
        .collect()
}

pub async fn setting_value(runtime: &RuntimeHandle, key: Arc<str>) -> Result<Option<Value>> {
    runtime
        .submit(move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id=?".into(),
                    vec![json!(key)],
                )
                .await
                .map_err(failure)?;
            rows.first()
                .map(|row| {
                    serde_json::from_str(row["value_json"].as_str().unwrap_or("null"))
                        .map_err(failure)
                })
                .transpose()
        })?
        .receive()
        .await
}
