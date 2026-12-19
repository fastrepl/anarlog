use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::{DetectEvent, InstalledApp};

use super::WorkerSignal;
use super::app::diff_apps;

pub(super) struct DetectorState {
    pub(super) last_state: bool,
    emitted_state: bool,
    last_change: Instant,
    debounce_duration: Duration,
    pending_change: Option<PendingMicChange>,
    active_apps: Vec<InstalledApp>,
}

struct PendingMicChange {
    apps: Option<Vec<InstalledApp>>,
    emit_at: Instant,
}

impl DetectorState {
    fn new() -> Self {
        Self {
            last_state: false,
            emitted_state: false,
            last_change: Instant::now(),
            debounce_duration: Duration::from_millis(500),
            pending_change: None,
            active_apps: Vec::new(),
        }
    }

    fn reconcile_apps(&mut self, apps: Vec<InstalledApp>) -> Vec<DetectEvent> {
        let events = diff_apps(&self.active_apps, &apps);
        self.active_apps = apps;
        events
    }

    fn record_edge(
        &mut self,
        new_state: bool,
        apps: Option<Vec<InstalledApp>>,
        now: Instant,
    ) -> Vec<DetectEvent> {
        self.last_state = new_state;
        if new_state == self.emitted_state {
            self.pending_change = None;
            return apps.map_or_else(Vec::new, |apps| self.reconcile_apps(apps));
        }

        if now.saturating_duration_since(self.last_change) < self.debounce_duration {
            self.pending_change = Some(PendingMicChange {
                apps,
                emit_at: self.last_change + self.debounce_duration,
            });
            return Vec::new();
        }

        self.commit_edge(apps, now)
    }

    fn commit_edge(&mut self, apps: Option<Vec<InstalledApp>>, now: Instant) -> Vec<DetectEvent> {
        self.emitted_state = self.last_state;
        self.last_change = now;
        self.pending_change = None;
        if self.emitted_state {
            apps.map_or_else(Vec::new, |apps| self.reconcile_apps(apps))
        } else {
            vec![DetectEvent::MicStopped(std::mem::take(
                &mut self.active_apps,
            ))]
        }
    }

    fn flush_pending(&mut self, now: Instant) -> Vec<DetectEvent> {
        if let Some(pending) = self
            .pending_change
            .take_if(|pending| now >= pending.emit_at)
        {
            self.commit_edge(pending.apps, now)
        } else {
            Vec::new()
        }
    }

    fn seed(&mut self, state: bool, now: Instant) {
        self.last_state = state;
        self.emitted_state = state;
        self.last_change = now;
        self.pending_change = None;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WatchMode {
    #[default]
    Listening,
    Polling(PollReason),
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PollReason {
    StateUnavailable,
    DeviceListStale,
    ListenerAddFailed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ContextRetention {
    #[default]
    Released,
    Leaked,
    Retained,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum WatchEvent {
    StateRead,
    Poll(PollReason),
    Synced { orphaned: bool },
    DeviceGone,
    Stop,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Watch {
    pub(super) mode: WatchMode,
    pub(super) retention: ContextRetention,
}

impl Watch {
    fn apply(&mut self, event: WatchEvent, callbacks_active: &AtomicBool) {
        use {PollReason::*, WatchEvent as E, WatchMode::*};
        self.mode = match (self.mode, event) {
            (_, E::Stop) => {
                callbacks_active.store(false, Ordering::SeqCst);
                Off
            }
            (mode, E::DeviceGone) => mode,
            (Off, _) => {
                tracing::debug!(?event, "mic_watch_event_after_stop");
                Off
            }
            (mode, E::Poll(reason)) => mode.max(Polling(reason)),
            (Polling(DeviceListStale), E::Synced { .. }) => Polling(StateUnavailable),
            (Polling(StateUnavailable), E::StateRead) => Listening,
            (mode, E::StateRead | E::Synced { .. }) => mode,
        };
        self.retention = self.retention.max(match event {
            E::DeviceGone => ContextRetention::Leaked,
            E::Synced { orphaned: true } => ContextRetention::Retained,
            _ => ContextRetention::Released,
        });
    }
}

pub(super) struct SharedContext {
    pub(super) callback: Arc<Mutex<crate::DetectCallback>>,
    pub(super) input_devices: Arc<Mutex<Vec<cidre::core_audio::Device>>>,
    refresh_lock: Arc<Mutex<()>>,
    sync_lock: Arc<Mutex<()>>,
    pub(super) state: Arc<Mutex<DetectorState>>,
    pub(super) polling_active: Arc<AtomicBool>,
    watch: Arc<Mutex<Watch>>,
    listener_callbacks_active: Arc<AtomicBool>,
    worker_signal: Option<mpsc::SyncSender<WorkerSignal>>,
}

impl SharedContext {
    #[cfg(test)]
    pub(super) fn new(callback: crate::DetectCallback) -> Self {
        Self::new_inner(callback, None)
    }

    pub(super) fn with_worker_signal(
        callback: crate::DetectCallback,
        worker_signal: mpsc::SyncSender<WorkerSignal>,
    ) -> Self {
        Self::new_inner(callback, Some(worker_signal))
    }

    fn new_inner(
        callback: crate::DetectCallback,
        worker_signal: Option<mpsc::SyncSender<WorkerSignal>>,
    ) -> Self {
        Self {
            callback: Arc::new(Mutex::new(callback)),
            input_devices: Arc::new(Mutex::new(Vec::new())),
            refresh_lock: Arc::new(Mutex::new(())),
            sync_lock: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(DetectorState::new())),
            polling_active: Arc::new(AtomicBool::new(false)),
            watch: Arc::new(Mutex::new(Watch::default())),
            listener_callbacks_active: Arc::new(AtomicBool::new(true)),
            worker_signal,
        }
    }

    pub(super) fn clone_shared(&self) -> Self {
        Self {
            callback: self.callback.clone(),
            input_devices: self.input_devices.clone(),
            refresh_lock: self.refresh_lock.clone(),
            sync_lock: self.sync_lock.clone(),
            state: self.state.clone(),
            polling_active: self.polling_active.clone(),
            watch: self.watch.clone(),
            listener_callbacks_active: self.listener_callbacks_active.clone(),
            worker_signal: self.worker_signal.clone(),
        }
    }

    pub(super) fn lock_refresh(&self) -> MutexGuard<'_, ()> {
        self.refresh_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn lock_sync(&self) -> MutexGuard<'_, ()> {
        self.sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn input_devices_snapshot(&self) -> Vec<cidre::core_audio::Device> {
        self.input_devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn wake_worker(&self) {
        if let Some(worker_signal) = &self.worker_signal {
            let _ = worker_signal.try_send(WorkerSignal::Wake);
        }
    }

    pub(super) fn watch(&self) -> Watch {
        *self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn on(&self, event: WatchEvent) {
        let mut watch = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        let before = watch.mode;
        watch.apply(event, &self.listener_callbacks_active);
        let after = watch.mode;
        drop(watch);
        if after == WatchMode::Off {
            self.polling_active.store(false, Ordering::SeqCst);
        } else if after != before {
            self.wake_worker();
        }
    }

    pub(super) fn listener_callbacks_active(&self) -> bool {
        self.listener_callbacks_active.load(Ordering::SeqCst)
    }

    pub(super) fn polling_fallback_active(&self) -> bool {
        matches!(self.watch().mode, WatchMode::Polling(_))
    }

    pub(super) fn app_polling_active(&self) -> bool {
        self.polling_active.load(Ordering::SeqCst) || self.polling_fallback_active()
    }

    fn emit(&self, events: Vec<DetectEvent>) {
        for event in events {
            tracing::info!(?event, "detected");
            if let Ok(guard) = self.callback.lock() {
                (*guard)(event);
            }
        }
    }

    pub(super) fn update_polled_apps(&self, apps: Vec<InstalledApp>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(pending) = &mut state.pending_change {
            pending.apps = Some(apps);
            return;
        }
        let events = state.reconcile_apps(apps);
        drop(state);
        self.emit(events);
    }

    pub(super) fn handle_mic_change(&self, mic_in_use: bool) {
        if !self.listener_callbacks_active() {
            return;
        }

        let app_snapshot = if mic_in_use {
            crate::list_mic_using_apps()
        } else {
            Ok(Vec::new())
        };
        self.handle_mic_change_with_snapshot(mic_in_use, app_snapshot);
    }

    pub(super) fn sync_polling_fallback_state(
        &self,
        mic_in_use: bool,
        current_apps: Vec<InstalledApp>,
    ) -> bool {
        let should_sync = self
            .state
            .lock()
            .is_ok_and(|state| state.last_state != mic_in_use);
        if should_sync {
            self.handle_mic_change_with_snapshot(mic_in_use, Ok(current_apps));
        }
        should_sync
    }

    pub(super) fn flush_pending_mic_change(&self) {
        let _serialized = self.lock_refresh();
        self.flush_pending_mic_change_at(Instant::now());
    }

    pub(super) fn next_pending_delay(&self, now: Instant) -> Option<Duration> {
        self.state.lock().ok().and_then(|state| {
            state
                .pending_change
                .as_ref()
                .map(|pending| pending.emit_at.saturating_duration_since(now))
        })
    }

    pub(super) fn seed_running_state(&self, mic_in_use: bool) {
        let app_snapshot = if mic_in_use {
            crate::list_mic_using_apps()
        } else {
            Ok(Vec::new())
        };
        self.seed_running_state_with_snapshot(mic_in_use, app_snapshot);
    }

    fn seed_running_state_with_snapshot(
        &self,
        mic_in_use: bool,
        app_snapshot: Result<Vec<InstalledApp>, crate::Error>,
    ) {
        let Ok(mut state_guard) = self.state.lock() else {
            return;
        };

        state_guard.seed(mic_in_use, Instant::now());
        self.polling_active.store(mic_in_use, Ordering::SeqCst);
        self.wake_worker();

        if !mic_in_use {
            state_guard.active_apps.clear();
            return;
        }

        match app_snapshot {
            Ok(apps) => {
                state_guard.active_apps = apps;
            }
            Err(error) => {
                tracing::warn!(?error, "seed_mic_snapshot_failed");
            }
        }
    }

    fn handle_mic_change_with_snapshot(
        &self,
        mic_in_use: bool,
        app_snapshot: Result<Vec<InstalledApp>, crate::Error>,
    ) {
        self.handle_mic_change_with_snapshot_at(mic_in_use, app_snapshot, Instant::now());
    }

    fn handle_mic_change_with_snapshot_at(
        &self,
        mic_in_use: bool,
        app_snapshot: Result<Vec<InstalledApp>, crate::Error>,
        now: Instant,
    ) {
        let Ok(mut state_guard) = self.state.lock() else {
            return;
        };

        if mic_in_use == state_guard.last_state {
            return;
        }

        self.polling_active.store(mic_in_use, Ordering::SeqCst);
        let apps = if mic_in_use {
            app_snapshot
                .inspect_err(|error| tracing::warn!(?error, "mic_started_snapshot_failed"))
                .ok()
        } else {
            Some(Vec::new())
        };
        let events = state_guard.record_edge(mic_in_use, apps, now);
        drop(state_guard);
        self.wake_worker();
        self.emit(events);
    }

    fn flush_pending_mic_change_at(&self, now: Instant) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let events = state.flush_pending(now);
        drop(state);
        self.emit(events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> InstalledApp {
        InstalledApp {
            id: id.to_string(),
            name: id.to_string(),
        }
    }

    fn test_context() -> (SharedContext, Arc<Mutex<Vec<DetectEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_sink = events.clone();
        let ctx = SharedContext::new(crate::new_callback(move |event| {
            event_sink.lock().unwrap().push(event);
        }));

        {
            let mut state = ctx.state.lock().unwrap();
            state.last_change = Instant::now() - Duration::from_secs(1);
        }

        (ctx, events)
    }

    impl SharedContext {
        fn enable_polling_fallback(&self) {
            self.on(WatchEvent::Poll(PollReason::StateUnavailable));
        }

        fn require_polling_fallback(&self) {
            self.on(WatchEvent::Poll(PollReason::ListenerAddFailed));
        }

        fn disable_polling_fallback(&self) {
            self.on(WatchEvent::StateRead);
        }

        fn set_device_list_stale(&self, stale: bool) {
            self.on(if stale {
                WatchEvent::Poll(PollReason::DeviceListStale)
            } else {
                WatchEvent::Synced { orphaned: false }
            });
        }

        fn deactivate_listener_callbacks(&self) {
            self.on(WatchEvent::Stop);
        }

        fn leak_device_listener_context(&self) {
            self.on(WatchEvent::DeviceGone);
        }

        fn require_device_listener_context_retention(&self) {
            self.on(WatchEvent::Synced { orphaned: true });
        }

        fn device_listener_context_leaked(&self) -> bool {
            self.watch().retention == ContextRetention::Leaked
        }

        fn device_listener_context_retention_required(&self) -> bool {
            self.watch().retention == ContextRetention::Retained
        }
    }

    #[test]
    fn test_seed_running_state_error_keeps_previous_apps_and_enables_polling() {
        let (ctx, events) = test_context();
        {
            let mut state = ctx.state.lock().unwrap();
            state.active_apps = vec![app("existing")];
        }

        ctx.seed_running_state_with_snapshot(
            true,
            Err(crate::Error::AudioProcessState(
                "snapshot failed".to_string(),
            )),
        );

        let state = ctx.state.lock().unwrap();
        assert!(ctx.polling_active.load(Ordering::SeqCst));
        assert!(state.last_state);
        assert_eq!(state.active_apps.len(), 1);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn test_handle_mic_change_error_does_not_emit_or_replace_active_apps() {
        let (ctx, events) = test_context();
        {
            let mut state = ctx.state.lock().unwrap();
            state.active_apps = vec![app("existing")];
        }

        ctx.handle_mic_change_with_snapshot(
            true,
            Err(crate::Error::AudioProcessState(
                "snapshot failed".to_string(),
            )),
        );

        let state = ctx.state.lock().unwrap();
        assert!(ctx.polling_active.load(Ordering::SeqCst));
        assert!(state.last_state);
        assert_eq!(state.active_apps.len(), 1);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn test_handle_mic_change_empty_snapshot_does_not_emit() {
        let (ctx, events) = test_context();

        ctx.handle_mic_change_with_snapshot(true, Ok(Vec::new()));

        let state = ctx.state.lock().unwrap();
        assert!(ctx.polling_active.load(Ordering::SeqCst));
        assert!(state.last_state);
        assert!(state.active_apps.is_empty());
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn rapid_stop_updates_state_immediately_and_emits_on_trailing_edge() {
        let (ctx, events) = test_context();
        let started_at = Instant::now();
        {
            let mut state = ctx.state.lock().unwrap();
            state.last_change = started_at - Duration::from_secs(1);
        }

        ctx.handle_mic_change_with_snapshot_at(true, Ok(vec![app("recorder")]), started_at);
        ctx.handle_mic_change_with_snapshot_at(
            false,
            Ok(Vec::new()),
            started_at + Duration::from_millis(100),
        );

        {
            let state = ctx.state.lock().unwrap();
            assert!(!state.last_state);
            assert!(state.pending_change.is_some());
        }
        assert!(!ctx.polling_active.load(Ordering::SeqCst));
        assert_eq!(events.lock().unwrap().len(), 1);

        ctx.flush_pending_mic_change_at(started_at + Duration::from_millis(499));
        assert_eq!(events.lock().unwrap().len(), 1);

        ctx.flush_pending_mic_change_at(started_at + Duration::from_millis(500));
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], DetectEvent::MicStarted(apps) if apps.len() == 1 && apps[0].id == "recorder")
        );
        assert!(
            matches!(&events[1], DetectEvent::MicStopped(apps) if apps.len() == 1 && apps[0].id == "recorder")
        );
    }

    #[test]
    fn rapid_mic_handoff_stops_the_previous_app_and_balances_the_next() {
        let (ctx, events) = test_context();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        ctx.handle_mic_change_with_snapshot_at(true, Ok(vec![app("a")]), start);
        ctx.handle_mic_change_with_snapshot_at(false, Ok(vec![]), at(100));
        ctx.handle_mic_change_with_snapshot_at(true, Ok(vec![app("b")]), at(200));
        ctx.flush_pending_mic_change_at(at(500));
        ctx.handle_mic_change_with_snapshot_at(false, Ok(vec![]), at(700));

        let events = events.lock().unwrap();
        assert!(matches!(
            events.as_slice(),
            [DetectEvent::MicStarted(a), DetectEvent::MicStarted(b),
             DetectEvent::MicStopped(stopped_a), DetectEvent::MicStopped(stopped_b)]
            if a[0].id == "a" && b[0].id == "b" && stopped_a[0].id == "a" && stopped_b[0].id == "b"
        ));
    }

    #[test]
    fn poll_during_a_pending_start_only_reports_the_latest_snapshot() {
        let (ctx, events) = test_context();
        let start = Instant::now();
        ctx.state.lock().unwrap().seed(false, start);
        ctx.handle_mic_change_with_snapshot_at(true, Ok(vec![app("a")]), start);
        ctx.update_polled_apps(vec![app("b")]);
        assert!(events.lock().unwrap().is_empty());
        ctx.flush_pending_mic_change_at(start + Duration::from_millis(500));
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [DetectEvent::MicStarted(apps)] if apps.len() == 1 && apps[0].id == "b"
        ));
    }

    #[test]
    fn rapid_bounce_back_cancels_pending_trailing_edge() {
        let (ctx, events) = test_context();
        let started_at = Instant::now();
        {
            let mut state = ctx.state.lock().unwrap();
            state.last_change = started_at - Duration::from_secs(1);
        }

        ctx.handle_mic_change_with_snapshot_at(true, Ok(vec![app("recorder")]), started_at);
        ctx.handle_mic_change_with_snapshot_at(
            false,
            Ok(Vec::new()),
            started_at + Duration::from_millis(100),
        );
        ctx.handle_mic_change_with_snapshot_at(
            true,
            Ok(vec![app("recorder")]),
            started_at + Duration::from_millis(200),
        );
        ctx.flush_pending_mic_change_at(started_at + Duration::from_secs(1));

        let state = ctx.state.lock().unwrap();
        assert!(state.last_state);
        assert!(state.pending_change.is_none());
        assert!(ctx.polling_active.load(Ordering::SeqCst));
        drop(state);
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[test]
    fn startup_edge_inside_debounce_window_is_emitted_at_deadline() {
        let (ctx, events) = test_context();
        let seeded_at = Instant::now();
        {
            let mut state = ctx.state.lock().unwrap();
            state.seed(false, seeded_at);
        }

        ctx.handle_mic_change_with_snapshot_at(
            true,
            Ok(vec![app("recorder")]),
            seeded_at + Duration::from_millis(100),
        );
        assert!(events.lock().unwrap().is_empty());

        ctx.flush_pending_mic_change_at(seeded_at + Duration::from_millis(500));

        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[test]
    fn deactivated_listener_context_ignores_late_callbacks() {
        let (ctx, events) = test_context();

        ctx.enable_polling_fallback();
        ctx.deactivate_listener_callbacks();
        ctx.handle_mic_change(true);

        assert!(!ctx.app_polling_active());
        assert!(!ctx.state.lock().unwrap().last_state);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn polling_fallback_keeps_app_polling_active_without_a_running_mic() {
        let (ctx, _) = test_context();

        assert!(!ctx.app_polling_active());
        ctx.enable_polling_fallback();
        assert!(ctx.app_polling_active());
        ctx.disable_polling_fallback();
        assert!(!ctx.app_polling_active());
    }

    #[test]
    fn required_polling_fallback_survives_healthy_device_callbacks() {
        let (ctx, _) = test_context();

        ctx.require_polling_fallback();
        ctx.disable_polling_fallback();

        assert!(ctx.polling_fallback_active());
    }

    #[test]
    fn polling_fallback_updates_coreaudio_state_without_duplicate_recovery_edge() {
        let (ctx, events) = test_context();

        ctx.enable_polling_fallback();
        assert!(ctx.sync_polling_fallback_state(true, vec![app("recorder")]));
        ctx.disable_polling_fallback();
        ctx.handle_mic_change_with_snapshot(true, Ok(vec![app("recorder")]));

        let state = ctx.state.lock().unwrap();
        assert!(state.last_state);
        assert_eq!(state.active_apps.len(), 1);
        assert_eq!(state.active_apps[0].id, "recorder");
        drop(state);
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[test]
    fn polling_fallback_preserves_running_state_while_apps_are_not_visible() {
        let (ctx, events) = test_context();

        ctx.handle_mic_change_with_snapshot(true, Ok(Vec::new()));

        assert!(!ctx.sync_polling_fallback_state(true, Vec::new()));
        assert!(ctx.state.lock().unwrap().last_state);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn device_listener_context_retention_is_shared() {
        let (ctx, _) = test_context();
        let cloned_ctx = ctx.clone_shared();

        cloned_ctx.leak_device_listener_context();
        assert!(ctx.device_listener_context_leaked());
        assert!(!ctx.device_listener_context_retention_required());

        cloned_ctx.require_device_listener_context_retention();
        assert!(ctx.device_listener_context_retention_required());
    }

    #[test]
    fn stale_device_list_keeps_polling_fallback_active_until_cleared() {
        let (ctx, _) = test_context();

        ctx.set_device_list_stale(true);
        ctx.disable_polling_fallback();
        assert!(ctx.polling_fallback_active());

        ctx.set_device_list_stale(false);
        ctx.disable_polling_fallback();
        assert!(!ctx.polling_fallback_active());
    }

    #[test]
    fn watch_mode_transitions_never_drop_a_stickier_poll_reason_or_leave_off() {
        use ContextRetention::*;
        use PollReason::*;
        use WatchMode::*;

        let events = [
            WatchEvent::StateRead,
            WatchEvent::Poll(StateUnavailable),
            WatchEvent::Poll(DeviceListStale),
            WatchEvent::Poll(ListenerAddFailed),
            WatchEvent::Synced { orphaned: false },
            WatchEvent::Synced { orphaned: true },
            WatchEvent::DeviceGone,
            WatchEvent::Stop,
        ];
        let listen = Listening;
        let unread = Polling(StateUnavailable);
        let stale = Polling(DeviceListStale);
        let failed = Polling(ListenerAddFailed);
        let table = [
            (
                listen,
                [listen, unread, stale, failed, listen, listen, listen, Off],
            ),
            (
                unread,
                [listen, unread, stale, failed, unread, unread, unread, Off],
            ),
            (
                stale,
                [stale, stale, stale, failed, unread, unread, stale, Off],
            ),
            (
                failed,
                [failed, failed, failed, failed, failed, failed, failed, Off],
            ),
            (Off, [Off; 8]),
        ];

        for (from, expected) in table {
            for (event, to) in events.into_iter().zip(expected) {
                let mut watch = Watch {
                    mode: from,
                    retention: Released,
                };
                watch.apply(event, &AtomicBool::new(true));
                assert_eq!(watch.mode, to, "{from:?} on {event:?}");
            }
        }

        let (gone, orphaned) = (
            WatchEvent::DeviceGone,
            WatchEvent::Synced { orphaned: true },
        );
        for (mode, from, event, to) in [
            (listen, Released, gone, Leaked),
            (Off, Released, gone, Leaked),
            (Off, Leaked, orphaned, Retained),
            (listen, Retained, gone, Retained),
            (stale, Leaked, WatchEvent::Stop, Leaked),
        ] {
            let mut watch = Watch {
                mode,
                retention: from,
            };
            watch.apply(event, &AtomicBool::new(true));
            assert_eq!(watch.retention, to, "{from:?} in {mode:?} on {event:?}");
        }
    }

    #[test]
    fn stop_closes_the_callback_gate_before_releasing_the_watch_lock() {
        for event in [
            WatchEvent::StateRead,
            WatchEvent::DeviceGone,
            WatchEvent::Stop,
        ] {
            let callbacks_active = AtomicBool::new(true);
            Watch::default().apply(event, &callbacks_active);
            let closed = !callbacks_active.load(Ordering::SeqCst);
            assert_eq!(closed, matches!(event, WatchEvent::Stop), "{event:?}");
        }
    }
}
