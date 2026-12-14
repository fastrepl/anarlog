#![forbid(unsafe_code)]

mod abandon;
pub mod deeplink;
mod library;
mod metrics;
mod queue;
mod search;
mod shutdown;
mod startup;
mod types;
pub mod updater;
mod watch;

use std::{
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use anlg_db_core::Db;
use anlg_db_execute::DbExecutor;
use futures::{FutureExt, future::BoxFuture};
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc, oneshot, watch as state};
pub use tokio_util::sync::CancellationToken;

pub use abandon::shielded;
pub use anlg_db_core::report_cloudsync_initialization_failures;
pub use anlg_search_core::{
    CreatedAtFilter, HighlightRange, SearchDocument, SearchFilters, SearchHit, SearchOptions,
    SearchRequest, SearchResult, Snippet, escape_literal_query,
};
pub use library::has_note_body_content;
pub use metrics::RuntimeMetrics;
pub use shutdown::ShutdownPhase;
pub use types::*;
pub use watch::{DocumentWatch, DocumentWatchEvent, MAX_WATCH_ROWS, QueryWatch, WatchSnapshot};

pub const QUEUE_CAPACITY: usize = 64;
pub const DATABASE_POOL_SIZE: u32 = 1;
pub const SERVICE_CAPACITY: usize = 16;
pub const MAX_WATCHES: usize = 32;
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Profile {
    pub database: PathBuf,
}

/// How startup treats a profile that another app may also open.
#[derive(Clone, Debug, Default)]
pub struct Startup {
    /// How long to wait for another process to release the profile's locks; zero refuses at
    /// once.
    pub lock_wait: Duration,
    /// Apply a pending reset the shipping app requested, instead of refusing to open.
    pub apply_reset: bool,
    /// Notes, recordings and attachments; `vault` beside the database when unset.
    pub vault: Option<PathBuf>,
    /// The shipping channel whose data this is; its app holds its running lock while it runs.
    pub channel: Option<String>,
    /// Recorded in the vault, a channel's data folder, once its library opens; kept from the
    /// first launch that does.
    pub takeover: Option<anlg_desktop_identity::takeover::Takeover>,
}

impl Startup {
    /// The shipping app's data in place. Its update relaunch starts this app before the
    /// replaced one has exited, so its locks are waited for.
    pub fn shipping(vault: PathBuf, identifier: &str) -> Self {
        Self {
            lock_wait: Duration::from_secs(60),
            apply_reset: true,
            vault: Some(vault),
            channel: Some(identifier.to_owned()),
            takeover: None,
        }
    }
}

/// What a starting runtime is doing, for a long-load notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupStatus {
    Opening,
    /// Another process holds the profile, such as the app an update is replacing.
    WaitingForLock,
    /// Migration `current` of `total` is running.
    Migrating {
        current: usize,
        total: usize,
    },
    /// Refused: the shipping app has yet to move notes from an older storage folder.
    UnfinishedMove(anlg_desktop_identity::vault::UnfinishedMove),
}

#[derive(Clone, Debug)]
pub enum RuntimeState {
    Starting,
    Ready,
    Draining,
    Flushing,
    Delayed(ShutdownPhase),
    Closed(Result<()>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum WatchTarget {
    Document(DocumentId),
    Session(SessionId),
}

#[derive(Default)]
struct DocumentObservationTracker {
    next_seq: u64,
    unscoped_seq: u64,
    watched_documents: HashMap<DocumentId, (usize, u64)>,
    watched_sessions: HashMap<SessionId, (usize, u64)>,
}

impl DocumentObservationTracker {
    fn next_seq(&mut self) -> u64 {
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("document observation sequence exhausted");
        self.next_seq
    }

    fn record_document(&mut self, document_id: &DocumentId, seq: u64) {
        if let Some((_, latest)) = self.watched_documents.get_mut(document_id) {
            *latest = (*latest).max(seq);
        }
    }

    fn record_session(&mut self, session_id: &SessionId, seq: u64) {
        if let Some((_, latest)) = self.watched_sessions.get_mut(session_id) {
            *latest = (*latest).max(seq);
        }
    }
}

pub(crate) struct WatchInterestGuard {
    tracker: Arc<Mutex<DocumentObservationTracker>>,
    target: WatchTarget,
}

impl Drop for WatchInterestGuard {
    fn drop(&mut self) {
        if let Ok(mut tracker) = self.tracker.lock() {
            match &self.target {
                WatchTarget::Document(id) => {
                    if let Some((refs, _)) = tracker.watched_documents.get_mut(id) {
                        *refs = refs.saturating_sub(1);
                        if *refs == 0 {
                            tracker.watched_documents.remove(id);
                        }
                    }
                }
                WatchTarget::Session(id) => {
                    if let Some((refs, _)) = tracker.watched_sessions.get_mut(id) {
                        *refs = refs.saturating_sub(1);
                        if *refs == 0 {
                            tracker.watched_sessions.remove(id);
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct Services {
    pub db: Arc<Db>,
    pub executor: DbExecutor,
    /// Notes, recordings and attachments.
    pub vault: Arc<PathBuf>,
    /// Cancelled as soon as shutdown starts; background jobs should stop and durable producers
    /// should not start new work.
    pub shutdown_requested: CancellationToken,
    /// Cancelled when the shutdown service-grace window elapses; durable producers with in-flight
    /// I/O should cancel it and persist a terminal outcome through `Services::submit` before the
    /// final abort deadline.
    pub shutdown_cutoff: CancellationToken,
    database: mpsc::Sender<Command>,
    background_database: mpsc::Sender<Work>,
    watch_slots: Arc<Semaphore>,
    watches: Arc<watch::WatchRegistry>,
    metrics: Arc<metrics::Metrics>,
    library: Arc<tokio::sync::Mutex<library::Cache>>,
    search: Arc<search::SearchService>,
    document_observations: Arc<Mutex<DocumentObservationTracker>>,
}

type Work = Box<dyn FnOnce(Services) -> BoxFuture<'static, ()> + Send>;
pub type FlushParticipant = Box<dyn FnOnce() -> BoxFuture<'static, Result<()>> + Send>;

enum Command {
    Work(Work),
    Register(shutdown::Participant, oneshot::Sender<Result<()>>),
}

impl Services {
    /// Assigns a strictly increasing observation sequence number scoped to a document and its
    /// owning session so unrelated document writes do not trigger unchanged-row watch publishes.
    pub fn observe_document(&self, document_id: &DocumentId, session_id: &SessionId) -> u64 {
        let mut tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        let seq = tracker.next_seq();
        tracker.record_document(document_id, seq);
        tracker.record_session(session_id, seq);
        seq
    }

    pub(crate) fn observe_document_absence(
        &self,
        document_id: &DocumentId,
        session_id: Option<&SessionId>,
    ) -> u64 {
        let mut tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        let seq = tracker.next_seq();
        tracker.record_document(document_id, seq);
        if let Some(session_id) = session_id {
            tracker.record_session(session_id, seq);
        }
        seq
    }

    pub(crate) fn observe_session_absence(&self, session_id: &SessionId) -> u64 {
        let mut tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        let seq = tracker.next_seq();
        tracker.record_session(session_id, seq);
        let default_note_id = DocumentId(session_id.0.clone());
        tracker.record_document(&default_note_id, seq);
        seq
    }

    pub(crate) fn register_watch_target(&self, target: WatchTarget) -> WatchInterestGuard {
        let mut tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        match &target {
            WatchTarget::Document(id) => {
                let entry = tracker
                    .watched_documents
                    .entry(id.clone())
                    .or_insert((0, 0));
                entry.0 += 1;
            }
            WatchTarget::Session(id) => {
                let entry = tracker.watched_sessions.entry(id.clone()).or_insert((0, 0));
                entry.0 += 1;
            }
        }
        WatchInterestGuard {
            tracker: self.document_observations.clone(),
            target,
        }
    }

    pub(crate) fn latest_observation_for(&self, target: &WatchTarget) -> u64 {
        let tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        let target_seq = match target {
            WatchTarget::Document(id) => tracker
                .watched_documents
                .get(id)
                .map_or(0, |(_, latest)| *latest),
            WatchTarget::Session(id) => tracker
                .watched_sessions
                .get(id)
                .map_or(0, |(_, latest)| *latest),
        };
        target_seq.max(tracker.unscoped_seq)
    }

    pub(crate) fn stamp_watch_observation(
        &self,
        target: &WatchTarget,
        rows: &[Value],
        record_external: bool,
    ) -> u64 {
        let mut tracker = self
            .document_observations
            .lock()
            .expect("document observations lock");
        let seq = tracker.next_seq();
        if record_external {
            match target {
                WatchTarget::Document(id) => tracker.record_document(id, seq),
                WatchTarget::Session(id) => tracker.record_session(id, seq),
            }
            if let Some(row) = rows.first() {
                if let Some(id) = row.get("id").and_then(Value::as_str) {
                    tracker.record_document(&DocumentId(id.into()), seq);
                }
                if let Some(session_id) = row.get("session_id").and_then(Value::as_str) {
                    tracker.record_session(&SessionId(session_id.into()), seq);
                }
            }
        }
        seq
    }

    /// Database work for an accepted service job. Unlike `RuntimeHandle::submit`, it is still
    /// accepted while shutdown drains service jobs, so a job that finishes then can record its
    /// outcome; the database queue closes once every service job has ended. A database job
    /// must not await it: the queue runs one job at a time.
    pub fn submit<T, F, Fut>(&self, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let permit = self
            .database
            .try_reserve()
            .map_err(|error| queue_error(&self.metrics, error))?;
        let (work, reply) = job(&self.metrics, work);
        self.metrics.admit();
        permit.send(Command::Work(work));
        Ok(reply)
    }

    /// Low-priority database work for internal background tasks (such as search projection).
    /// Serialized on the same single-connection database loop without consuming user queue slots.
    pub(crate) fn submit_background<T, F, Fut>(&self, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let permit = self
            .background_database
            .try_reserve()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ServiceError::Busy,
                mpsc::error::TrySendError::Closed(_) => ServiceError::Closed,
            })?;
        let (tx, rx) = oneshot::channel();
        let work: Work = Box::new(move |services| {
            Box::pin(async move {
                let result = AssertUnwindSafe(async move { work(services).await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err(types::failure("Background database work panicked")));
                let _ = tx.send(result);
            })
        });
        permit.send(work);
        Ok(Reply(rx))
    }
}

pub struct Reply<T>(oneshot::Receiver<Result<T>>);

impl<T> Reply<T> {
    pub async fn receive(self) -> Result<T> {
        self.0.await.map_err(|_| ServiceError::Closed)?
    }
}

#[derive(Clone)]
pub struct RuntimeHandle {
    sender: mpsc::Sender<Command>,
    service_sender: mpsc::Sender<Work>,
    admission: Arc<Mutex<bool>>,
    shutdown_requested: CancellationToken,
    state: state::Receiver<RuntimeState>,
    startup: state::Receiver<StartupStatus>,
    metrics: Arc<metrics::Metrics>,
    _owner: Arc<Owner>,
}

/// Requests shutdown once the last handle is dropped. `Services` keeps its own database sender so
/// draining service jobs can still record, so the channel no longer closes when handles go away.
struct Owner(CancellationToken);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl RuntimeHandle {
    pub fn start(profile: Profile) -> std::io::Result<(Self, Reply<()>)> {
        Self::start_with(profile, Startup::default())
    }

    pub fn start_with(profile: Profile, startup: Startup) -> std::io::Result<(Self, Reply<()>)> {
        Self::start_with_limits(profile, startup, queue::ShutdownLimits::default())
    }

    pub(crate) fn start_with_limits(
        profile: Profile,
        startup: Startup,
        shutdown_limits: queue::ShutdownLimits,
    ) -> std::io::Result<(Self, Reply<()>)> {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (background_database, background_receiver) = mpsc::channel(8);
        let (service_sender, service_receiver) = mpsc::channel(SERVICE_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (state_tx, state) = state::channel(RuntimeState::Starting);
        let (status_tx, status) = state::channel(StartupStatus::Opening);
        let shutdown_requested = CancellationToken::new();
        let handle = Self {
            sender,
            service_sender,
            admission: Arc::new(Mutex::new(true)),
            shutdown_requested: shutdown_requested.clone(),
            state,
            startup: status,
            metrics: Arc::new(metrics::Metrics::default()),
            _owner: Arc::new(Owner(shutdown_requested.clone())),
        };
        let worker_metrics = handle.metrics.clone();
        let database = handle.sender.clone();
        std::thread::Builder::new()
            .name("anarlog-runtime".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let error = types::failure(error);
                        let _ = ready_tx.send(Err(error.clone()));
                        state_tx.send_replace(RuntimeState::Closed(Err(error)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let startup = async {
                        // Quitting while another process holds the profile ends the wait, and
                        // nothing is opened or reset; a migration, once started, is never cut.
                        let lease = tokio::select! {
                            biased;
                            () = shutdown_requested.cancelled() => return Ok(None),
                            lease = startup::ProfileLease::acquire(&profile, &startup, || {
                                status_tx.send_replace(StartupStatus::WaitingForLock);
                            }) => lease?,
                        };
                        status_tx.send_replace(StartupStatus::Opening);
                        if let Some(pending) = startup::unfinished_move(&startup) {
                            let error = ServiceError::Unsupported(pending.to_string().into());
                            status_tx.send_replace(StartupStatus::UnfinishedMove(pending));
                            return Err(error);
                        }
                        startup::check_reset(&profile, &startup)?;
                        let db = startup::open(&profile, |status| {
                            status_tx.send_replace(status);
                        })
                        .await?;
                        startup::record_takeover(&startup);
                        let vault = Arc::new(startup.vault.clone().unwrap_or_else(|| {
                            let parent = profile.database.parent().unwrap_or(&profile.database);
                            std::fs::canonicalize(parent)
                                .unwrap_or_else(|_| parent.to_path_buf())
                                .join("vault")
                        }));
                        let search = Arc::new(search::SearchService::new(vault.clone()));
                        if let Err(error) = search.try_register().await {
                            tracing::warn!(
                                %error,
                                "deferred search index registration to background indexer"
                            );
                        }
                        Ok::<_, ServiceError>(Some((
                            lease,
                            Services {
                                executor: DbExecutor::new(db.clone()),
                                vault,
                                watches: Arc::new(watch::WatchRegistry::new(db.clone())),
                                metrics: worker_metrics,
                                library: Arc::new(tokio::sync::Mutex::new(
                                    library::Cache::new(&profile.database).await?,
                                )),
                                search,
                                document_observations: Arc::new(Mutex::new(
                                    DocumentObservationTracker::default(),
                                )),
                                db,
                                database,
                                background_database,
                                watch_slots: Arc::new(Semaphore::new(MAX_WATCHES)),
                                shutdown_requested,
                                shutdown_cutoff: CancellationToken::new(),
                            },
                        )))
                    }
                    .await;
                    match startup {
                        Ok(Some((lease, services))) => {
                            state_tx.send_replace(RuntimeState::Ready);
                            let _ = ready_tx.send(Ok(()));
                            let result = queue::run_with_limits(
                                receiver,
                                background_receiver,
                                service_receiver,
                                services,
                                &state_tx,
                                shutdown_limits,
                            )
                            .await;
                            drop(lease);
                            state_tx.send_replace(RuntimeState::Closed(result));
                        }
                        Ok(None) => {
                            let _ = ready_tx.send(Err(ServiceError::Closed));
                            state_tx.send_replace(RuntimeState::Closed(Ok(())));
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error.clone()));
                            state_tx.send_replace(RuntimeState::Closed(Err(error)));
                        }
                    }
                });
                runtime.shutdown_timeout(Duration::from_millis(250));
            })?;
        Ok((handle, Reply(ready_rx)))
    }

    pub fn state(&self) -> state::Receiver<RuntimeState> {
        self.state.clone()
    }

    pub fn startup(&self) -> state::Receiver<StartupStatus> {
        self.startup.clone()
    }

    pub fn metrics(&self) -> RuntimeMetrics {
        self.metrics.snapshot()
    }

    /// Accepted work runs even when its reply is dropped. Use cancellation only for reads.
    pub fn submit<T, F, Fut>(&self, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let (work, reply) = job(&self.metrics, work);
        self.enqueue(Command::Work(work))?;
        Ok(reply)
    }

    /// Independent bounded jobs; durable producers must observe shutdown and finish persisting
    /// through `Services::submit`.
    pub fn service<T, F, Fut>(&self, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let admission = self.admission.lock().map_err(types::failure)?;
        if !*admission {
            return Err(ServiceError::Closed);
        }
        self.ensure_ready()?;
        let permit = self
            .service_sender
            .try_reserve()
            .map_err(|error| queue_error(&self.metrics, error))?;
        let (work, reply) = job(&self.metrics, work);
        self.metrics.admit();
        permit.send(work);
        Ok(reply)
    }

    /// A network job with nothing local to finish: quit drops it at once instead of granting it
    /// the shutdown grace, except while it is inside `shielded`.
    pub fn abandonable_service<T, F, Fut>(&self, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.service(move |services| {
            abandon::abandon_on_shutdown(services.shutdown_requested.clone(), work(services))
        })
    }

    pub fn read<T, F, Fut>(&self, cancellation: CancellationToken, work: F) -> Result<Reply<T>>
    where
        T: Send + 'static,
        F: FnOnce(Services) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.submit(move |services| async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(ServiceError::Cancelled),
                result = work(services) => result,
            }
        })
    }

    pub fn search(
        &self,
        req: SearchRequest,
        cancel: CancellationToken,
    ) -> Result<Reply<SearchResult>> {
        self.service(move |services| async move { search::search(&services, req, cancel).await })
    }

    pub fn sync_search(&self) -> Result<Reply<()>> {
        self.service(|services| async move { search::sync_now(&services).await })
    }

    pub fn register_flush(&self, participant: FlushParticipant) -> Result<Reply<()>> {
        self.register_shutdown(ShutdownPhase::ApplicationState, participant)
    }

    /// FIFO barrier for already-admitted database work. Does not cancel late writes.
    pub fn flush(&self) -> Result<Reply<()>> {
        self.submit(|_| async { Ok(()) })
    }

    /// Draining belongs to the runtime, so dropping a waiter cannot interrupt it.
    pub async fn shutdown(&self) -> Result<()> {
        {
            let mut admission = self.admission.lock().map_err(types::failure)?;
            *admission = false;
            self.shutdown_requested.cancel();
        }
        let mut state = self.state.clone();
        loop {
            if let RuntimeState::Closed(result) = state.borrow_and_update().clone() {
                return result;
            }
            state.changed().await.map_err(|_| ServiceError::Closed)?;
        }
    }

    fn enqueue(&self, command: Command) -> Result<()> {
        let admission = self.admission.lock().map_err(types::failure)?;
        if !*admission {
            return Err(ServiceError::Closed);
        }
        self.ensure_ready()?;
        let permit = self
            .sender
            .try_reserve()
            .map_err(|error| queue_error(&self.metrics, error))?;
        if matches!(command, Command::Work(_)) {
            self.metrics.admit();
        }
        permit.send(command);
        Ok(())
    }

    fn ensure_ready(&self) -> Result<()> {
        match &*self.state.borrow() {
            RuntimeState::Ready => Ok(()),
            RuntimeState::Starting => {
                self.metrics.busy.fetch_add(1, Ordering::Relaxed);
                Err(ServiceError::Busy)
            }
            _ => Err(ServiceError::Closed),
        }
    }
}

fn queue_error(metrics: &metrics::Metrics, error: mpsc::error::TrySendError<()>) -> ServiceError {
    match error {
        mpsc::error::TrySendError::Full(_) => {
            metrics.busy.fetch_add(1, Ordering::Relaxed);
            ServiceError::Busy
        }
        mpsc::error::TrySendError::Closed(_) => ServiceError::Closed,
    }
}

fn job<T, F, Fut>(metrics: &Arc<metrics::Metrics>, work: F) -> (Work, Reply<T>)
where
    T: Send + 'static,
    F: FnOnce(Services) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let enqueued = Instant::now();
    let metrics = metrics.clone();
    (
        Box::new(move |services| {
            Box::pin(async move {
                metrics.start(enqueued.elapsed());
                let started = Instant::now();
                let result = AssertUnwindSafe(async move { work(services).await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err(types::failure("Runtime operation panicked")));
                metrics.complete(started.elapsed(), result.is_err());
                if matches!(result, Err(ServiceError::Cancelled)) {
                    metrics.cancelled.fetch_add(1, Ordering::Relaxed);
                }
                let _ = tx.send(result);
            })
        }),
        Reply(rx),
    )
}

#[cfg(test)]
mod shutdown_tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[tokio::test]
    async fn an_abandonable_job_that_ignores_shutdown_does_not_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (started_tx, started_rx) = oneshot::channel();
        let job = runtime
            .abandonable_service(move |_| async move {
                let _ = started_tx.send(());
                futures::future::pending::<Result<()>>().await
            })
            .unwrap();
        started_rx.await.unwrap();

        let started = Instant::now();
        runtime.shutdown().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "quit must not grant an abandonable job the shutdown grace"
        );
        assert!(matches!(job.receive().await, Err(ServiceError::Cancelled)));
    }

    #[tokio::test]
    async fn hung_service_job_aborts_after_grace_while_accepted_db_writes_persist() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            database: dir.path().join("library.sqlite"),
        };
        let (runtime, ready) = RuntimeHandle::start_with_limits(
            profile.clone(),
            Startup::default(),
            queue::ShutdownLimits {
                service_grace: Duration::from_millis(80),
                service_finalize_grace: Duration::from_millis(40),
                abort_drain_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        let (started_tx, started_rx) = oneshot::channel();
        let _hung = runtime
            .service(move |_| async move {
                let _ = started_tx.send(());
                futures::future::pending::<Result<()>>().await
            })
            .unwrap();
        started_rx.await.unwrap();

        let note_reply = runtime
            .create_note("Must persist past hung service".into())
            .unwrap();

        let shutdown_result = tokio::time::timeout(Duration::from_secs(3), runtime.shutdown())
            .await
            .expect("shutdown must not hang on an unresponsive service job");
        assert!(
            shutdown_result.is_ok(),
            "an abandoned service job must not fail the drain: {shutdown_result:?}"
        );
        note_reply
            .receive()
            .await
            .expect("accepted DB write must finish before shutdown closes");

        let (reopened, reopened_ready) = RuntimeHandle::start(profile).unwrap();
        reopened_ready.receive().await.unwrap();
        let library = reopened
            .library(Default::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(library.items.len(), 1);
        assert_eq!(
            library.items[0].title.as_ref(),
            "Must persist past hung service"
        );
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_queued_service_job_dropped_at_the_cutoff_closes_without_failing_the_drain() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start_with_limits(
            Profile {
                database: dir.path().join("library.sqlite"),
            },
            Startup::default(),
            queue::ShutdownLimits {
                service_grace: Duration::from_millis(80),
                service_finalize_grace: Duration::from_millis(40),
                abort_drain_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        let mut stalled = Vec::new();
        for _ in 0..4 {
            let (started_tx, started_rx) = oneshot::channel();
            stalled.push(
                runtime
                    .service(move |_| async move {
                        let _ = started_tx.send(());
                        futures::future::pending::<Result<()>>().await
                    })
                    .unwrap(),
            );
            started_rx.await.unwrap();
        }
        let queued = runtime.service(|_| async { Ok(()) }).unwrap();

        let shutdown_result = tokio::time::timeout(Duration::from_secs(3), runtime.shutdown())
            .await
            .expect("shutdown must not hang on stalled service jobs");
        assert!(
            shutdown_result.is_ok(),
            "dropping a queued service job must not fail the drain: {shutdown_result:?}"
        );
        assert!(matches!(queued.receive().await, Err(ServiceError::Closed)));
        for reply in stalled {
            assert!(reply.receive().await.is_err());
        }
    }

    #[tokio::test]
    async fn hung_shutdown_phase_participant_emits_delayed_then_caps_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            database: dir.path().join("library.sqlite"),
        };
        let (runtime, ready) = RuntimeHandle::start_with_limits(
            profile.clone(),
            Startup::default(),
            queue::ShutdownLimits {
                phase_budget_override: Some(Duration::from_millis(50)),
                phase_cap_extension_override: Some(Duration::from_millis(80)),
                abort_drain_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        let (release_blocking_tx, release_blocking_rx) = std::sync::mpsc::channel::<()>();
        runtime
            .register_shutdown(
                ShutdownPhase::ApplicationState,
                Box::new(move || {
                    Box::pin(async move {
                        let _ = release_blocking_rx.recv();
                        Ok(())
                    })
                }),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        let stop_services_ran = Arc::new(AtomicBool::new(false));
        let stop_flag = stop_services_ran.clone();
        runtime
            .register_shutdown(
                ShutdownPhase::StopServices,
                Box::new(move || {
                    Box::pin(async move {
                        stop_flag.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                }),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let mut state_rx = runtime.state();
        let observed_delayed = Arc::new(AtomicBool::new(false));
        let delayed_flag = observed_delayed.clone();
        let observer = tokio::spawn(async move {
            loop {
                if matches!(
                    *state_rx.borrow_and_update(),
                    RuntimeState::Delayed(ShutdownPhase::ApplicationState)
                ) {
                    delayed_flag.store(true, Ordering::SeqCst);
                }
                if matches!(*state_rx.borrow(), RuntimeState::Closed(_)) {
                    break;
                }
                if state_rx.changed().await.is_err() {
                    break;
                }
            }
        });

        let shutdown_result = tokio::time::timeout(Duration::from_secs(3), runtime.shutdown())
            .await
            .expect("shutdown must cap blocking phase participants instead of stalling forever");
        let _ = release_blocking_tx.send(());
        let _ = observer.await;
        assert!(shutdown_result.is_err());
        assert!(observed_delayed.load(Ordering::SeqCst));
        assert!(
            stop_services_ran.load(Ordering::SeqCst),
            "later shutdown phases must still run after an earlier phase hits its hard cap"
        );

        let (reopened, reopened_ready) = RuntimeHandle::start(profile).unwrap();
        reopened_ready
            .receive()
            .await
            .expect("profile lease must be released after capped shutdown");
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn service_job_observing_shutdown_cutoff_persists_before_abort() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            database: dir.path().join("library.sqlite"),
        };
        let (runtime, ready) = RuntimeHandle::start_with_limits(
            profile.clone(),
            Startup::default(),
            queue::ShutdownLimits {
                service_grace: Duration::from_millis(60),
                service_finalize_grace: Duration::from_millis(400),
                ..Default::default()
            },
        )
        .unwrap();
        ready.receive().await.unwrap();

        let (started_tx, started_rx) = oneshot::channel();
        let job = runtime
            .service(move |services| async move {
                let _ = started_tx.send(());
                services.shutdown_cutoff.cancelled().await;
                services
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(
                                "INSERT INTO sessions (id,title,kind) VALUES ('cutoff','Cutoff persisted','note')".into(),
                                vec![],
                            )
                            .await
                            .map(|_| ())
                            .map_err(types::failure)
                    })?
                    .receive()
                    .await
            })
            .unwrap();
        started_rx.await.unwrap();

        tokio::time::timeout(Duration::from_secs(3), runtime.shutdown())
            .await
            .expect("cooperative shutdown cutoff must complete cleanly")
            .expect("cooperative service job should finish within finalize grace");
        job.receive().await.unwrap();

        let (reopened, reopened_ready) = RuntimeHandle::start(profile).unwrap();
        reopened_ready.receive().await.unwrap();
        let library = reopened
            .library(Default::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(library.items.len(), 1);
        assert_eq!(library.items[0].title.as_ref(), "Cutoff persisted");
        reopened.shutdown().await.unwrap();
    }
}
