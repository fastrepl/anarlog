use std::sync::{Arc, Mutex};

use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::oneshot;

pub use super::tool_search::WebAccess;
use super::{
    ai::{MeetingTool, ReviewOpener, ToolContext, ToolExecutor},
    model::{MAX_TEXT, failure},
};
use crate::workspace::proposals::{self, NewProposal};

#[derive(Clone, Debug, PartialEq)]
pub enum EditTarget {
    Memo,
    Summary(Arc<str>),
    Changes,
}

#[derive(Clone, Debug)]
pub struct PendingEdit {
    pub id: Arc<str>,
    pub session_id: Arc<str>,
    pub target: EditTarget,
    pub current: Arc<str>,
    pub proposed: Arc<str>,
    pub source: Arc<str>,
    pub direct: bool,
    pub base_updated_at: Arc<str>,
    pub base_body: Arc<str>,
}

impl PendingEdit {
    pub fn summary_proposal(&self) -> Option<proposals::NewProposal> {
        let EditTarget::Summary(target) = &self.target else {
            return None;
        };
        Some(proposals::NewProposal {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            kind: proposals::SUMMARY,
            target_id: target.clone(),
            current: self.current.to_string(),
            proposed: self.proposed.to_string(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Declined,
    Approved,
    Applied,
    Dismissed,
    Failed,
    Unopened,
}

#[derive(Clone)]
pub struct Proposal {
    pub id: Arc<str>,
    pub before: Arc<str>,
    pub after: Arc<str>,
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Pending,
    Claimed,
    Cancelled,
}

enum Step {
    Claim,
    Release,
    Cancel,
    Drop,
    Resolve(bool),
    Settle(Decision),
}

struct Waiting {
    edit: PendingEdit,
    reply: oneshot::Sender<Decision>,
    stage: Stage,
}

#[derive(Clone, Default)]
pub struct Approvals(Arc<Mutex<Vec<Waiting>>>);

impl Approvals {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Vec<Waiting>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn get(&self, id: &str) -> Option<PendingEdit> {
        self.waiting()
            .iter()
            .find(|waiting| waiting.edit.id.as_ref() == id && waiting.stage == Stage::Pending)
            .map(|waiting| waiting.edit.clone())
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn is_claimed(&self, id: &str) -> bool {
        self.waiting()
            .iter()
            .any(|waiting| waiting.edit.id.as_ref() == id && waiting.stage != Stage::Pending)
    }

    fn step(&self, id: &str, step: Step) -> Option<Option<PendingEdit>> {
        let next = |stage| match (stage, &step) {
            (Stage::Pending, Step::Claim) => Some(Some(Stage::Claimed)),
            (Stage::Claimed, Step::Release) => Some(Some(Stage::Pending)),
            (Stage::Claimed | Stage::Cancelled, Step::Cancel) => Some(Some(Stage::Cancelled)),
            (Stage::Cancelled, Step::Release)
            | (Stage::Pending, Step::Resolve(_))
            | (Stage::Claimed | Stage::Cancelled, Step::Settle(_)) => Some(None),
            _ => None,
        };
        let mut waiting = self.waiting();
        let found = waiting
            .iter()
            .position(|entry| entry.edit.id.as_ref() == id && next(entry.stage).is_some());
        let Some(index) = found else {
            if matches!(step, Step::Cancel | Step::Drop) {
                waiting.retain(|entry| entry.edit.id.as_ref() != id);
            }
            return None;
        };
        let Some(Some(stage)) = next(waiting[index].stage) else {
            let reply = waiting.remove(index).reply;
            let _ = match step {
                Step::Resolve(true) => reply.send(Decision::Approved),
                Step::Resolve(false) => reply.send(Decision::Declined),
                Step::Settle(decision) => reply.send(decision),
                _ => Ok(()),
            };
            return Some(None);
        };
        waiting[index].stage = stage;
        if matches!(step, Step::Release) {
            waiting[index].edit.direct = false;
        }
        Some(Some(waiting[index].edit.clone()))
    }

    pub fn resolve(&self, id: &str, approved: bool) -> bool {
        self.step(id, Step::Resolve(approved)).is_some()
    }

    pub fn claim(&self, id: &str) -> Option<PendingEdit> {
        self.step(id, Step::Claim).flatten()
    }

    pub fn settle(&self, id: &str, decision: Decision) -> bool {
        self.step(id, Step::Settle(decision)).is_some()
    }

    pub fn release(&self, id: &str) -> bool {
        self.step(id, Step::Release).flatten().is_some()
    }

    pub fn pending(&self) -> Option<Proposal> {
        self.waiting()
            .iter()
            .find(|waiting| waiting.stage == Stage::Pending)
            .map(|waiting| Proposal {
                id: waiting.edit.id.clone(),
                before: waiting.edit.current.clone(),
                after: waiting.edit.proposed.clone(),
            })
    }

    pub fn decide(&self, id: &str, approved: bool) {
        self.resolve(id, approved);
    }

    async fn wait(
        &self,
        edit: PendingEdit,
        review: Option<&ReviewOpener>,
        cancel: &CancellationToken,
    ) -> Result<Decision> {
        let id = edit.id.clone();
        let stored = edit.target != EditTarget::Changes;
        let direct = edit.direct;
        let (reply, mut receive) = oneshot::channel();
        self.waiting().push(Waiting {
            edit,
            reply,
            stage: Stage::Pending,
        });
        let opened = review.is_some_and(|review| review(id.clone()));
        if !opened && (direct || !stored) {
            self.step(&id, Step::Drop);
            return Ok(if direct {
                Decision::Unopened
            } else {
                Decision::Declined
            });
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                if self.step(&id, Step::Cancel).is_none() {
                    return match receive.try_recv() {
                        Ok(Decision::Applied) => Ok(Decision::Applied),
                        _ => Err(ServiceError::Cancelled),
                    };
                }
                receive.await.map_err(|_| ServiceError::Cancelled)
            }
            approved = &mut receive => approved.map_err(|_| ServiceError::Closed),
        }
    }
}

pub fn executor(
    runtime: RuntimeHandle,
    approvals: Approvals,
    web: Option<WebAccess>,
) -> ToolExecutor {
    Arc::new(move |tool, context, cancellation| {
        let runtime = runtime.clone();
        let approvals = approvals.clone();
        let web = web.clone();
        Box::pin(async move {
            let services = Services {
                runtime: &runtime,
                approvals: &approvals,
                web: web.as_ref(),
            };
            execute(services, tool, context, cancellation).await
        })
    })
}

struct Services<'a> {
    runtime: &'a RuntimeHandle,
    approvals: &'a Approvals,
    web: Option<&'a WebAccess>,
}

pub(crate) const PRO_REQUIRED: &str = "This requires Anarlog Pro. Explain that an upgrade is required; do not claim the action succeeded.";

async fn execute(
    services: Services<'_>,
    tool: MeetingTool,
    context: ToolContext,
    cancellation: CancellationToken,
) -> Result<Value> {
    let Services {
        runtime,
        approvals,
        web,
    } = services;
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let pro_only = matches!(
        tool,
        MeetingTool::GetRecurringMeetingHistory(_)
            | MeetingTool::ReadFolderMaterial { .. }
            | MeetingTool::FindRelatedMeetings { .. }
            | MeetingTool::WebSearch { .. }
    );
    if pro_only && !context.pro {
        return Err(failure(PRO_REQUIRED));
    }
    match tool {
        MeetingTool::EditMemo {
            session_id,
            content,
        } => {
            let Some(session) = session_id.or_else(|| context.session.clone()) else {
                return Ok(
                    json!({"status": "error", "message": "No active session selected. Provide sessionId explicitly when calling edit_memo."}),
                );
            };
            let Some(meeting) = load_meeting(runtime, &session, &cancellation).await? else {
                return Ok(json!({"status": "error", "message": "Session not found."}));
            };
            let (target, current) = meeting
                .note
                .map(|note| (note.id, note.markdown))
                .unwrap_or_else(|| (session.clone(), String::new()));
            review(
                runtime,
                approvals,
                &context,
                NewProposal {
                    id: proposal_id(&context),
                    session_id: session.into(),
                    kind: proposals::MEMO,
                    target_id: target.into(),
                    current,
                    proposed: content,
                },
                EditTarget::Memo,
                None,
                &cancellation,
            )
            .await
        }
        MeetingTool::EditSummary {
            session_id,
            enhanced_note_id,
            content,
        } => {
            let Some(session) = session_id.or_else(|| context.session.clone()) else {
                return Ok(
                    json!({"status": "error", "message": "No active session selected. Provide sessionId explicitly when calling edit_summary."}),
                );
            };
            let notes = load_meeting(runtime, &session, &cancellation)
                .await?
                .map(|meeting| meeting.summaries)
                .unwrap_or_default();
            if notes.is_empty() {
                return Ok(
                    json!({"status": "error", "message": "No summaries found for this session"}),
                );
            }
            let candidates = notes
                .iter()
                .map(|note| {
                    let mut candidate = json!({
                        "enhancedNoteId": note.id,
                        "title": Some(note.title.trim()).filter(|title| !title.is_empty()).unwrap_or("Summary"),
                        "position": note.sort_order,
                    });
                    if !note.template_id.is_empty() {
                        candidate["templateId"] = json!(note.template_id);
                    }
                    candidate
                })
                .collect::<Vec<_>>();
            let known = |id: &String| notes.iter().any(|note| &note.id == id);
            if enhanced_note_id.as_ref().is_some_and(|id| !known(id)) {
                return Ok(
                    json!({"status": "error", "message": "That summary does not belong to the target session.", "candidates": candidates}),
                );
            }
            let active = context
                .summary
                .clone()
                .filter(|_| context.session.as_deref() == Some(session.as_str()));
            let chosen = enhanced_note_id
                .filter(known)
                .or_else(|| active.filter(known))
                .or_else(|| {
                    notes
                        .iter()
                        .find(|note| note.template_id.is_empty())
                        .map(|note| note.id.clone())
                })
                .or_else(|| (notes.len() == 1).then(|| notes[0].id.clone()));
            let Some(chosen) = chosen else {
                return Ok(
                    json!({"status": "error", "message": "Multiple summaries exist for this session. Specify enhancedNoteId explicitly.", "candidates": candidates}),
                );
            };
            let (current, base) = notes
                .iter()
                .find(|note| note.id == chosen)
                .map(|note| (note.markdown.clone(), note.updated_at.clone()))
                .unwrap_or_default();
            let prompt = context.edit_base.as_ref().filter(|prompt| {
                !base.is_empty()
                    && *prompt.id.0 == *chosen
                    && *prompt.session_id.0 == *session
                    && *prompt.updated_at == *base
            });
            let direct = match prompt {
                Some(prompt)
                    if context.edit_request.as_deref() == Some(chosen.as_str())
                        && context.session.as_deref() == Some(session.as_str())
                        && matches!(
                            super::correction::shared(runtime, &session).await,
                            Ok(false)
                        ) =>
                {
                    Some((prompt.updated_at.clone(), prompt.body.clone()))
                }
                _ => None,
            };
            review(
                runtime,
                approvals,
                &context,
                NewProposal {
                    id: proposal_id(&context),
                    session_id: session.into(),
                    kind: proposals::SUMMARY,
                    target_id: chosen.clone().into(),
                    current,
                    proposed: content,
                },
                EditTarget::Summary(chosen.into()),
                direct,
                &cancellation,
            )
            .await
        }
        MeetingTool::ListMeetings(input) => {
            pooled(runtime, cancellation, |pool| async move {
                anlg_agent_access::list_meetings(&pool, input)
                    .await
                    .map_err(failure)
            })
            .await
        }
        MeetingTool::GetMeeting(input) => {
            pooled(runtime, cancellation, |pool| async move {
                anlg_agent_access::get_meeting(&pool, input)
                    .await
                    .map_err(failure)
            })
            .await
        }
        MeetingTool::GetMeetingTranscript(input) => {
            pooled(runtime, cancellation, |pool| async move {
                anlg_agent_access::get_meeting_transcript(&pool, input)
                    .await
                    .map_err(failure)
            })
            .await
        }
        MeetingTool::GetRecurringMeetingHistory(input) => {
            pooled(runtime, cancellation, |pool| async move {
                anlg_agent_access::get_recurring_meeting_history(&pool, input)
                    .await
                    .map_err(failure)
            })
            .await
        }
        MeetingTool::SearchMeetings {
            query,
            filters,
            limit,
        } => {
            super::tool_search::search_meetings(
                runtime,
                query.unwrap_or_default(),
                filters,
                limit
                    .unwrap_or(super::tool_search::DEFAULT_MEETINGS_LIMIT)
                    .min(super::tool_search::MAX_MEETINGS_LIMIT as u32) as usize,
                &context.folders,
                cancellation,
            )
            .await
        }
        MeetingTool::SearchMeetingContent {
            query,
            meeting_ids,
            limit,
        } => {
            super::tool_search::search_meeting_content(
                runtime,
                query,
                meeting_ids,
                limit,
                &context.folders,
                cancellation,
            )
            .await
        }
        MeetingTool::FindRelatedMeetings { meeting_id, limit } => {
            let Some(session) = meeting_id.or_else(|| context.session.clone()) else {
                return Ok(
                    json!({"status": "error", "message": "No meeting is currently open", "results": []}),
                );
            };
            super::tool_search::find_related(runtime, session, limit, cancellation).await
        }
        MeetingTool::SearchContacts { query, limit } => {
            super::tool_search::contacts(runtime, query, limit.unwrap_or(8), cancellation).await
        }
        MeetingTool::SearchCalendarEvents { query, limit } => {
            super::tool_search::calendar_events(runtime, query, limit.unwrap_or(8), cancellation)
                .await
        }
        MeetingTool::ListFolders {
            query,
            limit,
            offset,
        } => {
            crate::workspace::chat_folders::list(
                runtime,
                query.unwrap_or_default(),
                limit.unwrap_or(100),
                offset.unwrap_or(0),
            )
            .await
        }
        MeetingTool::CreateFolder { folder_path } => {
            crate::workspace::chat_folders::create(runtime, folder_path).await
        }
        MeetingTool::MoveMeetingsToFolder {
            meeting_ids,
            folder_path,
        } => {
            crate::workspace::chat_folders::move_meetings(
                runtime,
                meeting_ids,
                folder_path,
                cancellation,
            )
            .await
        }
        MeetingTool::ReadFolderMaterial {
            material_id,
            max_chars,
        } => {
            crate::workspace::chat_folders::read_material(
                runtime,
                &context.folders,
                material_id,
                max_chars,
            )
            .await
        }
        MeetingTool::ApplySessionCorrection {
            session_id,
            target,
            enhanced_note_id,
            old_text,
            new_text,
            dictionary_terms,
        } => {
            if let Some(note) = super::correction::shared_elsewhere(
                runtime,
                context.session.as_deref(),
                session_id.as_deref().as_slice(),
            )
            .await?
            {
                return Ok(
                    json!({"status": "error", "message": super::correction::SHARED_NOTE, "sessionId": note}),
                );
            }
            let session = session_id.clone().or_else(|| context.session.clone());
            let reviewed = match &session {
                Some(note) if context.session.as_ref() != Some(note) => true,
                Some(note) => super::correction::shared(runtime, note).await?,
                None => false,
            };
            super::correction::apply(
                runtime,
                super::correction::Request {
                    explicit_session: session_id.is_some(),
                    session,
                    target: target.unwrap_or_else(|| "summary_and_transcript".into()),
                    summary: enhanced_note_id,
                    active_summary: context.summary.clone(),
                    old_text,
                    new_text,
                    dictionary_terms,
                },
                reviewed.then_some(Review {
                    approvals,
                    context: &context,
                    cancellation: &cancellation,
                }),
            )
            .await
        }
        MeetingTool::MoveMeetingContents {
            source_meeting_id,
            target_meeting_id,
        } => {
            let Some(source) = source_meeting_id.or_else(|| context.session.clone()) else {
                return Ok(
                    json!({"status": "error", "message": "No source meeting selected. Provide sourceMeetingId explicitly when calling move_meeting_contents."}),
                );
            };
            if super::correction::shared_elsewhere(
                runtime,
                context.session.as_deref(),
                &[&source, &target_meeting_id],
            )
            .await?
            .is_some()
            {
                return Ok(
                    json!({"status": "error", "message": super::correction::SHARED_NOTE, "sourceMeetingId": source, "targetMeetingId": target_meeting_id}),
                );
            }
            super::correction::move_contents(
                runtime,
                source,
                target_meeting_id,
                Review {
                    approvals,
                    context: &context,
                    cancellation: &cancellation,
                },
            )
            .await
        }
        MeetingTool::WebSearch {
            query,
            include_domains,
            exclude_domains,
            limit,
        } => {
            super::tool_search::web_search(
                web,
                json!({
                    "query": query,
                    "numResults": limit,
                    "includeDomains": include_domains,
                    "excludeDomains": exclude_domains,
                }),
            )
            .await
        }
    }
}

pub struct Review<'a> {
    approvals: &'a Approvals,
    context: &'a ToolContext,
    cancellation: &'a CancellationToken,
}

impl Review<'_> {
    pub async fn approve(&self, session: &str, current: String, proposed: String) -> Result<bool> {
        if current.len() + proposed.len() > MAX_TEXT {
            return Err(failure("Proposed edit exceeds review limit."));
        }
        let edit = PendingEdit {
            id: proposal_id(self.context),
            session_id: session.into(),
            target: EditTarget::Changes,
            current: current.into(),
            proposed: proposed.into(),
            source: "chat".into(),
            direct: false,
            base_updated_at: "".into(),
            base_body: "".into(),
        };
        Ok(self
            .approvals
            .wait(edit, self.context.review.as_ref(), self.cancellation)
            .await?
            == Decision::Approved)
    }
}

fn proposal_id(context: &ToolContext) -> Arc<str> {
    if context.call_id.is_empty() {
        uuid::Uuid::new_v4().to_string().into()
    } else {
        context.call_id.as_str().into()
    }
}

async fn pooled<T, F, Fut>(
    runtime: &RuntimeHandle,
    cancellation: CancellationToken,
    query: F,
) -> Result<Value>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(SqlitePool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>> + Send + 'static,
{
    runtime
        .read(cancellation, move |services| async move {
            let result = query(services.db.pool().clone()).await?;
            serde_json::to_value(result).map_err(failure)
        })?
        .receive()
        .await
}

pub(super) async fn load_meeting(
    runtime: &RuntimeHandle,
    session: &str,
    cancellation: &CancellationToken,
) -> Result<Option<anlg_agent_access::Meeting>> {
    let meeting_id = session.to_owned();
    runtime
        .read(cancellation.clone(), move |services| async move {
            match anlg_agent_access::get_meeting(
                services.db.pool(),
                anlg_agent_access::GetMeetingInput { meeting_id },
            )
            .await
            {
                Ok(meeting) => Ok(Some(meeting)),
                Err(anlg_agent_access::Error::NotFound(_)) => Ok(None),
                Err(error) => Err(failure(error)),
            }
        })?
        .receive()
        .await
}

async fn review(
    runtime: &RuntimeHandle,
    approvals: &Approvals,
    context: &ToolContext,
    proposal: NewProposal,
    target: EditTarget,
    direct: Option<(Arc<str>, Arc<str>)>,
    cancellation: &CancellationToken,
) -> Result<Value> {
    if proposal.current.len() + proposal.proposed.len() > MAX_TEXT {
        return Err(failure("Proposed edit exceeds review limit."));
    }
    let label = if target == EditTarget::Memo {
        "memo"
    } else {
        "summary"
    };
    let saving_failed =
        json!({"status": "error", "message": format!("Failed to save the proposed {label} edit.")});
    let edit = PendingEdit {
        id: proposal.id.clone(),
        session_id: proposal.session_id.clone(),
        target,
        current: proposal.current.as_str().into(),
        proposed: proposal.proposed.as_str().into(),
        source: "chat".into(),
        direct: direct.is_some(),
        base_updated_at: direct
            .as_ref()
            .map(|(updated_at, _)| updated_at.clone())
            .unwrap_or_default(),
        base_body: direct.map(|(_, body)| body).unwrap_or_default(),
    };
    if !edit.direct && proposals::persist_chat(runtime, proposal).await.is_err() {
        return Ok(saving_failed);
    }
    let id = edit.id.clone();
    let mut decision = approvals
        .wait(edit.clone(), context.review.as_ref(), cancellation)
        .await?;
    if decision == Decision::Unopened {
        let Some(proposal) = edit.summary_proposal() else {
            return Ok(saving_failed);
        };
        if proposals::persist_pending(runtime, proposal, &edit.base_updated_at)
            .await
            .is_err()
        {
            return Ok(saving_failed);
        }
        let edit = PendingEdit {
            direct: false,
            ..edit
        };
        decision = approvals.wait(edit, None, cancellation).await?;
    }
    match decision {
        Decision::Applied => return Ok(json!({"status": "applied"})),
        Decision::Dismissed => return Ok(json!({"status": "declined"})),
        Decision::Failed | Decision::Unopened => return Ok(saving_failed),
        Decision::Declined => {
            proposals::decline(runtime, id).await?;
            return Ok(json!({"status": "declined"}));
        }
        Decision::Approved => {}
    }
    if proposals::apply(runtime, id).await.is_err() {
        return Ok(
            json!({"status": "error", "message": format!("Failed to apply the {label} edit.")}),
        );
    }
    Ok(json!({"status": "applied"}))
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use super::*;

    fn pending(id: &str) -> PendingEdit {
        PendingEdit {
            id: id.into(),
            session_id: "s".into(),
            target: EditTarget::Summary("d".into()),
            current: "Old".into(),
            proposed: "New".into(),
            source: "chat".into(),
            direct: true,
            base_updated_at: "".into(),
            base_body: "".into(),
        }
    }

    #[test]
    fn a_claimed_edit_refuses_decline_and_reports_its_save_after_cancellation() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let cancel = CancellationToken::new();
            let opened: ReviewOpener = Arc::new(|_| true);
            let mut wait = Box::pin(approvals.wait(pending("e"), Some(&opened), &cancel));
            assert!(futures::poll!(&mut wait).is_pending());
            assert!(approvals.claim("e").is_some());
            assert!(approvals.claim("e").is_none());
            assert!(!approvals.resolve("e", false));
            assert!(approvals.pending().is_none());
            cancel.cancel();
            assert!(futures::poll!(&mut wait).is_pending());
            assert!(approvals.settle("e", Decision::Applied));
            assert!(matches!(
                futures::poll!(&mut wait),
                Poll::Ready(Ok(Decision::Applied))
            ));
        });
    }

    #[test]
    fn an_applied_edit_stays_applied_when_cancellation_arrives_with_the_reply() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let cancel = CancellationToken::new();
            let opened: ReviewOpener = Arc::new(|_| true);
            let mut wait = Box::pin(approvals.wait(pending("e"), Some(&opened), &cancel));
            assert!(futures::poll!(&mut wait).is_pending());
            approvals.claim("e");
            assert!(approvals.settle("e", Decision::Applied));
            cancel.cancel();
            assert!(matches!(
                futures::poll!(&mut wait),
                Poll::Ready(Ok(Decision::Applied))
            ));
        });
    }

    #[test]
    fn a_released_claim_returns_to_review_unless_the_turn_was_cancelled() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let cancel = CancellationToken::new();
            let opened: ReviewOpener = Arc::new(|_| true);
            let mut wait = Box::pin(approvals.wait(pending("e"), Some(&opened), &cancel));
            assert!(futures::poll!(&mut wait).is_pending());
            approvals.claim("e");
            assert!(approvals.release("e"));
            assert!(approvals.is_pending("e"));

            approvals.claim("e");
            cancel.cancel();
            assert!(futures::poll!(&mut wait).is_pending());
            assert!(!approvals.release("e"));
            assert!(!approvals.is_pending("e") && !approvals.is_claimed("e"));
            assert!(matches!(
                futures::poll!(&mut wait),
                Poll::Ready(Err(ServiceError::Cancelled))
            ));
        });
    }

    #[test]
    fn cancelling_an_unclaimed_edit_withdraws_it() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let cancel = CancellationToken::new();
            let opened: ReviewOpener = Arc::new(|_| true);
            let mut wait = Box::pin(approvals.wait(pending("e"), Some(&opened), &cancel));
            assert!(futures::poll!(&mut wait).is_pending());
            cancel.cancel();
            assert!(matches!(
                futures::poll!(&mut wait),
                Poll::Ready(Err(ServiceError::Cancelled))
            ));
            assert!(!approvals.is_pending("e") && !approvals.is_claimed("e"));
            assert!(approvals.claim("e").is_none());
            assert!(!approvals.resolve("e", true));
            assert!(!approvals.settle("e", Decision::Applied));
        });
    }

    #[test]
    fn an_unopened_direct_edit_is_withdrawn_without_review() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let closed: ReviewOpener = Arc::new(|_| false);
            let decision = approvals
                .wait(pending("e"), Some(&closed), &CancellationToken::new())
                .await;
            assert!(matches!(decision, Ok(Decision::Unopened)));
            assert!(!approvals.is_pending("e") && !approvals.release("e"));
        });
    }

    #[test]
    fn a_released_edit_is_decided_once_by_review() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let cancel = CancellationToken::new();
            let opened: ReviewOpener = Arc::new(|_| true);
            let mut wait = Box::pin(approvals.wait(pending("e"), Some(&opened), &cancel));
            assert!(futures::poll!(&mut wait).is_pending());
            assert!(!approvals.release("e"));
            assert!(!approvals.settle("e", Decision::Applied));
            approvals.claim("e");
            assert!(approvals.release("e"));
            approvals.decide("e", true);
            assert!(matches!(
                futures::poll!(&mut wait),
                Poll::Ready(Ok(Decision::Approved))
            ));
            assert!(approvals.claim("e").is_none());
            assert!(!approvals.resolve("e", false));
            assert!(!approvals.settle("e", Decision::Applied));
        });
    }

    #[test]
    fn a_cancelled_claim_and_a_newer_edit_with_the_same_id_are_answered_separately() {
        futures::executor::block_on(async {
            let approvals = Approvals::default();
            let opened: ReviewOpener = Arc::new(|_| true);
            let (first, second) = (CancellationToken::new(), CancellationToken::new());
            let mut saving = Box::pin(approvals.wait(pending("e"), Some(&opened), &first));
            assert!(futures::poll!(&mut saving).is_pending());
            approvals.claim("e");
            first.cancel();
            assert!(futures::poll!(&mut saving).is_pending());
            let mut newer = Box::pin(approvals.wait(pending("e"), Some(&opened), &second));
            assert!(futures::poll!(&mut newer).is_pending());
            assert!(approvals.is_pending("e") && approvals.is_claimed("e"));
            assert!(approvals.resolve("e", false));
            assert!(matches!(
                futures::poll!(&mut newer),
                Poll::Ready(Ok(Decision::Declined))
            ));
            assert!(approvals.settle("e", Decision::Applied));
            assert!(matches!(
                futures::poll!(&mut saving),
                Poll::Ready(Ok(Decision::Applied))
            ));
        });
    }
}
