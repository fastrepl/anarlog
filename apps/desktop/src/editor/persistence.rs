use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use desktop_runtime::{
    DocumentSnapshot, DraftSource, Reply, RuntimeHandle, SaveDocument, ServiceError,
};
use futures::{
    SinkExt,
    channel::{mpsc, oneshot},
    executor::block_on,
};

use super::document::Document;

const DEBOUNCE: Duration = Duration::from_millis(500);
const MAX_WAIT: Duration = Duration::from_secs(10);
const MAX_FLUSH_WAITERS: usize = 32;
const QUEUE_RETRY_DELAY: Duration = Duration::from_secs(1);
const DATABASE_RETRY_DELAY: Duration = Duration::from_secs(5);

pub type Flush = oneshot::Receiver<Result<(), ServiceError>>;

pub enum SaveEvent {
    Saved {
        revision: u64,
        snapshot: DocumentSnapshot,
    },
    Failed(ServiceError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebaseOutcome {
    Rebased,
    Stale,
    Dirty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMergeOutcome {
    Applied,
    Busy,
    StaleBase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalStatus {
    Clean { acknowledged: u64 },
    PendingOrSaving,
    Failed,
    Conflicted,
}

#[derive(Clone)]
struct Draft {
    revision: u64,
    document: Document,
}

struct QueuedEdit {
    draft: Draft,
    last_edit: Instant,
    immediate: bool,
}

struct FlushWaiter {
    revision: u64,
    min_save_seq: u64,
    tx: oneshot::Sender<Result<(), ServiceError>>,
}

enum JournalPhase {
    Clean,
    Pending {
        draft: Draft,
        first_dirty: Instant,
        last_edit: Instant,
        immediate: bool,
    },
    Saving {
        in_flight: Draft,
        queued: Option<QueuedEdit>,
        automatic: bool,
    },
    Failed {
        draft: Draft,
        error: ServiceError,
        retry_at: Option<Instant>,
    },
    Conflicted {
        draft: Draft,
    },
}

struct State {
    base: DocumentSnapshot,
    phase: JournalPhase,
    acknowledged: u64,
    save_seq: u64,
    last_saved: Option<(u64, DocumentSnapshot)>,
    composing: bool,
    moves: Vec<u64>,
    stopped: bool,
    waiters: Vec<FlushWaiter>,
}

impl State {
    #[cfg(test)]
    fn has_unsaved(&self) -> bool {
        !matches!(self.phase, JournalPhase::Clean)
    }

    #[cfg(test)]
    fn is_saving(&self) -> bool {
        matches!(self.phase, JournalPhase::Saving { .. })
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

fn fingerprint(written: (&str, &str)) -> u64 {
    let mut hasher = DefaultHasher::new();
    written.hash(&mut hasher);
    hasher.finish()
}

impl State {
    fn move_index(&self, snapshot: &DocumentSnapshot) -> Option<usize> {
        let written = fingerprint((&snapshot.updated_at, &snapshot.body));
        let index = self
            .moves
            .iter()
            .skip(1)
            .position(|moved| *moved == written)?;
        (self.moves[0] == fingerprint((&self.base.updated_at, &self.base.body)))
            .then_some(index + 1)
    }
}

impl DraftSource for Shared {
    fn has_unsaved_text(&self, session_id: &str) -> bool {
        let state = self.state.lock().expect("editor journal");
        state.base.session_id.0.as_ref() == session_id
            && (state.composing || !matches!(state.phase, JournalPhase::Clean))
    }

    fn expect_move(&self, session_id: &str, before: (&str, &str), after: Option<(&str, &str)>) {
        let mut state = self.state.lock().expect("editor journal");
        if state.base.session_id.0.as_ref() != session_id {
            return;
        }
        let from = fingerprint(before);
        if (&*state.base.updated_at, &*state.base.body) == before {
            state.moves = vec![from];
        } else {
            let known = state.moves.iter().position(|written| *written == from);
            state.moves.truncate(known.map_or(0, |index| index + 1));
        }
        if !state.moves.is_empty() {
            state.moves.extend(after.map(fingerprint));
        }
    }
}

pub struct SaveJournal {
    shared: Arc<Shared>,
}

impl SaveJournal {
    pub async fn start(
        runtime: RuntimeHandle,
        base: DocumentSnapshot,
    ) -> Result<(Self, mpsc::Receiver<SaveEvent>), ServiceError> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                base,
                phase: JournalPhase::Clean,
                acknowledged: 0,
                save_seq: 0,
                last_saved: None,
                composing: false,
                moves: Vec::new(),
                stopped: false,
                waiters: Vec::new(),
            }),
            wake: Condvar::new(),
        });
        runtime.track_drafts(&shared);
        let guard = Arc::downgrade(&shared);
        let registered = runtime.register_owned_flush(&shared, Box::new(move || Box::pin(async move {
            if let Some(shared) = guard.upgrade() {
                let state = shared.state.lock().map_err(|_| failed("Editor journal lock failed"))?;
                match &state.phase {
                    JournalPhase::Clean => {}
                    JournalPhase::Failed { .. } | JournalPhase::Conflicted { .. } if state.stopped => {}
                    JournalPhase::Failed { error, .. } => return Err(error.clone()),
                    JournalPhase::Conflicted { .. } => return Err(ServiceError::Conflict),
                    JournalPhase::Pending { .. } | JournalPhase::Saving { .. } => {
                        return Err(failed(
                            "Editor has unsaved changes. Await EditorPane::flush before runtime shutdown."
                        ));
                    }
                }
            }
            Ok(())
        })))?;
        let (events, receiver) = mpsc::channel(8);
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("anarlog-editor-save".into())
            .spawn(move || run(runtime, worker, events, registered))
            .map_err(|error| failed(error.to_string()))?;
        Ok((Self { shared }, receiver))
    }

    pub fn compose(&self) {
        self.shared.state.lock().expect("editor journal").composing = true;
    }

    pub fn publish(&self, revision: u64, document: Document) {
        let mut state = self.shared.state.lock().expect("editor journal");
        state.composing = false;
        let now = Instant::now();
        let draft = Draft { revision, document };
        match &mut state.phase {
            JournalPhase::Clean => {
                state.phase = JournalPhase::Pending {
                    draft,
                    first_dirty: now,
                    last_edit: now,
                    immediate: false,
                };
            }
            JournalPhase::Pending {
                draft: current,
                last_edit,
                ..
            } => {
                *current = draft;
                *last_edit = now;
            }
            JournalPhase::Saving { queued, .. } => match queued {
                Some(existing) => {
                    existing.draft = draft;
                    existing.last_edit = now;
                }
                None => {
                    *queued = Some(QueuedEdit {
                        draft,
                        last_edit: now,
                        immediate: false,
                    });
                }
            },
            JournalPhase::Failed { draft: current, .. }
            | JournalPhase::Conflicted { draft: current } => {
                *current = draft;
            }
        }
        self.shared.wake.notify_one();
    }

    pub fn remove_added_title(&self, title: &str) -> bool {
        let mut state = self.shared.state.lock().expect("editor journal");
        if state.last_saved.is_some()
            && super::title::first_line_title(&state.base.body).as_deref() != Some(title)
        {
            return false;
        }
        match &mut state.phase {
            JournalPhase::Clean => true,
            JournalPhase::Pending { draft, .. } | JournalPhase::Failed { draft, .. } => {
                let document = &mut draft.document;
                let removed = document.has_added_title_above(title);
                if removed {
                    let rest = document.root.children.split(1).1;
                    document.root = document.root.with_children(rest);
                    document.added_title = None;
                }
                removed
            }
            JournalPhase::Saving { .. } | JournalPhase::Conflicted { .. } => false,
        }
    }

    pub fn retry(&self) {
        let mut state = self.shared.state.lock().expect("editor journal");
        let now = Instant::now();
        match std::mem::replace(&mut state.phase, JournalPhase::Clean) {
            JournalPhase::Clean => {}
            JournalPhase::Pending {
                draft,
                first_dirty,
                last_edit,
                ..
            } => {
                state.phase = JournalPhase::Pending {
                    draft,
                    first_dirty,
                    last_edit,
                    immediate: true,
                };
            }
            JournalPhase::Saving {
                in_flight,
                mut queued,
                ..
            } => {
                if let Some(queued) = &mut queued {
                    queued.immediate = true;
                }
                state.phase = JournalPhase::Saving {
                    in_flight,
                    queued,
                    automatic: false,
                };
            }
            JournalPhase::Failed { draft, .. } => {
                state.phase = JournalPhase::Pending {
                    draft,
                    first_dirty: now,
                    last_edit: now,
                    immediate: true,
                };
            }
            JournalPhase::Conflicted { draft } => {
                state.phase = JournalPhase::Conflicted { draft };
            }
        }
        self.shared.wake.notify_one();
    }

    pub fn flush(&self, revision: u64) -> Flush {
        let (tx, rx) = oneshot::channel();
        let mut state = self.shared.state.lock().expect("editor journal");
        match &state.phase {
            JournalPhase::Clean if revision <= state.acknowledged => {
                let _ = tx.send(Ok(()));
                return rx;
            }
            JournalPhase::Conflicted { .. } => {
                let _ = tx.send(Err(ServiceError::Conflict));
                return rx;
            }
            _ => {}
        }
        if state.waiters.len() >= MAX_FLUSH_WAITERS {
            let _ = tx.send(Err(ServiceError::Busy));
            return rx;
        }
        let now = Instant::now();
        let mut target_revision = revision;
        let min_save_seq = match std::mem::replace(&mut state.phase, JournalPhase::Clean) {
            JournalPhase::Clean => state.save_seq + 1,
            JournalPhase::Pending {
                draft,
                first_dirty,
                last_edit,
                ..
            } => {
                target_revision = target_revision.max(draft.revision);
                state.phase = JournalPhase::Pending {
                    draft,
                    first_dirty,
                    last_edit,
                    immediate: true,
                };
                state.save_seq + 1
            }
            JournalPhase::Saving {
                in_flight,
                mut queued,
                ..
            } => {
                let needed_seq = if let Some(queued) = &mut queued {
                    queued.immediate = true;
                    if revision == 0 || revision >= queued.draft.revision {
                        target_revision = target_revision.max(queued.draft.revision);
                        state.save_seq + 2
                    } else {
                        state.save_seq + 1
                    }
                } else {
                    state.save_seq + 1
                };
                state.phase = JournalPhase::Saving {
                    in_flight,
                    queued,
                    automatic: false,
                };
                needed_seq
            }
            JournalPhase::Failed { draft, .. } => {
                target_revision = target_revision.max(draft.revision);
                state.phase = JournalPhase::Pending {
                    draft,
                    first_dirty: now,
                    last_edit: now,
                    immediate: true,
                };
                state.save_seq + 1
            }
            JournalPhase::Conflicted { .. } => unreachable!(),
        };
        state.waiters.push(FlushWaiter {
            revision: target_revision,
            min_save_seq,
            tx,
        });
        self.shared.wake.notify_one();
        rx
    }

    pub fn base(&self) -> DocumentSnapshot {
        self.shared
            .state
            .lock()
            .expect("editor journal")
            .base
            .clone()
    }

    pub fn saved(&self) -> Option<(u64, DocumentSnapshot)> {
        self.shared
            .state
            .lock()
            .expect("editor journal")
            .last_saved
            .clone()
    }

    pub fn wrote_move(&self, snapshot: &DocumentSnapshot) -> bool {
        let state = self.shared.state.lock().expect("editor journal");
        state.move_index(snapshot).is_some()
    }

    pub fn adopt_move(&self, snapshot: DocumentSnapshot, revision: u64) -> bool {
        let mut state = self.shared.state.lock().expect("editor journal");
        let Some(index) = state.move_index(&snapshot) else {
            return false;
        };
        if !matches!(state.phase, JournalPhase::Clean) || !snapshot.is_newer_than(&state.base) {
            return false;
        }
        state.moves.drain(..index);
        state.base = snapshot;
        state.acknowledged = revision;
        true
    }

    pub fn rebase_if_clean(&self, base: DocumentSnapshot) -> RebaseOutcome {
        let mut state = self.shared.state.lock().expect("editor journal");
        if !matches!(state.phase, JournalPhase::Clean) {
            return RebaseOutcome::Dirty;
        }
        if state.base.id == base.id && !base.is_newer_than(&state.base) {
            return RebaseOutcome::Stale;
        }
        let same_content = state.base.same_revision_content(&base);
        state.base = base;
        if !same_content {
            state.acknowledged = 0;
        }
        RebaseOutcome::Rebased
    }

    pub fn advance_base_observation(&self, base: &DocumentSnapshot) -> Option<DocumentSnapshot> {
        let mut state = self.shared.state.lock().expect("editor journal");
        if !state.base.same_revision_content(base) {
            return None;
        }
        if base.is_newer_than(&state.base) {
            state.base = base.clone();
        }
        Some(state.base.clone())
    }

    pub fn reopen_unsaved_conflict_for_retry(&self) -> bool {
        let mut state = self.shared.state.lock().expect("editor journal");
        if !state.base.is_unsaved() || state.last_saved.is_some() {
            return false;
        }
        Self::reopen_conflict(&mut state)
    }

    pub fn reopen_conflict_for_retry(&self) -> bool {
        Self::reopen_conflict(&mut self.shared.state.lock().expect("editor journal"))
    }

    fn reopen_conflict(state: &mut State) -> bool {
        match std::mem::replace(&mut state.phase, JournalPhase::Clean) {
            JournalPhase::Conflicted { draft } => {
                state.phase = JournalPhase::Failed {
                    draft,
                    error: ServiceError::Conflict,
                    retry_at: None,
                };
                true
            }
            other => {
                state.phase = other;
                false
            }
        }
    }

    pub fn resolve_conflict(
        &self,
        base: DocumentSnapshot,
        revision: u64,
        document: Document,
    ) -> Result<(), ServiceError> {
        let mut state = self.shared.state.lock().expect("editor journal");
        match state.phase {
            JournalPhase::Clean | JournalPhase::Conflicted { .. } => {
                let now = Instant::now();
                state.base = base;
                state.phase = JournalPhase::Pending {
                    draft: Draft { revision, document },
                    first_dirty: now,
                    last_edit: now,
                    immediate: true,
                };
                self.shared.wake.notify_one();
                Ok(())
            }
            JournalPhase::Pending { .. }
            | JournalPhase::Saving { .. }
            | JournalPhase::Failed { .. } => Err(ServiceError::Busy),
        }
    }

    pub fn apply_merge(
        &self,
        expected_base: &DocumentSnapshot,
        base: DocumentSnapshot,
        expected_revision: u64,
        revision: u64,
        document: Document,
    ) -> ApplyMergeOutcome {
        let mut state = self.shared.state.lock().expect("editor journal");
        match &state.phase {
            JournalPhase::Saving { .. } => return ApplyMergeOutcome::Busy,
            JournalPhase::Pending { draft, .. }
            | JournalPhase::Failed { draft, .. }
            | JournalPhase::Conflicted { draft }
                if draft.revision > expected_revision =>
            {
                return ApplyMergeOutcome::Busy;
            }
            JournalPhase::Clean
            | JournalPhase::Pending { .. }
            | JournalPhase::Failed { .. }
            | JournalPhase::Conflicted { .. } => {}
        }
        if !state.base.same_revision_content(expected_base) {
            return ApplyMergeOutcome::StaleBase;
        }
        let now = Instant::now();
        state.base = base;
        state.phase = JournalPhase::Pending {
            draft: Draft { revision, document },
            first_dirty: now,
            last_edit: now,
            immediate: true,
        };
        self.shared.wake.notify_one();
        ApplyMergeOutcome::Applied
    }

    pub(crate) fn status(&self) -> JournalStatus {
        let state = self.shared.state.lock().expect("editor journal");
        match state.phase {
            JournalPhase::Clean => JournalStatus::Clean {
                acknowledged: state.acknowledged,
            },
            JournalPhase::Pending { .. } | JournalPhase::Saving { .. } => {
                JournalStatus::PendingOrSaving
            }
            JournalPhase::Failed { .. } => JournalStatus::Failed,
            JournalPhase::Conflicted { .. } => JournalStatus::Conflicted,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_clean(&self) -> bool {
        matches!(
            self.shared.state.lock().expect("editor journal").phase,
            JournalPhase::Clean
        )
    }

    #[cfg(test)]
    pub(crate) fn is_saving(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("editor journal")
            .is_saving()
    }
}

impl Drop for SaveJournal {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.stopped = true;
            self.shared.wake.notify_one();
        }
    }
}

fn run(
    runtime: RuntimeHandle,
    shared: Arc<Shared>,
    mut events: mpsc::Sender<SaveEvent>,
    registered: Reply<()>,
) {
    let mut registered = block_on(registered.receive());
    let guarded = registered.is_ok();
    loop {
        let (draft, base, stopping, retrying) = {
            let mut state = shared.state.lock().expect("editor journal");
            loop {
                match &state.phase {
                    JournalPhase::Failed {
                        draft,
                        retry_at: Some(retry_at),
                        ..
                    } if !state.stopped => {
                        let wait = retry_at.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            let draft = draft.clone();
                            state.phase = JournalPhase::Saving {
                                in_flight: draft.clone(),
                                queued: None,
                                automatic: true,
                            };
                            break (draft, state.base.clone(), false, true);
                        }
                        state = shared
                            .wake
                            .wait_timeout(state, wait)
                            .expect("editor wake")
                            .0;
                    }
                    JournalPhase::Clean
                    | JournalPhase::Failed { .. }
                    | JournalPhase::Conflicted { .. } => {
                        if state.stopped {
                            return;
                        }
                        state = shared.wake.wait(state).expect("editor wake");
                    }
                    JournalPhase::Pending {
                        first_dirty,
                        last_edit,
                        immediate,
                        ..
                    } => {
                        let due = (*first_dirty + MAX_WAIT).min(*last_edit + DEBOUNCE);
                        let now = Instant::now();
                        if *immediate || state.stopped || now >= due {
                            let JournalPhase::Pending { draft, .. } =
                                std::mem::replace(&mut state.phase, JournalPhase::Clean)
                            else {
                                unreachable!();
                            };
                            let saving_draft = draft.clone();
                            state.phase = JournalPhase::Saving {
                                in_flight: draft,
                                queued: None,
                                automatic: false,
                            };
                            break (saving_draft, state.base.clone(), state.stopped, false);
                        }
                        let wait = due.saturating_duration_since(now);
                        state = shared
                            .wake
                            .wait_timeout(state, wait)
                            .expect("editor wake")
                            .0;
                    }
                    JournalPhase::Saving { .. } => {
                        unreachable!("single worker cannot observe Saving at loop start");
                    }
                }
            }
        };
        let body = draft.document.serialize_for_save().map_err(failed);
        let result = std::mem::replace(&mut registered, Ok(()))
            .and(body.clone())
            .and_then(|body| {
                let input = SaveDocument { base, body };
                if retrying {
                    runtime.try_save_document(input)
                } else {
                    runtime.save_document(input)
                }
                .and_then(|reply| block_on(reply.receive()))
            });
        if let (Ok(snapshot), Ok(body)) = (&result, &body)
            && let Err(error) = super::tasks::sync(&runtime, snapshot, body)
        {
            tracing::error!(%error, "note tasks were not saved");
        }
        let event = {
            let mut state = shared.state.lock().expect("editor journal");
            let JournalPhase::Saving {
                in_flight,
                queued,
                automatic,
            } = std::mem::replace(&mut state.phase, JournalPhase::Clean)
            else {
                unreachable!("worker must exit Saving");
            };
            let retry_delay = result
                .as_ref()
                .err()
                .filter(|_| guarded)
                .and_then(unstarted_retry_delay);
            if retrying && !automatic && retry_delay.is_some() {
                let next_save_seq = state.save_seq + 1;
                for waiter in &mut state.waiters {
                    waiter.min_save_seq = waiter.min_save_seq.min(next_save_seq);
                }
                let now = Instant::now();
                state.phase = JournalPhase::Pending {
                    draft: queued.map_or(in_flight, |queued| queued.draft),
                    first_dirty: now,
                    last_edit: now,
                    immediate: true,
                };
                continue;
            }
            let wait_result = match &result {
                Ok(snapshot) => {
                    state.base = snapshot.clone();
                    state.acknowledged = in_flight.revision;
                    state.save_seq += 1;
                    state.last_saved = Some((state.save_seq, snapshot.clone()));
                    if let Some(queued) = queued {
                        state.phase = JournalPhase::Pending {
                            draft: queued.draft,
                            first_dirty: Instant::now(),
                            last_edit: queued.last_edit,
                            immediate: queued.immediate,
                        };
                    }
                    Ok(())
                }
                Err(error) => {
                    let retained = queued.map_or(in_flight, |queued| queued.draft);
                    state.phase = if matches!(error, ServiceError::Conflict) {
                        JournalPhase::Conflicted { draft: retained }
                    } else {
                        JournalPhase::Failed {
                            draft: retained,
                            error: error.clone(),
                            retry_at: retry_delay.map(|delay| Instant::now() + delay),
                        }
                    };
                    Err(error.clone())
                }
            };
            let waiters = std::mem::take(&mut state.waiters);
            for waiter in waiters {
                if wait_result.is_err()
                    || (state.save_seq >= waiter.min_save_seq
                        && waiter.revision <= state.acknowledged)
                {
                    let _ = waiter.tx.send(wait_result.clone());
                } else {
                    state.waiters.push(waiter);
                }
            }
            if !state.waiters.is_empty()
                && let JournalPhase::Pending { immediate, .. } = &mut state.phase
            {
                *immediate = true;
            }
            match result {
                Ok(snapshot) => Some(SaveEvent::Saved {
                    revision: draft.revision,
                    snapshot,
                }),
                Err(_) if automatic && retry_delay.is_some() => None,
                Err(error) => Some(SaveEvent::Failed(error)),
            }
        };
        let failed = matches!(event, Some(SaveEvent::Failed(_)));
        if let Some(event) = event {
            let _ = block_on(events.send(event));
        }
        if stopping && failed {
            return;
        }
    }
}

fn unstarted_retry_delay(error: &ServiceError) -> Option<Duration> {
    match error {
        ServiceError::Busy => Some(QUEUE_RETRY_DELAY),
        ServiceError::NotStarted(_) => Some(DATABASE_RETRY_DELAY),
        _ => None,
    }
}

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop_runtime::{CancellationToken, Profile};
    use futures::StreamExt;

    #[test]
    fn a_recorded_move_answers_only_for_the_saved_text_it_started_from() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();
        let mut moved = base.clone();
        moved.updated_at = "2099-01-01T00:00:00.000Z".into();
        let expect = |after: Option<(&str, &str)>| {
            let before = (&*base.updated_at, &*base.body);
            journal
                .shared
                .expect_move(&base.session_id.0, before, after);
        };

        expect(Some((&moved.updated_at, &moved.body)));
        assert!(journal.wrote_move(&moved));
        expect(None);
        assert!(!journal.wrote_move(&moved), "the move was not committed");

        expect(Some((&moved.updated_at, &moved.body)));
        let text = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"typed"}]}]}"#;
        journal.publish(1, Document::parse(text.into()).unwrap());
        block_on(journal.flush(1)).unwrap().unwrap();
        assert!(!journal.wrote_move(&moved), "the note was saved since");
        assert!(!journal.adopt_move(moved, 1));
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn flush_persists_latest_real_document_and_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
        for revision in 1..=200 {
            let document = Document::parse(format!(
                r#"{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"revision {revision}"}}]}}]}}"#
            ).into()).unwrap();
            journal.publish(revision, document);
        }
        block_on(journal.flush(200)).unwrap().unwrap();
        let loaded = block_on(
            runtime
                .open_session(session.summary.id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(loaded.note.unwrap().body.contains("revision 200"));
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn closed_editors_do_not_exhaust_shutdown_registrations() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        for _ in 0..3 * desktop_runtime::QUEUE_CAPACITY {
            let (journal, _events) =
                block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();
            let shared = Arc::downgrade(&journal.shared);
            drop(journal);
            while shared.strong_count() > 0 {
                std::thread::yield_now();
            }
        }
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn conflict_preserves_pending_and_flush_reports_failure() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();
        let remote = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"remote"}]}]}"#;
        block_on(
            runtime
                .save_document(SaveDocument {
                    base,
                    body: remote.into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let local = Document::parse(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"local"}]}]}"#.into()).unwrap();
        journal.publish(1, local);
        assert!(matches!(
            block_on(journal.flush(1)).unwrap(),
            Err(ServiceError::Conflict)
        ));
        assert!(journal.shared.state.lock().unwrap().has_unsaved());
        assert!(block_on(runtime.shutdown()).is_err());
    }

    #[test]
    fn closed_conflicted_editor_does_not_fail_shutdown_while_its_worker_exits() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();
        let remote = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"remote"}]}]}"#;
        block_on(
            runtime
                .save_document(SaveDocument {
                    base,
                    body: remote.into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let local = Document::parse(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"local"}]}]}"#.into()).unwrap();
        journal.publish(1, local);
        assert!(matches!(
            block_on(journal.flush(1)).unwrap(),
            Err(ServiceError::Conflict)
        ));
        let worker = journal.shared.clone();
        drop(journal);
        assert!(block_on(runtime.shutdown()).is_ok());
        drop(worker);
    }

    #[test]
    fn explicit_conflict_recovery_retries_against_latest_canonical_base() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();
        let remote = block_on(runtime.save_document(SaveDocument {
            base, body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"remote"}]}]}"#.into(),
        }).unwrap().receive()).unwrap();
        let local = Document::parse(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"local"}]}]}"#.into()).unwrap();
        journal.publish(1, local.clone());
        assert!(block_on(journal.flush(1)).unwrap().is_err());
        journal.resolve_conflict(remote, 2, local).unwrap();
        assert!(block_on(journal.flush(2)).unwrap().is_ok());
        let reopened = block_on(
            runtime
                .open_session(session.summary.id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(reopened.note.unwrap().body.contains("local"));
        drop(journal);
        assert!(block_on(runtime.shutdown()).is_ok());
    }

    #[test]
    fn old_acknowledgements_do_not_clear_newer_drafts_and_flush_waiters_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
        let (release, resume) = oneshot::channel();
        let gate = runtime
            .submit(move |_| async move {
                resume.await.map_err(|_| ServiceError::Cancelled)?;
                Ok(())
            })
            .unwrap();
        let first = Document::parse(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"first"}]}]}"#.into()).unwrap();
        journal.publish(1, first);
        let first_flush = journal.flush(1);
        let start = Instant::now();
        while !journal.shared.state.lock().unwrap().is_saving() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "save worker did not start"
            );
            std::thread::yield_now();
        }
        let last = Document::parse(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"newest"}]}]}"#.into()).unwrap();
        journal.publish(2, last);
        let waiters: Vec<_> = (1..MAX_FLUSH_WAITERS).map(|_| journal.flush(2)).collect();
        assert!(matches!(
            block_on(journal.flush(2)).unwrap(),
            Err(ServiceError::Busy)
        ));
        release.send(()).unwrap();
        block_on(gate.receive()).unwrap();
        block_on(first_flush).unwrap().unwrap();
        for waiter in waiters {
            block_on(waiter).unwrap().unwrap();
        }
        let reopened = block_on(
            runtime
                .open_session(session.summary.id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(reopened.note.unwrap().body.contains("newest"));
        assert!(journal.is_clean());
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn flush_waits_for_pending_revision_zero_draft() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
        let draft = Document::parse(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"rev zero"}]}]}"#
                .into(),
        )
        .unwrap();
        journal.publish(0, draft);
        block_on(journal.flush(0)).unwrap().unwrap();
        assert!(journal.is_clean());
        let reopened = block_on(
            runtime
                .open_session(session.summary.id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(reopened.note.unwrap().body.contains("rev zero"));
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn uninterrupted_typing_is_persisted_at_max_wait() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let (journal, _events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
        let start = Instant::now();
        let mut revision = 0;
        while start.elapsed() < Duration::from_millis(11_000) {
            revision += 1;
            let body = format!(
                r#"{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"revision {revision}"}}]}}]}}"#
            );
            journal.publish(revision, Document::parse(body.into()).unwrap());
            std::thread::sleep(Duration::from_millis(100));
        }
        let reopened = block_on(
            runtime
                .open_session(session.summary.id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(
            reopened.note.unwrap().body.contains("revision"),
            "continuous typing must save before debounce becomes idle"
        );
        assert!(journal.shared.state.lock().unwrap().has_unsaved());
        assert!(block_on(journal.flush(revision)).unwrap().is_ok());
        drop(journal);
        assert!(block_on(runtime.shutdown()).is_ok());
    }

    fn text(value: &str) -> Document {
        Document::parse(
            format!(
                r#"{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"{value}"}}]}}]}}"#
            )
            .into(),
        )
        .unwrap()
    }

    fn execute(runtime: &RuntimeHandle, sql: &'static str) {
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), Vec::new())
                        .await
                        .map_err(|error| failed(error.to_string()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn block_queue(runtime: &RuntimeHandle) -> (oneshot::Sender<()>, Reply<()>) {
        let (started, running) = oneshot::channel();
        let (release, resume) = oneshot::channel::<()>();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = started.send(());
                let _ = resume.await;
                Ok(())
            })
            .unwrap();
        block_on(running).unwrap();
        (release, blocker)
    }

    fn fill_queue(runtime: &RuntimeHandle) -> Vec<Reply<()>> {
        std::iter::from_fn(|| runtime.flush().ok()).collect()
    }

    fn body(runtime: &RuntimeHandle, id: &desktop_runtime::SessionId) -> Arc<str> {
        block_on(
            runtime
                .open_session(id.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap()
        .body
    }

    #[test]
    fn a_save_that_never_started_saves_the_newest_draft_once_storage_is_free() {
        for locked in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("editor.db");
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: database.clone(),
            })
            .unwrap();
            block_on(ready.receive()).unwrap();
            let session =
                block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
            let (journal, mut events) =
                block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
            let blocked: Box<dyn FnOnce()> = if locked {
                execute(&runtime, "PRAGMA busy_timeout = 20");
                Box::new(hold(database, "BEGIN IMMEDIATE"))
            } else {
                let (release, blocker) = block_queue(&runtime);
                let held = fill_queue(&runtime);
                Box::new(move || {
                    release.send(()).unwrap();
                    block_on(blocker.receive()).unwrap();
                    for reply in held {
                        block_on(reply.receive()).unwrap();
                    }
                })
            };
            journal.publish(1, text("first"));
            assert!(
                matches!(
                    block_on(events.next()),
                    Some(SaveEvent::Failed(error)) if unstarted_retry_delay(&error).is_some()
                ),
                "locked: {locked}"
            );
            let refusals = || runtime.metrics().busy + runtime.metrics().failures;
            let first = refusals();
            journal.publish(2, text("newest"));
            crate::test_support::block_until("the second refusal", || refusals() > first);
            blocked();
            assert!(
                matches!(
                    block_on(events.next()),
                    Some(SaveEvent::Saved { revision: 2, .. })
                ),
                "a repeated refusal is not reported again, locked: {locked}"
            );
            assert!(body(&runtime, &session.summary.id).contains("newest"));
            drop(journal);
            block_on(runtime.shutdown()).unwrap();
        }
    }

    #[test]
    fn a_draft_without_a_shutdown_guard_waits_for_retry_save() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        for _ in 0..desktop_runtime::QUEUE_CAPACITY {
            block_on(
                runtime
                    .register_flush(Box::new(|| Box::pin(async { Ok(()) })))
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }
        let (journal, mut events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();

        journal.publish(1, text("local"));
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Busy))
        ));
        let waits_for_retry = || {
            matches!(
                journal.shared.state.lock().unwrap().phase,
                JournalPhase::Failed { retry_at: None, .. }
            )
        };
        assert!(waits_for_retry(), "after the refused guard");

        let (release, blocker) = block_queue(&runtime);
        let held = fill_queue(&runtime);
        journal.retry();
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Busy))
        ));
        assert!(waits_for_retry(), "after a refused Retry save");
        release.send(()).unwrap();
        block_on(blocker.receive()).unwrap();
        for reply in held {
            block_on(reply.receive()).unwrap();
        }
        journal.retry();
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Saved { revision: 1, .. })
        ));

        let (release, _blocker) = block_queue(&runtime);
        let _held = fill_queue(&runtime);
        journal.publish(2, text("later"));
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Busy))
        ));
        assert!(waits_for_retry(), "after a later refused save");
        release.send(()).unwrap();
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_flush_during_an_automatic_try_still_waits_for_storage() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("editor.db");
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: database.clone(),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let (journal, mut events) =
            block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
        let unlock = hold(database, "BEGIN IMMEDIATE");
        let (release, _blocker) = block_queue(&runtime);
        let held = fill_queue(&runtime);
        journal.publish(1, text("first"));
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Busy))
        ));
        release.send(()).unwrap();
        for reply in held {
            block_on(reply.receive()).unwrap();
        }
        let (release, _blocker) = block_queue(&runtime);
        crate::test_support::block_until("the queued automatic try", || {
            runtime.metrics().queued == 1
        });
        journal.publish(2, text("newest"));
        let flush = journal.flush(2);
        let (passed, next) = std::sync::mpsc::channel();
        let _next = runtime
            .submit(move |_| async move {
                let _ = passed.send(());
                Ok(())
            })
            .unwrap();
        release.send(()).unwrap();
        next.recv_timeout(Duration::from_secs(4))
            .expect("an automatic try must not hold up other library work");
        unlock();
        assert!(block_on(flush).unwrap().is_ok());
        assert!(body(&runtime, &session.summary.id).contains("newest"));
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn an_automatic_retry_keeps_a_version_stored_in_the_meantime() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("editor.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let session = block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
        let base = session.note.unwrap();
        let (journal, mut events) =
            block_on(SaveJournal::start(runtime.clone(), base.clone())).unwrap();

        let (release, _blocker) = block_queue(&runtime);
        let remote = runtime
            .save_document(SaveDocument {
                base,
                body: text("remote").serialize_for_save().unwrap(),
            })
            .unwrap();
        let _held = fill_queue(&runtime);
        journal.publish(1, text("local"));
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Busy))
        ));
        release.send(()).unwrap();
        block_on(remote.receive()).unwrap();
        crate::test_support::block_until("the conflict", || {
            journal.status() == JournalStatus::Conflicted
        });
        assert!(matches!(
            block_on(events.next()),
            Some(SaveEvent::Failed(ServiceError::Conflict))
        ));
        assert!(body(&runtime, &session.summary.id).contains("remote"));
        drop(journal);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_failure_after_the_write_began_waits_for_retry_save() {
        const REFUSE: &str = "CREATE TRIGGER broken AFTER UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END";
        const ROLL_BACK: &str = "CREATE TRIGGER broken AFTER UPDATE ON session_documents
             BEGIN SELECT RAISE(ROLLBACK, 'database is locked'); END";
        for trigger in [Some(REFUSE), Some(ROLL_BACK), None] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("editor.db");
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: database.clone(),
            })
            .unwrap();
            block_on(ready.receive()).unwrap();
            let session =
                block_on(runtime.create_note("fixture".into()).unwrap().receive()).unwrap();
            let id = session.summary.id.clone();
            let (journal, mut events) =
                block_on(SaveJournal::start(runtime.clone(), session.note.unwrap())).unwrap();
            let stored = body(&runtime, &id);
            let repair: Box<dyn FnOnce()> = if let Some(trigger) = trigger {
                execute(&runtime, trigger);
                Box::new(|| execute(&runtime, "DROP TRIGGER broken"))
            } else {
                execute(&runtime, "PRAGMA journal_mode = DELETE");
                execute(&runtime, "PRAGMA busy_timeout = 20");
                Box::new(hold(database, "BEGIN; SELECT id FROM sessions"))
            };
            journal.publish(1, text("local"));
            let Some(SaveEvent::Failed(error)) = block_on(events.next()) else {
                panic!("the write must fail: {trigger:?}");
            };
            assert!(
                error.to_string().ends_with("database is locked"),
                "{error} {trigger:?}"
            );
            assert!(unstarted_retry_delay(&error).is_none(), "{trigger:?}");
            repair();
            assert_eq!(body(&runtime, &id), stored, "{trigger:?}");
            assert_eq!(journal.status(), JournalStatus::Failed, "{trigger:?}");
            journal.retry();
            assert!(
                matches!(
                    block_on(events.next()),
                    Some(SaveEvent::Saved { revision: 1, .. })
                ),
                "{trigger:?}"
            );
            assert!(body(&runtime, &id).contains("local"), "{trigger:?}");
            drop(journal);
            block_on(runtime.shutdown()).unwrap();
        }
    }

    fn hold(database: std::path::PathBuf, sql: &'static str) -> impl FnOnce() {
        let (release, resume) = oneshot::channel::<()>();
        let (started, running) = oneshot::channel();
        let holder = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    use sqlx::{Connection, sqlite::SqliteConnectOptions};
                    let options = SqliteConnectOptions::new().filename(database);
                    let mut other = sqlx::SqliteConnection::connect_with(&options)
                        .await
                        .unwrap();
                    sqlx::raw_sql(sql).execute(&mut other).await.unwrap();
                    let _ = started.send(());
                    let _ = resume.await;
                    sqlx::raw_sql("ROLLBACK").execute(&mut other).await.unwrap();
                })
        });
        block_on(running).unwrap();
        move || {
            release.send(()).unwrap();
            holder.join().unwrap();
        }
    }
}
