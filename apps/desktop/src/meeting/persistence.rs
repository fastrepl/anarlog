use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anlg_listener_core::LiveTranscriptDelta;
use anlg_transcript::WordState;
use desktop_runtime::{Result, RuntimeHandle, ServiceError, Services, SessionId};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use super::model::{MAX_TEXT, MAX_WORDS, failure, validate_delta};
use super::store;

const BATCH_WINDOW: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(20);
const CHANNEL_LAG_MS: i64 = 90_000;

type FinalEnds = Arc<Mutex<BTreeMap<i32, i64>>>;
type Discarded = Arc<Mutex<HashMap<SessionId, Deletion>>>;

struct Deletion {
    at: Arc<str>,
    confirmed: bool,
}

struct Entry {
    delta: LiveTranscriptDelta,
    _permits: Vec<OwnedSemaphorePermit>,
}

enum Command {
    Delta(Entry),
    Flush(oneshot::Sender<Result<()>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Phase {
    Accepting = 0,
    Retired = 1,
    Drained = 2,
}

pub(super) struct Admission {
    mutex: tokio::sync::Mutex<()>,
    phase: AtomicU8,
    #[cfg(test)]
    on_worker_lock: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            mutex: tokio::sync::Mutex::new(()),
            phase: AtomicU8::new(Phase::Accepting as u8),
            #[cfg(test)]
            on_worker_lock: Mutex::new(None),
        }
    }

    pub(super) fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Acquire) {
            0 => Phase::Accepting,
            1 => Phase::Retired,
            _ => Phase::Drained,
        }
    }

    pub(super) fn advance(&self, from: Phase, to: Phase) -> bool {
        use Phase::{Accepting, Drained, Retired};
        match (from, to) {
            (Accepting, Retired) | (Retired, Drained) => self
                .phase
                .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            (Accepting | Retired | Drained, Accepting | Retired | Drained) => {
                tracing::warn!(?from, ?to, "persistence phase only moves forward");
                false
            }
        }
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutex.lock().await
    }

    fn try_lock(
        &self,
    ) -> std::result::Result<tokio::sync::MutexGuard<'_, ()>, tokio::sync::TryLockError> {
        self.mutex.try_lock()
    }

    fn try_lock_worker(
        &self,
    ) -> std::result::Result<tokio::sync::MutexGuard<'_, ()>, tokio::sync::TryLockError> {
        let guard = self.mutex.try_lock()?;
        #[cfg(test)]
        if let Some(hook) = self
            .on_worker_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
        {
            hook();
        }
        Ok(guard)
    }
}

#[derive(Clone)]
pub struct Persistence {
    sender: mpsc::Sender<Command>,
    words: Arc<Semaphore>,
    replacements: Arc<Semaphore>,
    text: Arc<Semaphore>,
    pub error: watch::Receiver<Option<ServiceError>>,
    admission: Arc<Admission>,
    pending_entries: Arc<AtomicUsize>,
    final_ends: FinalEnds,
}

impl Persistence {
    async fn spawn(
        runtime: &RuntimeHandle,
        transcript: Arc<str>,
        discarded: Discarded,
    ) -> Result<Self> {
        runtime
            .submit(move |services| async move {
                let session = store::recording_session(&services, &transcript).await?;
                if let Some(session) = &session {
                    discarded
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(session);
                }
                let (sender, receiver) = mpsc::channel(16);
                let (error, state) = watch::channel(None);
                let admission = Arc::new(Admission::new());
                let pending_entries = Arc::new(AtomicUsize::new(0));
                let final_ends = FinalEnds::default();
                tokio::spawn(run(
                    services,
                    transcript,
                    session,
                    discarded,
                    receiver,
                    error,
                    admission.clone(),
                    pending_entries.clone(),
                    final_ends.clone(),
                ));
                Ok(Self {
                    sender,
                    words: Arc::new(Semaphore::new(MAX_WORDS)),
                    replacements: Arc::new(Semaphore::new(MAX_WORDS)),
                    text: Arc::new(Semaphore::new(MAX_TEXT)),
                    error: state,
                    admission,
                    pending_entries,
                    final_ends,
                })
            })?
            .receive()
            .await
    }

    pub async fn install(runtime: &RuntimeHandle, transcript: Arc<str>) -> Result<Self> {
        let handle = Self::spawn(runtime, transcript, Discarded::default()).await?;
        let flush = handle.clone();
        runtime
            .register_flush(Box::new(move || {
                Box::pin(async move { flush.flush().await })
            }))?
            .receive()
            .await?;
        Ok(handle)
    }

    pub async fn push(&self, mut delta: LiveTranscriptDelta) -> Result<()> {
        if self.admission.phase() != Phase::Accepting {
            return Err(ServiceError::Closed);
        }
        let _admission = self.admission.lock().await;
        if self.admission.phase() != Phase::Accepting {
            return Err(ServiceError::Closed);
        }
        validate_delta(&delta)?;
        delta.partials.clear();
        if delta.new_words.is_empty() && delta.replaced_ids.is_empty() {
            return Ok(());
        }
        let text = delta
            .new_words
            .iter()
            .map(|word| word.id.len() + word.text.len())
            .sum::<usize>()
            + delta.replaced_ids.iter().map(String::len).sum::<usize>();
        let mut permits = Vec::new();
        for (semaphore, size) in [
            (&self.text, text),
            (&self.words, delta.new_words.len()),
            (&self.replacements, delta.replaced_ids.len()),
        ] {
            permits.push(
                semaphore
                    .clone()
                    .acquire_many_owned(size as u32)
                    .await
                    .map_err(|_| ServiceError::Closed)?,
            );
        }
        let permit = self
            .sender
            .reserve()
            .await
            .map_err(|_| ServiceError::Closed)?;
        self.pending_entries.fetch_add(1, Ordering::AcqRel);
        permit.send(Command::Delta(Entry {
            delta,
            _permits: permits,
        }));
        Ok(())
    }

    pub fn try_push(&self, mut delta: LiveTranscriptDelta) -> Result<()> {
        if self.admission.phase() != Phase::Accepting {
            return Err(ServiceError::Closed);
        }
        let _admission = self.admission.try_lock().map_err(|_| ServiceError::Busy)?;
        if self.admission.phase() != Phase::Accepting {
            return Err(ServiceError::Closed);
        }
        validate_delta(&delta)?;
        delta.partials.clear();
        if delta.new_words.is_empty() && delta.replaced_ids.is_empty() {
            return Ok(());
        }
        let text = delta
            .new_words
            .iter()
            .map(|word| word.id.len() + word.text.len())
            .sum::<usize>()
            + delta.replaced_ids.iter().map(String::len).sum::<usize>();
        let mut permits = Vec::new();
        for (semaphore, size) in [
            (&self.text, text),
            (&self.words, delta.new_words.len()),
            (&self.replacements, delta.replaced_ids.len()),
        ] {
            permits.push(
                semaphore
                    .clone()
                    .try_acquire_many_owned(size as u32)
                    .map_err(|_| ServiceError::Busy)?,
            );
        }
        let permit = self.sender.try_reserve().map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => ServiceError::Busy,
            mpsc::error::TrySendError::Closed(_) => ServiceError::Closed,
        })?;
        self.pending_entries.fetch_add(1, Ordering::AcqRel);
        permit.send(Command::Delta(Entry {
            delta,
            _permits: permits,
        }));
        Ok(())
    }

    pub fn persisted_through(&self) -> i64 {
        let ends = self
            .final_ends
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match (ends.values().min(), ends.values().max()) {
            (Some(earliest), Some(latest)) => (*earliest).max(latest - CHANNEL_LAG_MS),
            _ => i64::MIN,
        }
    }

    pub async fn retire(&self) -> Result<()> {
        self.retire_with_timeout(FLUSH_TIMEOUT).await
    }

    async fn close_admission(&self) {
        let _admission = self.admission.lock().await;
        self.admission.advance(Phase::Accepting, Phase::Retired);
    }

    async fn retire_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.drain_with_timeout(timeout).await
    }

    pub(crate) fn close_immediately(&self) {
        self.admission.advance(Phase::Accepting, Phase::Retired);
    }

    fn is_drained(&self) -> bool {
        self.admission.phase() == Phase::Drained
    }

    fn needs_drain(&self) -> bool {
        if self.is_drained() {
            return false;
        }
        self.admission.try_lock().is_err() || self.pending_entries.load(Ordering::Acquire) > 0
    }

    pub async fn flush(&self) -> Result<()> {
        self.flush_with_timeout(FLUSH_TIMEOUT).await
    }

    async fn flush_with_timeout(&self, timeout: Duration) -> Result<()> {
        if self.is_drained() {
            return Ok(());
        }
        tokio::time::timeout(timeout, async {
            let (reply, receive) = oneshot::channel();
            self.sender
                .send(Command::Flush(reply))
                .await
                .map_err(|_| ServiceError::Closed)?;
            receive.await.map_err(|_| ServiceError::Closed)?
        })
        .await
        .map_err(|_| failure("Transcript flush timed out; journal and pending writes retained."))?
    }

    async fn drain_with_timeout(&self, timeout: Duration) -> Result<()> {
        if self.is_drained() {
            return Ok(());
        }
        self.close_immediately();
        tokio::time::timeout(timeout, async {
            self.close_admission().await;
            let (reply, receive) = oneshot::channel();
            self.sender
                .send(Command::Flush(reply))
                .await
                .map_err(|_| ServiceError::Closed)?;
            receive.await.map_err(|_| ServiceError::Closed)??;
            if !self.is_drained() {
                let _admission = self.admission.lock().await;
                if self.pending_entries.load(Ordering::Acquire) == 0 {
                    self.admission.advance(Phase::Retired, Phase::Drained);
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| failure("Transcript flush timed out; journal and pending writes retained."))?
    }

    #[cfg(test)]
    pub(crate) fn set_worker_admission_hook_for_test(&self, hook: Box<dyn Fn() + Send + Sync>) {
        *self
            .admission
            .on_worker_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) async fn acquire_all_words_for_test(&self) -> OwnedSemaphorePermit {
        self.words
            .clone()
            .acquire_many_owned(MAX_WORDS as u32)
            .await
            .unwrap()
    }

    #[cfg(test)]
    pub(crate) fn admission_is_locked_for_test(&self) -> bool {
        self.admission.try_lock().is_err()
    }

    #[cfg(test)]
    pub(crate) fn is_drained_for_test(&self) -> bool {
        self.is_drained()
    }
}

const MAX_PERSISTENCE_MEMBERS: usize = 16;
const MAX_DRAINING_MEMBERS: usize = 64;

#[derive(Clone)]
struct GroupMember {
    id: u64,
    persistence: Persistence,
}

pub struct PersistenceLease {
    persistence: Persistence,
    group: PersistenceGroup,
    id: u64,
}

impl PersistenceLease {
    pub fn handle(&self) -> Persistence {
        self.persistence.clone()
    }

    pub fn retirer(&self) -> PersistenceRetirer {
        PersistenceRetirer {
            persistence: self.persistence.clone(),
            group: self.group.clone(),
            id: self.id,
        }
    }

    pub async fn retire(&self) -> Result<()> {
        self.retirer().retire().await
    }

    #[cfg(test)]
    pub(crate) fn test_detached() -> Self {
        let (sender, _receiver) = mpsc::channel(1);
        let (_error_tx, error) = watch::channel(None);
        Self {
            persistence: Persistence {
                sender,
                words: Arc::new(Semaphore::new(MAX_WORDS)),
                replacements: Arc::new(Semaphore::new(MAX_WORDS)),
                text: Arc::new(Semaphore::new(MAX_TEXT)),
                error,
                admission: Arc::new(Admission::new()),
                pending_entries: Arc::new(AtomicUsize::new(0)),
                final_ends: FinalEnds::default(),
            },
            group: PersistenceGroup::default(),
            id: 0,
        }
    }
}

impl std::ops::Deref for PersistenceLease {
    type Target = Persistence;

    fn deref(&self) -> &Self::Target {
        &self.persistence
    }
}

impl Drop for PersistenceLease {
    fn drop(&mut self) {
        self.persistence.close_immediately();
        let keep = self.persistence.needs_drain();
        self.group.settle(self.id, &self.persistence, keep);
    }
}

#[derive(Clone)]
pub struct PersistenceRetirer {
    persistence: Persistence,
    group: PersistenceGroup,
    id: u64,
}

impl PersistenceRetirer {
    pub async fn retire(&self) -> Result<()> {
        self.retire_inner(FLUSH_TIMEOUT).await
    }

    #[cfg(test)]
    pub(crate) async fn retire_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.retire_inner(timeout).await
    }

    async fn retire_inner(&self, timeout: Duration) -> Result<()> {
        let result = self.persistence.retire_with_timeout(timeout).await;
        self.group.settle(self.id, &self.persistence, true);
        result
    }
}

#[derive(Clone, Default)]
pub struct PersistenceGroup {
    discarded: Discarded,
    members: Arc<Mutex<Vec<GroupMember>>>,
    next_id: Arc<AtomicU64>,
}

impl PersistenceGroup {
    pub async fn install(runtime: &RuntimeHandle) -> Result<Self> {
        let group = Self::default();
        let flush = group.clone();
        runtime
            .register_flush(Box::new(move || {
                Box::pin(async move { flush.flush_all().await })
            }))?
            .receive()
            .await?;
        Ok(group)
    }

    pub fn set_discarded(&self, sessions: &[SessionId], deleted_at: Option<Arc<str>>) {
        let mut discarded = self
            .discarded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for session in sessions {
            if let Some(deleted_at) = &deleted_at {
                discarded.insert(
                    session.clone(),
                    Deletion {
                        at: deleted_at.clone(),
                        confirmed: false,
                    },
                );
            } else {
                discarded.remove(session);
            }
        }
    }

    pub fn confirm_discarded(&self, sessions: &[SessionId]) {
        let mut discarded = self
            .discarded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for session in sessions {
            if let Some(deletion) = discarded.get_mut(session) {
                deletion.confirmed = true;
            }
        }
    }

    async fn flush_all(&self) -> Result<()> {
        self.flush_all_with_timeout(FLUSH_TIMEOUT).await
    }

    pub(crate) async fn flush_all_with_timeout(&self, timeout: Duration) -> Result<()> {
        let members = self.prune().clone();
        let results = futures::future::join_all(members.into_iter().map(|member| {
            let group = self.clone();
            async move {
                let mut live = Ok(());
                if member.persistence.admission.phase() == Phase::Accepting {
                    live = member.persistence.flush_with_timeout(timeout).await;
                    if member.persistence.admission.phase() == Phase::Accepting {
                        return live;
                    }
                }
                let result = member.persistence.drain_with_timeout(timeout).await;
                drop(group.prune());
                live.and(result)
            }
        }))
        .await;
        results.into_iter().rfind(Result::is_err).unwrap_or(Ok(()))
    }

    pub async fn transcript(
        &self,
        runtime: &RuntimeHandle,
        transcript: Arc<str>,
    ) -> Result<PersistenceLease> {
        if !has_room(&self.prune()) {
            return Err(ServiceError::Busy);
        }
        let handle = Persistence::spawn(runtime, transcript, self.discarded.clone()).await?;
        let mut members = self.prune();
        if !has_room(&members) {
            handle.close_immediately();
            return Err(ServiceError::Busy);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        members.push(GroupMember {
            id,
            persistence: handle.clone(),
        });
        Ok(PersistenceLease {
            persistence: handle,
            group: self.clone(),
            id,
        })
    }

    fn prune(&self) -> MutexGuard<'_, Vec<GroupMember>> {
        let mut members = self
            .members
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        members.retain(|member| !member.persistence.is_drained());
        members
    }

    fn settle(&self, id: u64, persistence: &Persistence, keep: bool) {
        let mut members = self.prune();
        members.retain(|member| member.id != id);
        if keep && !persistence.is_drained() {
            members.push(GroupMember {
                id,
                persistence: persistence.clone(),
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn draining_len(&self) -> usize {
        self.prune()
            .iter()
            .filter(|member| member.persistence.admission.phase() != Phase::Accepting)
            .count()
    }
}

fn has_room(members: &[GroupMember]) -> bool {
    let active = members
        .iter()
        .filter(|member| member.persistence.admission.phase() == Phase::Accepting)
        .count();
    active < MAX_PERSISTENCE_MEMBERS && members.len() < MAX_DRAINING_MEMBERS
}

pub fn coalesce(deltas: impl IntoIterator<Item = LiveTranscriptDelta>) -> LiveTranscriptDelta {
    let mut words = BTreeMap::new();
    let mut replacements = BTreeSet::new();
    for delta in deltas {
        for id in delta.replaced_ids {
            words.remove(&id);
            replacements.insert(id);
        }
        for word in delta.new_words {
            words.insert(word.id.clone(), word);
        }
    }
    let mut new_words: Vec<_> = words.into_values().collect();
    new_words.sort_by_key(|word| word.start_ms);
    LiveTranscriptDelta {
        new_words,
        replaced_ids: replacements.into_iter().collect(),
        partials: Vec::new(),
    }
}

async fn given_up_at_quit(
    services: &Services,
    transcript: &str,
    session: Option<&SessionId>,
    discarded: &Discarded,
) -> bool {
    let Some(session) = session else {
        return false;
    };
    if !services.shutdown_requested.is_cancelled() {
        return false;
    }
    let deleted_at = discarded
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(session)
        .filter(|deletion| deletion.confirmed)
        .map(|deletion| deletion.at.clone());
    let Some(deleted_at) = deleted_at else {
        return false;
    };
    matches!(
        store::was_note_deleted(services, transcript, session, &deleted_at).await,
        Ok(true)
    )
}

#[allow(clippy::too_many_arguments)]
async fn run(
    services: Services,
    transcript: Arc<str>,
    session: Option<SessionId>,
    discarded: Discarded,
    mut receiver: mpsc::Receiver<Command>,
    errors: watch::Sender<Option<ServiceError>>,
    admission: Arc<Admission>,
    pending_entries: Arc<AtomicUsize>,
    final_ends: FinalEnds,
) {
    let access = || {
        session
            .as_ref()
            .map_or_else(super::access::param, super::access::including)
    };
    let mut quitting = false;
    while let Some(first) = receiver.recv().await {
        let mut entries = Vec::new();
        let mut barrier = None;
        match first {
            Command::Delta(entry) => entries.push(entry),
            Command::Flush(reply) => barrier = Some(reply),
        }
        let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
        while barrier.is_none() {
            match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(Command::Delta(entry))) => entries.push(entry),
                Ok(Some(Command::Flush(reply))) => barrier = Some(reply),
                _ => break,
            }
        }
        if !entries.is_empty() {
            let entry_count = entries.len();
            let operation = uuid::Uuid::new_v4().to_string();
            let delta = coalesce(entries.iter_mut().map(|entry| {
                std::mem::replace(
                    &mut entry.delta,
                    LiveTranscriptDelta {
                        new_words: Vec::new(),
                        replaced_ids: Vec::new(),
                        partials: Vec::new(),
                    },
                )
            }));
            let mut backoff = Duration::from_millis(250);
            loop {
                let write = store::journal(&services, &transcript, &operation, &delta, access());
                tokio::pin!(write);
                let result = match tokio::time::timeout(WRITE_TIMEOUT, &mut write).await {
                    Ok(result) => result,
                    Err(_) => {
                        errors.send_replace(Some(failure(
                            "Transcript storage is stalled; waiting for the accepted write.",
                        )));
                        write.await
                    }
                };
                match result {
                    Ok(()) => {
                        errors.send_replace(None);
                        pending_entries.fetch_sub(entry_count, Ordering::Release);
                        let mut ends = final_ends
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        for word in &delta.new_words {
                            if word.state == WordState::Final {
                                let end = ends.entry(word.channel).or_insert(word.end_ms);
                                *end = (*end).max(word.end_ms);
                            }
                        }
                        break;
                    }
                    Err(_)
                        if given_up_at_quit(
                            &services,
                            &transcript,
                            session.as_ref(),
                            &discarded,
                        )
                        .await =>
                    {
                        tracing::info!("stopped saving words for a deleted note at quit");
                        pending_entries.fetch_sub(entry_count, Ordering::Release);
                        break;
                    }
                    Err(error) => {
                        errors.send_replace(Some(error));
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {
                                backoff = (backoff * 2).min(Duration::from_secs(5));
                            }
                            _ = services.shutdown_requested.cancelled(), if !quitting => {
                                quitting = true;
                                backoff = Duration::from_millis(250);
                            }
                        }
                    }
                }
            }
        }
        drop(entries);
        if let Some(reply) = barrier {
            let result = async {
                for _ in 0..5 {
                    let snapshot =
                        store::load_snapshot(&services, transcript.clone(), true, access()).await?;
                    match store::save_with_access(&services, snapshot, access()).await {
                        Err(ServiceError::Conflict) => continue,
                        result => return result,
                    }
                }
                Err(ServiceError::Conflict)
            }
            .await;
            let result = match result {
                Err(_)
                    if given_up_at_quit(&services, &transcript, session.as_ref(), &discarded)
                        .await =>
                {
                    Ok(())
                }
                result => result,
            };
            if let Err(error) = &result {
                errors.send_replace(Some(error.clone()));
            } else if admission.phase() == Phase::Retired
                && let Ok(_admission) = admission.try_lock_worker()
                && pending_entries.load(Ordering::Acquire) == 0
            {
                admission.advance(Phase::Retired, Phase::Drained);
            }
            let _ = reply.send(result);
        }
    }
}
