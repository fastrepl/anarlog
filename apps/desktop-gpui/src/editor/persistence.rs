use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use desktop_runtime::{DocumentSnapshot, RuntimeHandle, SaveDocument, ServiceError};
use futures::{
    SinkExt,
    channel::{mpsc, oneshot},
    executor::block_on,
};

use super::document::Document;

const DEBOUNCE: Duration = Duration::from_millis(500);
const MAX_WAIT: Duration = Duration::from_secs(10);
const MAX_FLUSH_WAITERS: usize = 32;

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
    /// Clean: no unsaved draft, no in-flight save, no active save error.
    Clean,
    /// Unsaved draft waiting for debounce/max-wait or an immediate flush/retry.
    Pending {
        draft: Draft,
        first_dirty: Instant,
        last_edit: Instant,
        immediate: bool,
    },
    /// A save is currently executing in the background worker; `queued` captures any
    /// newer edit published while `in_flight` was running.
    Saving {
        in_flight: Draft,
        queued: Option<QueuedEdit>,
    },
    /// The last save failed with a non-conflict error (retryable via `retry`/`flush`).
    Failed { draft: Draft, error: ServiceError },
    /// The last save failed with a genuine CAS `ServiceError::Conflict`; requires
    /// explicit `resolve_conflict` (or `apply_merge`) against a newer canonical base.
    Conflicted { draft: Draft },
}

struct State {
    base: DocumentSnapshot,
    phase: JournalPhase,
    acknowledged: u64,
    save_seq: u64,
    last_saved: Option<(u64, DocumentSnapshot)>,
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

pub struct SaveJournal {
    shared: Arc<Shared>,
}

impl SaveJournal {
    /// Awaited, not blocked on: the editor starts journals from executor tasks, and a
    /// headless test executor runs those on the UI thread the runtime may be waiting for.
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
                stopped: false,
                waiters: Vec::new(),
            }),
            wake: Condvar::new(),
        });
        let guard = Arc::downgrade(&shared);
        runtime.register_owned_flush(&shared, Box::new(move || Box::pin(async move {
            if let Some(shared) = guard.upgrade() {
                let state = shared.state.lock().map_err(|_| failed("Editor journal lock failed"))?;
                match &state.phase {
                    JournalPhase::Clean => {}
                    // A closed editor's worker can still hold the journal briefly, but after a
                    // failure or conflict it saves nothing more.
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
        })))?.receive().await?;
        let (events, receiver) = mpsc::channel(8);
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("anarlog-editor-save".into())
            .spawn(move || run(runtime, worker, events))
            .map_err(|error| failed(error.to_string()))?;
        Ok((Self { shared }, receiver))
    }

    pub fn publish(&self, revision: u64, document: Document) {
        let mut state = self.shared.state.lock().expect("editor journal");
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
            } => {
                if let Some(queued) = &mut queued {
                    queued.immediate = true;
                }
                state.phase = JournalPhase::Saving { in_flight, queued };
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
                state.phase = JournalPhase::Saving { in_flight, queued };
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

    /// The journal's current canonical base snapshot used for CAS writes and 3-way merge ancestors.
    pub fn base(&self) -> DocumentSnapshot {
        self.shared
            .state
            .lock()
            .expect("editor journal")
            .base
            .clone()
    }

    /// The monotonic local save sequence and the exact snapshot it persisted (`None` before any
    /// local save). Stored separately from `base` so external rebases cannot swap its snapshot.
    pub fn saved(&self) -> Option<(u64, DocumentSnapshot)> {
        self.shared
            .state
            .lock()
            .expect("editor journal")
            .last_saved
            .clone()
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

    /// Advances `state.base`'s observation sequence when `base` has identical stored fields
    /// and a strictly newer `observed_seq`, without disturbing pending drafts or `acknowledged`.
    /// Returns the resulting `state.base` when its stored fields still match `base`, or `None`
    /// if the journal has already moved to a different revision.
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

    /// Converts a first-save conflict on an unsaved document back into a retryable failure
    /// when conflict resolution finds no competing document in storage, keeping `state.base`
    /// unsaved so retry preserves the create-only database guard.
    pub fn reopen_unsaved_conflict_for_retry(&self) -> bool {
        let mut state = self.shared.state.lock().expect("editor journal");
        if !state.base.is_unsaved() || state.last_saved.is_some() {
            return false;
        }
        match std::mem::replace(&mut state.phase, JournalPhase::Clean) {
            JournalPhase::Conflicted { draft } => {
                state.phase = JournalPhase::Failed {
                    draft,
                    error: ServiceError::Conflict,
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

    /// Replaces a clean, pending, failed, or conflicted draft with a 3-way merged document
    /// rebased onto `base`, refusing if a save is currently in flight, a newer edit arrived,
    /// or the journal's base changed since `expected_base` was captured.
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

fn run(runtime: RuntimeHandle, shared: Arc<Shared>, mut events: mpsc::Sender<SaveEvent>) {
    loop {
        let (draft, base, stopping) = {
            let mut state = shared.state.lock().expect("editor journal");
            loop {
                match &state.phase {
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
                            };
                            break (saving_draft, state.base.clone(), state.stopped);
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
        let result = body.clone().and_then(|body| {
            runtime
                .save_document(SaveDocument { base, body })
                .and_then(|reply| block_on(reply.receive()))
        });
        // Before acknowledging, so a flushed save has its tasks written too.
        if let (Ok(snapshot), Ok(body)) = (&result, &body)
            && let Err(error) = super::tasks::sync(&runtime, snapshot, body)
        {
            tracing::error!(%error, "note tasks were not saved");
        }
        let event = {
            let mut state = shared.state.lock().expect("editor journal");
            let JournalPhase::Saving { in_flight, queued } =
                std::mem::replace(&mut state.phase, JournalPhase::Clean)
            else {
                unreachable!("worker must exit Saving");
            };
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
                Ok(snapshot) => SaveEvent::Saved {
                    revision: draft.revision,
                    snapshot,
                },
                Err(error) => SaveEvent::Failed(error),
            }
        };
        let failed = matches!(event, SaveEvent::Failed(_));
        let _ = block_on(events.send(event));
        if stopping && failed {
            return;
        }
    }
}

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop_runtime::{CancellationToken, Profile};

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
            // The registration lasts until the save thread lets go of the closed journal.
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
        // Stands in for the save worker thread that has not exited yet.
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
}
