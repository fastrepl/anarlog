//! Shipping's pre-meeting brief (`session/insights/pre-meeting.ts`, `past-notes.ts`,
//! `hooks/useCreatePreMeetingBrief.ts` and `pre-meeting-brief-job.ts`): earlier notes with
//! the same series, title or people, their saved `key_facts`, and the brief the configured
//! model streams into an upcoming meeting's empty memo.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use chrono::{DateTime, Local, Utc};
use desktop_runtime::{
    CancellationToken, DocumentSnapshot, Result, RuntimeHandle, ServiceError, SessionId,
};
use futures::StreamExt;
use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use regex::Regex;
use serde_json::{Value, json};

use super::{NoteView, icon};
use crate::ui::a11y::Accessible;
use crate::{
    application::toasts,
    editor::{EditorPane, EditorReadOnlyReason, holds::NoteHolds},
    meeting::{
        ai::{AiServices, StreamObserver, Structured},
        ai_view::AiViewServices,
        live::SessionMode,
        model::failure,
    },
    ui::theme::{Theme, radius},
    workspace::automation_runner::{PreparingBrief, RunGuard, hold_pre_meeting_brief},
    workspace::calendar::parse_instant,
};

const MAX_PAST_NOTES: usize = 8;
const MAX_SOURCE_LENGTH: usize = 6000;
const MAX_BRIEF_MEETINGS: usize = 5;
const AFTER_START_GRACE_MS: i64 = 5 * 60 * 1000;
const MAX_FACTS: usize = 3;
const MAX_PROMPT_FACTS: usize = 4;
const MAX_BRIEF_BULLETS: usize = 3;
const MAX_SUMMARY_LENGTH: usize = 320;
const BRIEF_TIMEOUT: Duration = Duration::from_secs(45);
const CRM_CONTEXT_TIMEOUT: Duration = Duration::from_secs(10);
const BRIEF_MAX_OUTPUT_TOKENS: u32 = 512;
const ERROR: &str = "Could not create the pre-meeting brief. Try again.";
const EMPTY_MEMO_DOC: &str = r#"{"type":"doc","content":[{"type":"paragraph"}]}"#;

/// Shipping's `useSessionCalendarEvent` (`SESSION_EVENT_MATCH`, `SESSION_EVENT_ORDER`).
pub(super) const SESSION_EVENT_SQL: &str =
    "SELECT event.id, event.title, event.started_at, event.ended_at,
       event.is_all_day, event.location, event.description, event.participants_json
     FROM sessions AS session
     JOIN events AS event ON event.deleted_at IS NULL AND (event.id = session.event_id OR (
       event.tracking_id_event <> ''
       AND event.tracking_id_event = CASE WHEN json_valid(session.event_json)
         THEN json_extract(session.event_json, '$.tracking_id') ELSE '' END
       AND event.calendar_id = CASE WHEN json_valid(session.event_json)
         THEN json_extract(session.event_json, '$.calendar_id') ELSE '' END))
     WHERE session.id = ? AND session.deleted_at IS NULL
     ORDER BY CASE WHEN event.id = session.event_id THEN 0 ELSE 1 END, event.started_at, event.id
     LIMIT 1";

const SESSIONS_SQL: &str = "SELECT id, owner_user_id AS user_id, title, created_at, event_json
     FROM sessions WHERE deleted_at IS NULL AND locked = 0 ORDER BY created_at, id";

const PARTICIPANTS_SQL: &str = "SELECT participant.session_id, participant.human_id,
       participant.owner_user_id AS user_id, participant.source,
       COALESCE(NULLIF(human.name, ''), NULLIF(participant.display_name, ''), participant.human_id) AS name,
       COALESCE(NULLIF(human.name, ''), participant.display_name) AS display_name,
       COALESCE(NULLIF(human.email, ''), participant.email) AS email
     FROM session_participants AS participant
     LEFT JOIN humans AS human ON human.id = participant.human_id AND human.deleted_at IS NULL
     WHERE participant.deleted_at IS NULL
     ORDER BY participant.session_id, participant.created_at, participant.id";

const DOCUMENTS_SQL: &str = "SELECT session_id, kind, body, sort_order, source_hash
     FROM session_documents
     WHERE kind IN ('summary', 'template_output', 'key_facts') AND deleted_at IS NULL
       AND session_id IN (SELECT value FROM json_each(?))
     ORDER BY session_id, CASE WHEN kind = 'key_facts' THEN updated_at END, sort_order, created_at, id";

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct EventParticipant {
    name: String,
    email: String,
    is_current_user: bool,
}

/// Shipping's `PreMeetingBriefEvent`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct BriefEvent {
    title: String,
    started_at: String,
    ended_at: String,
    is_all_day: bool,
    location: String,
    description: String,
    participants: Vec<EventParticipant>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Relationship {
    SharedParticipants,
    MatchingTitle,
    SameSeries,
}

/// Shipping's `PastSessionNote`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PastNote {
    title: String,
    date_label: String,
    participant_names: Vec<String>,
    source_summary: String,
    relationship: Relationship,
    /// The saved `key_facts` document, when it was made from the current summaries.
    summary: Option<String>,
    date_ms: i64,
}

/// What the brief needs about the open note, loaded when it opens.
#[derive(Clone, Debug, Default)]
pub(super) struct Brief {
    /// The linked calendar event (`useSessionCalendarEvent`).
    event: Option<BriefEvent>,
    event_id: Option<Arc<str>>,
    /// The note's title and people, briefed when there is no calendar event.
    fallback: BriefEvent,
    has_participants: bool,
    notes: Vec<PastNote>,
}

impl Brief {
    /// Shipping's `canCreatePreMeetingBrief`.
    pub(super) fn available(&self, now: DateTime<Utc>) -> bool {
        (match &self.event {
            Some(event) => should_show(event, now),
            None => self.has_participants,
        }) && !source_notes(&self.notes).is_empty()
    }

    fn upcoming(&self, now: DateTime<Utc>) -> bool {
        self.event
            .as_ref()
            .is_some_and(|event| parse_instant(&event.started_at).is_some_and(|start| start > now))
    }
}

/// Explicit lifecycle for a pre-meeting brief streaming into a session's memo.
#[derive(Default)]
pub(super) struct BriefJob {
    next_generation: u64,
    phase: BriefPhase,
}

#[derive(Default)]
enum BriefPhase {
    #[default]
    Idle,
    Generating(ActiveBrief),
}

struct ActiveBrief {
    generation: u64,
    session: SessionId,
    editor: Entity<EditorPane>,
    cancellation: CancellationToken,
    last_written_body: Option<String>,
    restore_body: String,
    _run: RunGuard,
}

impl Drop for ActiveBrief {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl BriefJob {
    fn is_generating(&self) -> bool {
        matches!(self.phase, BriefPhase::Generating(_))
    }

    pub(super) fn session(&self) -> Option<&SessionId> {
        match &self.phase {
            BriefPhase::Idle => None,
            BriefPhase::Generating(active) => Some(&active.session),
        }
    }

    fn generating_for(&self, session: &SessionId) -> bool {
        self.session() == Some(session)
    }

    fn start(
        &mut self,
        session: SessionId,
        editor: Entity<EditorPane>,
        replacing: Option<String>,
        run: RunGuard,
    ) -> (u64, CancellationToken) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        let cancellation = CancellationToken::new();
        self.phase = BriefPhase::Generating(ActiveBrief {
            generation,
            session,
            editor,
            cancellation: cancellation.clone(),
            restore_body: replacing
                .clone()
                .unwrap_or_else(|| EMPTY_MEMO_DOC.to_owned()),
            last_written_body: replacing,
            _run: run,
        });
        (generation, cancellation)
    }

    fn active_mut(&mut self, generation: u64) -> Option<&mut ActiveBrief> {
        match &mut self.phase {
            BriefPhase::Generating(active) if active.generation == generation => Some(active),
            _ => None,
        }
    }

    fn active_generation(&self) -> Option<u64> {
        match &self.phase {
            BriefPhase::Idle => None,
            BriefPhase::Generating(active) => Some(active.generation),
        }
    }

    fn take(&mut self) -> Option<ActiveBrief> {
        match std::mem::take(&mut self.phase) {
            BriefPhase::Idle => None,
            BriefPhase::Generating(active) => Some(active),
        }
    }

    fn take_if_generation(&mut self, generation: u64) -> Option<ActiveBrief> {
        if self.active_generation() == Some(generation) {
            self.take()
        } else {
            None
        }
    }

    fn take_if_session_in(&mut self, ids: &[SessionId]) -> Option<ActiveBrief> {
        if self.session().is_some_and(|session| ids.contains(session)) {
            self.take()
        } else {
            None
        }
    }
}

struct SessionRow {
    id: String,
    user_id: String,
    title: String,
    created_at: String,
    event: Value,
}

struct ParticipantRow {
    session_id: String,
    human_id: String,
    user_id: String,
    source: String,
    name: String,
}

fn text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_owned()
}

fn event_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

fn parse_participants(raw: &str) -> Vec<EventParticipant> {
    serde_json::from_str::<Vec<Value>>(raw)
        .unwrap_or_default()
        .iter()
        .filter(|participant| participant.is_object())
        .map(|participant| EventParticipant {
            name: text(participant, "name"),
            email: text(participant, "email"),
            is_current_user: participant["is_current_user"] == true,
        })
        .collect()
}

fn brief_event_from_row(row: &Value) -> BriefEvent {
    BriefEvent {
        title: text(row, "title"),
        started_at: text(row, "started_at"),
        ended_at: text(row, "ended_at"),
        is_all_day: row["is_all_day"].as_i64().unwrap_or(0) != 0 || row["is_all_day"] == true,
        location: text(row, "location"),
        description: text(row, "description"),
        participants: parse_participants(row["participants_json"].as_str().unwrap_or("[]")),
    }
}

pub(super) async fn load(runtime: &RuntimeHandle, session: SessionId) -> Result<Brief> {
    load_with_event(runtime, session, None).await
}

async fn load_with_event(
    runtime: &RuntimeHandle,
    session: SessionId,
    event_id: Option<Arc<str>>,
) -> Result<Brief> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            let executor = &services.executor;
            let rows = executor
                .execute(
                    "SELECT owner_user_id, title FROM sessions WHERE id = ? AND deleted_at IS NULL"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(failure)?;
            let current = rows.first().ok_or(ServiceError::Conflict)?;
            let owner = text(current, "owner_user_id");
            let explicit_event = if let Some(ref event_id) = event_id {
                executor
                    .execute(
                        "SELECT id, title, started_at, ended_at, is_all_day, location, description,
                                participants_json
                         FROM events
                         WHERE id = ? AND deleted_at IS NULL
                         LIMIT 1"
                            .into(),
                        vec![json!(event_id)],
                    )
                    .await
                    .map_err(failure)?
                    .into_iter()
                    .next()
            } else {
                None
            };
            let event_row = match explicit_event {
                Some(row) => Some(row),
                None => executor
                    .execute(SESSION_EVENT_SQL.into(), vec![json!(session)])
                    .await
                    .map_err(failure)?
                    .into_iter()
                    .next(),
            };
            let event = event_row.as_ref().map(brief_event_from_row);
            let event_id = event_row
                .as_ref()
                .and_then(|row| row["id"].as_str())
                .filter(|id| !id.is_empty())
                .map(Arc::from);
            let participants = executor
                .execute(PARTICIPANTS_SQL.into(), vec![])
                .await
                .map_err(failure)?;
            let own: Vec<&Value> = participants
                .iter()
                .filter(|row| row["session_id"] == json!(session) && row["source"] != "excluded")
                .collect();
            let fallback = BriefEvent {
                title: text(current, "title"),
                participants: own
                    .iter()
                    .filter(|row| text(row, "human_id") != owner)
                    .map(|row| EventParticipant {
                        name: text(row, "display_name"),
                        email: text(row, "email"),
                        is_current_user: false,
                    })
                    .collect(),
                ..BriefEvent::default()
            };
            let has_participants = own.iter().any(|row| {
                let human = text(row, "human_id");
                !human.is_empty() && human != owner
            });
            let sessions: Vec<SessionRow> = executor
                .execute(SESSIONS_SQL.into(), vec![])
                .await
                .map_err(failure)?
                .iter()
                .map(|row| SessionRow {
                    id: text(row, "id"),
                    user_id: text(row, "user_id"),
                    title: text(row, "title"),
                    created_at: text(row, "created_at"),
                    event: event_value(row["event_json"].as_str().unwrap_or_default()),
                })
                .collect();
            let participants: Vec<ParticipantRow> = participants
                .iter()
                .map(|row| ParticipantRow {
                    session_id: text(row, "session_id"),
                    human_id: text(row, "human_id"),
                    user_id: text(row, "user_id"),
                    source: text(row, "source"),
                    name: text(row, "name"),
                })
                .collect();
            let related: Vec<&str> = candidates(&sessions, &participants, &session.0)
                .1
                .iter()
                .map(|candidate| candidate.row.id.as_str())
                .collect();
            let documents = executor
                .execute(
                    DOCUMENTS_SQL.into(),
                    vec![json!(json!(related).to_string())],
                )
                .await
                .map_err(failure)?;
            let mut summaries: HashMap<String, Vec<(i64, String)>> = HashMap::new();
            let mut key_facts: HashMap<String, (String, String)> = HashMap::new();
            for row in &documents {
                let id = text(row, "session_id");
                if row["kind"] == "key_facts" {
                    key_facts.insert(id, (text(row, "body"), text(row, "source_hash")));
                } else {
                    summaries
                        .entry(id)
                        .or_default()
                        .push((row["sort_order"].as_i64().unwrap_or(0), text(row, "body")));
                }
            }
            Ok(Brief {
                event,
                event_id,
                fallback,
                has_participants,
                notes: past_notes(&sessions, &participants, &summaries, &key_facts, &session.0),
            })
        })?
        .receive()
        .await
}

/// Loads brief sources directly for a calendar event without creating a session row.
pub(super) async fn load_for_event(
    runtime: &RuntimeHandle,
    event_id: Arc<str>,
    cancellation: CancellationToken,
) -> Result<Option<Brief>> {
    runtime
        .read(cancellation, move |services| async move {
            let executor = &services.executor;
            let event_rows = executor
                .execute(
                    "SELECT title, started_at, ended_at, is_all_day, location, description,
                            participants_json, recurrence_series_id
                     FROM events
                     WHERE id = ? AND deleted_at IS NULL
                     LIMIT 1"
                        .into(),
                    vec![json!(event_id)],
                )
                .await
                .map_err(failure)?;
            let Some(row) = event_rows.first() else {
                return Ok(None);
            };
            let participants_parsed =
                parse_participants(row["participants_json"].as_str().unwrap_or("[]"));
            let brief_event = BriefEvent {
                title: text(row, "title"),
                started_at: text(row, "started_at"),
                ended_at: text(row, "ended_at"),
                is_all_day: row["is_all_day"].as_i64().unwrap_or(0) != 0
                    || row["is_all_day"] == true,
                location: text(row, "location"),
                description: text(row, "description"),
                participants: participants_parsed.clone(),
            };
            let attendee_emails: Vec<String> = participants_parsed
                .iter()
                .filter(|p| !p.is_current_user)
                .map(|p| p.email.trim().to_ascii_lowercase())
                .filter(|email| !email.is_empty())
                .collect();
            let has_participants = participants_parsed.iter().any(|p| {
                !p.is_current_user && (!p.email.trim().is_empty() || !p.name.trim().is_empty())
            });
            let human_rows = if attendee_emails.is_empty() {
                Vec::new()
            } else {
                executor
                    .execute(
                        "SELECT id FROM humans
                         WHERE deleted_at IS NULL
                           AND lower(email) IN (SELECT value FROM json_each(?))"
                            .into(),
                        vec![json!(json!(attendee_emails).to_string())],
                    )
                    .await
                    .map_err(failure)?
            };
            let current_ids: Vec<String> = human_rows
                .iter()
                .map(|row| text(row, "id"))
                .filter(|id| !id.is_empty())
                .collect();
            let current_series = {
                let id = text(row, "recurrence_series_id");
                let trimmed = id.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            let synthetic_current = SessionRow {
                id: String::new(),
                user_id: String::new(),
                title: brief_event.title.clone(),
                created_at: brief_event.started_at.clone(),
                event: json!({
                    "started_at": brief_event.started_at,
                    "recurrence_series_id": current_series,
                }),
            };
            let sessions: Vec<SessionRow> = executor
                .execute(SESSIONS_SQL.into(), vec![])
                .await
                .map_err(failure)?
                .iter()
                .map(|row| SessionRow {
                    id: text(row, "id"),
                    user_id: text(row, "user_id"),
                    title: text(row, "title"),
                    created_at: text(row, "created_at"),
                    event: event_value(row["event_json"].as_str().unwrap_or_default()),
                })
                .collect();
            let participants: Vec<ParticipantRow> = executor
                .execute(PARTICIPANTS_SQL.into(), vec![])
                .await
                .map_err(failure)?
                .iter()
                .map(|row| ParticipantRow {
                    session_id: text(row, "session_id"),
                    human_id: text(row, "human_id"),
                    user_id: text(row, "user_id"),
                    source: text(row, "source"),
                    name: text(row, "name"),
                })
                .collect();
            let id_refs: Vec<&str> = current_ids.iter().map(String::as_str).collect();
            let found =
                candidates_for_target(&sessions, &participants, &synthetic_current, &id_refs);
            let related: Vec<&str> = found.iter().map(|c| c.row.id.as_str()).collect();
            let documents = if related.is_empty() {
                Vec::new()
            } else {
                executor
                    .execute(
                        DOCUMENTS_SQL.into(),
                        vec![json!(json!(related).to_string())],
                    )
                    .await
                    .map_err(failure)?
            };
            let mut summaries: HashMap<String, Vec<(i64, String)>> = HashMap::new();
            let mut key_facts: HashMap<String, (String, String)> = HashMap::new();
            for row in &documents {
                let id = text(row, "session_id");
                if row["kind"] == "key_facts" {
                    key_facts.insert(id, (text(row, "body"), text(row, "source_hash")));
                } else {
                    summaries
                        .entry(id)
                        .or_default()
                        .push((row["sort_order"].as_i64().unwrap_or(0), text(row, "body")));
                }
            }
            let notes =
                past_notes_from_candidates(&id_refs, found, &participants, &summaries, &key_facts);
            Ok(Some(Brief {
                fallback: brief_event.clone(),
                event: Some(brief_event),
                event_id: Some(event_id.clone()),
                has_participants,
                notes,
            }))
        })?
        .receive()
        .await
}

fn series_id(event: &Value) -> Option<String> {
    event["recurrence_series_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn session_title(row: &SessionRow) -> String {
    match row.title.trim() {
        "" => "Untitled".into(),
        title => title.to_owned(),
    }
}

fn title_key(row: &SessionRow) -> String {
    let key = spaces(&session_title(row).to_lowercase(), " ");
    if matches!(key.as_str(), "new note" | "untitled") {
        String::new()
    } else {
        key
    }
}

/// `event.started_at || created_at` as epoch milliseconds, or 0.
fn timestamp(row: &SessionRow) -> i64 {
    let value = row.event["started_at"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(&row.created_at);
    parse_instant(value).map_or(0, |at| at.timestamp_millis())
}

/// date-fns `MMM d, yyyy` in local time.
fn date_label(row: &SessionRow) -> String {
    let value = row.event["started_at"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(&row.created_at);
    parse_instant(value)
        .map(|at| at.with_timezone(&Local).format("%b %-d, %Y").to_string())
        .unwrap_or_default()
}

/// Adds `id` unless present, keeping first-seen order like the JavaScript `Set`s shipping uses.
fn insert<'a>(ids: &mut Vec<&'a str>, id: &'a str) {
    if !ids.contains(&id) {
        ids.push(id);
    }
}

/// Shipping's `getSessionParticipantIds`: the people other than the note's owner.
fn participant_ids<'a>(rows: &[&'a ParticipantRow], user: Option<&str>) -> Vec<&'a str> {
    let mut ids = Vec::new();
    for row in rows {
        if row.source == "excluded" || row.human_id.is_empty() {
            continue;
        }
        let owner = Some(row.user_id.trim()).filter(|owner| !owner.is_empty());
        let current = match user {
            Some(user) => row.human_id == user,
            None => owner.is_some_and(|owner| row.human_id == owner),
        };
        if !current {
            insert(&mut ids, &row.human_id);
        }
    }
    ids
}

fn relationship(
    current: (&[&str], Option<&str>, &str),
    candidate: (&[&str], Option<&str>, &str),
) -> Option<Relationship> {
    let (current_ids, current_series, current_title) = current;
    let (candidate_ids, candidate_series, candidate_title) = candidate;
    if current_series.is_some() && candidate_series == current_series {
        return Some(Relationship::SameSeries);
    }
    let shared = !current_ids.is_empty()
        && !candidate_ids.is_empty()
        && candidate_ids.iter().any(|id| current_ids.contains(id));
    if !current_title.is_empty() && current_title == candidate_title && shared {
        Some(Relationship::MatchingTitle)
    } else if shared {
        Some(Relationship::SharedParticipants)
    } else {
        None
    }
}

struct Candidate<'a> {
    row: &'a SessionRow,
    relationship: Relationship,
    ids: Vec<&'a str>,
}

fn candidates_for_target<'a>(
    sessions: &'a [SessionRow],
    participants: &'a [ParticipantRow],
    current: &SessionRow,
    current_ids: &[&'a str],
) -> Vec<Candidate<'a>> {
    let mut by_session: HashMap<&str, Vec<&ParticipantRow>> = HashMap::new();
    for row in participants {
        by_session.entry(&row.session_id).or_default().push(row);
    }
    let user = Some(current.user_id.as_str()).filter(|user| !user.is_empty());
    let ids_for = |id: &str| participant_ids(by_session.get(id).map_or(&[], Vec::as_slice), user);
    let current_series = series_id(&current.event);
    let current_title = title_key(current);
    if current_series.is_none() && current_title.is_empty() && current_ids.is_empty() {
        return Vec::new();
    }
    let current_time = timestamp(current);
    let mut found = Vec::new();
    for row in sessions.iter().filter(|row| row.id != current.id) {
        let time = timestamp(row);
        if current_time > 0 && time > 0 && time >= current_time {
            continue;
        }
        let ids = ids_for(&row.id);
        let Some(relationship) = relationship(
            (current_ids, current_series.as_deref(), &current_title),
            (&ids, series_id(&row.event).as_deref(), &title_key(row)),
        ) else {
            continue;
        };
        found.push(Candidate {
            row,
            relationship,
            ids,
        });
    }
    found
}

/// The earlier notes related to `session` by series, title and people, before their summaries
/// are known (shipping's candidate loop up to `getSessionKeyFactsSource`).
fn candidates<'a>(
    sessions: &'a [SessionRow],
    participants: &'a [ParticipantRow],
    session: &str,
) -> (Vec<&'a str>, Vec<Candidate<'a>>) {
    let Some(current) = sessions.iter().find(|row| row.id == session) else {
        return Default::default();
    };
    let mut by_session: HashMap<&str, Vec<&ParticipantRow>> = HashMap::new();
    for row in participants {
        by_session.entry(&row.session_id).or_default().push(row);
    }
    let user = Some(current.user_id.as_str()).filter(|user| !user.is_empty());
    let current_ids = participant_ids(by_session.get(session).map_or(&[], Vec::as_slice), user);
    let found = candidates_for_target(sessions, participants, current, &current_ids);
    (current_ids, found)
}

fn past_notes_from_candidates(
    current_ids: &[&str],
    candidates: Vec<Candidate<'_>>,
    participants: &[ParticipantRow],
    summaries: &HashMap<String, Vec<(i64, String)>>,
    key_facts: &HashMap<String, (String, String)>,
) -> Vec<PastNote> {
    let mut names: HashMap<&str, &str> = HashMap::new();
    for row in participants {
        if !row.name.trim().is_empty() {
            names.insert(&row.human_id, row.name.trim());
        }
    }
    let mut notes: Vec<PastNote> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let source = key_facts_source(summaries.get(&candidate.row.id)?)?;
            let title = session_title(candidate.row);
            let date_label = date_label(candidate.row);
            let hash = source_hash(&[title.as_str(), &date_label, &source].join("\n"));
            let summary = key_facts
                .get(&candidate.row.id)
                .filter(|(body, saved)| saved == &hash && !body.trim().is_empty())
                .map(|(body, _)| body.trim().to_owned());
            let mut all = Vec::new();
            for id in current_ids.iter().chain(&candidate.ids) {
                insert(&mut all, id);
            }
            let mut participant_names: Vec<String> = Vec::new();
            for id in all {
                let name = names.get(id).copied().unwrap_or(id);
                if !participant_names
                    .iter()
                    .any(|seen| seen.to_lowercase() == name.to_lowercase())
                {
                    participant_names.push(name.to_owned());
                }
            }
            participant_names
                .sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
            Some(PastNote {
                title,
                date_label,
                participant_names,
                source_summary: source,
                relationship: candidate.relationship,
                summary,
                date_ms: timestamp(candidate.row),
            })
        })
        .collect();
    notes.sort_by(|a, b| {
        (b.relationship as u8)
            .cmp(&(a.relationship as u8))
            .then(b.date_ms.cmp(&a.date_ms))
    });
    notes.truncate(MAX_PAST_NOTES);
    notes
}

/// Shipping's `buildPastSessionNotes`: up to eight related earlier notes with summaries, by
/// relationship then most recent.
fn past_notes(
    sessions: &[SessionRow],
    participants: &[ParticipantRow],
    summaries: &HashMap<String, Vec<(i64, String)>>,
    key_facts: &HashMap<String, (String, String)>,
    session: &str,
) -> Vec<PastNote> {
    let (current_ids, candidates) = candidates(sessions, participants, session);
    past_notes_from_candidates(&current_ids, candidates, participants, summaries, key_facts)
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("brief pattern")
}

static IMAGE: LazyLock<Regex> = LazyLock::new(|| regex(r"!\[[^\]]*]\([^)]+\)"));
static LINK: LazyLock<Regex> = LazyLock::new(|| regex(r"\[([^\]]+)]\([^)]+\)"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| regex(r"\s+"));

fn spaces(text: &str, with: &str) -> String {
    SPACE.replace_all(text, with).into_owned()
}

/// Shipping's `extractPlainText`: TipTap JSON's text joined by spaces, other text as is.
fn plain_text(value: &str) -> String {
    fn node_text(node: &Value) -> String {
        match node["text"].as_str().filter(|text| !text.is_empty()) {
            Some(text) => text.to_owned(),
            None => node["content"]
                .as_array()
                .map(|children| children.iter().map(node_text).collect::<Vec<_>>().join(" "))
                .unwrap_or_default(),
        }
    }
    let trimmed = value.trim();
    if !trimmed.starts_with('{') {
        return trimmed.to_owned();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(doc) if doc["type"] == "doc" && doc["content"].is_array() => {
            spaces(node_text(&doc).trim(), " ")
        }
        _ => trimmed.to_owned(),
    }
}

/// JavaScript's `slice`-based word truncation, counted in UTF-16 units like shipping.
fn truncate(text: &str, max: usize, ellipsis: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return text.to_owned();
    }
    let slice = &units[..(max + 1).min(units.len())];
    let last_space = slice.iter().rposition(|unit| *unit == u16::from(b' '));
    let end = match last_space {
        Some(space) if space as f64 > max as f64 * 0.6 => space,
        _ => max,
    };
    format!(
        "{}{ellipsis}",
        String::from_utf16_lossy(&slice[..end.min(slice.len())]).trim()
    )
}

/// Shipping's `getSessionKeyFactsSource`: the note's summaries as one plain text.
fn key_facts_source(summaries: &[(i64, String)]) -> Option<String> {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| regex(r"[`*_~>#]"));
    static LIST: LazyLock<Regex> = LazyLock::new(|| regex(r"(^|\s)([-+]|[0-9]+[.)])\s+"));
    let mut summaries: Vec<&(i64, String)> = summaries
        .iter()
        .filter(|(_, body)| !body.trim().is_empty())
        .collect();
    summaries.sort_by_key(|(position, _)| *position);
    let joined = summaries
        .iter()
        .map(|(_, body)| plain_text(body))
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = IMAGE.replace_all(&joined, "");
    let text = LINK.replace_all(&text, "$1");
    let text = MARKS.replace_all(&text, "");
    let text = LIST.replace_all(&text, " ");
    let text = spaces(&text, " ");
    let text = text.trim();
    (!text.is_empty()).then(|| truncate(text, MAX_SOURCE_LENGTH, "..."))
}

/// Shipping's `createSourceHash`: 32-bit FNV-1a over UTF-16 units, in hex.
fn source_hash(text: &str) -> String {
    let mut hash: u32 = 0x811c9dc5;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    format!("{hash:x}")
}

/// Shipping's `compactBriefText`.
fn compact(value: &str, max: usize) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"<[^>]*>"));
    static URL: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)https?://\S+"));
    static LIST: LazyLock<Regex> = LazyLock::new(|| regex(r"(^|\s)([-*+]|\d+[.)])\s+"));
    static MARKS: LazyLock<Regex> = LazyLock::new(|| regex(r"[`_~>#]"));
    let text = plain_text(value);
    let text = TAG.replace_all(&text, " ");
    let text = IMAGE.replace_all(&text, " ");
    let text = LINK.replace_all(&text, "$1");
    let text = URL.replace_all(&text, " ");
    let text = LIST.replace_all(&text, " ");
    let text = MARKS.replace_all(&text, "");
    truncate(spaces(&text, " ").trim(), max, "…")
}

/// Shipping's `getPreMeetingBriefFacts`: saved key facts, else the summary itself.
fn facts(note: &PastNote) -> Vec<String> {
    let mut generated: Vec<String> = Vec::new();
    if let Some(summary) = &note.summary {
        for fact in summary
            .split('\n')
            .map(|line| compact(line, MAX_SUMMARY_LENGTH))
            .filter(|line| !line.is_empty())
            .take(MAX_FACTS)
        {
            if !generated.contains(&fact) {
                generated.push(fact);
            }
        }
    }
    if !generated.is_empty() {
        return generated;
    }
    let source = compact(&note.source_summary, MAX_SUMMARY_LENGTH);
    if source.is_empty() {
        Vec::new()
    } else {
        vec![source]
    }
}

/// Shipping's `selectBriefSourceNotes`.
fn source_notes(notes: &[PastNote]) -> Vec<&PastNote> {
    notes
        .iter()
        .filter(|note| !facts(note).is_empty())
        .take(MAX_BRIEF_MEETINGS)
        .collect()
}

/// Shipping's `shouldShowPreMeetingBrief`: before the start, then until the end (or five
/// minutes after a start without an end).
fn should_show(event: &BriefEvent, now: DateTime<Utc>) -> bool {
    if event.is_all_day {
        return false;
    }
    let Some(start) = parse_instant(&event.started_at) else {
        return false;
    };
    if start > now {
        return true;
    }
    let hide_after = parse_instant(&event.ended_at)
        .unwrap_or(start + chrono::Duration::milliseconds(AFTER_START_GRACE_MS));
    hide_after > now
}

fn participant_names(event: &BriefEvent) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for participant in event.participants.iter().filter(|p| !p.is_current_user) {
        let name = match participant.name.trim() {
            "" => participant.email.trim(),
            name => name,
        };
        if !name.is_empty() && !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    }
    names.truncate(8);
    names
}

/// `pre-meeting-brief.system.md.jinja`.
fn system_prompt(language: &str) -> String {
    format!(
        "You write a 20-second pre-meeting brief from the meeting notes and CRM records in the user message only.

Write in {language}.

Fill opener with one sentence that names the single most important thing that should or will likely be discussed. Use a real fact from the notes or CRM context. Fill bullets with exactly three supporting details: an open loop, a named commitment, an active deal, or something to listen for.

Do not justify why the meeting exists. Everyone already knows they are meeting. Do not write that a sync is crucial, important, or needed for alignment.

Do not copy these instructions into opener or bullets. Do not write labels, headings, or placeholder lines. Do not repeat the opener as a bullet.

Rules:

- Three bullets total. Never a second list.
- Do not write a recap and then a preview. Each topic appears once.
- Do not restate the calendar title, time, location, or attendee list.
- Every name and fact must come from the notes or CRM context. If it is not there, omit it."
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CrmDealSummary {
    pub name: String,
    pub stage: String,
    pub amount: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CrmNoteSummary {
    pub title: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CrmAttendeeContext {
    pub provider_name: String,
    pub contact_name: String,
    pub email: String,
    pub company_name: String,
    pub job_title: String,
    pub deals: Vec<CrmDealSummary>,
    pub notes: Vec<CrmNoteSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CrmSourceFilter {
    None,
    AllConnected,
    Providers(Vec<String>),
}

impl CrmSourceFilter {
    pub(crate) fn merge(filters: impl IntoIterator<Item = Option<String>>) -> Self {
        let mut providers = Vec::new();
        for filter in filters {
            match filter.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                None => return Self::AllConnected,
                Some("none") => {}
                Some(id) => {
                    if !providers.iter().any(|seen: &String| seen == id) {
                        providers.push(id.to_owned());
                    }
                }
            }
        }
        if providers.is_empty() {
            Self::None
        } else {
            Self::Providers(providers)
        }
    }

    pub(crate) fn requires_crm(&self) -> bool {
        match self {
            Self::None => false,
            Self::AllConnected => true,
            Self::Providers(ids) => !ids.is_empty(),
        }
    }

    fn allows(&self, provider_id: &str) -> bool {
        match self {
            Self::None => false,
            Self::AllConnected => true,
            Self::Providers(ids) => ids.iter().any(|id| id == provider_id),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct CrmFetchResult {
    pub contexts: Vec<CrmAttendeeContext>,
    pub transient_error: bool,
}

pub(super) async fn fetch_crm_context(
    client: Option<&crate::workspace::automation_runner::AutomationClient>,
    event: &BriefEvent,
    filter: &CrmSourceFilter,
    cancellation: &CancellationToken,
) -> CrmFetchResult {
    fetch_crm_context_with_timeout(client, event, filter, cancellation, CRM_CONTEXT_TIMEOUT).await
}

async fn fetch_crm_context_with_timeout(
    client: Option<&crate::workspace::automation_runner::AutomationClient>,
    event: &BriefEvent,
    filter: &CrmSourceFilter,
    cancellation: &CancellationToken,
    timeout: Duration,
) -> CrmFetchResult {
    use crate::workspace::{automation_runner::CrmCallOutcome, automations::CRM_PROVIDERS};

    if matches!(filter, CrmSourceFilter::None) || cancellation.is_cancelled() {
        return CrmFetchResult::default();
    }
    let Some(client) = client else {
        return CrmFetchResult::default();
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let connections = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return CrmFetchResult::default(),
        _ = tokio::time::sleep_until(deadline) => {
            return CrmFetchResult {
                contexts: Vec::new(),
                transient_error: true,
            };
        }
        result = client.connections() => match result {
            Ok(connections) => connections,
            Err(_) => {
                return CrmFetchResult {
                    contexts: Vec::new(),
                    transient_error: true,
                };
            }
        }
    };
    let targets: Vec<(&'static str, &'static str, String)> = CRM_PROVIDERS
        .iter()
        .filter(|(id, _)| filter.allows(id))
        .filter_map(|(id, name)| {
            connections
                .iter()
                .find(|conn| conn.integration.as_ref() == *id && !conn.reconnect)
                .map(|conn| (*id, *name, conn.id.to_string()))
        })
        .collect();
    if targets.is_empty() {
        return CrmFetchResult::default();
    }

    let mut seen = Vec::new();
    let mut participants = Vec::new();
    for participant in event.participants.iter().filter(|p| !p.is_current_user) {
        let email = participant.email.trim();
        let name = participant.name.trim();
        if email.is_empty() && name.is_empty() {
            continue;
        }
        let key = if !email.is_empty() {
            email.to_ascii_lowercase()
        } else {
            format!("name:{}", name.to_ascii_lowercase())
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        participants.push((
            (!email.is_empty()).then(|| email.to_owned()),
            (!name.is_empty()).then(|| name.to_owned()),
        ));
        if participants.len() >= 4 {
            break;
        }
    }
    if participants.is_empty() {
        return CrmFetchResult::default();
    }

    let mut contexts = Vec::new();
    let mut transient_error = false;
    'providers: for (provider_id, provider_name, connection_id) in targets {
        for (email, name) in &participants {
            if cancellation.is_cancelled() {
                break 'providers;
            }
            if tokio::time::Instant::now() >= deadline {
                transient_error = true;
                break 'providers;
            }
            let mut body = json!({
                "provider": provider_id,
                "connection_id": connection_id,
                "limit": 3,
            });
            if let Some(email) = email {
                body["email"] = json!(email);
            }
            if let Some(name) = name {
                body["name"] = json!(name);
            }
            let call = tokio::select! {
                biased;
                _ = cancellation.cancelled() => break 'providers,
                _ = tokio::time::sleep_until(deadline) => {
                    transient_error = true;
                    break 'providers;
                }
                result = client.crm_contact_context(body) => result,
            };
            match call {
                Ok(CrmCallOutcome::Ok(value)) => {
                    let contact = &value["contact"];
                    let deals: Vec<CrmDealSummary> = value["deals"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|deal| {
                            let summary = CrmDealSummary {
                                name: text(deal, "name"),
                                stage: text(deal, "stage"),
                                amount: text(deal, "amount"),
                            };
                            (!summary.name.is_empty()
                                || !summary.stage.is_empty()
                                || !summary.amount.is_empty())
                            .then_some(summary)
                        })
                        .take(3)
                        .collect();
                    let notes: Vec<CrmNoteSummary> = value["notes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|note| {
                            let summary = CrmNoteSummary {
                                title: text(note, "title"),
                                body: text(note, "body"),
                                created_at: text(note, "createdAt"),
                            };
                            (!summary.body.is_empty() || !summary.title.is_empty())
                                .then_some(summary)
                        })
                        .take(3)
                        .collect();
                    if !contact.is_object() && deals.is_empty() && notes.is_empty() {
                        continue;
                    }
                    let contact_name = text(contact, "name");
                    let contact_email = text(contact, "email");
                    contexts.push(CrmAttendeeContext {
                        provider_name: provider_name.to_owned(),
                        contact_name: if contact_name.is_empty() {
                            name.clone().unwrap_or_default()
                        } else {
                            contact_name
                        },
                        email: if contact_email.is_empty() {
                            email.clone().unwrap_or_default()
                        } else {
                            contact_email
                        },
                        company_name: text(contact, "companyName"),
                        job_title: text(contact, "jobTitle"),
                        deals,
                        notes,
                    });
                    if contexts.len() >= 6 {
                        break 'providers;
                    }
                }
                Ok(CrmCallOutcome::ReconnectRequired) => break,
                Ok(CrmCallOutcome::NotFound | CrmCallOutcome::Ambiguous) => continue,
                Err(_) => {
                    transient_error = true;
                    continue;
                }
            }
        }
    }
    CrmFetchResult {
        contexts,
        transient_error,
    }
}

/// `pre-meeting-brief.user.md.jinja` with shipping's `getBriefPromptMeetings` plus CRM context.
fn user_prompt(event: &BriefEvent, notes: &[&PastNote], crm: &[CrmAttendeeContext]) -> String {
    let title = match event.title.trim() {
        "" => "Untitled",
        title => title,
    };
    let when = [event.started_at.as_str(), event.ended_at.as_str()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" – ");
    let source_lead = match (notes.is_empty(), crm.is_empty()) {
        (false, true) => "Write a new brief from these notes only.",
        (true, false) => "Write a new brief from these CRM records only.",
        _ => "Write a new brief from these meeting notes and CRM records only.",
    };
    let mut prompt = format!(
        "{source_lead} Cover at most three threads. Do not write a recap list and a separate upcoming list. Use the upcoming meeting only to know who and what this is — do not dump those fields into the brief.

# Upcoming meeting

Title: {title}
When: {}
Location: {}
Participants: {}
Description: {}
",
        compact(&when, 160),
        compact(&event.location, 120),
        participant_names(event).join(", "),
        compact(&event.description, 400),
    );
    if !notes.is_empty() || crm.is_empty() {
        prompt.push_str("\n# Recent meetings\n\n");
        let mut remaining = MAX_PROMPT_FACTS;
        for note in notes {
            if remaining == 0 {
                break;
            }
            let facts: Vec<String> = facts(note).into_iter().take(remaining).collect();
            remaining -= facts.len();
            if facts.is_empty() {
                continue;
            }
            prompt.push_str(&format!(
                "\n\n## {} ({})\n\nParticipants: {}\n\n{}\n\n",
                note.title,
                note.date_label,
                note.participant_names.join(", "),
                facts.join("\n")
            ));
        }
    }
    if !crm.is_empty() {
        prompt.push_str("\n# CRM context\n");
        for contact in crm {
            let label = match (contact.contact_name.as_str(), contact.email.as_str()) {
                ("", email) => email.to_owned(),
                (name, "") => name.to_owned(),
                (name, email) => format!("{name} ({email})"),
            };
            prompt.push_str(&format!(
                "\n## {} — {}\n",
                compact(&label, 140),
                contact.provider_name
            ));
            let role = [contact.job_title.as_str(), contact.company_name.as_str()]
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !role.is_empty() {
                prompt.push_str(&format!("Role: {}\n", compact(&role, 120)));
            }
            for deal in &contact.deals {
                let parts = [
                    deal.name.as_str(),
                    deal.stage.as_str(),
                    deal.amount.as_str(),
                ]
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
                if !parts.is_empty() {
                    prompt.push_str(&format!("- Deal: {}\n", compact(&parts, 180)));
                }
            }
            for note in &contact.notes {
                let text = [note.title.as_str(), note.body.as_str()]
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                if !text.is_empty() {
                    let prefix = date_label_short(&note.created_at);
                    if prefix.is_empty() {
                        prompt.push_str(&format!("- Note: {}\n", compact(&text, 240)));
                    } else {
                        prompt.push_str(&format!("- Note ({prefix}): {}\n", compact(&text, 240)));
                    }
                }
            }
        }
    }
    prompt
}

fn date_label_short(created_at: &str) -> &str {
    let trimmed = created_at.trim();
    if trimmed.len() >= 10 && trimmed.is_char_boundary(10) {
        &trimmed[..10]
    } else {
        ""
    }
}

/// Shipping's zod `briefSchema`.
fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "opener": {"type": "string"},
            "bullets": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": MAX_BRIEF_BULLETS},
        },
        "required": ["opener", "bullets"],
        "additionalProperties": false,
    })
}

fn sanitize_opener(text: &str) -> String {
    let body = text.replace('*', "");
    let body = body.trim();
    if body.is_empty() || section_label(body) || instruction_leftover(body) {
        String::new()
    } else {
        body.to_owned()
    }
}

fn sanitize_bullet(text: &str) -> String {
    static MARKER: LazyLock<Regex> = LazyLock::new(|| regex(r"^(?:[-*+]|\d+[.)])\s+"));
    let item = MARKER.replace(text, "").replace('*', "");
    let item = item.trim();
    if item.is_empty() || instruction_leftover(item) {
        String::new()
    } else {
        item.to_owned()
    }
}

fn section_label(text: &str) -> bool {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"(?i)^(quick\s+)?(recap|summary|overview|agenda|insights?|upcoming|next steps|prepare|brief)\b",
        )
    });
    let plain: String = text
        .chars()
        .filter(|c| !matches!(c, '#' | '*' | '_'))
        .collect();
    let plain = plain.trim();
    plain.is_empty()
        || (plain.encode_utf16().count() < 48 && plain.ends_with(':'))
        || LABEL.is_match(plain)
}

fn instruction_leftover(text: &str) -> bool {
    static LEFTOVER: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"(?i)one sentence|why this conversation matters|would not immediately remember|open loop or commitment|thing to listen for or decide|this (meeting|sync|conversation) is (crucial|important|needed|essential)|aligning the team's vision",
        )
    });
    let plain: String = text
        .chars()
        .filter(|c| !matches!(c, '#' | '*' | '_'))
        .collect();
    LEFTOVER.is_match(plain.trim())
}

/// Shipping's `formatPreMeetingBrief` over a (partial) `{opener, bullets}` object.
fn format_brief(brief: &Value) -> String {
    let opener = sanitize_opener(brief["opener"].as_str().unwrap_or_default());
    let bullets: Vec<String> = brief["bullets"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|bullet| sanitize_bullet(bullet.as_str().unwrap_or_default()))
        .filter(|bullet| !bullet.is_empty())
        .take(MAX_BRIEF_BULLETS)
        .map(|bullet| format!("- {bullet}"))
        .collect();
    [
        (!opener.is_empty()).then(|| format!("**{opener}**")),
        (!bullets.is_empty()).then(|| bullets.join("\n")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Shipping's `trimPreMeetingBrief`, for a reply that is Markdown instead of the object.
fn trim_brief(text: &str) -> String {
    static HEADING: LazyLock<Regex> = LazyLock::new(|| regex(r"^#{1,6}\s+(.+)$"));
    static BULLET: LazyLock<Regex> = LazyLock::new(|| regex(r"^(?:[-*+]|\d+[.)])\s+(.+)$"));
    let mut opener: Option<String> = None;
    let mut bullets: Vec<String> = Vec::new();
    for line in text
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(bullet) = BULLET.captures(line) {
            let item = sanitize_bullet(&bullet[1]);
            if !item.is_empty() && bullets.len() < MAX_BRIEF_BULLETS {
                bullets.push(format!("- {item}"));
            }
            continue;
        }
        if !bullets.is_empty() || opener.is_some() {
            continue;
        }
        let heading = HEADING.captures(line);
        let body = sanitize_opener(heading.as_ref().map_or(line, |heading| &heading[1]));
        if !body.is_empty() {
            opener = Some(format!("**{body}**"));
        }
    }
    [opener, (!bullets.is_empty()).then(|| bullets.join("\n"))]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The object so far in a streamed JSON reply, like the AI SDK's partial output: open strings
/// and containers close, and a dangling key or comma is dropped.
fn partial_json(text: &str) -> Option<Value> {
    let mut text = text.trim_start();
    for _ in 0..8 {
        let mut stack = Vec::new();
        let (mut string, mut escape) = (false, false);
        let mut cut = None;
        for (index, c) in text.char_indices() {
            if string {
                match (escape, c) {
                    (true, _) => escape = false,
                    (false, '\\') => escape = true,
                    (false, '"') => string = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => string = true,
                '{' | '[' => {
                    stack.push(c);
                    cut = Some(index + 1);
                }
                '}' | ']' => {
                    stack.pop();
                }
                ',' => cut = Some(index),
                _ => {}
            }
        }
        let mut repaired = text.to_owned();
        if string {
            if escape {
                repaired.pop();
            }
            repaired.push('"');
        }
        for open in stack.iter().rev() {
            repaired.push(if *open == '{' { '}' } else { ']' });
        }
        if let Ok(value) = serde_json::from_str(&repaired) {
            return Some(value);
        }
        text = &text[..cut.filter(|cut| *cut < text.len())?];
    }
    None
}

/// The streamed reply as the memo's Markdown so far.
fn streamed_brief(text: &str) -> String {
    partial_json(text)
        .filter(Value::is_object)
        .map(|brief| format_brief(&brief))
        .unwrap_or_default()
}

/// The finished brief: the object when it matches the schema, else shipping's fallback that
/// keeps a Markdown reply with exactly three bullets.
fn final_brief(text: &str) -> Option<String> {
    let valid = serde_json::from_str::<Value>(text).ok().filter(|brief| {
        brief["opener"].is_string()
            && brief["bullets"].as_array().is_some_and(|bullets| {
                (1..=MAX_BRIEF_BULLETS).contains(&bullets.len())
                    && bullets.iter().all(Value::is_string)
            })
    });
    let brief = match valid {
        Some(brief) => format_brief(&brief),
        None => {
            let brief = trim_brief(text);
            if brief.matches("\n- ").count() + usize::from(brief.starts_with("- "))
                != MAX_BRIEF_BULLETS
            {
                return None;
            }
            brief
        }
    };
    let brief = brief.trim();
    (!brief.is_empty()).then(|| brief.to_owned())
}

/// Shipping's `streamPreMeetingBrief`: the brief's Markdown (`None` when the reply holds no
/// usable brief), with the reply's text passed to `observe` as it streams.
pub(super) async fn generate(
    ai: &AiServices,
    session: SessionId,
    language: String,
    event: &BriefEvent,
    notes: &[&PastNote],
    crm: &[CrmAttendeeContext],
    cancellation: CancellationToken,
    observe: StreamObserver,
) -> Result<Option<String>> {
    if notes.is_empty() && crm.is_empty() {
        return Ok(None);
    }
    let reply = tokio::time::timeout(
        BRIEF_TIMEOUT,
        ai.generate(
            session,
            system_prompt(&language),
            user_prompt(event, notes, crm),
            Some(Structured {
                schema: schema(),
                max_tokens: BRIEF_MAX_OUTPUT_TOKENS,
            }),
            cancellation,
            observe,
        ),
    )
    .await
    .map_err(|_| failure("Pre-meeting brief timed out."))??;
    Ok(final_brief(&reply))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BriefOutcome {
    Written,
    SkippedNonEmpty,
    SkippedNoContext,
    SkippedExpired,
    SkippedRescheduled,
    DeferredMissingClient,
}

/// Only treats a memo as empty when it is blank text or a recognized empty TipTap/ProseMirror
/// document (`{"type": "doc", ...}` containing no non-empty paragraphs or non-paragraph nodes).
/// Attachment-only TipTap memos and non-blank Markdown memos (including JSON scalars like `"123"`)
/// are always preserved as non-empty.
pub(in crate::workspace) fn is_empty_memo_body(body: &str, body_format: &str) -> bool {
    fn is_empty_paragraph(node: &Value) -> bool {
        let Some(obj) = node.as_object() else {
            return false;
        };
        if obj.get("type").and_then(Value::as_str) != Some("paragraph") {
            return false;
        }
        match obj.get("content") {
            None | Some(Value::Null) => true,
            Some(Value::Array(children)) => children.iter().all(|child| {
                let Some(child_obj) = child.as_object() else {
                    return false;
                };
                child_obj.get("type").and_then(Value::as_str) == Some("text")
                    && child_obj
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.trim().is_empty())
            }),
            _ => false,
        }
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if body_format.eq_ignore_ascii_case("markdown") {
        return false;
    }
    if trimmed == EMPTY_MEMO_DOC {
        return true;
    }
    let Ok(doc) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    let Some(obj) = doc.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("doc") {
        return false;
    }
    match obj.get("content") {
        None | Some(Value::Null) => true,
        Some(Value::Array(blocks)) => blocks.iter().all(is_empty_paragraph),
        _ => false,
    }
}

fn meeting_started(start_ms: Option<i64>) -> bool {
    start_ms.is_some_and(|start| Utc::now().timestamp_millis() > start)
}

#[cfg(test)]
type BriefSaveHook = (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
fn brief_save_hooks() -> &'static std::sync::Mutex<HashMap<SessionId, BriefSaveHook>> {
    static HOOKS: std::sync::OnceLock<std::sync::Mutex<HashMap<SessionId, BriefSaveHook>>> =
        std::sync::OnceLock::new();
    HOOKS.get_or_init(std::sync::Mutex::default)
}

#[cfg(test)]
pub(in crate::workspace) struct BriefSavePauseGuard(SessionId);

#[cfg(test)]
impl Drop for BriefSavePauseGuard {
    fn drop(&mut self) {
        if let Ok(mut hooks) = brief_save_hooks().lock() {
            hooks.remove(&self.0);
        }
    }
}

#[cfg(test)]
pub(in crate::workspace) fn pause_before_brief_save_for_test(
    session: SessionId,
) -> (
    std::sync::mpsc::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    BriefSavePauseGuard,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    brief_save_hooks()
        .lock()
        .unwrap()
        .insert(session.clone(), (entered_tx, continue_rx));
    (entered_rx, continue_tx, BriefSavePauseGuard(session))
}

#[cfg(test)]
async fn maybe_pause_before_brief_save(session: &SessionId) {
    let hook = brief_save_hooks()
        .lock()
        .ok()
        .and_then(|mut hooks| hooks.remove(session));
    if let Some((entered_tx, continue_rx)) = hook {
        let _ = entered_tx.send(());
        let _ = continue_rx.await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EventScheduleCheck {
    Valid {
        deadline_ms: Option<i64>,
        event_guard: Option<(String, String)>,
    },
    ExpiredOrIneligible,
    Rescheduled,
}

async fn verify_event_still_due_on_executor(
    executor: &anlg_db_execute::DbExecutor,
    event_id: &str,
    expected_start_ms: Option<i64>,
) -> Result<EventScheduleCheck> {
    let sql = format!(
        "{} AND e.id = ? LIMIT 1",
        crate::meeting::schedule::brief_schedule::UPCOMING_BRIEF_SQL
    );
    let rows = executor
        .execute(sql, vec![json!(event_id)])
        .await
        .map_err(failure)?;
    let Some(row) = rows.first() else {
        return Ok(EventScheduleCheck::ExpiredOrIneligible);
    };
    let meeting = crate::meeting::schedule::brief_schedule::BriefMeeting::from_row(row);
    if !meeting.eligible() {
        return Ok(EventScheduleCheck::ExpiredOrIneligible);
    }
    let Some(current_start_ms) = meeting.start_ms() else {
        return Ok(EventScheduleCheck::ExpiredOrIneligible);
    };
    if Utc::now().timestamp_millis() > current_start_ms {
        return Ok(EventScheduleCheck::ExpiredOrIneligible);
    }
    if expected_start_ms.is_some_and(|expected| current_start_ms != expected) {
        return Ok(EventScheduleCheck::Rescheduled);
    }
    Ok(EventScheduleCheck::Valid {
        deadline_ms: Some(current_start_ms),
        event_guard: Some((event_id.to_owned(), meeting.started_at.to_string())),
    })
}

async fn verify_event_still_due(
    runtime: &RuntimeHandle,
    event_id: &str,
    expected_start_ms: Option<i64>,
    cancellation: &CancellationToken,
) -> Result<EventScheduleCheck> {
    let event_id = event_id.to_owned();
    runtime
        .read(cancellation.clone(), move |services| async move {
            verify_event_still_due_on_executor(&services.executor, &event_id, expected_start_ms)
                .await
        })?
        .receive()
        .await
}

async fn verify_session_event_still_due_on_executor(
    executor: &anlg_db_execute::DbExecutor,
    session: &SessionId,
    event_id: Option<&str>,
    expected_start_ms: Option<i64>,
) -> Result<EventScheduleCheck> {
    if let Some(event_id) = event_id {
        return verify_event_still_due_on_executor(executor, event_id, expected_start_ms).await;
    }
    let Some(expected) = expected_start_ms else {
        return Ok(EventScheduleCheck::Valid {
            deadline_ms: None,
            event_guard: None,
        });
    };
    let rows = executor
        .execute(
            "SELECT event_id FROM sessions WHERE id = ? AND deleted_at IS NULL LIMIT 1".into(),
            vec![json!(session.0)],
        )
        .await
        .map_err(failure)?;
    let linked_event = rows
        .first()
        .and_then(|row| row["event_id"].as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(linked_event) = linked_event {
        return verify_event_still_due_on_executor(executor, linked_event, Some(expected)).await;
    }
    if meeting_started(Some(expected)) {
        Ok(EventScheduleCheck::ExpiredOrIneligible)
    } else {
        Ok(EventScheduleCheck::Valid {
            deadline_ms: Some(expected),
            event_guard: None,
        })
    }
}

async fn verify_session_event_still_due(
    runtime: &RuntimeHandle,
    session: &SessionId,
    event_id: Option<&str>,
    expected_start_ms: Option<i64>,
    cancellation: &CancellationToken,
) -> Result<EventScheduleCheck> {
    let session = session.clone();
    let event_id = event_id.map(str::to_owned);
    runtime
        .read(cancellation.clone(), move |services| async move {
            verify_session_event_still_due_on_executor(
                &services.executor,
                &session,
                event_id.as_deref(),
                expected_start_ms,
            )
            .await
        })?
        .receive()
        .await
}

async fn classify_empty_brief_save_miss(
    executor: &anlg_db_execute::DbExecutor,
    session: &SessionId,
    event_id: Option<&str>,
    start_ms: Option<i64>,
    had_deadline: bool,
) -> Result<BriefOutcome> {
    match verify_session_event_still_due_on_executor(executor, session, event_id, start_ms).await? {
        EventScheduleCheck::ExpiredOrIneligible => return Ok(BriefOutcome::SkippedExpired),
        EventScheduleCheck::Rescheduled => return Ok(BriefOutcome::SkippedRescheduled),
        EventScheduleCheck::Valid { .. } => {}
    }
    if had_deadline {
        let doc_rows = executor
            .execute(
                "SELECT body, body_format FROM session_documents
                 WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL
                 LIMIT 1"
                    .into(),
                vec![json!(session.0)],
            )
            .await
            .map_err(failure)?;
        let still_empty = doc_rows.first().is_none_or(|doc| {
            is_empty_memo_body(
                doc["body"].as_str().unwrap_or_default(),
                doc["body_format"].as_str().unwrap_or_default(),
            )
        });
        if still_empty {
            return Ok(BriefOutcome::SkippedExpired);
        }
    }
    Ok(BriefOutcome::SkippedNonEmpty)
}

pub(in crate::workspace) async fn save_brief_if_empty(
    runtime: &RuntimeHandle,
    session: SessionId,
    event_id: Option<&str>,
    base: DocumentSnapshot,
    body: String,
    start_ms: Option<i64>,
    cancellation: &CancellationToken,
) -> Result<BriefOutcome> {
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    if !is_empty_memo_body(&base.body, &base.body_format) {
        return Ok(BriefOutcome::SkippedNonEmpty);
    }
    let event_id = event_id.map(str::to_owned);
    let cancel = cancellation.clone();
    runtime
        .submit(move |services| async move {
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            let (deadline_ms, event_guard) = match verify_session_event_still_due_on_executor(
                &services.executor,
                &session,
                event_id.as_deref(),
                start_ms,
            )
            .await?
            {
                EventScheduleCheck::Valid {
                    deadline_ms,
                    event_guard,
                } => (deadline_ms, event_guard),
                EventScheduleCheck::ExpiredOrIneligible => return Ok(BriefOutcome::SkippedExpired),
                EventScheduleCheck::Rescheduled => return Ok(BriefOutcome::SkippedRescheduled),
            };
            #[cfg(test)]
            maybe_pause_before_brief_save(&session).await;
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            let live_now_sql = crate::workspace::calendar::LIVE_NOW_MS_SQL;
            if base.is_unsaved() {
                let mut sql = String::from(
                    "INSERT INTO session_documents (id, workspace_id, session_id, kind, body_format, body, generation_metadata_json, created_by, updated_by)
                     SELECT ?, workspace_id, id, 'note', 'prosemirror_json', ?, json_object('pre_meeting_brief', ?), owner_user_id, owner_user_id
                     FROM sessions
                     WHERE id = ? AND deleted_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM session_documents WHERE session_id = sessions.id AND kind = 'note' AND deleted_at IS NULL)",
                );
                let mut params = vec![
                    json!(base.id),
                    json!(body),
                    json!(brief_marker(&body)),
                    json!(base.session_id),
                ];
                if let Some((ref guard_event_id, ref guard_started_at)) = event_guard {
                    sql.push_str(
                        " AND EXISTS (SELECT 1 FROM events WHERE id = ? AND deleted_at IS NULL AND is_all_day = 0 AND started_at = ?)",
                    );
                    params.push(json!(guard_event_id));
                    params.push(json!(guard_started_at));
                }
                if let Some(deadline) = deadline_ms {
                    sql.push_str(&format!(" AND {live_now_sql} <= ?"));
                    params.push(json!(deadline));
                }
                sql.push_str(
                    " ON CONFLICT(id) DO UPDATE SET
                       kind = 'note',
                       body_format = excluded.body_format,
                       body = excluded.body,
                       generation_metadata_json = excluded.generation_metadata_json,
                       updated_by = excluded.updated_by,
                       updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                       deleted_at = NULL
                     WHERE session_documents.deleted_at IS NOT NULL
                       AND session_documents.session_id = excluded.session_id
                     RETURNING id",
                );
                let row = services
                    .executor
                    .execute(sql, params)
                    .await
                    .map_err(failure)?;
                if row.is_empty() {
                    return classify_empty_brief_save_miss(
                        &services.executor,
                        &session,
                        event_id.as_deref(),
                        start_ms,
                        deadline_ms.is_some(),
                    )
                    .await;
                }
                services.observe_document(&base.id, &base.session_id);
                return Ok(BriefOutcome::Written);
            }
            let mut sql = format!(
                "UPDATE session_documents
                 SET body = ?, body_format = 'prosemirror_json',
                     generation_metadata_json = {BRIEF_MARKER_SQL},
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id = ? AND session_id = ? AND body = ? AND body_format = ? AND updated_at = ?
                   AND deleted_at IS NULL
                   AND EXISTS (SELECT 1 FROM sessions WHERE id = session_documents.session_id AND deleted_at IS NULL)",
            );
            let mut params = vec![
                json!(body),
                json!(brief_marker(&body)),
                json!(base.id),
                json!(base.session_id),
                json!(base.body),
                json!(base.body_format),
                json!(base.updated_at),
            ];
            if let Some((ref guard_event_id, ref guard_started_at)) = event_guard {
                sql.push_str(
                    " AND EXISTS (SELECT 1 FROM events WHERE id = ? AND deleted_at IS NULL AND is_all_day = 0 AND started_at = ?)",
                );
                params.push(json!(guard_event_id));
                params.push(json!(guard_started_at));
            }
            if let Some(deadline) = deadline_ms {
                sql.push_str(&format!(" AND {live_now_sql} <= ?"));
                params.push(json!(deadline));
            }
            sql.push_str(" RETURNING id");
            let row = services
                .executor
                .execute(sql, params)
                .await
                .map_err(failure)?;
            if row.is_empty() {
                return classify_empty_brief_save_miss(
                    &services.executor,
                    &session,
                    event_id.as_deref(),
                    start_ms,
                    deadline_ms.is_some(),
                )
                .await;
            }
            services.observe_document(&base.id, &base.session_id);
            Ok(BriefOutcome::Written)
        })?
        .receive()
        .await
}

pub(crate) async fn prepare_brief_for_session(
    runtime: &RuntimeHandle,
    ai: &AiServices,
    client: Option<&crate::workspace::automation_runner::AutomationClient>,
    session: SessionId,
    crm_filter: &CrmSourceFilter,
    start_ms: Option<i64>,
    cancellation: CancellationToken,
) -> Result<BriefOutcome> {
    prepare_brief_for_session_inner(
        runtime,
        ai,
        client,
        session,
        None,
        crm_filter,
        start_ms,
        false,
        cancellation,
    )
    .await
}

async fn brief_language(runtime: &RuntimeHandle, auto_only: bool) -> Result<String> {
    let settings = match crate::meeting::config::preferences(runtime).await {
        Ok(settings) => Some(settings),
        Err(_) if auto_only => return Err(ServiceError::Cancelled),
        Err(_) => None,
    };
    if let Some(settings) = &settings
        && (settings.value("intelligence_disabled") == &Value::Bool(true)
            || auto_only && settings.value("auto_pre_meeting_brief") == &Value::Bool(false))
    {
        return Err(ServiceError::Cancelled);
    }
    let language = settings
        .map(|settings| settings.text("ai_language"))
        .unwrap_or_default();
    Ok(if language.is_empty() {
        "en".into()
    } else {
        language
    })
}

async fn prepare_brief_for_session_inner(
    runtime: &RuntimeHandle,
    ai: &AiServices,
    client: Option<&crate::workspace::automation_runner::AutomationClient>,
    session: SessionId,
    event_id: Option<Arc<str>>,
    crm_filter: &CrmSourceFilter,
    start_ms: Option<i64>,
    auto_only: bool,
    cancellation: CancellationToken,
) -> Result<BriefOutcome> {
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    match verify_session_event_still_due(
        runtime,
        &session,
        event_id.as_deref(),
        start_ms,
        &cancellation,
    )
    .await?
    {
        EventScheduleCheck::Valid { .. } => {}
        EventScheduleCheck::ExpiredOrIneligible => return Ok(BriefOutcome::SkippedExpired),
        EventScheduleCheck::Rescheduled => return Ok(BriefOutcome::SkippedRescheduled),
    }
    let open = runtime
        .open_session(session.clone(), cancellation.clone())?
        .receive()
        .await?;
    if let Some(note) = &open.note
        && !is_empty_memo_body(&note.body, &note.body_format)
    {
        return Ok(BriefOutcome::SkippedNonEmpty);
    }
    if crm_filter.requires_crm() && client.is_none() {
        return Ok(BriefOutcome::DeferredMissingClient);
    }
    let brief = load_with_event(runtime, session.clone(), event_id.clone()).await?;
    let notes = source_notes(&brief.notes);
    let event = brief.event.as_ref().unwrap_or(&brief.fallback);
    let crm = fetch_crm_context(client, event, crm_filter, &cancellation).await;
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    match verify_session_event_still_due(
        runtime,
        &session,
        event_id.as_deref(),
        start_ms,
        &cancellation,
    )
    .await?
    {
        EventScheduleCheck::Valid { .. } => {}
        EventScheduleCheck::ExpiredOrIneligible => return Ok(BriefOutcome::SkippedExpired),
        EventScheduleCheck::Rescheduled => return Ok(BriefOutcome::SkippedRescheduled),
    }
    if notes.is_empty() && crm.contexts.is_empty() {
        if crm.transient_error {
            return Err(failure("Could not reach CRM for pre-meeting brief"));
        }
        return Ok(BriefOutcome::SkippedNoContext);
    }
    let language = brief_language(runtime, auto_only).await?;
    let observe: StreamObserver = Arc::new(|_| {});
    let Some(markdown) = generate(
        ai,
        session.clone(),
        language,
        event,
        &notes,
        &crm.contexts,
        cancellation.clone(),
        observe,
    )
    .await?
    else {
        return Err(failure("Could not generate a usable pre-meeting brief"));
    };
    let Some(body) = markdown_body(&markdown) else {
        return Err(failure("Could not format the pre-meeting brief"));
    };
    let base = open
        .note
        .unwrap_or_else(|| DocumentSnapshot::unsaved_note(session.clone()));
    save_brief_if_empty(
        runtime,
        session,
        event_id.as_deref(),
        base,
        body,
        start_ms,
        &cancellation,
    )
    .await
}

/// Prepares a pre-meeting brief for a scheduled calendar event. If the event does not yet have
/// a linked session, past notes and CRM context are checked and the brief is generated BEFORE
/// atomically creating the session and writing its brief memo via
/// `calendar::commit_scheduled_brief_for_event`, avoiding orphan empty notes.
pub(crate) async fn prepare_brief_for_event(
    runtime: &RuntimeHandle,
    ai: &AiServices,
    client: Option<&crate::workspace::automation_runner::AutomationClient>,
    event_id: Arc<str>,
    viewer: Option<Arc<str>>,
    crm_filter: &CrmSourceFilter,
    start_ms: Option<i64>,
    auto_only: bool,
    cancellation: CancellationToken,
) -> Result<(BriefOutcome, Option<SessionId>)> {
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    match verify_event_still_due(runtime, &event_id, start_ms, &cancellation).await? {
        EventScheduleCheck::Valid { .. } => {}
        EventScheduleCheck::ExpiredOrIneligible => return Ok((BriefOutcome::SkippedExpired, None)),
        EventScheduleCheck::Rescheduled => return Ok((BriefOutcome::SkippedRescheduled, None)),
    }
    let existing = {
        let event_id = event_id.clone();
        runtime
            .read(cancellation.clone(), move |services| async move {
                crate::workspace::calendar::find_event_session(&services.executor, &event_id).await
            })?
            .receive()
            .await?
    };
    if let Some(session) = existing {
        let outcome = prepare_brief_for_session_inner(
            runtime,
            ai,
            client,
            session.clone(),
            Some(event_id),
            crm_filter,
            start_ms,
            auto_only,
            cancellation,
        )
        .await?;
        return Ok((outcome, Some(session)));
    }
    if crm_filter.requires_crm() && client.is_none() {
        return Ok((BriefOutcome::DeferredMissingClient, None));
    }

    let Some(brief) = load_for_event(runtime, event_id.clone(), cancellation.clone()).await? else {
        return Ok((BriefOutcome::SkippedNoContext, None));
    };
    let notes = source_notes(&brief.notes);
    let event = brief.event.as_ref().unwrap_or(&brief.fallback);
    let crm = fetch_crm_context(client, event, crm_filter, &cancellation).await;
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    match verify_event_still_due(runtime, &event_id, start_ms, &cancellation).await? {
        EventScheduleCheck::Valid { .. } => {}
        EventScheduleCheck::ExpiredOrIneligible => return Ok((BriefOutcome::SkippedExpired, None)),
        EventScheduleCheck::Rescheduled => return Ok((BriefOutcome::SkippedRescheduled, None)),
    }
    if notes.is_empty() && crm.contexts.is_empty() {
        if crm.transient_error {
            return Err(failure("Could not reach CRM for pre-meeting brief"));
        }
        return Ok((BriefOutcome::SkippedNoContext, None));
    }
    let language = brief_language(runtime, auto_only).await?;
    let observe: StreamObserver = Arc::new(|_| {});
    let Some(markdown) = generate(
        ai,
        SessionId(event_id.clone()),
        language,
        event,
        &notes,
        &crm.contexts,
        cancellation.clone(),
        observe,
    )
    .await?
    else {
        return Err(failure("Could not generate a usable pre-meeting brief"));
    };
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let Some(body) = markdown_body(&markdown) else {
        return Err(failure("Could not format the pre-meeting brief"));
    };
    let committed = crate::workspace::calendar::commit_scheduled_brief_for_event(
        runtime,
        event_id,
        viewer,
        start_ms,
        body,
        cancellation,
    )?
    .receive()
    .await?;
    Ok(match committed {
        crate::workspace::calendar::AtomicBriefCommit::Written(session) => {
            (BriefOutcome::Written, Some(session))
        }
        crate::workspace::calendar::AtomicBriefCommit::SkippedNonEmpty(session) => {
            (BriefOutcome::SkippedNonEmpty, Some(session))
        }
        crate::workspace::calendar::AtomicBriefCommit::SkippedExpired => {
            (BriefOutcome::SkippedExpired, None)
        }
        crate::workspace::calendar::AtomicBriefCommit::SkippedRescheduled => {
            (BriefOutcome::SkippedRescheduled, None)
        }
    })
}

pub(in crate::workspace) const BRIEF_MARKER_SQL: &str = "json_set(CASE WHEN json_valid(generation_metadata_json) THEN generation_metadata_json ELSE '{}' END, '$.pre_meeting_brief', ?)";

pub(in crate::workspace) fn brief_marker(body: &str) -> String {
    source_hash(body)
}

async fn mark_brief(runtime: &RuntimeHandle, session: SessionId, body: String) -> Result<()> {
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    format!(
                        "UPDATE session_documents SET generation_metadata_json = {BRIEF_MARKER_SQL}
                         WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL AND body = ?"
                    ),
                    vec![json!(brief_marker(&body)), json!(session), json!(body)],
                )
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

fn markdown_body(markdown: &str) -> Option<String> {
    anlg_tiptap::md_to_tiptap_json(markdown)
        .ok()
        .map(|doc| doc.to_string())
}

impl NoteView {
    pub(super) fn load_brief(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let brief = load(&runtime, session.clone()).await;
            let _ = this.update(cx, |this, cx| {
                if this.current.as_ref().map(|s| &s.summary.id) == Some(&session) {
                    this.brief = brief.ok().map(Arc::new);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn brief_generating(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|s| self.brief_job.generating_for(&s.summary.id))
    }

    fn is_brief_editor_blocked(&self, editor: &Entity<EditorPane>, cx: &gpui::App) -> bool {
        self.is_writers_paused_or_closing()
            || editor
                .read(cx)
                .is_locked_by_other_than(EditorReadOnlyReason::BriefGenerating, cx)
    }

    fn brief_preparing(&self, cx: &gpui::App) -> bool {
        self.brief
            .as_ref()
            .and_then(|brief| brief.event_id.as_deref())
            .is_some_and(|id| PreparingBrief::event(cx) == Some(id))
    }

    fn memo_holds_brief(&self) -> bool {
        let (body, _) = &self.details.memo;
        !body.is_empty() && self.details.memo_brief.as_deref() == Some(&*brief_marker(body))
    }

    pub(super) fn regenerate_brief_row(&self, cx: &gpui::App) -> Option<bool> {
        (self.memo_holds_brief()
            && !self.is_viewing_kept_version()
            && self
                .brief
                .as_ref()
                .is_some_and(|brief| brief.upcoming(Utc::now())))
        .then(|| !self.brief_regenerable(cx))
    }

    fn brief_regenerable(&self, cx: &gpui::App) -> bool {
        self.memo_holds_brief()
            && !self.is_viewing_kept_version()
            && self.brief_available(cx)
            && self
                .brief
                .as_ref()
                .is_some_and(|brief| brief.upcoming(Utc::now()))
            && self.memo_editor().is_some_and(|editor| {
                let editor = editor.read(cx);
                !editor.is_dirty()
                    && self.details.memo_brief.as_deref()
                        == Some(&*brief_marker(editor.base_body()))
            })
    }

    /// Shipping's `useCreatePreMeetingBrief` `available`.
    fn brief_available(&self, cx: &gpui::App) -> bool {
        let pro = crate::product::account::is_pro(cx);
        self.mode == SessionMode::Inactive
            && !self.brief_job.is_generating()
            && !self.brief_preparing(cx)
            && !self.is_writers_paused_or_closing()
            && !self.session_id().is_some_and(|id| NoteHolds::held(cx, id))
            && !self.memo_editor().is_some_and(|editor| {
                editor
                    .read(cx)
                    .is_locked_by_other_than(EditorReadOnlyReason::BriefGenerating, cx)
            })
            && self
                .model
                .is_some_and(|model| model.configured && !(model.hosted && !pro))
            && self
                .brief
                .as_ref()
                .is_some_and(|brief| brief.available(Utc::now()))
    }

    /// Shipping's `CreateBriefSuggestion`, above the memo's template suggestions.
    pub(super) fn brief_suggestion(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.brief_preparing(cx) {
            let label = crate::i18n::t_resolved("Preparing a brief…", cx);
            return Some(
                div()
                    .id("preparing-brief")
                    .a11y_text(label.text)
                    .a11y_language(label.locale)
                    .mb_6()
                    .ml(px(-12.))
                    .h_8()
                    .max_w_full()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(colors.muted_foreground)
                    .child(super::summary::pulse(
                        icon("editor/SparkleIcon.svg", 16., colors.muted_foreground),
                        "preparing-brief-pulse",
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(SharedString::new_static(label.text)),
                    )
                    .into_any_element(),
            );
        }
        if !self.brief_available(cx) {
            return None;
        }
        let label = crate::i18n::t_resolved("Create a brief to prepare this meeting", cx);
        Some(
            div()
                .id("create-brief")
                .a11y_button(label.text)
                .a11y_language(label.locale)
                .mb_6()
                .ml(px(-12.))
                .h_8()
                .max_w_full()
                .px_3()
                .rounded(radius::FULL)
                .flex()
                .items_center()
                .gap_2()
                .text_color(colors.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent).text_color(colors.foreground))
                .on_click(cx.listener(|this, _, _, cx| this.create_brief(cx)))
                .child(icon("editor/SparkleIcon.svg", 16., colors.muted_foreground))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(SharedString::new_static(label.text)),
                )
                .into_any_element(),
        )
    }

    /// Stops any active brief without writing to SQLite (for writer pause / window close),
    /// reverts any uncommitted streaming preview back to an empty memo, and releases only
    /// [`EditorReadOnlyReason::BriefGenerating`].
    pub(super) fn abort_brief(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.brief_job.take() {
            finish_aborted_brief(job, true, cx);
            cx.notify();
        }
    }

    /// Cancels a streaming brief for any session in `ids` so it stops mutating a deleted or held
    /// memo, reverting any uncommitted streaming preview when no newer draft is dirty in another
    /// window and the editor still displays what the brief last previewed.
    pub(super) fn cancel_brief(
        &mut self,
        ids: &[SessionId],
        dirty_memos: &[(SessionId, Entity<EditorPane>)],
        cx: &mut Context<Self>,
    ) -> Option<crate::editor::persistence::Flush> {
        if let Some(job) = self.brief_job.take_if_session_in(ids) {
            let superseded = dirty_memos
                .iter()
                .any(|(id, editor)| id == &job.session && editor != &job.editor);
            finish_aborted_brief(job, !superseded, cx);
            cx.notify();
        }
        None
    }

    /// Points a running brief at the session's memo editor once it is shown again.
    pub(super) fn adopt_brief_editor(
        &mut self,
        editor: &Entity<EditorPane>,
        cx: &mut Context<Self>,
    ) {
        let session = self.current.as_ref().map(|s| s.summary.id.clone());
        if let Some(id) = session.as_ref()
            && NoteHolds::held(cx, id)
        {
            let _ = self.cancel_brief(std::slice::from_ref(id), &[], cx);
            return;
        }
        let Some(id) = session.as_ref() else {
            return;
        };
        if !self.brief_job.generating_for(id) {
            return;
        }
        if self.is_brief_editor_blocked(editor, cx) {
            self.abort_brief(cx);
            return;
        }
        let adopted = match &mut self.brief_job.phase {
            BriefPhase::Generating(job) if &job.editor != editor => Some((
                std::mem::replace(&mut job.editor, editor.clone()),
                job.last_written_body.clone(),
                job.restore_body.clone(),
            )),
            _ => None,
        };
        if let Some((previous, preview, restore)) = adopted {
            if let Some(preview) = preview.as_deref() {
                previous.update(cx, |editor, cx| {
                    editor.clear_brief_preview(preview, &restore, cx);
                });
            }
            brief_editor(&previous, false, cx);
            brief_editor(editor, true, cx);
            if let Some(preview) = preview.as_deref() {
                let installed = editor.update(cx, |editor, cx| {
                    editor.set_brief_preview(Some(&restore), preview, cx)
                });
                if let BriefPhase::Generating(job) = &mut self.brief_job.phase {
                    job.last_written_body =
                        installed.or_else(|| (restore != EMPTY_MEMO_DOC).then_some(restore));
                }
            }
        }
    }

    fn create_brief(&mut self, cx: &mut Context<Self>) {
        if self.brief_available(cx) {
            self.start_brief(None, cx);
        }
    }

    pub(super) fn regenerate_brief(&mut self, cx: &mut Context<Self>) {
        if !self.brief_regenerable(cx) {
            return;
        }
        let Some(current) = self
            .memo_editor()
            .and_then(|editor| editor.read(cx).document_body())
        else {
            return;
        };
        self.start_brief(Some(current), cx);
    }

    /// Shipping's `createBrief` and `runPreMeetingBriefJob`.
    fn start_brief(&mut self, replacing: Option<String>, cx: &mut Context<Self>) {
        let (Some(session), Some(brief), Some(editor), Some(services)) = (
            self.current.as_ref().map(|s| s.summary.id.clone()),
            self.brief.clone(),
            self.memo_editor(),
            cx.try_global::<AiViewServices>().cloned(),
        ) else {
            return;
        };
        if NoteHolds::held(cx, &session) || self.is_brief_editor_blocked(&editor, cx) {
            return;
        }
        let notes: Vec<PastNote> = source_notes(&brief.notes).into_iter().cloned().collect();
        if notes.is_empty() {
            return;
        }
        let event = brief
            .event
            .clone()
            .unwrap_or_else(|| brief.fallback.clone());
        let Some(run) = hold_pre_meeting_brief(&session) else {
            return;
        };
        let (generation, cancellation) =
            self.brief_job
                .start(session.clone(), editor.clone(), replacing, run);
        let job_cancel = cancellation.clone();
        brief_editor(&editor, true, cx);
        cx.notify();
        let (send, mut deltas) = futures::channel::mpsc::unbounded::<String>();
        let observe: StreamObserver = Arc::new(move |update| {
            let _ = send.unbounded_send(update.text);
        });
        let runtime = self.runtime.clone();
        let automation_client = self.automation_client.clone();
        let ai = services.ai.clone();
        let reply = services.ai.enqueue(Box::pin(async move {
            let language = crate::meeting::config::preferences(&runtime)
                .await
                .map(|settings| settings.text("ai_language"))
                .unwrap_or_default();
            let language = if language.is_empty() {
                "en".into()
            } else {
                language
            };
            let notes: Vec<&PastNote> = notes.iter().collect();
            let crm = fetch_crm_context(
                automation_client.as_ref(),
                &event,
                &CrmSourceFilter::AllConnected,
                &cancellation,
            )
            .await;
            generate(
                &ai,
                session,
                language,
                &event,
                &notes,
                &crm.contexts,
                cancellation,
                observe,
            )
            .await
        }));
        cx.spawn(async move |this, cx| {
            let mut text = String::new();
            let mut shown = String::new();
            while let Some(delta) = deltas.next().await {
                if job_cancel.is_cancelled() {
                    break;
                }
                text.push_str(&delta);
                let markdown = streamed_brief(&text);
                if markdown.is_empty() || markdown == shown {
                    continue;
                }
                shown = markdown;
                if this
                    .update(cx, |this, cx| {
                        if !job_cancel.is_cancelled() {
                            this.show_brief_for_generation(generation, &shown, false, cx);
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = match reply {
                Ok(reply) => reply.await.map_err(failure).and_then(|result| result),
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                if job_cancel.is_cancelled() {
                    if let Some(job) = this.brief_job.take_if_generation(generation) {
                        finish_aborted_brief(job, true, cx);
                        cx.notify();
                    }
                    return;
                }
                let blocked = match &this.brief_job.phase {
                    BriefPhase::Generating(job) if job.generation == generation => {
                        NoteHolds::held(cx, &job.session)
                            || this.is_brief_editor_blocked(&job.editor, cx)
                    }
                    _ => return,
                };
                if blocked {
                    if let Some(job) = this.brief_job.take_if_generation(generation) {
                        finish_aborted_brief(job, true, cx);
                    }
                    cx.notify();
                    return;
                }
                let committed = match result {
                    Ok(Some(markdown)) => {
                        this.show_brief_for_generation(generation, &markdown, true, cx)
                    }
                    Err(ServiceError::Cancelled) => false,
                    Ok(None) | Err(_) => {
                        toasts::show(
                            toasts::Toast::error(crate::i18n::t(ERROR, cx))
                                .id("pre-meeting-brief-error"),
                            cx,
                        );
                        false
                    }
                };
                if let Some(job) = this.brief_job.take_if_generation(generation) {
                    if committed {
                        brief_editor(&job.editor, false, cx);
                    } else {
                        finish_aborted_brief(job, true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(test)]
    fn show_brief(&mut self, markdown: &str, flush: bool, cx: &mut Context<Self>) {
        if let Some(generation) = self.brief_job.active_generation() {
            self.show_brief_for_generation(generation, markdown, flush, cx);
        }
    }

    /// Streams an uncommitted brief preview while generating (`flush == false`) and commits +
    /// saves the final brief to SQLite once generation succeeds (`flush == true`).
    fn show_brief_for_generation(
        &mut self,
        generation: u64,
        markdown: &str,
        flush: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((session, editor, cancelled)) = (match &self.brief_job.phase {
            BriefPhase::Generating(job) if job.generation == generation => Some((
                job.session.clone(),
                job.editor.clone(),
                job.cancellation.is_cancelled(),
            )),
            _ => None,
        }) else {
            return false;
        };
        if cancelled || NoteHolds::held(cx, &session) || self.is_brief_editor_blocked(&editor, cx) {
            if let Some(job) = self.brief_job.take_if_generation(generation) {
                finish_aborted_brief(job, true, cx);
                cx.notify();
            }
            return false;
        }
        let Some(body) = markdown_body(markdown) else {
            return false;
        };
        let Some(job) = self.brief_job.active_mut(generation) else {
            return false;
        };
        let saved = job.editor.update(cx, |editor, cx| {
            if flush {
                if editor.commit_brief_content(
                    job.last_written_body.as_deref(),
                    &job.restore_body,
                    &body,
                    cx,
                ) {
                    job.last_written_body = editor.document_body();
                    Some(editor.flush())
                } else {
                    None
                }
            } else {
                if let Some(written) =
                    editor.set_brief_preview(job.last_written_body.as_deref(), &body, cx)
                {
                    job.last_written_body = Some(written);
                }
                None
            }
        });
        let Some(saved) = saved else {
            return false;
        };
        if let Some(body) = job.last_written_body.clone() {
            let runtime = self.runtime.clone();
            cx.background_executor()
                .spawn(async move {
                    if matches!(saved.await, Ok(Ok(()))) {
                        crate::log_err!(mark_brief(&runtime, session, body).await);
                    }
                })
                .detach();
        }
        true
    }
}

#[cfg(test)]
impl NoteView {
    /// Whether the model and brief reads `show` starts have landed. A model or brief a test
    /// sets before then is overwritten when they do.
    pub(crate) fn brief_loaded_for_test(&self) -> bool {
        self.model.is_some() && self.brief.is_some()
    }

    pub(crate) fn brief_available_for_test(&self, cx: &gpui::App) -> bool {
        self.brief_available(cx)
    }

    pub(crate) fn brief_generating_for_test(&self) -> bool {
        self.brief_generating()
    }

    pub(crate) fn create_brief_for_test(&mut self, cx: &mut Context<Self>) {
        self.create_brief(cx);
    }

    pub(crate) fn install_pausing_brief_provider(runtime: &RuntimeHandle, cx: &mut gpui::App) {
        use std::sync::Mutex;

        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        struct PausingProvider {
            calls: std::sync::atomic::AtomicUsize,
            held: Mutex<Option<futures::channel::mpsc::UnboundedSender<Result<ProviderEvent>>>>,
        }

        impl ProviderAdapter for PausingProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (tx, rx) = futures::channel::mpsc::unbounded();
                if call == 0 {
                    let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                        r#"{"opener": "Confirm pricing"#.to_owned(),
                    )));
                    *self.held.lock().unwrap() = Some(tx);
                } else {
                    let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                        r#"{"opener": "Confirm final pricing", "bullets": ["Ana owns SKU list", "Legal review open", "Confirm budget"]}"#.to_owned(),
                    )));
                }
                Box::pin(async move { Ok(rx.boxed()) })
            }
        }

        let provider: Arc<dyn ProviderAdapter> = Arc::new(PausingProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            held: Mutex::new(None),
        });
        let approvals = crate::meeting::tools::Approvals::default();
        let ai_services = AiViewServices {
            ai: Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider.clone();
                        Box::pin(async move { Ok(provider) })
                    }),
                    crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: crate::meeting::context::resolver(runtime.clone()),
            approvals,
        };
        cx.set_global(ai_services);
    }

    pub(crate) fn start_test_brief(&mut self, cx: &mut Context<Self>) {
        self.model = Some(super::summary::ModelState {
            configured: true,
            hosted: false,
            local: false,
        });
        self.brief = Some(Arc::new(Brief {
            event: None,
            event_id: None,
            fallback: BriefEvent {
                title: "Pricing sync".into(),
                started_at: String::new(),
                ended_at: String::new(),
                is_all_day: false,
                location: String::new(),
                description: String::new(),
                participants: vec![EventParticipant {
                    name: "Ana Lima".into(),
                    email: String::new(),
                    is_current_user: false,
                }],
            },
            has_participants: true,
            notes: vec![PastNote {
                title: "Pricing sync".into(),
                date_label: "Mar 10, 2026".into(),
                participant_names: vec!["Ana Lima".into()],
                source_summary: "Key fact".into(),
                relationship: Relationship::MatchingTitle,
                summary: Some("Key fact".into()),
                date_ms: 1,
            }],
        }));
        self.create_brief(cx);
    }
}

fn finish_aborted_brief(job: ActiveBrief, rollback: bool, cx: &mut gpui::App) {
    job.cancellation.cancel();
    if rollback && let Some(preview) = job.last_written_body.as_deref() {
        job.editor.update(cx, |editor, cx| {
            editor.clear_brief_preview(preview, &job.restore_body, cx);
        });
    }
    brief_editor(&job.editor, false, cx);
}

/// While generating, the memo is read-only under [`EditorReadOnlyReason::BriefGenerating`] and
/// says "Creating brief..." (shipping's `readOnly={isGenerating}` and placeholder).
fn brief_editor(editor: &Entity<EditorPane>, generating: bool, cx: &mut gpui::App) {
    editor.update(cx, |editor, cx| {
        editor.set_placeholder(Some(
            if generating {
                "Creating brief..."
            } else {
                "Start writing..."
            }
            .into(),
        ));
        editor.set_read_only_reason(EditorReadOnlyReason::BriefGenerating, generating, cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_json_reads_as_a_growing_brief_and_markdown_replies_need_three_bullets() {
        let reply = r#"{"opener": "Confirm the **pricing** decision", "bullets": ["- Ana owns the SKU list", "Legal review is open", "Listen for budget"]}"#;
        let shown: Vec<String> = (1..=reply.len())
            .filter(|end| reply.is_char_boundary(*end))
            .map(|end| streamed_brief(&reply[..end]))
            .collect();
        assert!(shown.contains(&"**Confirm the pri**".to_owned()));
        assert!(
            shown.contains(
                &"**Confirm the pricing decision**\n\n- Ana owns the SKU list".to_owned()
            )
        );
        let brief = "**Confirm the pricing decision**\n\n- Ana owns the SKU list\n- Legal review is open\n- Listen for budget";
        assert_eq!(shown.last().unwrap(), brief);
        assert_eq!(final_brief(reply).unwrap(), brief);
        // Shipping's fallback keeps a Markdown reply only with exactly three bullets.
        let markdown = "## Recap:\nConfirm the pricing decision\n- Ana owns the SKU list\n- Legal review is open\n- Listen for budget";
        assert_eq!(final_brief(markdown).unwrap(), brief);
        assert_eq!(final_brief("Confirm pricing\n- One\n- Two"), None);
    }

    struct Fake(Arc<std::sync::Mutex<Option<(String, bool)>>>);

    impl crate::meeting::ai::ProviderAdapter for Fake {
        fn stream(
            &self,
            request: crate::meeting::ai::Request,
        ) -> futures::future::BoxFuture<
            'static,
            Result<futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>>,
        > {
            use crate::meeting::ai::{Part, ProviderEvent, Role};
            let prompt = request
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .flat_map(|message| &message.parts)
                .filter_map(|part| match part {
                    Part::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            *self.0.lock().unwrap() = Some((prompt, request.structured.is_some()));
            Box::pin(async move {
                let reply = r#"{"opener": "Confirm who signs off on pricing", "bullets": ["Ana owns the SKU list", "Legal review is open", "Listen for the budget owner"]}"#;
                let chunks: Vec<Result<ProviderEvent>> = reply
                    .as_bytes()
                    .chunks(9)
                    .map(|chunk| {
                        Ok(ProviderEvent::Text(
                            String::from_utf8(chunk.to_vec()).unwrap(),
                        ))
                    })
                    .collect();
                Ok(futures::stream::iter(chunks).boxed())
            })
        }
    }

    #[tokio::test]
    async fn brief_streams_from_related_past_notes_and_their_current_key_facts() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql(r#"INSERT INTO sessions(id,title,owner_user_id,created_at,event_json) VALUES
            ('next','Pricing sync','me','2026-11-01T09:00:00Z','{"started_at":"2099-01-01T09:00:00Z"}'),
            ('past','Pricing sync','me','2026-03-10T12:00:00Z','{}'),
            ('older','Kickoff','me','2026-02-01T12:00:00Z','{}'),
            ('later','Pricing sync','me','2099-02-01T12:00:00Z','{}')"#, vec![]).await;
        sql(
            "INSERT INTO humans(id,name) VALUES ('ana','Ana Lima'),('me','Me')",
            vec![],
        )
        .await;
        sql("INSERT INTO session_participants(id,session_id,human_id,owner_user_id,source) VALUES
            ('p1','next','ana','me','auto'),('p2','past','ana','me','auto'),('p3','older','ana','me','auto'),
            ('p4','next','me','me','auto'),('p5','later','ana','me','auto')", vec![]).await;
        sql("INSERT INTO session_documents(id,session_id,kind,body,body_format,source_hash) VALUES
            ('d1','past','summary',?,'markdown',''),('d2','older','summary','Kickoff recap: scope agreed','markdown',''),
            ('d3','later','summary','Future plans','markdown',''),
            ('k1','past','key_facts',?,'markdown','fddbda5e'),('k2','older','key_facts','Stale fact','markdown','0')",
            vec![json!("## Decisions\n- Ana owns the **SKU** list\n- Legal review is open"), json!("Ana owns the SKU list\nLegal review closes Friday")]).await;
        let brief = load(&runtime, SessionId("next".into())).await.unwrap();
        assert!(brief.event.is_none() && brief.available(Utc::now()));
        let seen = Arc::new(std::sync::Mutex::new(None));
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(Fake(seen.clone()));
        let ai = AiServices::new(
            runtime.clone(),
            Arc::new(move |_| {
                let provider = provider.clone();
                Box::pin(async move { Ok(provider) })
            }),
            Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
            Arc::new(|_| false),
        )
        .unwrap();
        let streamed = Arc::new(std::sync::Mutex::new(String::new()));
        let observed = streamed.clone();
        let notes = source_notes(&brief.notes);
        let markdown = generate(
            &ai,
            SessionId("next".into()),
            "en".into(),
            &brief.fallback,
            &notes,
            &[],
            CancellationToken::new(),
            Arc::new(move |update| observed.lock().unwrap().push_str(&update.text)),
        )
        .await
        .unwrap()
        .unwrap();
        let expected = "**Confirm who signs off on pricing**\n\n- Ana owns the SKU list\n- Legal review is open\n- Listen for the budget owner";
        assert_eq!(markdown, expected);
        assert_eq!(streamed_brief(&streamed.lock().unwrap()), expected);
        let (prompt, structured) = seen.lock().unwrap().clone().unwrap();
        assert!(structured);
        // The matching-title note leads with its key facts, whose hash shipping computed; the
        // stale facts fall back to the summary, and the later note is left out.
        assert!(prompt.contains("## Pricing sync (Mar 10, 2026)\n\nParticipants: Ana Lima\n\nAna owns the SKU list\nLegal review closes Friday\n\n"));
        assert!(prompt.contains(
            "## Kickoff (Feb 1, 2026)\n\nParticipants: Ana Lima\n\nKickoff recap: scope agreed"
        ));
        assert!(!prompt.contains("Stale fact") && !prompt.contains("Future plans"));
        assert!(
            prompt.contains("Title: Pricing sync\nWhen: \nLocation: \nParticipants: Ana Lima\n")
        );
        runtime.shutdown().await.unwrap();
    }

    #[gpui::test]
    fn a_held_note_cancels_its_streaming_brief_and_blocks_writes(cx: &mut gpui::TestAppContext) {
        use std::sync::Mutex;

        use futures::executor::block_on;

        use crate::contracts::{EditorInit, LaneContext};
        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        struct PausingProvider {
            delta: Mutex<Option<futures::channel::mpsc::UnboundedSender<Result<ProviderEvent>>>>,
        }

        impl ProviderAdapter for PausingProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                    r#"{"opener": "Confirm pricing"#.to_owned(),
                )));
                *self.delta.lock().unwrap() = Some(tx);
                Box::pin(async move { Ok(rx.boxed()) })
            }
        }

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();

        let provider = Arc::new(PausingProvider {
            delta: Mutex::new(None),
        });
        let provider_handle = provider.clone();
        let approvals = crate::meeting::tools::Approvals::default();
        let ai_services = AiViewServices {
            ai: Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider_handle.clone();
                        Box::pin(async move { Ok(provider as Arc<dyn ProviderAdapter>) })
                    }),
                    crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: crate::meeting::context::resolver(runtime.clone()),
            approvals,
        };
        cx.update(|cx| cx.set_global(ai_services));

        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let init = EditorInit {
            session_id: session.clone(),
            document: open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let runtime_clone = runtime.clone();
        let memo = cx.update(|window, cx| {
            cx.new(|cx| {
                EditorPane::new(
                    LaneContext {
                        runtime: runtime_clone,
                    },
                    init,
                    window,
                    cx,
                )
            })
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let upcoming = Arc::new(Brief {
            event: None,
            event_id: None,
            fallback: BriefEvent {
                title: "Pricing sync".into(),
                started_at: String::new(),
                ended_at: String::new(),
                is_all_day: false,
                location: String::new(),
                description: String::new(),
                participants: vec![EventParticipant {
                    name: "Ana Lima".into(),
                    email: String::new(),
                    is_current_user: false,
                }],
            },
            has_participants: true,
            notes: vec![PastNote {
                title: "Pricing sync".into(),
                date_label: "Mar 10, 2026".into(),
                participant_names: vec!["Ana Lima".into()],
                source_summary: "Key fact".into(),
                relationship: Relationship::MatchingTitle,
                summary: Some("Key fact".into()),
                date_ms: 1,
            }],
        });

        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
            note.model = Some(crate::workspace::open_note::summary::ModelState {
                configured: true,
                hosted: false,
                local: false,
            });
            note.brief = Some(upcoming);
            note.create_brief(cx);
        });
        assert!(note.read_with(cx, |note, _| note.brief_generating()));
        // Wait until the initial delta actually streams into the memo before taking the hold.
        for _ in 0..400 {
            cx.run_until_parked();
            if provider.delta.lock().unwrap().is_some()
                && !memo.read_with(cx, |editor, _| editor.is_pristine())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(provider.delta.lock().unwrap().is_some());
        assert!(!memo.read_with(cx, |editor, _| editor.is_pristine()));

        // Holding the note (as during deletion) must cancel the job, revert partial content, and block writes.
        let hold = cx.update(|_, cx| NoteHolds::hold(vec![session.clone()], cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| !note.brief_generating()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        note.read_with(cx, |note, cx| {
            assert!(!note.brief_generating(), "held note must cancel brief_job");
            assert!(
                !note.brief_available(cx),
                "brief must stay unavailable while held"
            );
        });
        assert!(
            memo.read_with(cx, |editor, _| editor.is_pristine()),
            "cancelled partial brief must restore an empty memo"
        );
        if let Some(tx) = provider.delta.lock().unwrap().take() {
            let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                r#", "bullets": ["One", "Two", "Three"]}"#.to_owned(),
            )));
            drop(tx);
        }
        note.update(cx, |note, cx| {
            note.show_brief("**Should not apply**\n\n- One\n- Two\n- Three", true, cx);
        });
        cx.run_until_parked();
        assert!(memo.read_with(cx, |editor, _| editor.is_pristine()));

        cx.update(|_, cx| hold.release(cx));
        block_on(memo.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        drop((memo, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn cancelling_a_brief_preserves_edits_saved_in_an_adopted_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        use crate::contracts::{EditorInit, LaneContext};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        cx.update(|cx| NoteView::install_pausing_brief_provider(&runtime, cx));

        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let make_memo = |snapshot, cx: &mut gpui::VisualTestContext| {
            let init = EditorInit {
                session_id: session.clone(),
                document: snapshot,
                return_focus: cx.update(|_, cx| cx.focus_handle()),
            };
            let runtime_clone = runtime.clone();
            let editor = cx.update(|window, cx| {
                cx.new(|cx| {
                    EditorPane::new(
                        LaneContext {
                            runtime: runtime_clone,
                        },
                        init,
                        window,
                        cx,
                    )
                })
            });
            for _ in 0..400 {
                cx.run_until_parked();
                if editor.read_with(cx, |editor, _| editor.document_body().is_some()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            editor
        };

        let memo = make_memo(open.note.clone().unwrap(), cx);
        note.update(cx, |note, cx| {
            note.show(open.clone(), cx);
            note.set_content(&session, memo.clone().into(), cx);
            note.start_test_brief(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if !memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!memo.read_with(cx, |editor, _| editor.is_pristine()));
        block_on(memo.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();

        // Reload the note with an edit saved from another window and adopt that editor.
        let mut reloaded_doc = open.note.unwrap();
        reloaded_doc.body = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Send the price sheet"}]}
        ]})
        .to_string()
        .into();
        let reloaded = make_memo(reloaded_doc, cx);
        note.update(cx, |note, cx| {
            note.adopt_brief_editor(&reloaded, cx);
            let flush = note.cancel_brief(std::slice::from_ref(&session), &[], cx);
            assert!(
                flush.is_none(),
                "cancelling must not overwrite newer saved edits"
            );
        });
        assert!(
            reloaded
                .read_with(cx, |editor, _| editor.document_body())
                .unwrap()
                .contains("Send the price sheet")
        );
        drop((memo, reloaded, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn brief_job_blocked_by_pause_or_close_does_not_write_or_clear_unrelated_locks(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use futures::executor::block_on;

        use crate::contracts::{EditorInit, LaneContext};
        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        struct GatedBriefProvider {
            senders: Mutex<Vec<futures::channel::mpsc::UnboundedSender<Result<ProviderEvent>>>>,
        }

        impl ProviderAdapter for GatedBriefProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                self.senders.lock().unwrap().push(tx);
                Box::pin(async move { Ok(rx.boxed()) })
            }
        }

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("brief-lock.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();

        let provider = Arc::new(GatedBriefProvider {
            senders: Mutex::new(Vec::new()),
        });
        let provider_handle = provider.clone();
        let approvals = crate::meeting::tools::Approvals::default();
        let ai_services = AiViewServices {
            ai: Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider_handle.clone();
                        Box::pin(async move { Ok(provider as Arc<dyn ProviderAdapter>) })
                    }),
                    crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: crate::meeting::context::resolver(runtime.clone()),
            approvals,
        };
        cx.update(|cx| cx.set_global(ai_services));

        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let init = EditorInit {
            session_id: session.clone(),
            document: open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let runtime_clone = runtime.clone();
        let memo = cx.update(|window, cx| {
            cx.new(|cx| {
                EditorPane::new(
                    LaneContext {
                        runtime: runtime_clone,
                    },
                    init,
                    window,
                    cx,
                )
            })
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // 1. Lock the memo with WindowClosing while a brief is streaming; finishing the stream
        // must NOT write into the memo or strip WindowClosing.
        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| note.brief.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        note.update(cx, |note, cx| {
            note.start_test_brief(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if !provider.senders.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(memo.read_with(cx, |e, _| {
            e.has_read_only_reason(EditorReadOnlyReason::BriefGenerating)
        }));

        memo.update(cx, |e, cx| {
            e.lock_read_only(EditorReadOnlyReason::WindowClosing, cx);
        });
        let tx = provider.senders.lock().unwrap().remove(0);
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#"{"opener": "Should not write while closing", "bullets": ["One", "Two", "Three"]}"#
                .to_owned(),
        )));
        drop(tx);
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| !note.brief_generating()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            memo.read_with(cx, |e, _| e.is_pristine() && !e.is_dirty()),
            "brief blocked by WindowClosing must not write into the memo"
        );
        memo.read_with(cx, |e, _| {
            assert!(e.is_read_only());
            assert!(
                e.has_read_only_reason(EditorReadOnlyReason::WindowClosing),
                "brief completion must preserve WindowClosing"
            );
            assert!(
                !e.has_read_only_reason(EditorReadOnlyReason::BriefGenerating),
                "brief completion must release BriefGenerating"
            );
        });

        // 2. Pausing writers via `flush_summaries(true)` aborts an active brief without writing
        // and preserves `WritersPaused` on the memo.
        memo.update(cx, |e, cx| {
            e.unlock_read_only(EditorReadOnlyReason::WindowClosing, cx);
        });
        note.update(cx, |note, cx| note.start_test_brief(cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if !provider.senders.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        memo.update(cx, |e, cx| {
            e.lock_read_only(EditorReadOnlyReason::WritersPaused, cx);
        });
        note.update(cx, |note, cx| {
            let _ = note.flush_summaries(true, cx);
        });
        assert!(note.read_with(cx, |note, cx| !note.brief_generating()
            && !note.brief_available(cx)));
        let tx = provider.senders.lock().unwrap().remove(0);
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#"{"opener": "Should not write while paused", "bullets": ["One", "Two", "Three"]}"#
                .to_owned(),
        )));
        drop(tx);
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(memo.read_with(cx, |e, _| e.is_pristine() && !e.is_dirty()));
        memo.read_with(cx, |e, _| {
            assert!(e.is_read_only());
            assert!(e.has_read_only_reason(EditorReadOnlyReason::WritersPaused));
            assert!(!e.has_read_only_reason(EditorReadOnlyReason::BriefGenerating));
        });

        drop((memo, note));
        block_on(runtime.shutdown()).unwrap();
    }

    struct MemoNote<'a> {
        _directory: tempfile::TempDir,
        runtime: RuntimeHandle,
        open: desktop_runtime::OpenSession,
        note: Entity<NoteView>,
        memo: Entity<EditorPane>,
        cx: &'a mut gpui::VisualTestContext,
    }

    fn memo_note<'a>(
        cx: &'a mut gpui::TestAppContext,
        provider: Arc<dyn crate::meeting::ai::ProviderAdapter>,
        database: &str,
    ) -> MemoNote<'a> {
        use futures::executor::block_on;

        use crate::contracts::{EditorInit, LaneContext};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join(database),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let approvals = crate::meeting::tools::Approvals::default();
        let ai_services = AiViewServices {
            ai: Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider.clone();
                        Box::pin(async move { Ok(provider) })
                    }),
                    crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: crate::meeting::context::resolver(runtime.clone()),
            approvals,
        };
        cx.update(|cx| cx.set_global(ai_services));

        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let init = EditorInit {
            session_id: open.summary.id.clone(),
            document: open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let lane = LaneContext {
            runtime: runtime.clone(),
        };
        let memo = cx.update(|window, cx| cx.new(|cx| EditorPane::new(lane, init, window, cx)));
        for _ in 0..400 {
            cx.run_until_parked();
            if memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        MemoNote {
            _directory: directory,
            runtime,
            open,
            note,
            memo,
            cx,
        }
    }

    #[gpui::test]
    fn streaming_brief_preview_preserves_memo_undo_history_across_abort_and_commit(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use futures::executor::block_on;

        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        struct ControlledBriefProvider {
            senders: Mutex<Vec<futures::channel::mpsc::UnboundedSender<Result<ProviderEvent>>>>,
        }

        impl ProviderAdapter for ControlledBriefProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                self.senders.lock().unwrap().push(tx);
                Box::pin(async move { Ok(rx.boxed()) })
            }
        }

        let provider = Arc::new(ControlledBriefProvider {
            senders: Mutex::new(Vec::new()),
        });
        let MemoNote {
            _directory,
            runtime,
            open,
            note,
            memo,
            cx,
        } = memo_note(cx, provider.clone(), "brief-undo-history.sqlite");
        let session = open.summary.id.clone();

        let flush_clean = |memo: &Entity<EditorPane>, cx: &mut gpui::VisualTestContext| {
            block_on(memo.update(cx, |editor, _| editor.flush()))
                .unwrap()
                .unwrap();
            for _ in 0..400 {
                cx.run_until_parked();
                if !memo.read_with(cx, |editor, _| editor.is_dirty()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // Write an earlier draft, clear it, and save so the memo is pristine while keeping the
        // earlier draft on its undo stack.
        let earlier_doc = json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Earlier memo draft"}]}]
        })
        .to_string();
        memo.update(cx, |editor, cx| editor.replace_content(&earlier_doc, cx));
        flush_clean(&memo, cx);
        memo.update(cx, |editor, cx| editor.replace_content(EMPTY_MEMO_DOC, cx));
        flush_clean(&memo, cx);
        assert!(memo.read_with(cx, |editor, _| editor.is_pristine() && !editor.is_dirty()));

        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| note.brief_loaded_for_test()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        note.update(cx, |note, cx| note.start_test_brief(cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if !provider.senders.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let tx = provider.senders.lock().unwrap().remove(0);
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#"{"opener": "Partial preview"#.to_owned(),
        )));
        for _ in 0..400 {
            cx.run_until_parked();
            if !memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            memo.read_with(cx, |editor, _| {
                !editor.is_pristine()
                    && editor
                        .document_body()
                        .unwrap_or_default()
                        .contains("Partial preview")
            }),
            "partial brief preview must be displayed before aborting"
        );

        // Aborting a streaming preview must restore the original model with its undo history.
        note.update(cx, |note, cx| note.abort_brief(cx));
        drop(tx);
        cx.run_until_parked();
        assert!(memo.read_with(cx, |editor, _| editor.is_pristine()));
        assert!(memo.update(cx, |editor, cx| editor.undo_for_test(cx)));
        assert!(
            memo.read_with(cx, |editor, _| editor
                .document_body()
                .unwrap_or_default()
                .contains("Earlier memo draft")),
            "aborting a streaming brief preview must preserve prior memo undo history"
        );

        // Clear and save again, then stream and commit a completed brief: Undo once removes the
        // new brief, and Undo a second time recovers the earlier cleared text.
        memo.update(cx, |editor, cx| editor.replace_content(EMPTY_MEMO_DOC, cx));
        flush_clean(&memo, cx);
        note.update(cx, |note, cx| note.create_brief(cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if !provider.senders.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let tx = provider.senders.lock().unwrap().remove(0);
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#"{"opener": "Confirm final"#.to_owned(),
        )));
        for _ in 0..400 {
            cx.run_until_parked();
            if !memo.read_with(cx, |editor, _| editor.is_pristine()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            memo.read_with(cx, |editor, _| {
                !editor.is_pristine()
                    && editor
                        .document_body()
                        .unwrap_or_default()
                        .contains("Confirm final")
            }),
            "streaming brief preview must be displayed before committing"
        );
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#" pricing", "bullets": ["Ana owns SKU list", "Legal review open", "Confirm budget"]}"#
                .to_owned(),
        )));
        drop(tx);
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| !note.brief_generating()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(memo.read_with(cx, |editor, _| {
            editor
                .document_body()
                .unwrap_or_default()
                .contains("Confirm final pricing")
        }));
        assert!(memo.update(cx, |editor, cx| editor.undo_for_test(cx)));
        assert!(
            memo.read_with(cx, |editor, _| editor.is_pristine()),
            "first undo should revert the committed brief back to the cleared memo"
        );
        assert!(memo.update(cx, |editor, cx| editor.undo_for_test(cx)));
        assert!(
            memo.read_with(cx, |editor, _| editor
                .document_body()
                .unwrap_or_default()
                .contains("Earlier memo draft")),
            "second undo should recover the cleared memo text from before the streaming brief"
        );

        flush_clean(&memo, cx);
        drop((memo, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_regeneration_lands_in_a_memo_reopened_before_it_loads(cx: &mut gpui::TestAppContext) {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures::channel::mpsc::UnboundedSender;
        use futures::executor::block_on;

        use crate::contracts::{EditorInit, LaneContext};
        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        type Held = Arc<Mutex<Option<UnboundedSender<Result<ProviderEvent>>>>>;
        struct HeldSecondProvider(AtomicUsize, Held);

        impl ProviderAdapter for HeldSecondProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                        r#"{"opener": "Confirm pricing", "bullets": ["Brief number 1", "Legal review open", "Confirm budget"]}"#.to_owned(),
                    )));
                } else {
                    let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
                        r#"{"opener": "Confirm final pricing"#.to_owned(),
                    )));
                    *self.1.lock().unwrap() = Some(tx);
                }
                Box::pin(async move { Ok(rx.boxed()) })
            }
        }

        let held: Held = Arc::default();
        let MemoNote {
            _directory,
            runtime,
            open,
            note,
            memo,
            cx,
        } = memo_note(
            cx,
            Arc::new(HeldSecondProvider(AtomicUsize::new(0), held.clone())),
            "brief-reopen.sqlite",
        );
        let session = open.summary.id.clone();
        let wait = |cx: &mut gpui::VisualTestContext,
                    what: &str,
                    done: &dyn Fn(&mut gpui::VisualTestContext) -> bool| {
            let executor = cx.executor();
            crate::test_support::wait_until(executor, what, || done(cx));
        };
        let body_of = |editor: &Entity<EditorPane>, cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.document_body().unwrap_or_default())
        };
        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
        });
        wait(cx, "the brief inputs to load", &|cx| {
            note.read_with(cx, |note, _| note.brief_loaded_for_test())
        });
        note.update(cx, |note, cx| note.start_test_brief(cx));
        wait(cx, "the first brief to save", &|cx| {
            note.read_with(cx, |note, _| {
                !note.brief_generating() && note.memo_holds_brief()
            })
        });
        note.update(cx, |note, _| {
            let mut brief = (**note.brief.as_ref().unwrap()).clone();
            let mut event = brief.fallback.clone();
            event.started_at = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
            brief.event = Some(event);
            brief.event_id = Some("ev-upcoming".into());
            note.brief = Some(Arc::new(brief));
        });

        note.update(cx, |note, cx| note.regenerate_brief(cx));
        wait(cx, "the regeneration preview", &|cx| {
            body_of(&memo, cx).contains("Confirm final pricing")
        });
        let saved = block_on(
            runtime
                .open_session(session.clone(), desktop_runtime::CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let reopened = cx.update(|window, cx| {
            let init = EditorInit {
                session_id: session.clone(),
                document: saved.note.unwrap(),
                return_focus: cx.focus_handle(),
            };
            let lane = LaneContext {
                runtime: runtime.clone(),
            };
            cx.new(|cx| EditorPane::new(lane, init, window, cx))
        });
        assert!(reopened.read_with(cx, |editor, _| editor.document_body().is_none()));
        note.update(cx, |note, cx| {
            note.set_content(&session, reopened.clone().into(), cx)
        });
        wait(cx, "the reopened memo to load", &|cx| {
            body_of(&reopened, cx).contains("Brief number 1")
        });

        let tx = held.lock().unwrap().take().unwrap();
        let _ = tx.unbounded_send(Ok(ProviderEvent::Text(
            r#"", "bullets": ["Brief number 2", "Legal review open", "Confirm budget"]}"#
                .to_owned(),
        )));
        drop(tx);
        wait(cx, "the regenerated brief to save", &|cx| {
            note.read_with(cx, |note, _| {
                !note.brief_generating() && note.details.memo.0.contains("Brief number 2")
            })
        });
        assert!(body_of(&reopened, cx).contains("Brief number 2"));
        drop((memo, reopened, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn regenerate_brief_is_hidden_while_another_devices_version_is_open(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures::executor::block_on;

        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};

        struct CountingProvider(AtomicUsize);

        impl ProviderAdapter for CountingProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                self.0.fetch_add(1, Ordering::SeqCst);
                let reply = r#"{"opener": "Confirm pricing", "bullets": ["Ana owns SKU list", "Legal review open", "Confirm budget"]}"#;
                Box::pin(async move {
                    Ok(
                        futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))])
                            .boxed(),
                    )
                })
            }
        }

        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let MemoNote {
            _directory,
            runtime,
            open,
            note,
            memo,
            cx,
        } = memo_note(cx, provider.clone(), "brief-kept-version.sqlite");
        let session = open.summary.id.clone();
        let wait = |cx: &mut gpui::VisualTestContext,
                    what: &str,
                    done: &dyn Fn(&mut gpui::VisualTestContext) -> bool| {
            let executor = cx.executor();
            crate::test_support::wait_until(executor, what, || done(cx));
        };
        let conflict_session = session.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                             VALUES ('title', 'sessions', ?, 'title', '\"Their title\"')"
                                .into(),
                            vec![json!(conflict_session)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
        });
        wait(
            cx,
            "the brief inputs and the other version to load",
            &|cx| {
                note.read_with(cx, |note, _| {
                    note.brief_loaded_for_test() && note.version_conflicts_len() == 1
                })
            },
        );
        note.update(cx, |note, cx| note.start_test_brief(cx));
        wait(cx, "the first brief", &|cx| {
            note.read_with(cx, |note, _| {
                !note.brief_generating() && note.memo_holds_brief()
            })
        });
        note.update(cx, |note, _| {
            let mut brief = (**note.brief.as_ref().unwrap()).clone();
            let mut event = brief.fallback.clone();
            event.started_at = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
            brief.event = Some(event);
            brief.event_id = Some("ev-upcoming".into());
            note.brief = Some(Arc::new(brief));
        });
        let regenerate_row = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| {
                note.menu_items(cx)
                    .into_iter()
                    .find(|item| item.action == super::super::MenuAction::RegenerateBrief)
                    .map(|item| item.disabled)
            })
        };
        assert_eq!(regenerate_row(cx), Some(false));

        note.update_in(cx, |note, window, cx| note.view_kept_version(window, cx));
        assert!(note.read_with(cx, |note, _| note.is_viewing_kept_version()));
        assert_eq!(regenerate_row(cx), None);
        note.update(cx, |note, cx| note.regenerate_brief(cx));
        cx.run_until_parked();
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);

        note.update(cx, |note, cx| note.close_kept_version(cx));
        assert_eq!(regenerate_row(cx), Some(false));
        drop((memo, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn regenerate_replaces_only_an_untouched_brief_and_a_scheduled_brief_hides_the_button(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures::executor::block_on;

        use crate::meeting::ai::{ProviderAdapter, ProviderEvent, Request};
        use crate::workspace::automation_runner::PreparingBrief;

        struct NumberedProvider(AtomicUsize);

        impl ProviderAdapter for NumberedProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<futures::stream::BoxStream<'static, Result<ProviderEvent>>>,
            > {
                let call = self.0.fetch_add(1, Ordering::SeqCst) + 1;
                let reply = format!(
                    r#"{{"opener": "Confirm pricing", "bullets": ["Brief number {call}", "Legal review open", "Confirm budget"]}}"#
                );
                Box::pin(async move {
                    Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply))]).boxed())
                })
            }
        }

        let provider = Arc::new(NumberedProvider(AtomicUsize::new(0)));
        let MemoNote {
            _directory,
            runtime,
            open,
            note,
            memo,
            cx,
        } = memo_note(cx, provider.clone(), "brief-regenerate.sqlite");
        let session = open.summary.id.clone();
        let wait = |cx: &mut gpui::VisualTestContext,
                    what: &str,
                    done: &dyn Fn(&mut gpui::VisualTestContext) -> bool| {
            let executor = cx.executor();
            crate::test_support::wait_until(executor, what, || done(cx));
        };
        note.update(cx, |note, cx| {
            note.show(open, cx);
            note.set_content(&session, memo.clone().into(), cx);
        });
        wait(cx, "the brief inputs to load", &|cx| {
            note.read_with(cx, |note, _| note.brief_loaded_for_test())
        });
        let regenerate_row = |cx: &mut gpui::VisualTestContext| {
            note.read_with(cx, |note, cx| {
                note.menu_items(cx)
                    .into_iter()
                    .find(|item| item.action == super::super::MenuAction::RegenerateBrief)
                    .map(|item| item.disabled)
            })
        };

        note.update(cx, |note, cx| note.start_test_brief(cx));
        wait(cx, "the first brief", &|cx| {
            note.read_with(cx, |note, _| {
                !note.brief_generating() && note.memo_holds_brief()
            })
        });
        assert!(memo.read_with(cx, |editor, _| {
            editor
                .document_body()
                .unwrap_or_default()
                .contains("Brief number 1")
        }));
        assert_eq!(regenerate_row(cx), None);
        let link_upcoming_event = |cx: &mut gpui::VisualTestContext| {
            note.update(cx, |note, _| {
                let mut brief = (**note.brief.as_ref().unwrap()).clone();
                let mut event = brief.fallback.clone();
                event.started_at = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
                brief.event = Some(event);
                brief.event_id = Some("ev-upcoming".into());
                note.brief = Some(Arc::new(brief));
            })
        };
        link_upcoming_event(cx);
        assert_eq!(regenerate_row(cx), Some(false));

        note.update(cx, |note, cx| note.regenerate_brief(cx));
        wait(cx, "the regenerated brief", &|cx| {
            note.read_with(cx, |note, _| {
                !note.brief_generating() && note.memo_holds_brief()
            }) && note.read_with(cx, |note, _| note.details.memo.0.contains("Brief number 2"))
        });
        assert!(!memo.read_with(cx, |editor, _| {
            editor
                .document_body()
                .unwrap_or_default()
                .contains("Brief number 1")
        }));
        let marked = note.read_with(cx, |note, _| {
            (note.details.memo.clone(), note.details.memo_brief.clone())
        });

        let edited = json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "My own agenda"}]}]
        })
        .to_string();
        memo.update(cx, |editor, cx| editor.replace_content(&edited, cx));
        block_on(memo.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        wait(cx, "the edit to save", &|cx| {
            note.read_with(cx, |note, _| !note.memo_holds_brief())
                && memo.read_with(cx, |editor, _| {
                    !editor.is_dirty() && editor.base_body().contains("My own agenda")
                })
        });
        link_upcoming_event(cx);
        assert_eq!(regenerate_row(cx), None);

        note.update(cx, |note, _| {
            (note.details.memo, note.details.memo_brief) = marked.clone();
        });
        assert_eq!(regenerate_row(cx), Some(true));
        note.update(cx, |note, cx| note.regenerate_brief(cx));
        cx.run_until_parked();
        assert_eq!(provider.0.load(Ordering::SeqCst), 2);
        assert!(memo.read_with(cx, |editor, _| {
            editor
                .document_body()
                .unwrap_or_default()
                .contains("My own agenda")
        }));

        note.update(cx, |note, cx| assert!(note.brief_available(cx)));
        let notified = std::rc::Rc::new(std::cell::Cell::new(0));
        let _observer = cx.update(|_, cx| {
            let notified = notified.clone();
            cx.observe(&note, move |_, _| notified.set(notified.get() + 1))
        });
        cx.update(|_, cx| PreparingBrief::set(Some("ev-upcoming".into()), cx));
        cx.run_until_parked();
        assert!(notified.get() > 0);
        note.update(cx, |note, cx| {
            assert!(note.brief_preparing(cx));
            assert!(!note.brief_available(cx));
            PreparingBrief::set(None, cx);
            assert!(note.brief_available(cx));
        });

        drop((memo, note));
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn user_prompt_includes_crm_context_even_without_past_notes_and_detects_empty_memos() {
        assert!(is_empty_memo_body("", "prosemirror_json"));
        assert!(is_empty_memo_body(EMPTY_MEMO_DOC, "prosemirror_json"));
        assert!(is_empty_memo_body(
            r#"{"type":"doc","content":[]}"#,
            "prosemirror_json"
        ));
        assert!(is_empty_memo_body(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"   "}]}]}"#,
            "prosemirror_json"
        ));
        assert!(!is_empty_memo_body(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Existing note"}]}]}"#,
            "prosemirror_json"
        ));
        // Attachment-only TipTap memos and non-blank Markdown memos (including JSON scalars)
        // must never be classified as empty.
        assert!(!is_empty_memo_body(
            r#"{"type":"doc","content":[{"type":"attachment","attrs":{"attachmentId":"att-1","fileName":"deck.pdf"}}]}"#,
            "prosemirror_json"
        ));
        assert!(!is_empty_memo_body(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"attachment","attrs":{"attachmentId":"att-1"}}]}]}"#,
            "prosemirror_json"
        ));
        assert!(!is_empty_memo_body("123", "markdown"));
        assert!(!is_empty_memo_body("123", "prosemirror_json"));
        assert!(!is_empty_memo_body("true", "markdown"));
        assert!(!is_empty_memo_body("{}", "prosemirror_json"));

        let event = BriefEvent {
            title: "Enterprise Discovery".into(),
            participants: vec![EventParticipant {
                name: "Ada Lovelace".into(),
                email: "ada@acme.com".into(),
                is_current_user: false,
            }],
            ..BriefEvent::default()
        };
        let crm = [CrmAttendeeContext {
            provider_name: "HubSpot".into(),
            contact_name: "Ada Lovelace".into(),
            email: "ada@acme.com".into(),
            company_name: "Acme".into(),
            job_title: "CTO".into(),
            deals: vec![CrmDealSummary {
                name: "Acme Q1 Pilot".into(),
                stage: "Security Review".into(),
                amount: "$24,000".into(),
            }],
            notes: vec![CrmNoteSummary {
                title: "Intro call".into(),
                body: "Requested SOC2 report before legal sign-off".into(),
                created_at: "2026-11-20T09:00:00Z".into(),
            }],
        }];
        let prompt = user_prompt(&event, &[], &crm);
        assert!(prompt.contains("Write a new brief from these CRM records only."));
        assert!(!prompt.contains("# Recent meetings"));
        assert!(prompt.contains("# CRM context"));
        assert!(prompt.contains("## Ada Lovelace (ada@acme.com) — HubSpot"));
        assert!(prompt.contains("Role: CTO · Acme"));
        assert!(prompt.contains("- Deal: Acme Q1 Pilot · Security Review · $24,000"));
        assert!(prompt.contains(
            "- Note (2026-11-20): Intro call: Requested SOC2 report before legal sign-off"
        ));
    }

    #[tokio::test]
    async fn fetch_crm_context_stops_at_overall_deadline_and_keeps_collected_records() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nango/connections"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "connections": [
                    {"integration_id": "hubspot", "connection_id": "hs-1", "status": "connected"},
                    {"integration_id": "salesforce", "connection_id": "sf-1", "status": "connected"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/crm/contact-context"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(json!({
                        "contact": {"id": "1", "name": "Ada Lovelace", "email": "ada@acme.com"},
                        "deals": [],
                        "notes": []
                    })),
            )
            .mount(&server)
            .await;

        let client = crate::workspace::automation_runner::AutomationClient::new(
            &server.uri(),
            "token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let event = BriefEvent {
            participants: vec![
                EventParticipant {
                    name: "Ada".into(),
                    email: "ada@acme.com".into(),
                    is_current_user: false,
                },
                EventParticipant {
                    name: "Bob".into(),
                    email: "bob@acme.com".into(),
                    is_current_user: false,
                },
            ],
            ..BriefEvent::default()
        };
        let started = std::time::Instant::now();
        let result = fetch_crm_context_with_timeout(
            Some(&client),
            &event,
            &CrmSourceFilter::AllConnected,
            &CancellationToken::new(),
            Duration::from_millis(350),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_millis(750),
            "overall CRM enrichment deadline should bound sequential lookups"
        );
        assert_eq!(result.contexts.len(), 1);
        assert!(result.transient_error);
    }
}
