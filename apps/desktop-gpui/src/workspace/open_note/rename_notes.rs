//! Settings → Meetings "Rename notes with AI": renames a chosen set of existing notes one at a
//! time through the AI queue, from each note's summary, else its memo, else a transcript
//! excerpt. Deleted and locked notes, notes being recorded, notes without content and notes
//! titled after their calendar event are never touched; any failure skips that note.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use desktop_runtime::{CancellationToken, RenameSession, Result, RuntimeHandle, SessionId};
use gpui::{App, AppContext, Context, Entity, Global};
use serde_json::{Value, json};

use crate::meeting::{
    ai::AiServices, ai_view::AiViewServices, context::markdown, model::failure,
    store::TranscriptStore,
};

/// How many recent notes a days scope reads at most.
const MAX_CANDIDATES: u32 = 5_000;
const TRANSCRIPT_CHARS: usize = 6_000;
const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    /// The N most recent notes.
    Last(usize),
    /// Notes that happened in the last N days.
    Days(i64),
}

impl Scope {
    pub const OPTIONS: [(Scope, &'static str, &'static str); 7] = [
        (Scope::Last(10), "last:10", "Last 10 notes"),
        (Scope::Last(25), "last:25", "Last 25 notes"),
        (Scope::Last(50), "last:50", "Last 50 notes"),
        (Scope::Last(100), "last:100", "Last 100 notes"),
        (Scope::Days(7), "days:7", "Notes from the last 7 days"),
        (Scope::Days(30), "days:30", "Notes from the last 30 days"),
        (Scope::Days(90), "days:90", "Notes from the last 90 days"),
    ];

    pub fn value(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(scope, _, _)| *scope == self)
            .map_or("last:25", |(_, value, _)| *value)
    }

    fn parse(value: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, option, _)| *option == value)
            .map(|(scope, _, _)| *scope)
    }
}

/// A note as the selection sees it, newest first.
#[derive(Clone, Debug)]
struct Candidate {
    id: String,
    title: String,
    /// When the note happened (its event's start, else its creation), in ms since the epoch.
    starts_ms: i64,
    locked: bool,
    /// Titles of the calendar event the note came from (saved copy and live event).
    event_titles: Vec<String>,
}

fn has_calendar_title(candidate: &Candidate) -> bool {
    let title = candidate.title.trim();
    !title.is_empty()
        && candidate
            .event_titles
            .iter()
            .any(|event| event.trim().eq_ignore_ascii_case(title))
}

fn may_rename(candidate: &Candidate, only_untitled: bool) -> bool {
    if only_untitled {
        super::auto_title::is_placeholder(&candidate.title)
    } else {
        !has_calendar_title(candidate)
    }
}

fn select(
    candidates: &[Candidate],
    scope: Scope,
    only_untitled: bool,
    now_ms: i64,
) -> Vec<Candidate> {
    let in_scope: Box<dyn Iterator<Item = &Candidate>> = match scope {
        Scope::Last(count) => Box::new(candidates.iter().take(count)),
        Scope::Days(days) => {
            let since = now_ms.saturating_sub(days.saturating_mul(DAY_MS));
            Box::new(
                candidates
                    .iter()
                    .filter(move |note| note.starts_ms >= since),
            )
        }
    };
    in_scope
        .filter(|note| !note.locked && may_rename(note, only_untitled))
        .cloned()
        .collect()
}

/// The text a title is written from: the first summary with content, else the memo, else
/// the transcript.
fn source_text(summaries: &[String], memo: &str, transcript: &str) -> Option<String> {
    let usable = |text: &str| text.chars().any(char::is_alphanumeric);
    summaries
        .iter()
        .map(|summary| summary.trim())
        .find(|summary| usable(summary))
        .or_else(|| Some(memo.trim()).filter(|memo| usable(memo)))
        .or_else(|| Some(transcript.trim()).filter(|text| usable(text)))
        .map(str::to_owned)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Status {
    #[default]
    Idle,
    Loading,
    Running {
        current: usize,
        total: usize,
    },
    Done {
        renamed: usize,
        skipped: usize,
        cancelled: bool,
    },
    Failed(String),
}

impl Status {
    pub fn running(&self) -> bool {
        matches!(self, Self::Loading | Self::Running { .. })
    }

    /// The line shown under the Rename button.
    pub fn line(&self, cx: &App) -> Option<String> {
        use crate::i18n::{t, tf};
        match self {
            Self::Idle => None,
            Self::Loading => Some(t("Finding notes…", cx).into()),
            Self::Running { current, total } => Some(tf(
                "Renaming {current} of {total}…",
                &[
                    ("current", &current.to_string()),
                    ("total", &total.to_string()),
                ],
                cx,
            )),
            Self::Done {
                renamed: 0,
                skipped: 0,
                cancelled: false,
            } => Some(t("No notes to rename.", cx).into()),
            Self::Done {
                renamed,
                skipped,
                cancelled,
            } => Some(tf(
                if *cancelled {
                    "Cancelled. Renamed {renamed}, skipped {skipped}"
                } else {
                    "Renamed {renamed}, skipped {skipped}"
                },
                &[
                    ("renamed", &renamed.to_string()),
                    ("skipped", &skipped.to_string()),
                ],
                cx,
            )),
            Self::Failed(error) => Some(error.clone()),
        }
    }
}

/// The job and its choices; one per app so it outlives the settings page.
pub struct RenameNotes {
    pub scope: Scope,
    pub only_untitled: bool,
    pub status: Status,
    /// The latest per-note failure, shown when the job ends.
    pub last_error: Option<String>,
    cancellation: CancellationToken,
}

struct RenameNotesGlobal(Entity<RenameNotes>);
impl Global for RenameNotesGlobal {}

pub fn model(cx: &mut App) -> Entity<RenameNotes> {
    if let Some(global) = cx.try_global::<RenameNotesGlobal>() {
        return global.0.clone();
    }
    let entity = cx.new(|_| RenameNotes {
        scope: Scope::Last(25),
        only_untitled: true,
        status: Status::Idle,
        last_error: None,
        cancellation: CancellationToken::new(),
    });
    cx.set_global(RenameNotesGlobal(entity.clone()));
    entity
}

enum Step {
    Renamed,
    Skipped,
}

impl RenameNotes {
    pub fn set_scope(&mut self, value: &str, cx: &mut Context<Self>) {
        if let Some(scope) = Scope::parse(value).filter(|_| !self.status.running()) {
            self.scope = scope;
            cx.notify();
        }
    }

    pub fn set_only_untitled(&mut self, only_untitled: bool, cx: &mut Context<Self>) {
        if !self.status.running() {
            self.only_untitled = only_untitled;
            cx.notify();
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.cancellation.cancel();
        cx.notify();
    }

    pub fn start(&mut self, runtime: RuntimeHandle, cx: &mut Context<Self>) {
        if self.status.running() {
            return;
        }
        self.last_error = None;
        let no_model = crate::i18n::t("Set up a language model to rename notes.", cx);
        let Some(ai) = cx.try_global::<AiViewServices>().map(|ai| ai.ai.clone()) else {
            self.status = Status::Failed(no_model.into());
            cx.notify();
            return;
        };
        let pro = crate::product::account::is_pro(cx);
        let capture = cx
            .try_global::<crate::meeting::MeetingServices>()
            .map(|services| services.capture.clone());
        let cancellation = CancellationToken::new();
        self.cancellation = cancellation.clone();
        self.status = Status::Loading;
        let (scope, only_untitled) = (self.scope, self.only_untitled);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let finish = |status: Status, cx: &mut gpui::AsyncApp| {
                let _ = this.update(cx, |this, cx| {
                    this.status = status;
                    cx.notify();
                });
            };
            // The same gate as automatic summaries: the hosted model needs Pro.
            let usable = match super::summary::load_model(&runtime) {
                Ok(reply) => reply
                    .receive()
                    .await
                    .is_ok_and(|model| model.configured && (!model.hosted || pro)),
                Err(_) => false,
            };
            if !usable {
                return finish(Status::Failed(no_model.into()), cx);
            }
            let targets = match candidates(&runtime).await {
                Ok(candidates) => select(&candidates, scope, only_untitled, now_ms()),
                Err(error) => {
                    tracing::warn!(%error, "rename notes: listing notes failed");
                    return finish(Status::Failed(error.to_string()), cx);
                }
            };
            let total = targets.len();
            let (mut renamed, mut skipped) = (0, 0);
            for (index, note) in targets.into_iter().enumerate() {
                if cancellation.is_cancelled() {
                    break;
                }
                let alive = this
                    .update(cx, |this, cx| {
                        this.status = Status::Running {
                            current: index + 1,
                            total,
                        };
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    return;
                }
                let session = SessionId::from(note.id.clone());
                if capture
                    .as_ref()
                    .is_some_and(|capture| capture.is_active(&session))
                {
                    skipped += 1;
                    continue;
                }
                match rename(&runtime, &ai, session, only_untitled, cancellation.clone()).await {
                    Ok(Step::Renamed) => renamed += 1,
                    Ok(Step::Skipped) => skipped += 1,
                    Err(error) => {
                        skipped += 1;
                        if !cancellation.is_cancelled() {
                            tracing::warn!(%error, "rename notes: note skipped");
                            let message = error.to_string();
                            let _ = this.update(cx, |this, _| this.last_error = Some(message));
                        }
                    }
                }
            }
            finish(
                Status::Done {
                    renamed,
                    skipped,
                    cancelled: cancellation.is_cancelled(),
                },
                cx,
            );
        })
        .detach();
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_owned()
}

/// Every live note, newest first, as the library orders them.
async fn candidates(runtime: &RuntimeHandle) -> Result<Vec<Candidate>> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            let rows = services
                .executor
                .execute(
                    "WITH base AS (
                        SELECT id, title, created_at, locked, event_id,
                            CASE WHEN json_valid(event_json) THEN event_json END AS saved
                        FROM sessions WHERE deleted_at IS NULL
                    )
                    SELECT id, title, locked,
                        COALESCE(json_extract(saved, '$.title'), '') AS saved_event_title,
                        COALESCE((SELECT e.title FROM events e
                            WHERE e.id = base.event_id AND base.event_id <> '' AND e.deleted_at IS NULL), '')
                            AS live_event_title,
                        CAST(ROUND((julianday(COALESCE(NULLIF(json_extract(saved, '$.started_at'), ''), created_at))
                            - 2440587.5) * 86400000) AS INTEGER) AS starts_ms
                    FROM base
                    ORDER BY starts_ms DESC, created_at DESC, id DESC
                    LIMIT ?"
                        .into(),
                    vec![json!(MAX_CANDIDATES)],
                )
                .await
                .map_err(failure)?;
            Ok(rows
                .iter()
                .map(|row| Candidate {
                    id: text(row, "id"),
                    title: text(row, "title"),
                    starts_ms: row["starts_ms"].as_i64().unwrap_or_default(),
                    locked: row["locked"].as_i64().unwrap_or_default() != 0,
                    event_titles: ["saved_event_title", "live_event_title"]
                        .into_iter()
                        .map(|key| text(row, key))
                        .filter(|title| !title.trim().is_empty())
                        .collect(),
                })
                .collect())
        })?
        .receive()
        .await
}

/// The note's summaries (in order) and memo as Markdown, or `None` when it is deleted or locked.
async fn documents(
    runtime: &RuntimeHandle,
    session: SessionId,
) -> Result<Option<(Vec<String>, String)>> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            let live = services
                .executor
                .execute(
                    "SELECT id FROM sessions WHERE id = ? AND deleted_at IS NULL AND locked = 0"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(failure)?;
            if live.is_empty() {
                return Ok(None);
            }
            let rows = services
                .executor
                .execute(
                    "SELECT kind, body, body_format FROM session_documents
                    WHERE session_id = ? AND deleted_at IS NULL AND kind IN ('summary', 'note')
                    ORDER BY sort_order, created_at, id LIMIT 101"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(failure)?;
            let (mut summaries, mut memo) = (Vec::new(), String::new());
            for row in rows {
                let body =
                    markdown(&text(&row, "body"), &text(&row, "body_format")).unwrap_or_default();
                match row["kind"].as_str() {
                    Some("summary") => summaries.push(body),
                    _ if memo.trim().is_empty() => memo = body,
                    _ => {}
                }
            }
            Ok(Some((summaries, memo)))
        })?
        .receive()
        .await
}

async fn transcript(runtime: &RuntimeHandle, session: SessionId) -> Result<String> {
    let transcript = TranscriptStore(runtime.clone())
        .load(session, CancellationToken::new())?
        .receive()
        .await?;
    let mut text = String::new();
    for segment in &transcript.segments {
        if text.chars().count() >= TRANSCRIPT_CHARS {
            break;
        }
        let words = segment.text.trim();
        if !words.is_empty() {
            text.push_str(words);
            text.push('\n');
        }
    }
    Ok(text.chars().take(TRANSCRIPT_CHARS).collect())
}

async fn rename(
    runtime: &RuntimeHandle,
    ai: &Arc<AiServices>,
    session: SessionId,
    only_untitled: bool,
    cancellation: CancellationToken,
) -> Result<Step> {
    let Some((summaries, memo)) = documents(runtime, session.clone()).await? else {
        return Ok(Step::Skipped);
    };
    let transcript = if summaries
        .iter()
        .chain([&memo])
        .all(|text| text.trim().is_empty())
    {
        transcript(runtime, session.clone())
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    let Some(source) = source_text(&summaries, &memo, &transcript) else {
        return Ok(Step::Skipped);
    };
    let (queued_ai, id) = (ai.clone(), session.clone());
    let reply = ai
        .enqueue(Box::pin(async move {
            super::auto_title::title_for(&queued_ai, id, &source, cancellation).await
        }))?
        .await
        .map_err(failure)??;
    let Some(title) = reply else {
        return Ok(Step::Skipped);
    };
    // Reread so a rename since the list was read is respected; the rename below only applies
    // while that title and revision are still current.
    let stored = super::auto_title::stored(runtime, &session).await?;
    if (only_untitled && !super::auto_title::is_placeholder(&stored.title))
        || stored.title.trim() == title
    {
        return Ok(Step::Skipped);
    }
    runtime
        .rename_session(RenameSession {
            base: stored,
            title: title.into(),
        })?
        .receive()
        .await?;
    Ok(Step::Renamed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn note(id: &str, title: &str, days_ago: i64) -> Candidate {
        Candidate {
            id: id.into(),
            title: title.into(),
            starts_ms: NOW - days_ago * DAY_MS,
            locked: false,
            event_titles: Vec::new(),
        }
    }

    fn ids(notes: &[Candidate]) -> Vec<&str> {
        notes.iter().map(|note| note.id.as_str()).collect()
    }

    #[test]
    fn selection_respects_scope_and_never_touches_locked_or_calendar_titles() {
        let mut locked = note("locked", "", 0);
        locked.locked = true;
        let mut calendar = note("calendar", "Quarterly roadmap review", 1);
        calendar.event_titles = vec!["quarterly roadmap review".into()];
        let notes = [
            locked,
            calendar,
            note("typed", "Weekly sync", 2),
            note("untitled", "Untitled note", 3),
            note("fallback", "Zoom · 2026-11-02 · 10:00", 20),
            note("old", "", 40),
        ];
        assert_eq!(
            ids(&select(&notes, Scope::Last(5), true, NOW)),
            ["untitled", "fallback"]
        );
        assert_eq!(
            ids(&select(&notes, Scope::Last(4), false, NOW)),
            ["typed", "untitled"]
        );
        assert_eq!(
            ids(&select(&notes, Scope::Days(30), true, NOW)),
            ["untitled", "fallback"]
        );
    }

    #[test]
    fn source_prefers_summary_then_memo_then_transcript() {
        let summaries = vec!["  ".to_owned(), "Budget review".to_owned()];
        assert_eq!(
            source_text(&summaries, "memo", "transcript").as_deref(),
            Some("Budget review")
        );
        assert_eq!(
            source_text(&[], " Memo ", "transcript").as_deref(),
            Some("Memo")
        );
        assert_eq!(
            source_text(&[], "\n", "We talked").as_deref(),
            Some("We talked")
        );
        assert_eq!(source_text(&[], " ", "--"), None);
    }
}
