use std::sync::Arc;

use anlg_template_app::{
    ContextBlock, EnhanceSystem, EnhanceTemplate, EnhanceUser, Participant, Segment, Session,
    SessionContext, Template, TemplateSection, Transcript,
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
                    load_context(&runtime, session, SummaryRequest::Preview).await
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
            if_unwritten: false,
        },
    )
    .await
}

/// The summary document to write and its context. `target` regenerates that summary;
/// `template` is an explicit choice (`Some(None)` is Auto), otherwise shipping's enhancer
/// order applies: the summary's template, the memo's, the recurring series's, then the default
/// template.
/// When `if_empty` is set and a summary already has content, returns `Ok(None)` without
/// mutating or creating summary metadata.
pub async fn load_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    target: Option<DocumentId>,
    template: Option<Option<String>>,
    if_empty: bool,
) -> Result<Option<(DocumentSnapshot, SummaryContext)>> {
    prepare_summary(
        runtime,
        session,
        SummaryRequest::Prepare {
            target,
            template,
            if_empty,
            if_unwritten: false,
        },
    )
    .await
}

/// [`load_summary`] for Generate on a summary an earlier run left unwritten: unless `target`
/// still holds the empty body a generation creates, returns `Ok(None)` without mutating it, so
/// anything saved since, even a cleared summary, stands. The summary keeps its own template, so
/// the checked revision is the generation base, with no metadata update or reread in between.
pub async fn load_unwritten_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    target: DocumentId,
) -> Result<Option<(DocumentSnapshot, SummaryContext)>> {
    prepare_summary(
        runtime,
        session,
        SummaryRequest::Prepare {
            target: Some(target),
            template: None,
            if_empty: false,
            if_unwritten: true,
        },
    )
    .await
}

async fn prepare_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    request: SummaryRequest,
) -> Result<Option<(DocumentSnapshot, SummaryContext)>> {
    let Some(context) = load_context_opt(runtime, session, request).await? else {
        return Ok(None);
    };
    Ok(Some(context.summary.ok_or(ServiceError::Conflict)?))
}

enum SummaryRequest {
    Preview,
    Prepare {
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        if_empty: bool,
        if_unwritten: bool,
    },
}

/// Deduplicated non-empty template candidates in shipping's enhancer order:
/// the summary's, the memo's, the recurring series's, then the default template.
fn template_candidates<'a>(
    summary: &'a str,
    memo: &'a str,
    series: &'a str,
    default: &'a str,
) -> Vec<&'a str> {
    let mut candidates = Vec::with_capacity(4);
    for candidate in [summary, memo, series, default] {
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Shipping's `resolveTemplateId` for a summary: an explicit choice wins, then the first
/// non-empty of the summary's, the memo's, the recurring series's, and the default template.
#[cfg(test)]
fn summary_template(
    explicit: Option<Option<String>>,
    summary: &str,
    memo: &str,
    series: &str,
    default: &str,
) -> String {
    match explicit {
        Some(choice) => choice.unwrap_or_default(),
        None => template_candidates(summary, memo, series, default)
            .into_iter()
            .next()
            .unwrap_or_default()
            .to_owned(),
    }
}

fn session_series_id<'a>(row: &'a Value, event: &'a Value) -> &'a str {
    [
        row["series_id"].as_str(),
        event["recurrence_series_id"].as_str(),
        row["event_series_id"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|id| !id.is_empty())
    .unwrap_or_default()
}

fn decode_enhance_template(row: &Value) -> Result<EnhanceTemplate> {
    let sections = crate::workspace::templates::decode_sections(string(row, "sections_json")?)
        .map_err(failure)?
        .into_iter()
        .map(|section| TemplateSection {
            title: section.title.to_string(),
            description: (!section.description.is_empty()).then(|| section.description.to_string()),
        })
        .collect();
    Ok(EnhanceTemplate {
        title: string(row, "title")?.into(),
        description: row["description"].as_str().map(str::to_owned),
        sections,
    })
}

/// Resolves the template ID and decoded template for a summary: an explicit choice wins; otherwise
/// walks `[summary, memo, series, default]`, skipping deleted or unusable templates so stale rules
/// fall back cleanly to the next valid template or Auto.
async fn resolve_template(
    executor: &anlg_db_execute::DbExecutor,
    explicit: Option<Option<String>>,
    summary: &str,
    memo: &str,
    series: &str,
    default: &str,
) -> Result<(String, Option<EnhanceTemplate>)> {
    let lookup = |id: String| async move {
        let row = executor
            .execute(
                "SELECT title, description, sections_json FROM templates WHERE id = ?".into(),
                vec![json!(id)],
            )
            .await
            .map_err(failure)?
            .into_iter()
            .next();
        Ok::<_, ServiceError>(row)
    };
    if let Some(choice) = explicit {
        let id = choice.unwrap_or_default();
        if id.is_empty() {
            return Ok((String::new(), None));
        }
        return match lookup(id.clone()).await? {
            Some(row) => Ok((id, Some(decode_enhance_template(&row)?))),
            None => Ok((String::new(), None)),
        };
    }
    for candidate in template_candidates(summary, memo, series, default) {
        if let Some(row) = lookup(candidate.to_owned()).await? {
            match decode_enhance_template(&row) {
                Ok(template) => return Ok((candidate.to_owned(), Some(template))),
                Err(error) => {
                    tracing::warn!(
                        template_id = candidate,
                        %error,
                        "skipping unusable implicit summary template candidate"
                    );
                }
            }
        }
    }
    Ok((String::new(), None))
}

async fn load_context(
    runtime: &RuntimeHandle,
    session: SessionId,
    request: SummaryRequest,
) -> Result<AiContext> {
    load_context_opt(runtime, session, request)
        .await?
        .ok_or(ServiceError::Conflict)
}

async fn load_context_opt(
    runtime: &RuntimeHandle,
    session: SessionId,
    request: SummaryRequest,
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
    let transcript = Transcript {
        started_at: transcripts
            .transcripts
            .iter()
            .filter_map(|t| u64::try_from(t.started_at).ok())
            .min(),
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
        // Shipping marks "now" only while the session is recording; this context has no capture state yet.
        now_ms: None,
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
    let mut dictionary_terms = settings
        .strings("personalization_dictionary_terms")
        .unwrap_or_default();
    super::config::normalize_keywords(&mut dictionary_terms);
    let summary = SummaryContext {
        system: EnhanceSystem {
            language,
            format_override: if content.template.is_none() {
                settings.text("auto_summary_prompt")
            } else {
                String::new()
            },
            dictionary_terms,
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
        let rows = services.executor.execute("SELECT s.title, s.created_at, s.event_json, s.series_id, COALESCE(e.recurrence_series_id, '') AS event_series_id, s.owner_user_id, s.workspace_id FROM sessions s LEFT JOIN events e ON e.id = s.event_id AND e.deleted_at IS NULL WHERE s.id = ? AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?)))".into(), vec![json!(session), super::access::param()]).await.map_err(failure)?;
        let row = rows.first().ok_or(ServiceError::Conflict)?;
        let title = string(row, "title")?.to_owned();
        let event: Value = serde_json::from_str(string(row, "event_json")?).unwrap_or(Value::Null);
        let event_name = event["title"].as_str().or_else(|| event["name"].as_str()).map(str::to_owned);
        let series_id = session_series_id(row, &event);
        let series_template = if series_id.is_empty() {
            String::new()
        } else {
            let rule_rows = services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id = ?".into(),
                    vec![json!(crate::workspace::calendar_rules::TEMPLATES_ID)],
                )
                .await
                .map_err(failure)?;
            crate::workspace::calendar_rules::SeriesRules::from_rows(&rule_rows)
                .template(series_id)
                .map(|id| id.to_string())
                .unwrap_or_default()
        };
        let docs = services.executor.execute("SELECT id, session_id, body_format, body, updated_at, kind, template_id FROM session_documents WHERE session_id = ? AND deleted_at IS NULL AND kind NOT IN ('meeting_chat', 'meeting_screen') ORDER BY sort_order, created_at, id LIMIT 101".into(), vec![json!(session)]).await.map_err(failure)?;
        if docs.len() > 100 { return Err(failure("Meeting contains too many documents for AI context.")); }
        let is_summary = |document: &Value| document["kind"] == "summary" || document["kind"] == "template_output";
        let (target, explicit, if_empty, if_unwritten) = match request {
            SummaryRequest::Preview => (None, None, false, false),
            SummaryRequest::Prepare {
                target,
                template,
                if_empty,
                if_unwritten,
            } => (
                target,
                (!if_unwritten).then_some(template),
                if_empty,
                if_unwritten,
            ),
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
        if if_unwritten
            && let Some(document) = chosen
            && !crate::workspace::summary_unwritten(
                string(document, "body_format")?,
                string(document, "body")?,
            )
        {
            return Ok(None);
        }
        let memo_template = docs.iter().find(|document| document["kind"] == "note").and_then(|document| document["template_id"].as_str()).unwrap_or_default();
        let chosen_template = chosen.and_then(|document| document["template_id"].as_str()).unwrap_or_default();
        let (template_id, template) = match &explicit {
            Some(explicit) => {
                resolve_template(
                    &services.executor,
                    explicit.clone(),
                    chosen_template,
                    memo_template,
                    &series_template,
                    &default_template,
                )
                .await?
            }
            None => match chosen {
                Some(_) => {
                    resolve_template(
                        &services.executor,
                        Some((!chosen_template.is_empty()).then(|| chosen_template.to_owned())),
                        "",
                        "",
                        "",
                        "",
                    )
                    .await?
                }
                None => {
                    resolve_template(
                        &services.executor,
                        None,
                        "",
                        "",
                        &series_template,
                        &default_template,
                    )
                    .await?
                }
            },
        };
        let summary_title = template
            .as_ref()
            .map(|template| template.title.trim())
            .filter(|title| !title.is_empty())
            .unwrap_or("Summary")
            .to_owned();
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
        let participants = services.executor.execute("SELECT COALESCE(NULLIF(h.name, ''), p.display_name) AS name, h.job_title, o.name AS organization FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL LEFT JOIN organizations o ON o.id = h.organization_id AND o.deleted_at IS NULL WHERE p.session_id = ? AND p.source <> 'excluded' AND p.deleted_at IS NULL ORDER BY p.id LIMIT 500".into(), vec![json!(session)]).await.map_err(failure)?
            .into_iter().map(|row| {
                let text = |key: &str| row[key].as_str().map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
                Participant { name: row["name"].as_str().unwrap_or_default().into(), job_title: text("job_title"), organization: text("organization") }
            }).collect();
        let chat = services.executor.execute(super::schedule::records::CHAT_SQL.into(), vec![json!(session)]).await.map_err(failure)?;
        let meeting_chat = Some(super::schedule::records::chat_markdown(&super::schedule::records::parse_chat(&chat))).filter(|chat| !chat.is_empty());
        let rows = services.executor.execute("SELECT memo FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY started_at_ms, id LIMIT 1".into(), vec![json!(session)]).await.map_err(failure)?;
        let pre_memo = transcript_memo(rows.first().and_then(|row| row["memo"].as_str()).unwrap_or_default());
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

/// `transcripts.memo` has no format column. Capture now stores the note as
/// Markdown, but transcripts recorded by earlier releases hold the editor's
/// ProseMirror JSON, which would otherwise reach the model verbatim.
fn transcript_memo(memo: &str) -> String {
    let trimmed = memo.trim_start();
    if trimmed.starts_with('{')
        && let Ok(doc) = serde_json::from_str::<Value>(trimmed)
        && doc["type"] == "doc"
        && let Ok(md) = anlg_tiptap::tiptap_json_to_md(&doc)
    {
        return md;
    }
    memo.to_owned()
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
        let pick = |explicit, summary, memo, series| {
            summary_template(explicit, summary, memo, series, "default")
        };
        assert_eq!(pick(Some(None), "summary", "memo", "series"), "");
        assert_eq!(
            pick(Some(Some("chosen".into())), "summary", "memo", "series"),
            "chosen"
        );
        assert_eq!(pick(None, "summary", "memo", "series"), "summary");
        assert_eq!(pick(None, "", "memo", "series"), "memo");
        assert_eq!(pick(None, "", "", "series"), "series");
        assert_eq!(pick(None, "", "", ""), "default");
    }

    #[tokio::test]
    async fn load_summary_uses_series_default_respects_explicit_override_and_falls_back_when_deleted()
     {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("summary-series-template.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql(
            "INSERT INTO templates (id,title,description,sections_json) VALUES
             ('tpl-global','Global','Default','[{\"title\":\"Global Section\"}]'),
             ('tpl-series','Weekly Standup','Recurring','[{\"title\":\"Standup\"}]'),
             ('tpl-oneoff','One-Off','Ad hoc','[{\"title\":\"Ad Hoc\"}]')",
            vec![],
        )
        .await;
        sql(
            "INSERT INTO app_settings (id,value_json) VALUES
             ('selected_template_id','\"tpl-global\"'),
             ('recurring_series_templates','[{\"series_id\":\"weekly-sync\",\"template_id\":\"tpl-series\"}]')",
            vec![],
        )
        .await;
        sql(
            "INSERT INTO events (id,tracking_id_event,calendar_id,title,started_at,ended_at,recurrence_series_id) VALUES
             ('ev-1','tr-1','cal','Weekly Sync','2026-11-16T09:00:00Z','2026-11-16T09:30:00Z','weekly-sync'),
             ('ev-2','tr-2','cal','Weekly Sync 2','2026-11-23T09:00:00Z','2026-11-23T09:30:00Z','weekly-sync')",
            vec![],
        )
        .await;
        sql(
            "INSERT INTO sessions (id,title,event_id,series_id,event_json) VALUES
             ('s-1','Weekly Sync','ev-1','weekly-sync','{\"title\":\"Weekly Sync\",\"recurrence_series_id\":\"weekly-sync\"}'),
             ('s-event-only','Weekly Sync 2','ev-2','','{}'),
             ('s-plain','Ad Hoc','','','{}')",
            vec![],
        )
        .await;

        // Default resolution uses the recurring series's template over the global default.
        let (doc, ctx) = load_summary(&runtime, SessionId("s-1".into()), None, None, false)
            .await
            .unwrap()
            .expect("summary context");
        assert_eq!(
            ctx.user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Weekly Standup")
        );
        let row = &sql(
            "SELECT kind, template_id, title FROM session_documents WHERE id = ?",
            vec![json!(doc.id.0)],
        )
        .await[0];
        assert_eq!(row["kind"], "template_output");
        assert_eq!(row["template_id"], "tpl-series");
        assert_eq!(row["title"], "Weekly Standup");

        // Sessions linked through `events.recurrence_series_id` also pick the series template.
        let (_, event_only_ctx) = load_summary(
            &runtime,
            SessionId("s-event-only".into()),
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .expect("event-linked summary context");
        assert_eq!(
            event_only_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Weekly Standup")
        );

        // Explicit one-off template selection overrides the series default for that run.
        let (doc, oneoff_ctx) = load_summary(
            &runtime,
            SessionId("s-1".into()),
            Some(doc.id.clone()),
            Some(Some("tpl-oneoff".into())),
            false,
        )
        .await
        .unwrap()
        .expect("explicit override summary context");
        assert_eq!(
            oneoff_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("One-Off")
        );

        // Explicit Auto overrides the series default as well.
        let (_, auto_ctx) = load_summary(
            &runtime,
            SessionId("s-1".into()),
            Some(doc.id.clone()),
            Some(None),
            false,
        )
        .await
        .unwrap()
        .expect("explicit auto summary context");
        assert!(auto_ctx.user.template.is_none());

        // Non-recurring sessions still use the global default template.
        let (_, plain_ctx) = load_summary(&runtime, SessionId("s-plain".into()), None, None, false)
            .await
            .unwrap()
            .expect("plain summary context");
        assert_eq!(
            plain_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Global")
        );

        // Deleting the referenced series template directly falls back to the global default,
        // and then to Auto when no global default exists, without erroring.
        sql("DELETE FROM templates WHERE id = 'tpl-series'", vec![]).await;
        sql(
            "INSERT INTO sessions (id,title,series_id,event_json) VALUES
             ('s-fallback-global','Weekly 3','weekly-sync','{}'),
             ('s-fallback-auto','Weekly 4','weekly-sync','{}')",
            vec![],
        )
        .await;
        let (fallback_doc, fallback_ctx) = load_summary(
            &runtime,
            SessionId("s-fallback-global".into()),
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .expect("fallback global summary context");
        assert_eq!(
            fallback_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Global")
        );
        assert_eq!(
            sql(
                "SELECT template_id FROM session_documents WHERE id = ?",
                vec![json!(fallback_doc.id.0)],
            )
            .await[0]["template_id"],
            "tpl-global"
        );

        sql(
            "UPDATE app_settings SET value_json = '\"\"' WHERE id = 'selected_template_id'",
            vec![],
        )
        .await;
        let (auto_doc, fallback_auto_ctx) = load_summary(
            &runtime,
            SessionId("s-fallback-auto".into()),
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .expect("fallback auto summary context");
        assert!(fallback_auto_ctx.user.template.is_none());
        let auto_row = &sql(
            "SELECT kind, template_id, title FROM session_documents WHERE id = ?",
            vec![json!(auto_doc.id.0)],
        )
        .await[0];
        assert_eq!(auto_row["kind"], "summary");
        assert_eq!(auto_row["template_id"], "");
        assert_eq!(auto_row["title"], "Summary");

        // Legacy JSON-string sections decode cleanly, and unusable implicit candidates fall
        // through to the next valid template instead of failing generation.
        let legacy_sections =
            json!(json!([{"title": "Agenda", "description": "Topics"}]).to_string()).to_string();
        sql(
            "INSERT INTO templates (id,title,description,sections_json) VALUES
             ('tpl-legacy','Legacy Series','',?),
             ('tpl-corrupt','Broken Series','','not-valid-json')",
            vec![json!(legacy_sections)],
        )
        .await;
        sql(
            "UPDATE app_settings SET value_json = '\"tpl-global\"' WHERE id = 'selected_template_id'",
            vec![],
        )
        .await;
        sql(
            "INSERT OR REPLACE INTO app_settings (id,value_json) VALUES
             ('recurring_series_templates', ?)",
            vec![json!(
                json!([
                    {"series_id": "legacy-sync", "template_id": "tpl-legacy"},
                    {"series_id": "corrupt-sync", "template_id": "tpl-corrupt"},
                ])
                .to_string()
            )],
        )
        .await;
        sql(
            "INSERT INTO sessions (id,title,series_id,event_json) VALUES
             ('s-legacy','Legacy Weekly','legacy-sync','{}'),
             ('s-corrupt','Broken Weekly','corrupt-sync','{}')",
            vec![],
        )
        .await;

        let (_, legacy_ctx) =
            load_summary(&runtime, SessionId("s-legacy".into()), None, None, false)
                .await
                .unwrap()
                .expect("legacy series template context");
        let legacy_tpl = legacy_ctx.user.template.expect("legacy template");
        assert_eq!(legacy_tpl.title, "Legacy Series");
        assert_eq!(legacy_tpl.sections.len(), 1);
        assert_eq!(legacy_tpl.sections[0].title, "Agenda");
        assert_eq!(
            legacy_tpl.sections[0].description.as_deref(),
            Some("Topics")
        );

        let (_, corrupt_fallback_ctx) =
            load_summary(&runtime, SessionId("s-corrupt".into()), None, None, false)
                .await
                .unwrap()
                .expect("corrupt implicit template falls back to global default");
        assert_eq!(
            corrupt_fallback_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Global")
        );

        // Shared templates with null section descriptions decode cleanly for both series defaults
        // and explicit selection, while non-string non-null descriptions remain rejected.
        sql(
            "INSERT INTO templates (id,title,description,sections_json) VALUES
             ('tpl-null-desc','Shared Standup','',?),
             ('tpl-bad-desc','Bad Desc','',?)",
            vec![
                json!(json!([{"title": "Updates", "description": Value::Null}]).to_string()),
                json!(json!([{"title": "Updates", "description": 123}]).to_string()),
            ],
        )
        .await;
        sql(
            "INSERT OR REPLACE INTO app_settings (id,value_json) VALUES
             ('recurring_series_templates', ?)",
            vec![json!(
                json!([{"series_id": "null-desc-sync", "template_id": "tpl-null-desc"}])
                    .to_string()
            )],
        )
        .await;
        sql(
            "INSERT INTO sessions (id,title,series_id,event_json) VALUES
             ('s-null-desc','Shared Standup 1','null-desc-sync','{}')",
            vec![],
        )
        .await;
        let (null_doc, null_series_ctx) =
            load_summary(&runtime, SessionId("s-null-desc".into()), None, None, false)
                .await
                .unwrap()
                .expect("null-description series template context");
        let null_tpl = null_series_ctx
            .user
            .template
            .expect("shared standup template");
        assert_eq!(null_tpl.title, "Shared Standup");
        assert_eq!(null_tpl.sections.len(), 1);
        assert_eq!(null_tpl.sections[0].title, "Updates");
        assert_eq!(null_tpl.sections[0].description, None);

        let (_, null_explicit_ctx) = load_summary(
            &runtime,
            SessionId("s-null-desc".into()),
            Some(null_doc.id.clone()),
            Some(Some("tpl-null-desc".into())),
            false,
        )
        .await
        .unwrap()
        .expect("explicit null-description template context");
        assert_eq!(
            null_explicit_ctx
                .user
                .template
                .as_ref()
                .map(|template| template.title.as_str()),
            Some("Shared Standup")
        );
        assert!(
            load_summary(
                &runtime,
                SessionId("s-null-desc".into()),
                Some(null_doc.id),
                Some(Some("tpl-bad-desc".into())),
                false,
            )
            .await
            .is_err()
        );

        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn transcript_memo_converts_legacy_prosemirror_json() {
        let legacy = r#"{"type":"doc","content":[{"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Prep"}]},{"type":"paragraph","content":[{"type":"text","text":"Ask about scope"}]}]}"#;
        let md = transcript_memo(legacy);
        assert!(md.contains("# Prep"));
        assert!(md.contains("Ask about scope"));
        assert!(!md.contains("\"type\""));
        assert_eq!(
            transcript_memo("# Prep\n\n- Ask about scope"),
            "# Prep\n\n- Ask about scope"
        );
        assert_eq!(transcript_memo("{not json"), "{not json");
        assert_eq!(
            transcript_memo(r#"{"type":"other"}"#),
            r#"{"type":"other"}"#
        );
        assert_eq!(transcript_memo(""), "");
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
