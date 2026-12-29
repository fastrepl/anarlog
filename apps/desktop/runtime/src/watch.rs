use std::{
    collections::{HashMap, HashSet},
    io,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, OnceLock, atomic::Ordering},
    time::Duration,
};

use anlg_db_core::Db;
use anlg_db_execute::DbExecutor;
use anlg_db_reactive::{
    DependencyAnalysis, DependencyTarget, LiveQueryRuntime, QueryEventSink,
    SubscriptionRegistration,
};
use futures::FutureExt;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::{
    CancellationToken, DocumentId, DocumentSnapshot, MAX_DOCUMENT_BYTES, Reply, Result,
    RuntimeHandle, ServiceError, Services, SessionId, WatchTarget, Work, types::failure,
};

pub const MAX_WATCH_ROWS: usize = 1000;
const OVERSIZED_SNAPSHOT: &str = "Watch snapshot exceeds row bound";
const WAITING_REFRESH: Duration = Duration::from_secs(2);

struct SizeBound(usize);

impl io::Write for SizeBound {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        if self.0 > MAX_DOCUMENT_BYTES {
            return Err(io::Error::other("Watch exceeds 16 MiB"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounded(rows: anlg_db_execute::Result<Vec<Value>>) -> Result<Vec<Value>> {
    let rows = rows.map_err(failure)?;
    if serde_json::to_writer(&mut SizeBound(0), &rows).is_err() {
        return Err(ServiceError::Unsupported("Result exceeds 16 MiB".into()));
    }
    Ok(rows)
}

struct SerializedWatch {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub(crate) struct WatchRegistry {
    runtime: LiveQueryRuntime<Sink>,
    ids: tokio::sync::Mutex<HashSet<String>>,
    serialized: tokio::sync::Mutex<HashMap<String, SerializedWatch>>,
    executor: tokio::runtime::Handle,
}

impl WatchRegistry {
    pub(crate) fn new(db: Arc<Db>) -> Self {
        Self {
            runtime: LiveQueryRuntime::new(db),
            ids: tokio::sync::Mutex::new(HashSet::new()),
            serialized: tokio::sync::Mutex::new(HashMap::new()),
            executor: tokio::runtime::Handle::current(),
        }
    }

    async fn unsubscribe(&self, id: &str) -> Result<()> {
        let serialized = self.serialized.lock().await.remove(id);
        if let Some(watch) = serialized {
            watch.stop.cancel();
            let _ = watch.task.await;
            return Ok(());
        }
        let mut ids = self.ids.lock().await;
        if ids.contains(id) {
            if self.runtime.dependency_analysis(id).await.is_some() {
                self.runtime.unsubscribe(id).await.map_err(failure)?;
            }
            ids.remove(id);
        }
        Ok(())
    }

    pub(crate) async fn close(&self) {
        let serialized: Vec<_> = {
            let mut serialized = self.serialized.lock().await;
            serialized.drain().map(|(_, watch)| watch).collect()
        };
        for watch in &serialized {
            watch.stop.cancel();
        }
        for watch in serialized {
            let _ = watch.task.await;
        }
        let mut ids = self.ids.lock().await;
        for id in ids.drain() {
            let _ = self.runtime.unsubscribe(&id).await;
        }
    }
}

#[derive(Clone, Debug)]
pub struct WatchSnapshot {
    pub sequence: u64,
    pub observed_seq: Option<u64>,
    pub rows: Arc<[Value]>,
}

#[derive(Clone)]
struct Sink {
    snapshots: watch::Sender<WatchSnapshot>,
    errors: mpsc::Sender<ServiceError>,
    terminal_error: Arc<Mutex<Option<ServiceError>>>,
    metrics: Arc<crate::metrics::Metrics>,
    invalidate_on_refresh: bool,
    accepted: Arc<OnceLock<bool>>,
}

impl QueryEventSink for Sink {
    fn send_result(&self, rows: Vec<Value>) -> std::result::Result<(), String> {
        if self.snapshots.receiver_count() == 0 {
            return Err("Watch receiver closed".into());
        }
        let mut size = SizeBound(0);
        if rows.len() > MAX_WATCH_ROWS || serde_json::to_writer(&mut size, &rows).is_err() {
            let error = ServiceError::Unsupported(
                "Watch exceeds 1000 rows or 16 MiB; paginate the query".into(),
            );
            *self.terminal_error.lock().map_err(|e| e.to_string())? = Some(error);
            self.snapshots
                .send_modify(|snapshot| snapshot.sequence += 1);
            return Err(OVERSIZED_SNAPSHOT.into());
        }
        self.snapshots.send_if_modified(|snapshot| {
            if !self.invalidate_on_refresh
                && snapshot.sequence > 0
                && snapshot.rows.as_ref() == rows.as_slice()
            {
                return false;
            }
            self.metrics.snapshot_count.fetch_add(1, Ordering::Relaxed);
            self.metrics
                .snapshot_rows
                .fetch_add(rows.len() as u64, Ordering::Relaxed);
            self.metrics
                .snapshot_bytes
                .fetch_add(size.0 as u64, Ordering::Relaxed);
            snapshot.sequence += 1;
            snapshot.rows = rows.into();
            true
        });
        Ok(())
    }

    fn send_error(&self, error: String) -> std::result::Result<(), String> {
        if !*self.accepted.get_or_init(|| false) {
            return Ok(());
        }
        let error = ServiceError::Failed(error.into());
        if self.errors.try_send(error.clone()).is_err() {
            *self.terminal_error.lock().map_err(|e| e.to_string())? = Some(error);
            self.snapshots
                .send_modify(|snapshot| snapshot.sequence += 1);
            return Err("Watch error queue overflow; subscription terminated".into());
        }
        self.snapshots
            .send_modify(|snapshot| snapshot.sequence += 1);
        Ok(())
    }
}

pub struct QueryWatch {
    pub registration: SubscriptionRegistration,
    pub snapshots: watch::Receiver<WatchSnapshot>,
    pub errors: mpsc::Receiver<ServiceError>,
    terminal_error: Arc<Mutex<Option<ServiceError>>>,
    refreshes: Option<watch::Receiver<u64>>,
    registry: Arc<WatchRegistry>,
    open: bool,
    slot: Option<OwnedSemaphorePermit>,
}

impl QueryWatch {
    pub fn opened_oversized(error: &ServiceError) -> bool {
        matches!(error, ServiceError::Failed(message) if message.ends_with(OVERSIZED_SNAPSHOT))
    }

    pub fn follows_changes(&self) -> bool {
        self.slot.is_none()
            || matches!(
                self.registration.analysis,
                DependencyAnalysis::Reactive { .. }
            )
    }

    pub fn terminal_error(&self) -> Option<ServiceError> {
        self.terminal_error
            .lock()
            .ok()
            .and_then(|error| error.clone())
    }

    pub async fn unsubscribe(mut self) -> Result<()> {
        if !std::mem::take(&mut self.open) {
            return Ok(());
        }
        let slot = self.slot.take();
        let registry = self.registry.clone();
        let id = self.registration.id.clone();
        match self
            .registry
            .executor
            .spawn(async move {
                let result = registry.unsubscribe(&id).await;
                drop(slot);
                result
            })
            .await
        {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => Err(failure(error)),
        }
    }
}

impl Drop for QueryWatch {
    fn drop(&mut self) {
        if !std::mem::take(&mut self.open) {
            return;
        }
        let slot = self.slot.take();
        let registry = self.registry.clone();
        let id = self.registration.id.clone();
        self.registry.executor.spawn(async move {
            let _ = registry.unsubscribe(&id).await;
            drop(slot);
        });
    }
}

#[derive(Clone, Debug)]
pub enum DocumentWatchEvent {
    Present(DocumentSnapshot),
    Absent { observed_seq: Option<u64> },
}

impl DocumentWatchEvent {
    pub fn observed_seq(&self) -> Option<u64> {
        match self {
            Self::Present(snapshot) => snapshot.observed_seq,
            Self::Absent { observed_seq } => *observed_seq,
        }
    }

    pub fn into_snapshot(self) -> Option<DocumentSnapshot> {
        match self {
            Self::Present(snapshot) => Some(snapshot),
            Self::Absent { .. } => None,
        }
    }
}

fn decode_document_snapshot(snapshot: &WatchSnapshot) -> Result<DocumentWatchEvent> {
    match snapshot.rows.first().cloned() {
        Some(row) => {
            let mut document: DocumentSnapshot = serde_json::from_value(row).map_err(failure)?;
            document.observed_seq = snapshot.observed_seq;
            Ok(DocumentWatchEvent::Present(document))
        }
        None => Ok(DocumentWatchEvent::Absent {
            observed_seq: snapshot.observed_seq,
        }),
    }
}

pub struct DocumentWatch(pub QueryWatch);

impl DocumentWatch {
    pub fn snapshot(&self) -> Result<DocumentWatchEvent> {
        let snapshot = self.0.snapshots.borrow().clone();
        if let Some(error) = self.0.terminal_error() {
            return Err(error);
        }
        decode_document_snapshot(&snapshot)
    }

    pub fn snapshot_and_update(&mut self) -> Result<DocumentWatchEvent> {
        let snapshot = self.0.snapshots.borrow_and_update().clone();
        if let Some(error) = self.0.terminal_error() {
            return Err(error);
        }
        decode_document_snapshot(&snapshot)
    }

    pub fn refresh_count(&self) -> u64 {
        self.0
            .refreshes
            .as_ref()
            .map_or(0, |refreshes| *refreshes.borrow())
    }

    pub async fn wait_for_refresh_after(&mut self, after: u64) -> Result<u64> {
        let refreshes = self.0.refreshes.as_mut().ok_or(ServiceError::Unsupported(
            "Refresh barrier is only available for serialized document watches".into(),
        ))?;
        loop {
            let current = *refreshes.borrow_and_update();
            if current > after {
                return Ok(current);
            }
            refreshes
                .changed()
                .await
                .map_err(|_| ServiceError::Closed)?;
        }
    }

    pub async fn unsubscribe(self) -> Result<()> {
        self.0.unsubscribe().await
    }
}

async fn refresh_serialized_watch(
    services: &Services,
    target: &WatchTarget,
    table: &'static str,
    last_table_seq: u64,
    sql: &str,
    params: &[Value],
    stop: &CancellationToken,
    snapshots: &watch::Sender<WatchSnapshot>,
    refreshes: &watch::Sender<u64>,
    errors: &mpsc::Sender<ServiceError>,
    terminal_error: &Arc<Mutex<Option<ServiceError>>>,
) -> (bool, u64) {
    if stop.is_cancelled() || snapshots.is_closed() {
        return (false, last_table_seq);
    }
    let current_table_seq = services
        .db
        .change_notifier()
        .latest_table_seq(table)
        .unwrap_or(0);
    match services
        .executor
        .execute(sql.to_owned(), params.to_vec())
        .await
    {
        Ok(rows) => {
            if stop.is_cancelled() || snapshots.is_closed() {
                return (false, last_table_seq);
            }
            let mut size = SizeBound(0);
            if rows.len() > MAX_WATCH_ROWS || serde_json::to_writer(&mut size, &rows).is_err() {
                let error = ServiceError::Unsupported(
                    "Watch exceeds 1000 rows or 16 MiB; paginate the query".into(),
                );
                if let Ok(mut guard) = terminal_error.lock() {
                    *guard = Some(error);
                }
                snapshots.send_modify(|snapshot| snapshot.sequence += 1);
                refreshes.send_modify(|count| *count += 1);
                return (false, last_table_seq.max(current_table_seq));
            }
            let latest_target_seq = services.latest_observation_for(target);
            snapshots.send_if_modified(|snapshot| {
                let rows_changed =
                    snapshot.sequence == 0 || snapshot.rows.as_ref() != rows.as_slice();
                let table_changed = current_table_seq > last_table_seq;
                let has_newer_target_observation = snapshot
                    .observed_seq
                    .is_some_and(|observed| latest_target_seq > observed);
                if !rows_changed && !(table_changed && has_newer_target_observation) {
                    return false;
                }
                services
                    .metrics
                    .snapshot_count
                    .fetch_add(1, Ordering::Relaxed);
                services
                    .metrics
                    .snapshot_rows
                    .fetch_add(rows.len() as u64, Ordering::Relaxed);
                services
                    .metrics
                    .snapshot_bytes
                    .fetch_add(size.0 as u64, Ordering::Relaxed);
                snapshot.sequence += 1;
                snapshot.observed_seq =
                    Some(services.stamp_watch_observation(target, &rows, rows_changed));
                snapshot.rows = rows.into();
                true
            });
            refreshes.send_modify(|count| *count += 1);
            (true, last_table_seq.max(current_table_seq))
        }
        Err(error) => {
            let error = ServiceError::Failed(error.to_string().into());
            if errors.try_send(error.clone()).is_err() {
                if let Ok(mut guard) = terminal_error.lock() {
                    *guard = Some(error);
                }
                snapshots.send_modify(|snapshot| snapshot.sequence += 1);
                refreshes.send_modify(|count| *count += 1);
                return (false, last_table_seq);
            }
            snapshots.send_modify(|snapshot| snapshot.sequence += 1);
            refreshes.send_modify(|count| *count += 1);
            (true, last_table_seq)
        }
    }
}

impl RuntimeHandle {
    pub fn watch_document(&self, id: SessionId) -> Result<Reply<QueryWatch>> {
        self.watch_serialized_table_query(
            "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL ORDER BY CASE WHEN id = ? THEN 0 ELSE 1 END, created_at, id LIMIT 1".into(),
            vec![serde_json::json!(id), serde_json::json!(id)],
            "session_documents",
            WatchTarget::Session(id),
        )
    }

    pub fn watch_document_by_id(&self, id: DocumentId) -> Result<Reply<QueryWatch>> {
        self.watch_serialized_table_query(
            "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = ? AND deleted_at IS NULL".into(),
            vec![serde_json::json!(id)],
            "session_documents",
            WatchTarget::Document(id),
        )
    }

    pub fn watch_library(&self) -> Result<Reply<QueryWatch>> {
        self.watch_query_policy(
            "SELECT id, updated_at,
                EXISTS(SELECT 1 FROM tags LIMIT 1) AS has_tags,
                EXISTS(SELECT 1 FROM session_tags LIMIT 1) AS has_session_tags,
                EXISTS(SELECT 1 FROM session_documents LIMIT 1) AS has_documents,
                EXISTS(SELECT 1 FROM transcripts LIMIT 1) AS has_transcripts,
                EXISTS(SELECT 1 FROM session_attachments LIMIT 1) AS has_attachments,
                EXISTS(SELECT 1 FROM session_participants LIMIT 1) AS has_participants,
                EXISTS(SELECT 1 FROM events LIMIT 1) AS has_events,
                EXISTS(SELECT 1 FROM calendars LIMIT 1) AS has_calendars,
                EXISTS(SELECT 1 FROM session_meeting_kinds LIMIT 1) AS has_meeting_kinds
             FROM sessions WHERE deleted_at IS NULL ORDER BY updated_at DESC, id DESC LIMIT 1"
                .into(),
            vec![],
            true,
            false,
        )
    }

    pub fn watch_query(&self, sql: String, params: Vec<Value>) -> Result<Reply<QueryWatch>> {
        self.watch_query_policy(sql, params, false, false)
    }

    pub fn follow_query(&self, sql: String, params: Vec<Value>) -> Result<Reply<QueryWatch>> {
        self.watch_query_policy(sql, params, false, true)
    }

    pub fn watch_changes(&self, sql: String, params: Vec<Value>) -> Result<Reply<QueryWatch>> {
        self.watch_query_policy(sql, params, true, false)
    }

    pub fn read_rows(&self, sql: String, params: Vec<Value>) -> Result<Reply<Vec<Value>>> {
        self.read(
            crate::CancellationToken::new(),
            move |services| async move { bounded(services.executor.execute(sql, params).await) },
        )
    }

    pub fn read_display_rows(
        &self,
        cancel: crate::CancellationToken,
        sql: String,
        params: Vec<Value>,
        text_column: &'static str,
    ) -> Result<Reply<Vec<Value>>> {
        self.read(cancel, move |services| async move {
            bounded(
                services
                    .executor
                    .execute_for_display(sql, params, text_column)
                    .await,
            )
        })
    }

    fn watch_serialized_table_query(
        &self,
        sql: String,
        params: Vec<Value>,
        table: &'static str,
        target: WatchTarget,
    ) -> Result<Reply<QueryWatch>> {
        self.submit(move |services| async move {
            let watch_slots = services.watch_slots.clone();
            let mut slot = watch_slots.clone().try_acquire_owned().ok();
            let interest = services.register_watch_target(target.clone());
            let mut change_rx = services.db.change_notifier().subscribe();
            let initial_table_seq = services
                .db
                .change_notifier()
                .latest_table_seq(table)
                .unwrap_or(0);
            let initial_rows = services
                .executor
                .execute(sql.clone(), params.clone())
                .await
                .map_err(failure)?;
            let mut size = SizeBound(0);
            if initial_rows.len() > MAX_WATCH_ROWS
                || serde_json::to_writer(&mut size, &initial_rows).is_err()
            {
                return Err(ServiceError::Unsupported(
                    "Watch exceeds 1000 rows or 16 MiB; paginate the query".into(),
                ));
            }
            let initial_seq = services.stamp_watch_observation(&target, &initial_rows, true);
            services
                .metrics
                .snapshot_count
                .fetch_add(1, Ordering::Relaxed);
            services
                .metrics
                .snapshot_rows
                .fetch_add(initial_rows.len() as u64, Ordering::Relaxed);
            services
                .metrics
                .snapshot_bytes
                .fetch_add(size.0 as u64, Ordering::Relaxed);
            let (snapshots, receiver) = watch::channel(WatchSnapshot {
                sequence: 0,
                observed_seq: None,
                rows: Arc::from([]),
            });
            snapshots.send_modify(|snapshot| {
                snapshot.sequence = 1;
                snapshot.observed_seq = Some(initial_seq);
                snapshot.rows = initial_rows.into();
            });
            let (refreshes_tx, refreshes_rx) = watch::channel(0_u64);
            let (errors, error_receiver) = mpsc::channel(8);
            let terminal_error = Arc::new(Mutex::new(None));
            let id = Uuid::new_v4().to_string();
            let registration = SubscriptionRegistration {
                id: id.clone(),
                analysis: DependencyAnalysis::Reactive {
                    targets: HashSet::from([DependencyTarget::Table(table.to_owned())]),
                },
            };
            let stop = CancellationToken::new();
            let registry = services.watches.clone();
            let task = {
                let stop = stop.clone();
                let terminal_error = terminal_error.clone();
                let background_database = services.background_database.clone();
                registry.executor.spawn(async move {
                    let _interest = interest;
                    let mut last_table_seq = initial_table_seq;
                    loop {
                        let triggered = tokio::select! {
                            biased;
                            _ = stop.cancelled() => break,
                            _ = snapshots.closed() => break,
                            change = change_rx.recv() => match change {
                                Ok(change) => {
                                    change.table.eq_ignore_ascii_case(table)
                                        && change.seq > last_table_seq
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => true,
                                Err(broadcast::error::RecvError::Closed) => break,
                            },
                        };
                        if !triggered {
                            continue;
                        }
                        let delay = if slot.is_some() {
                            Duration::from_millis(10)
                        } else {
                            WAITING_REFRESH
                        };
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => break,
                            _ = snapshots.closed() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                        if slot.is_none() {
                            slot = watch_slots.clone().try_acquire_owned().ok();
                        }
                        while matches!(
                            change_rx.try_recv(),
                            Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_))
                        ) {}
                        let permit = tokio::select! {
                            biased;
                            _ = stop.cancelled() => break,
                            _ = snapshots.closed() => break,
                            permit = background_database.reserve() => match permit {
                                Ok(permit) => permit,
                                Err(_) => break,
                            },
                        };
                        let target_work = target.clone();
                        let sql = sql.clone();
                        let params = params.clone();
                        let stop_work = stop.clone();
                        let snapshots_work = snapshots.clone();
                        let refreshes_work = refreshes_tx.clone();
                        let errors_work = errors.clone();
                        let terminal_error_work = terminal_error.clone();
                        let (done_tx, done_rx) = oneshot::channel::<(bool, u64)>();
                        let work: Work = Box::new(move |services| {
                            Box::pin(async move {
                                let outcome = AssertUnwindSafe(refresh_serialized_watch(
                                    &services,
                                    &target_work,
                                    table,
                                    last_table_seq,
                                    &sql,
                                    &params,
                                    &stop_work,
                                    &snapshots_work,
                                    &refreshes_work,
                                    &errors_work,
                                    &terminal_error_work,
                                ))
                                .catch_unwind()
                                .await
                                .unwrap_or((false, last_table_seq));
                                let _ = done_tx.send(outcome);
                            })
                        });
                        permit.send(work);
                        match done_rx.await {
                            Ok((true, next_table_seq)) => last_table_seq = next_table_seq,
                            Ok((false, _)) | Err(_) => break,
                        }
                    }
                })
            };
            registry
                .serialized
                .lock()
                .await
                .insert(id, SerializedWatch { stop, task });
            Ok(QueryWatch {
                registration,
                snapshots: receiver,
                errors: error_receiver,
                terminal_error,
                refreshes: Some(refreshes_rx),
                registry,
                open: true,
                slot: None,
            })
        })
    }

    fn watch_query_policy(
        &self,
        sql: String,
        params: Vec<Value>,
        invalidate_on_refresh: bool,
        wait_for_slot: bool,
    ) -> Result<Reply<QueryWatch>> {
        self.submit(move |services| async move {
            let slot = services.watch_slots.clone().try_acquire_owned().ok();
            if slot.is_none() && !wait_for_slot {
                return Err(ServiceError::Busy);
            }
            let (snapshots, receiver) = watch::channel(WatchSnapshot {
                sequence: 0,
                observed_seq: None,
                rows: Arc::from([]),
            });
            let (errors, error_receiver) = mpsc::channel(8);
            let terminal_error = Arc::new(Mutex::new(None));
            let registry = services.watches.clone();
            let sink = Sink {
                snapshots,
                errors,
                terminal_error: terminal_error.clone(),
                metrics: services.metrics.clone(),
                invalidate_on_refresh,
                accepted: Arc::new(OnceLock::from(true)),
            };
            let registration = if slot.is_some() {
                let registration = registry
                    .runtime
                    .subscribe(sql, params, sink)
                    .await
                    .map_err(failure)?;
                registry.ids.lock().await.insert(registration.id.clone());
                registration
            } else {
                let changes = services.db.change_notifier().subscribe();
                let rows = services
                    .executor
                    .execute(sql.clone(), params.clone())
                    .await
                    .map_err(failure)?;
                sink.send_result(rows).map_err(failure)?;
                let registration = SubscriptionRegistration {
                    id: Uuid::new_v4().to_string(),
                    analysis: DependencyAnalysis::NonReactive {
                        reason: "waiting for a watch slot".into(),
                    },
                };
                let stop = CancellationToken::new();
                let task = registry.executor.spawn(follow_without_slot(
                    registry.clone(),
                    services.executor,
                    services.background_database,
                    services.watch_slots,
                    sql,
                    params,
                    sink,
                    changes,
                    stop.clone(),
                ));
                registry
                    .serialized
                    .lock()
                    .await
                    .insert(registration.id.clone(), SerializedWatch { stop, task });
                registration
            };
            Ok(QueryWatch {
                registration,
                snapshots: receiver,
                errors: error_receiver,
                terminal_error,
                refreshes: None,
                registry,
                open: true,
                slot,
            })
        })
    }
}

async fn follow_without_slot<C: Clone>(
    registry: Arc<WatchRegistry>,
    executor: DbExecutor,
    background_database: mpsc::Sender<Work>,
    watch_slots: Arc<Semaphore>,
    sql: String,
    params: Vec<Value>,
    sink: Sink,
    mut changes: broadcast::Receiver<C>,
    stop: CancellationToken,
) {
    let snapshots = sink.snapshots.clone();
    let ended = async {
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = snapshots.closed() => {}
        }
    };
    tokio::pin!(ended);
    let mut retry = false;
    loop {
        if !retry {
            tokio::select! {
                biased;
                _ = &mut ended => return,
                change = changes.recv() => if matches!(change, Err(broadcast::error::RecvError::Closed)) {
                    return;
                },
            }
        }
        tokio::select! {
            biased;
            _ = &mut ended => return,
            _ = tokio::time::sleep(WAITING_REFRESH) => {}
        }
        while matches!(
            changes.try_recv(),
            Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_))
        ) {}
        if let Ok(_slot) = watch_slots.clone().try_acquire_owned() {
            let accepted = Arc::new(OnceLock::new());
            let live = Sink {
                accepted: accepted.clone(),
                ..sink.clone()
            };
            let permit = tokio::select! {
                biased;
                _ = &mut ended => return,
                permit = background_database.reserve() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let (done, registered) = oneshot::channel();
            let (sql, params) = (sql.clone(), params.clone());
            permit.send(Box::new(move |services| {
                Box::pin(async move {
                    let _ = done.send(services.watches.runtime.subscribe(sql, params, live).await);
                })
            }));
            if let Ok(Ok(registration)) = registered.await {
                let reactive = matches!(registration.analysis, DependencyAnalysis::Reactive { .. });
                let promoted = *accepted.get_or_init(|| reactive);
                if promoted {
                    ended.as_mut().await;
                }
                let _ = registry.runtime.unsubscribe(&registration.id).await;
                if promoted {
                    return;
                }
            }
        }
        match executor.execute(sql.clone(), params.clone()).await {
            Ok(rows) => {
                retry = false;
                if sink.send_result(rows).is_err() {
                    return;
                }
            }
            Err(error) => {
                if !retry {
                    tracing::warn!(%error, "open note refresh failed; retrying");
                }
                retry = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_empty_refresh_does_not_overtake_terminal_error_notification() {
        let (snapshots, mut receiver) = watch::channel(WatchSnapshot {
            sequence: 0,
            observed_seq: None,
            rows: Arc::from([]),
        });
        let (errors, _errors) = mpsc::channel(8);
        let sink = Sink {
            snapshots,
            errors,
            terminal_error: Arc::new(Mutex::new(None)),
            metrics: Arc::new(crate::metrics::Metrics::default()),
            invalidate_on_refresh: false,
            accepted: Arc::new(OnceLock::from(true)),
        };
        sink.send_result(vec![]).unwrap();
        assert_eq!(receiver.borrow_and_update().sequence, 1);
        sink.send_result(vec![]).unwrap();
        assert!(!receiver.has_changed().unwrap());
        assert_eq!(sink.metrics.snapshot_count.load(Ordering::Relaxed), 1);
        assert!(
            sink.send_result(vec![serde_json::json!({
                "title": "x".repeat(MAX_DOCUMENT_BYTES)
            })])
            .is_err()
        );
        assert!(receiver.has_changed().unwrap());
        assert!(matches!(
            *sink.terminal_error.lock().unwrap(),
            Some(ServiceError::Unsupported(_))
        ));
        assert!(receiver.borrow().rows.is_empty());
    }

    #[tokio::test]
    async fn unpolled_unsubscribe_does_not_block_subsequent_watches() {
        use std::task::{Context, Poll, Waker};

        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(crate::Profile {
            database: dir.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let watch = runtime
            .watch_query("SELECT id FROM sessions".into(), vec![])
            .unwrap()
            .receive()
            .await
            .unwrap();
        let registry = watch.registry.clone();
        let guard = registry.ids.lock().await;
        let mut unsub = Box::pin(watch.unsubscribe());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(unsub.as_mut().poll(&mut cx), Poll::Pending));
        drop(guard);

        let next = tokio::time::timeout(
            Duration::from_secs(3),
            runtime
                .watch_query("SELECT id FROM sessions".into(), vec![])
                .unwrap()
                .receive(),
        )
        .await
        .expect("unpolled unsubscribe must not stall subsequent watch registrations")
        .unwrap();
        next.unsubscribe().await.unwrap();
        drop(unsub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_waiting_watch_survives_a_failed_promotion_and_releases_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(crate::Profile {
            database: dir.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let execute = async |statements: &'static [&'static str]| {
            runtime
                .submit(move |services| async move {
                    for sql in statements {
                        services
                            .executor
                            .execute((*sql).into(), vec![])
                            .await
                            .map_err(failure)?;
                    }
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        };
        execute(&[
            "CREATE TABLE probe (id TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL)",
            "INSERT INTO probe (id, value) VALUES ('p', 'before')",
        ])
        .await;
        let services = runtime
            .submit(|services| async move { Ok(services) })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let (promotions, mut promotion) = mpsc::channel::<Work>(1);
        let (snapshots, mut receiver) = watch::channel(WatchSnapshot {
            sequence: 0,
            observed_seq: None,
            rows: Arc::from([]),
        });
        let (errors, mut error_receiver) = mpsc::channel(8);
        let stop = CancellationToken::new();
        let follower = tokio::spawn(follow_without_slot(
            services.watches.clone(),
            services.executor.clone(),
            promotions,
            slots.clone(),
            "SELECT value FROM probe".into(),
            vec![],
            Sink {
                snapshots,
                errors,
                terminal_error: Arc::new(Mutex::new(None)),
                metrics: services.metrics.clone(),
                invalidate_on_refresh: false,
                accepted: Arc::new(OnceLock::from(true)),
            },
            services.db.change_notifier().subscribe(),
            stop.clone(),
        ));

        execute(&[
            "ALTER TABLE probe RENAME TO hidden",
            "UPDATE hidden SET value = 'after'",
        ])
        .await;
        let failing = promotion.recv().await.unwrap();
        assert_eq!(slots.available_permits(), 0);
        failing(services.clone()).await;
        drop(slots.acquire().await.unwrap());

        let recovering = promotion.recv().await.unwrap();
        assert!(error_receiver.try_recv().is_err());
        execute(&["ALTER TABLE hidden RENAME TO probe"]).await;
        recovering(services.clone()).await;
        receiver
            .wait_for(|snapshot| {
                snapshot
                    .rows
                    .first()
                    .is_some_and(|row| row["value"] == "after")
            })
            .await
            .unwrap();
        execute(&["UPDATE probe SET value = 'live'"]).await;
        receiver
            .wait_for(|snapshot| snapshot.rows[0]["value"] == "live")
            .await
            .unwrap();
        assert_eq!(slots.available_permits(), 0);

        stop.cancel();
        follower.await.unwrap();
        assert_eq!(slots.available_permits(), 1);
        runtime.shutdown().await.unwrap();
    }
}
