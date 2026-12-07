use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anlg_listener_core::LiveTranscriptDelta;
use anlg_transcript::WordState;
use desktop_runtime::{Result, RuntimeHandle, ServiceError, Services};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use super::model::{MAX_TEXT, MAX_WORDS, failure, validate_delta};
use super::store;

const BATCH_WINDOW: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(20);
/// A channel whose final words trail the furthest channel's by more than this has gone quiet
/// rather than awaiting a response; capture treats 90 s without final words as a stall.
const CHANNEL_LAG_MS: i64 = 90_000;

type FinalEnds = Arc<Mutex<BTreeMap<i32, i64>>>;

struct Entry {
    delta: LiveTranscriptDelta,
    _permits: Vec<OwnedSemaphorePermit>,
}

enum Command {
    Delta(Entry),
    Flush(oneshot::Sender<Result<()>>),
}

struct Admission {
    mutex: tokio::sync::Mutex<()>,
    #[cfg(test)]
    on_worker_lock: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Admission {
    fn new() -> Self {
        Self {
            mutex: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            on_worker_lock: Mutex::new(None),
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
    retired: Arc<AtomicBool>,
    admission: Arc<Admission>,
    pending_entries: Arc<AtomicUsize>,
    drained: Arc<AtomicBool>,
    final_ends: FinalEnds,
}

impl Persistence {
    async fn spawn(runtime: &RuntimeHandle, transcript: Arc<str>) -> Result<Self> {
        runtime
            .submit(move |services| async move {
                let (sender, receiver) = mpsc::channel(16);
                let (error, state) = watch::channel(None);
                let retired = Arc::new(AtomicBool::new(false));
                let admission = Arc::new(Admission::new());
                let pending_entries = Arc::new(AtomicUsize::new(0));
                let drained = Arc::new(AtomicBool::new(false));
                let final_ends = FinalEnds::default();
                tokio::spawn(run(
                    services,
                    transcript,
                    receiver,
                    error,
                    retired.clone(),
                    admission.clone(),
                    pending_entries.clone(),
                    drained.clone(),
                    final_ends.clone(),
                ));
                Ok(Self {
                    sender,
                    words: Arc::new(Semaphore::new(MAX_WORDS)),
                    replacements: Arc::new(Semaphore::new(MAX_WORDS)),
                    text: Arc::new(Semaphore::new(MAX_TEXT)),
                    error: state,
                    retired,
                    admission,
                    pending_entries,
                    drained,
                    final_ends,
                })
            })?
            .receive()
            .await
    }

    pub async fn install(runtime: &RuntimeHandle, transcript: Arc<str>) -> Result<Self> {
        let handle = Self::spawn(runtime, transcript).await?;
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
        if self.retired.load(Ordering::Acquire) {
            return Err(ServiceError::Closed);
        }
        let _admission = self.admission.lock().await;
        if self.retired.load(Ordering::Acquire) {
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
        if self.retired.load(Ordering::Acquire) {
            return Err(ServiceError::Closed);
        }
        let _admission = self.admission.try_lock().map_err(|_| ServiceError::Busy)?;
        if self.retired.load(Ordering::Acquire) {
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

    /// Through when every channel's speech is durably journaled (shipping's
    /// `persisted_through_ms`, per channel): final words arrive per channel, so audio a slower
    /// channel hasn't finalized yet stays.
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
        self.retired.store(true, Ordering::Release);
    }

    async fn retire_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.drain_with_timeout(timeout).await
    }

    pub(crate) fn close_immediately(&self) {
        self.retired.store(true, Ordering::Release);
    }

    fn is_drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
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
                if self.retired.load(Ordering::Acquire)
                    && self.pending_entries.load(Ordering::Acquire) == 0
                {
                    self.drained.store(true, Ordering::Release);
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

#[derive(Default)]
struct GroupState {
    active: Vec<GroupMember>,
    draining: Vec<GroupMember>,
}

/// Owned membership lease in a [`PersistenceGroup`]. Dropping the lease closes admission and
/// frees its active-capture slot immediately so failed or aborted starts never leak capacity,
/// while preserving any still-undrained accepted writes in the group's bounded draining set.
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
                retired: Arc::new(AtomicBool::new(false)),
                admission: Arc::new(Admission::new()),
                pending_entries: Arc::new(AtomicUsize::new(0)),
                drained: Arc::new(AtomicBool::new(false)),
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
        self.group.release_lease(self.id, &self.persistence);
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
        match &result {
            Ok(()) if self.persistence.is_drained() => self.group.finish_retired(self.id),
            Ok(()) | Err(_) => self
                .group
                .move_to_draining(self.id, self.persistence.clone()),
        }
        result
    }
}

#[derive(Clone, Default)]
pub struct PersistenceGroup {
    state: Arc<Mutex<GroupState>>,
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

    async fn flush_all(&self) -> Result<()> {
        self.flush_all_with_timeout(FLUSH_TIMEOUT).await
    }

    pub(crate) async fn flush_all_with_timeout(&self, timeout: Duration) -> Result<()> {
        let (active, draining) = {
            let mut state = self.state.lock().map_err(failure)?;
            state
                .active
                .retain(|member| !member.persistence.is_drained());
            state
                .draining
                .retain(|member| !member.persistence.is_drained());
            let mut seen = HashSet::new();
            let active: Vec<GroupMember> = state
                .active
                .iter()
                .filter(|member| seen.insert(member.id))
                .cloned()
                .collect();
            let draining: Vec<GroupMember> = state
                .draining
                .iter()
                .filter(|member| seen.insert(member.id))
                .cloned()
                .collect();
            (active, draining)
        };
        let active_results = futures::future::join_all(
            active
                .into_iter()
                .map(|member| async move { member.persistence.flush_with_timeout(timeout).await }),
        )
        .await;
        let draining_results = futures::future::join_all(draining.into_iter().map(|member| {
            let group = self.clone();
            async move {
                let result = member.persistence.drain_with_timeout(timeout).await;
                if result.is_ok() && member.persistence.is_drained() {
                    group.prune_drained();
                }
                result
            }
        }))
        .await;
        let mut result = Ok(());
        for outcome in active_results.into_iter().chain(draining_results) {
            if let Err(error) = outcome {
                result = Err(error);
            }
        }
        result
    }

    pub async fn transcript(
        &self,
        runtime: &RuntimeHandle,
        transcript: Arc<str>,
    ) -> Result<PersistenceLease> {
        {
            let mut state = self.state.lock().map_err(failure)?;
            state
                .active
                .retain(|member| !member.persistence.is_drained());
            state
                .draining
                .retain(|member| !member.persistence.is_drained());
            if state.active.len() >= MAX_PERSISTENCE_MEMBERS
                || state.active.len() + state.draining.len() >= MAX_DRAINING_MEMBERS
            {
                return Err(ServiceError::Busy);
            }
        }
        let handle = Persistence::spawn(runtime, transcript).await?;
        let mut state = self.state.lock().map_err(failure)?;
        state
            .active
            .retain(|member| !member.persistence.is_drained());
        state
            .draining
            .retain(|member| !member.persistence.is_drained());
        if state.active.len() >= MAX_PERSISTENCE_MEMBERS
            || state.active.len() + state.draining.len() >= MAX_DRAINING_MEMBERS
        {
            handle.close_immediately();
            return Err(ServiceError::Busy);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        state.active.push(GroupMember {
            id,
            persistence: handle.clone(),
        });
        Ok(PersistenceLease {
            persistence: handle,
            group: self.clone(),
            id,
        })
    }

    fn finish_retired(&self, id: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .active
            .retain(|member| member.id != id && !member.persistence.is_drained());
        state
            .draining
            .retain(|member| member.id != id && !member.persistence.is_drained());
    }

    fn move_to_draining(&self, id: u64, persistence: Persistence) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .active
            .retain(|member| member.id != id && !member.persistence.is_drained());
        state
            .draining
            .retain(|member| !member.persistence.is_drained());
        if !persistence.is_drained()
            && !state.draining.iter().any(|member| member.id == id)
            && state.draining.len() < MAX_DRAINING_MEMBERS
        {
            state.draining.push(GroupMember { id, persistence });
        }
    }

    fn release_lease(&self, id: u64, persistence: &Persistence) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .active
            .retain(|member| member.id != id && !member.persistence.is_drained());
        state
            .draining
            .retain(|member| !member.persistence.is_drained());
        if persistence.needs_drain()
            && !state.draining.iter().any(|member| member.id == id)
            && state.draining.len() < MAX_DRAINING_MEMBERS
        {
            state.draining.push(GroupMember {
                id,
                persistence: persistence.clone(),
            });
        }
    }

    fn prune_drained(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .draining
            .retain(|member| !member.persistence.is_drained());
    }

    #[cfg(test)]
    pub(crate) fn draining_len(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .draining
            .retain(|member| !member.persistence.is_drained());
        state.draining.len()
    }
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

#[allow(clippy::too_many_arguments)]
async fn run(
    services: Services,
    transcript: Arc<str>,
    mut receiver: mpsc::Receiver<Command>,
    errors: watch::Sender<Option<ServiceError>>,
    retired: Arc<AtomicBool>,
    admission: Arc<Admission>,
    pending_entries: Arc<AtomicUsize>,
    drained: Arc<AtomicBool>,
    final_ends: FinalEnds,
) {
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
                let write = store::journal(&services, &transcript, &operation, &delta);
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
                    Err(error) => {
                        errors.send_replace(Some(error));
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                    }
                }
            }
        }
        drop(entries);
        if let Some(reply) = barrier {
            let result = async {
                for _ in 0..5 {
                    let snapshot = store::load(&services, transcript.clone()).await?;
                    match store::save(&services, snapshot).await {
                        Err(ServiceError::Conflict) => continue,
                        result => return result,
                    }
                }
                Err(ServiceError::Conflict)
            }
            .await;
            if let Err(error) = &result {
                errors.send_replace(Some(error.clone()));
            } else if retired.load(Ordering::Acquire)
                && let Ok(_admission) = admission.try_lock_worker()
                && pending_entries.load(Ordering::Acquire) == 0
            {
                drained.store(true, Ordering::Release);
            }
            let _ = reply.send(result);
        }
    }
}
