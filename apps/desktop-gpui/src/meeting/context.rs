use std::sync::Arc;

use anlg_template_app::{
    ContextBlock, EnhanceSystem, EnhanceTemplate, EnhanceUser, Participant, Segment, Session,
    SessionContext, Template, Transcript,
};
use desktop_runtime::{
    CancellationToken, DocumentId, DocumentSnapshot, Result, RuntimeHandle, ServiceError, SessionId,
};
use serde_json::{Value, json};

use super::{
    ai::{Message, Part, Role, SummaryContext},
    ai_view::{AiContext, ContextPurpose, ContextResolver},
    config::preferences,
    model::{MAX_TEXT, failure},
    store::{TranscriptStore, statement, string},
};

pub fn resolver(runtime: RuntimeHandle) -> ContextResolver {
    Arc::new(move |session, purpose| {
        let runtime = runtime.clone();
        Box::pin(async move {
            match purpose {
                ContextPurpose::Preview => {
                    load_context(&runtime, session, SummaryRequest::Preview, None).await
                }
                ContextPurpose::Live(live) => {
                    load_context(&runtime, session, SummaryRequest::Preview, Some(live)).await
                }
                ContextPurpose::Summarize => load(&runtime, session).await,
            }
        })
    })
}

pub async fn load(runtime: &RuntimeHandle, session: SessionId) -> Result<AiContext> {
    load_context(
        runtime,
        session,
        SummaryRequest::Prepare {
            target: None,
            template: None,
            if_empty: false,
        },
        None,
    )
    .await
}

/// The summary document to write and its context. `target` regenerates that summary;
/// `template` is an explicit choice (`Some(None)` is Auto), otherwise shipping's enhancer
/// order applies: the summary's template, the memo's, then the default template.
/// When `if_empty` is set and a summary already has content, returns `Ok(None)` without
/// mutating or creating summary metadata.
pub async fn load_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    target: Option<DocumentId>,
    template: Option<Option<String>>,
    if_empty: bool,
) -> Result<Option<(DocumentSnapshot, SummaryContext)>> {
    let Some(context) = load_context_opt(
        runtime,
        session,
        SummaryRequest::Prepare {
            target,
            template,
            if_empty,
        },
        None,
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(context.summary.ok_or(ServiceError::Conflict)?))
}

type LiveSegments = Arc<[Arc<anlg_listener_core::LiveTranscriptSegment>]>;

/// For chat's "What did I miss?": when the note's transcript started (wall-clock ms) and where
/// its latest speech ends (ms from that start), counting the live stream while recording.
/// `None` when nothing has been transcribed yet.
pub async fn speech_span(
    runtime: &RuntimeHandle,
    session: SessionId,
    live: Option<LiveSegments>,
) -> Result<Option<(i64, i64)>> {
    let transcripts = TranscriptStore(runtime.clone())
        .load(session, CancellationToken::new())?
        .receive()
        .await?;
    let Some(started_at) = transcripts
        .transcripts
        .iter()
        .filter_map(|t| u64::try_from(t.started_at).ok())
        .min()
    else {
        return Ok(None);
    };
    let spoken = |text: &str, words: usize| !text.trim().is_empty() || words > 0;
    let stored = transcripts
        .segments
        .iter()
        .filter(|segment| spoken(&segment.text, segment.words.len()))
        .map(|segment| segment.end_ms);
    let live = live
        .iter()
        .flat_map(|live| live.iter())
        .filter(|segment| spoken(&segment.text, segment.words.len()))
        .map(|segment| segment.end_ms);
    Ok(stored
        .chain(live)
        .max()
        .map(|latest| (i64::try_from(started_at).unwrap_or(i64::MAX), latest)))
}

enum SummaryRequest {
    Preview,
    Prepare {
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        if_empty: bool,
    },
}

/// Shipping's `resolveTemplateId` for a summary: an explicit choice wins, then the first
/// non-empty of the summary's, the memo's and the default template.
fn summary_template(
    explicit: Option<Option<String>>,
    summary: &str,
    memo: &str,
    default: &str,
) -> String {
    match explicit {
        Some(choice) => choice.unwrap_or_default(),
        None => [summary, memo, default]
            .into_iter()
            .find(|id| !id.is_empty())
            .unwrap_or_default()
            .to_owned(),
    }
}

async fn load_context(
    runtime: &RuntimeHandle,
    session: SessionId,
    request: SummaryRequest,
    live: Option<LiveSegments>,
) -> Result<AiContext> {
    load_context_opt(runtime, session, request, live)
        .await?
        .ok_or(ServiceError::Conflict)
}

async fn load_context_opt(
    runtime: &RuntimeHandle,
    session: SessionId,
    request: SummaryRequest,
    live: Option<LiveSegments>,
) -> Result<Option<AiContext>> {
    let settings = preferences(runtime).await?;
    let template_id = settings.text("selected_template_id");
    let Some(content) = snapshot(runtime, session.clone(), template_id, request).await? else {
        return Ok(None);
    };
    let transcripts = TranscriptStore(runtime.clone())
        .load(session.clone(), CancellationToken::new())?
        .receive()
        .await?;
    let started_at = transcripts
        .transcripts
        .iter()
        .filter_map(|t| u64::try_from(t.started_at).ok())
        .min();
    let transcript = match live {
        // While recording, the transcript the note shows (stored and live words), marked "now".
        Some(live) => {
            let stored: Vec<_> = transcripts
                .segments
                .iter()
                .map(|segment| (**segment).clone())
                .collect();
            Transcript {
                started_at,
                ended_at: None,
                segments: crate::editor::transcript::live_lines(&stored, &live)
                    .into_iter()
                    .map(|(speaker, start_ms, text)| Segment {
                        speaker,
                        text,
                        start_ms: Some(start_ms),
                    })
                    .collect(),
                now_ms: started_at.and_then(|started| {
                    let now = u64::try_from(chrono::Utc::now().timestamp_millis()).ok()?;
                    i64::try_from(now.checked_sub(started)?).ok()
                }),
            }
        }
        None => Transcript {
            started_at,
            ended_at: None,
            segments: transcripts
                .segments
                .iter()
                .map(|segment| Segment {
                    speaker: segment.speaker_label.clone(),
                    text: segment.text.clone(),
                    start_ms: Some(segment.start_ms),
                })
                .collect(),
            // Shipping marks "now" only while the session is recording.
            now_ms: None,
        },
    };
    let language = Some(settings.text("ai_language")).filter(|s| !s.is_empty());
    let system = anlg_template_app::render(Template::ChatSystem(anlg_template_app::ChatSystem {
        language: language.clone(),
    }))
    .map_err(failure)?;
    let block = anlg_template_app::render(Template::ContextBlock(ContextBlock {
        contexts: vec![SessionContext {
            session_id: Some(session.0.to_string()),
            title: content.session.title.clone(),
            date: content.session.started_at.clone(),
            raw_content: Some(content.memo.clone()),
            enhanced_content: content
                .summary
                .as_ref()
                .map(|summary| markdown(&summary.body, &summary.body_format))
                .transpose()?,
            meeting_chat: content.meeting_chat.clone(),
            transcript: Some(transcript.clone()),
            participants: content.participants.clone(),
            event: content.session.event.clone(),
        }],
        current_session_id: Some(session.0.to_string()),
    }))
    .map_err(failure)?;
    let prompt = format!("{system}\n\n{block}");
    if prompt.len() > MAX_TEXT {
        return Err(failure("Meeting context exceeds the provider input limit."));
    }
    let mut history = vec![Message {
        id: format!("context:{}", session.0),
        role: Role::System,
        parts: vec![Part::Text { text: prompt }],
    }];
    history.extend(content.history);
    let summary = SummaryContext {
        system: EnhanceSystem {
            language,
            format_override: if content.template.is_none() {
                settings.text("auto_summary_prompt")
            } else {
                String::new()
            },
        },
        user: EnhanceUser {
            session: content.session,
            participants: content.participants,
            template: content.template,
            transcripts: vec![transcript],
            pre_meeting_memo: content.pre_memo,
            post_meeting_memo: content.memo,
        },
    };
    Ok(Some(AiContext {
        group: session.0,
        history,
        summary: content.summary.map(|base| (base, summary)),
    }))
}

struct Snapshot {
    session: Session,
    memo: String,
    pre_memo: String,
    participants: Vec<Participant>,
    template: Option<EnhanceTemplate>,
    summary: Option<DocumentSnapshot>,
    history: Vec<Message>,
    meeting_chat: Option<String>,
}

async fn snapshot(
    runtime: &RuntimeHandle,
    session: SessionId,
    default_template: String,
    request: SummaryRequest,
) -> Result<Option<Snapshot>> {
    runtime.submit(move |services| async move {
        let rows = services.executor.execute("SELECT title, created_at, event_json, owner_user_id, workspace_id FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))".into(), vec![json!(session), super::access::param()]).await.map_err(failure)?;
        let row = rows.first().ok_or(ServiceError::Conflict)?;
        let title = string(row, "title")?.to_owned();
        let event: Value = serde_json::from_str(string(row, "event_json")?).unwrap_or(Value::Null);
        let event_name = event["title"].as_str().or_else(|| event["name"].as_str()).map(str::to_owned);
        let docs = services.executor.execute("SELECT id, session_id, body_format, body, updated_at, kind, template_id FROM session_documents WHERE session_id = ? AND deleted_at IS NULL AND kind NOT IN ('meeting_chat', 'meeting_screen') ORDER BY sort_order, created_at, id LIMIT 101".into(), vec![json!(session)]).await.map_err(failure)?;
        if docs.len() > 100 { return Err(failure("Meeting contains too many documents for AI context.")); }
        let is_summary = |document: &Value| document["kind"] == "summary" || document["kind"] == "template_output";
        let (target, explicit, if_empty) = match request {
            SummaryRequest::Preview => (None, None, false),
            SummaryRequest::Prepare {
                target,
                template,
                if_empty,
            } => (target, Some(template), if_empty),
        };
        let chosen = match &target {
            Some(id) => Some(docs.iter().find(|document| document["id"] == json!(id) && is_summary(document)).ok_or(ServiceError::Conflict)?),
            None => docs.iter().find(|document| is_summary(document)),
        };
        if if_empty {
            for document in docs.iter().filter(|document| {
                is_summary(document)
                    && target
                        .as_ref()
                        .is_none_or(|id| document["id"] == json!(id))
            }) {
                if crate::workspace::summary_has_content(string(document, "body")?, &title) {
                    return Ok(None);
                }
            }
        }
        let memo_template = docs.iter().find(|document| document["kind"] == "note").and_then(|document| document["template_id"].as_str()).unwrap_or_default();
        let chosen_template = chosen.and_then(|document| document["template_id"].as_str()).unwrap_or_default();
        let template_id = match &explicit {
            Some(explicit) => summary_template(explicit.clone(), chosen_template, memo_template, &default_template),
            None => chosen.map_or(default_template.clone(), |_| chosen_template.to_owned()),
        };
        let template_row = if template_id.is_empty() { None } else {
            services.executor.execute("SELECT title, description, sections_json FROM templates WHERE id = ?".into(), vec![json!(template_id)]).await.map_err(failure)?.into_iter().next()
        };
        let template = template_row.as_ref().map(|row| Ok::<_, ServiceError>(EnhanceTemplate {
            title: string(row, "title")?.into(),
            description: row["description"].as_str().map(str::to_owned),
            sections: serde_json::from_str(string(row, "sections_json")?).map_err(failure)?,
        })).transpose()?;
        let summary_title = template_row.as_ref().and_then(|row| row["title"].as_str()).map(str::trim).filter(|title| !title.is_empty()).unwrap_or("Summary").to_owned();
        let kind = if template_id.is_empty() { "summary" } else { "template_output" };
        let mut memo = String::new();
        for document in &docs {
            if string(document, "body")?.len() > MAX_TEXT { return Err(failure("Meeting document exceeds context limit.")); }
            if document["kind"] == "note" { memo = markdown(string(document, "body")?, string(document, "body_format")?)?; }
        }
        let summary = match (chosen, explicit.is_some()) {
            (Some(document), true) if document["template_id"] != json!(template_id) || document["kind"] != kind => {
                // Shipping's `replaceSummaryDocumentTemplate`, keeping the body until the new
                // summary replaces it.
                let id = string(document, "id")?.to_owned();
                services.executor.execute_transaction(vec![statement(
                    "UPDATE session_documents SET kind = ?, template_id = ?, title = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND session_id = ? AND kind IN ('summary', 'template_output') AND deleted_at IS NULL",
                    vec![json!(kind), json!(template_id), json!(summary_title), json!(id), json!(session)], Some(1)),
                ]).await.map_err(failure)?;
                let rows = services.executor.execute("SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = ?".into(), vec![json!(id)]).await.map_err(failure)?;
                Some(document_snapshot(
                    rows.first().ok_or(ServiceError::Conflict)?,
                    &services,
                )?)
            }
            (Some(document), _) => Some(document_snapshot(document, &services)?),
            (None, true) => {
                let id = uuid::Uuid::new_v4().to_string();
                let body = json!({"type": "doc", "content": []}).to_string();
                services.executor.execute_transaction(vec![statement(
                    "INSERT INTO session_documents (id, session_id, workspace_id, kind, template_id, title, body_format, body) SELECT ?, id, workspace_id, ?, ?, ?, 'prosemirror_json', ? FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))",
                    vec![json!(id), json!(kind), json!(template_id), json!(summary_title), json!(body), json!(session), super::access::param()], Some(1)),
                ]).await.map_err(failure)?;
                let rows = services.executor.execute("SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = ?".into(), vec![json!(id)]).await.map_err(failure)?;
                Some(document_snapshot(
                    rows.first().ok_or(ServiceError::Conflict)?,
                    &services,
                )?)
            }
            (None, false) => None,
        };
        let participants = services.executor.execute("SELECT COALESCE(NULLIF(h.name, ''), p.display_name) AS name, h.job_title FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL WHERE p.session_id = ? AND p.source <> 'excluded' AND p.deleted_at IS NULL ORDER BY p.id LIMIT 500".into(), vec![json!(session)]).await.map_err(failure)?
            .into_iter().map(|row| Participant { name: row["name"].as_str().unwrap_or_default().into(), job_title: row["job_title"].as_str().map(str::to_owned) }).collect();
        let chat = services.executor.execute(super::schedule::records::CHAT_SQL.into(), vec![json!(session)]).await.map_err(failure)?;
        let meeting_chat = Some(super::schedule::records::chat_markdown(&super::schedule::records::parse_chat(&chat))).filter(|chat| !chat.is_empty());
        let rows = services.executor.execute("SELECT memo FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY started_at_ms, id LIMIT 1".into(), vec![json!(session)]).await.map_err(failure)?;
        let pre_memo = rows.first().and_then(|row| row["memo"].as_str()).unwrap_or_default().to_owned();
        let rows = services.executor.execute("SELECT id, role, content, parts_json FROM chat_messages WHERE chat_group_id = ? AND deleted_at IS NULL ORDER BY created_at DESC, id DESC LIMIT 20".into(), vec![json!(session)]).await.map_err(failure)?;
        let mut history = Vec::new();
        for row in rows.into_iter().rev() {
            let parts_json = string(&row, "parts_json")?;
            if parts_json.len() > MAX_TEXT { return Err(failure("Saved chat message exceeds context limit.")); }
            let mut parts = history_parts(parts_json)?;
            if parts.is_empty() { parts.push(Part::Text { text: string(&row, "content")?.into() }); }
            history.push(Message { id: string(&row, "id")?.into(), role: serde_json::from_value(row["role"].clone()).map_err(failure)?, parts });
        }
        Ok(Some(Snapshot {
            session: Session { title: Some(title), started_at: Some(string(row, "created_at")?.into()), ended_at: None, event: event_name.map(|name| anlg_template_app::Event { name }) },
            memo, pre_memo, participants, template, summary, history, meeting_chat,
        }))
    })?.receive().await
}

pub fn markdown(body: &str, format: &str) -> Result<String> {
    if body.is_empty() {
        return Ok(String::new());
    }
    match format {
        "markdown" | "text" => Ok(body.into()),
        "prosemirror_json" => {
            anlg_tiptap::tiptap_json_to_md(&serde_json::from_str(body).map_err(failure)?)
                .map_err(failure)
        }
        _ => Err(failure("Document format cannot be used as AI context.")),
    }
}

fn history_parts(encoded: &str) -> Result<Vec<Part>> {
    let parts: Vec<Value> = serde_json::from_str(encoded).map_err(failure)?;
    parts.into_iter().filter(|part| part["type"] != "step-start").map(|mut part| {
        if let Some(name) = part["type"].as_str().and_then(|kind| kind.strip_prefix("tool-")).map(str::to_owned) {
            part["type"] = json!("dynamic-tool");
            part["toolName"] = json!(name);
        }
        if part["type"] == "dynamic-tool" {
            if part.get("input").is_none() { part["input"] = Value::Null; }
            if part.get("output").is_none() {
                part["output"] = json!({"state":part["state"],"error":part["errorText"]});
            }
        }
        serde_json::from_value(part).map_err(|_| failure("This saved chat contains a part the native assistant cannot read; the original is preserved."))
    }).collect()
}

pub(super) fn document_snapshot(
    row: &Value,
    services: &desktop_runtime::Services,
) -> Result<DocumentSnapshot> {
    let id: DocumentId = string(row, "id")?.to_owned().into();
    let session_id: SessionId = string(row, "session_id")?.to_owned().into();
    let observed_seq = Some(services.observe_document(&id, &session_id));
    Ok(DocumentSnapshot {
        id,
        session_id,
        body_format: string(row, "body_format")?.into(),
        body: string(row, "body")?.into(),
        updated_at: string(row, "updated_at")?.into(),
        observed_seq,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_template_follows_shipping_enhancer_order() {
        let pick = |explicit, summary, memo| summary_template(explicit, summary, memo, "default");
        assert_eq!(pick(Some(None), "summary", "memo"), "");
        assert_eq!(
            pick(Some(Some("chosen".into())), "summary", "memo"),
            "chosen"
        );
        assert_eq!(pick(None, "summary", "memo"), "summary");
        assert_eq!(pick(None, "", "memo"), "memo");
        assert_eq!(pick(None, "", ""), "default");
    }

    #[test]
    fn source_tool_parts_load_without_rewriting_persisted_history() {
        let encoded = r#"[{"type":"step-start"},{"type":"text","text":"회의"},{"type":"tool-search_meetings","toolCallId":"call","state":"output-available","input":{"query":"회의"},"output":[]}]"#;
        let parts = history_parts(encoded).unwrap();
        assert_eq!(parts.len(), 2);
        assert!(
            matches!(&parts[1], Part::Tool { name, call_id, .. } if name == "search_meetings" && call_id == "call")
        );
        assert!(history_parts(r#"[{"type":"unknown-rich-part"}]"#).is_err());
    }
}
