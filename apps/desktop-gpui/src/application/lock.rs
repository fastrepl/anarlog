//! The app lock and the reveal state of locked notes (`lock/{store,gate,screen,auth}.ts(x)`).
//! With "Require unlocking to open Anarlog" on, the main window shows "Anarlog is Locked" until the device owner
//! authenticates, and locks again whenever the main window is hidden. Locking the app also
//! hides every note that was revealed.

use std::collections::{HashSet, VecDeque};

use desktop_runtime::{QueryWatch, Reply, RuntimeHandle, ServiceError, SessionId};
use gpui::{
    App, ClickEvent, Div, Global, MouseButton, SharedString, Subscription, Task, Window,
    WindowVisibility, div, prelude::*, px, svg,
};
use serde_json::Value;

#[cfg(test)]
use crate::meeting::capture::Phase;
use crate::ui::a11y::Accessible;
use crate::{
    meeting::access,
    platform::device_auth,
    product::settings,
    ui::theme::{MEDIUM, Theme, radius, theme},
};

/// `DEVICE_AUTH_REASON` in `lock/auth.ts`.
pub const OPEN_APP: &str = "open";
pub const LOCK_NOTE: &str = "lock this note";
pub const UNLOCK_NOTE: &str = "unlock this note";

const LOCKED_NOTES_SQL: &str =
    "SELECT json_group_array(id) AS ids FROM sessions WHERE locked = 1 AND deleted_at IS NULL";

#[derive(Default)]
pub struct AppLock {
    runtime: Option<RuntimeHandle>,
    /// The `lock_app` setting as last read, or on once turned on here; `None` until then.
    enabled: Option<bool>,
    turn_on: Option<TurnOn>,
    available: bool,
    gate: Gate,
    prompt: Option<Prompt>,
    revealed: HashSet<SessionId>,
    /// Sessions whose deferred recovery (for example after Undo during startup) waits until
    /// meeting services install and the app/note lock state settles.
    pending_recoveries: HashSet<SessionId>,
    recovery_queue: VecDeque<SessionId>,
    /// `None` until the first read.
    locked_notes: Option<HashSet<SessionId>>,
    /// The main window is hidden; the next prompt waits until it shows again.
    hidden: bool,
    /// The library failed to open, so nothing was read that the gate could hide.
    library_failed: bool,
}

impl Global for AppLock {}

/// The main window's gate while the lock is on, in the order the owner moves through it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    /// Prompts once it can: at launch (shipping's `promptedRef`), and when the main window
    /// shows again, even if a prompt its hiding made worthless has yet to settle.
    #[default]
    Due,
    Locked,
    Unlocked,
}

/// The one device authentication open at a time, by what its approval opens.
#[derive(Clone, Debug, PartialEq)]
enum Prompt {
    Confirm,
    Unlock,
    Reveal(SessionId),
    /// An unlock or reveal that the app locked again during, so it opens nothing.
    Stale,
}

/// A turn-on made here holds the lock on until it is read back, so an older read cannot turn
/// it off. Once the owner turns the lock off again it is released, and the next read applies.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TurnOn {
    Held,
    Released,
}

enum Event {
    Read(Option<bool>),
    TurnOn,
    CancelTurnOn,
    SaveFailed,
    Lock,
    Hidden,
    Shown,
    Prompt(Prompt),
    Answered(bool),
}

impl AppLock {
    fn should_lock(&self) -> bool {
        (self.turn_on.is_some() || self.enabled == Some(true)) && self.available
    }

    /// The only writer of the gate, the prompt and a turn-on. Returns whether hiding the main
    /// window locks the app, a prompt opened, or an answer approved what its prompt opens.
    fn on(&mut self, event: Event) -> bool {
        match event {
            Event::Read(Some(read)) => {
                self.enabled = Some(read);
                self.turn_on = self.turn_on.filter(|held| !read && *held == TurnOn::Held);
            }
            Event::TurnOn => {
                (self.enabled, self.turn_on) = (self.enabled.or(Some(true)), Some(TurnOn::Held))
            }
            Event::CancelTurnOn if self.turn_on.is_some() => self.turn_on = Some(TurnOn::Released),
            Event::SaveFailed => self.turn_on = None,
            Event::Lock => {
                self.gate = self.gate.min(Gate::Locked);
                if let Some(Prompt::Unlock | Prompt::Reveal(_)) = self.prompt {
                    self.prompt = Some(Prompt::Stale);
                }
            }
            Event::Hidden if !self.hidden && self.should_lock() => {
                (self.hidden, self.gate) = (true, Gate::Locked);
                return true;
            }
            Event::Hidden => self.hidden = true,
            Event::Shown if self.hidden && self.should_lock() && self.gate == Gate::Locked => {
                (self.hidden, self.gate) = (false, Gate::Due);
            }
            Event::Shown => self.hidden = false,
            Event::Prompt(prompt) if self.prompt.is_none() => {
                if prompt == Prompt::Unlock {
                    self.gate = self.gate.max(Gate::Locked);
                }
                self.prompt = Some(prompt);
                return true;
            }
            Event::Answered(approved) if self.prompt.is_some() => {
                match self.prompt.take() {
                    Some(Prompt::Unlock) if approved => self.gate = Gate::Unlocked,
                    Some(Prompt::Reveal(id)) if approved => _ = self.revealed.insert(id),
                    Some(Prompt::Confirm) => {}
                    _ => return false,
                }
                return approved;
            }
            Event::Answered(_) => tracing::warn!("no prompt is open"),
            Event::Read(None) | Event::CancelTurnOn | Event::Prompt(_) => {}
        }
        false
    }
}

/// What a note shows: its content, the "Note is Locked" screen, or nothing until known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteAccess {
    Open,
    Locked,
    Unknown,
}

/// The `lock_app` setting, read as soon as the library opens. `main` starts the read before
/// GPUI, so the main window usually knows before its first frame whether to show the notes
/// or the lock screen.
pub struct StartupLock(futures::channel::oneshot::Receiver<desktop_runtime::Result<bool>>);

impl Global for StartupLock {}

impl StartupLock {
    pub fn request(runtime: &RuntimeHandle) -> Self {
        let runtime = runtime.clone();
        let (sender, receiver) = futures::channel::oneshot::channel();
        // The runtime refuses reads until the library opens, so the wait runs off the main thread.
        let _ = std::thread::Builder::new()
            .name("startup-lock".into())
            .spawn(move || {
                let _ = sender.send(futures::executor::block_on(async {
                    if !crate::runtime_bridge::ready(&runtime).await {
                        return Err(ServiceError::Closed);
                    }
                    let rows = settings::read(&runtime)?.receive().await?;
                    Ok(lock_setting(&rows))
                }));
            });
        Self(receiver)
    }

    /// A read that finished before the main window opened.
    #[cfg(debug_assertions)]
    pub fn finished(result: desktop_runtime::Result<bool>) -> Self {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let _ = sender.send(result);
        Self(receiver)
    }
}

/// Installs the lock, reads the setting and the locked notes, and follows the main window.
pub fn install(runtime: &RuntimeHandle, window: &mut Window, cx: &mut App) -> Subscription {
    let startup = cx
        .has_global::<StartupLock>()
        .then(|| cx.remove_global::<StartupLock>());
    cx.set_global(AppLock {
        runtime: Some(runtime.clone()),
        available: device_auth::available(cx),
        hidden: presence::ordered_out(window),
        ..Default::default()
    });
    // Only a finished read decides the first frame. A read still running or failed leaves the
    // setting unknown, which keeps the window blank until the watch below reads it.
    if let Some(Ok(Some(Ok(enabled)))) = startup.map(|mut lock| lock.0.try_recv()) {
        set_enabled(Some(enabled), cx);
    }
    watch(runtime, cx);
    window.observe_window_visibility(|visibility, window, cx| match visibility {
        WindowVisibility::Hidden if presence::ordered_out(window) => main_hidden(cx),
        WindowVisibility::Visible if cx.try_global::<AppLock>().is_some_and(|lock| lock.hidden) => {
            main_shown(cx)
        }
        _ => {}
    })
}

/// `lock_app` resolved as `settings::decode` would, from its own row and then the legacy
/// settings and main documents. A value this build cannot read, such as one a newer version
/// wrote or one too large to read, counts as on; one never stored leaves it off.
fn lock_setting(rows: &[Value]) -> bool {
    let stored = |id: &str| {
        let row = rows
            .iter()
            .find(|row| row["id"] == id && row["source_rank"] == 0)?;
        Some(
            row["value_json"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok()),
        )
    };
    let value = match stored("lock_app") {
        Some(value) => Some(value.and_then(|value| value.as_bool())),
        None => [
            (settings::LEGACY_SETTINGS, "/general/lock_app"),
            (settings::LEGACY_MAIN, "/lock_app"),
        ]
        .into_iter()
        .find_map(|(id, pointer)| match stored(id)? {
            Some(document) => document.pointer(pointer).map(Value::as_bool),
            None => Some(None),
        }),
    };
    match value {
        None => false,
        Some(Some(enabled)) => enabled,
        Some(None) => {
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!("the app lock setting is unreadable and counts as on");
            }
            true
        }
    }
}

fn locked_ids(rows: &[Value]) -> HashSet<SessionId> {
    rows.first()
        .and_then(|row| row["ids"].as_str())
        .and_then(|ids| serde_json::from_str::<Vec<String>>(ids).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|id| SessionId(id.into()))
        .collect()
}

/// Reads the lock setting and the locked notes, and follows them while the runtime runs.
fn watch(runtime: &RuntimeHandle, cx: &mut App) {
    follow(runtime, settings::watch, cx, |rows, cx| match rows {
        Ok(rows) => set_enabled(Some(lock_setting(rows)), cx),
        // Keeps the last read setting; one never read stays unknown, so the gate stays closed.
        Err(ServiceError::Closed) => set_enabled(None, cx),
        // The last known setting stays; until the first read the gate hides the content.
        Err(error) => tracing::warn!(%error, "the app lock setting is unavailable"),
    });
    follow(
        runtime,
        |runtime| runtime.watch_query(LOCKED_NOTES_SQL.into(), vec![]),
        cx,
        |rows, cx| match rows {
            Ok(rows) => set_locked_notes(locked_ids(rows), cx),
            Err(ServiceError::Closed) => {}
            Err(error) => tracing::warn!(%error, "locked notes are unavailable"),
        },
    );
}

/// Applies every snapshot of a watch from when the runtime is ready until it closes, and
/// subscribes again after a failure. `Closed` is reported once the runtime stops.
fn follow(
    runtime: &RuntimeHandle,
    subscribe: impl Fn(&RuntimeHandle) -> desktop_runtime::Result<Reply<QueryWatch>> + 'static,
    cx: &mut App,
    apply: impl Fn(Result<&[Value], ServiceError>, &mut App) + 'static,
) {
    const RETRY: std::time::Duration = std::time::Duration::from_millis(500);
    const MAX_RETRY: std::time::Duration = std::time::Duration::from_secs(10);
    let runtime = runtime.clone();
    cx.spawn(async move |cx| {
        let mut pause = RETRY;
        while crate::runtime_bridge::ready(&runtime).await {
            match async { subscribe(&runtime)?.receive().await }.await {
                Ok(mut watch) => {
                    loop {
                        // An error bumps the sequence without new rows. Read the snapshot first,
                        // so the error behind its bump is already queued, and never apply a
                        // failed read's rows: empty rows would open every locked note.
                        let snapshot = watch.snapshots.borrow_and_update().clone();
                        if let Some(error) = watch
                            .terminal_error()
                            .or_else(|| watch.errors.try_recv().ok())
                        {
                            cx.update(|cx| apply(Err(error), cx));
                            break;
                        }
                        if snapshot.sequence > 0 {
                            pause = RETRY;
                            cx.update(|cx| apply(Ok(&snapshot.rows), cx));
                        }
                        if watch.snapshots.changed().await.is_err() {
                            break;
                        }
                    }
                    let _ = watch.unsubscribe().await;
                }
                Err(error) => cx.update(|cx| apply(Err(error), cx)),
            }
            cx.background_executor().timer(pause).await;
            pause = (pause * 2).min(MAX_RETRY);
        }
        cx.update(|cx| apply(Err(ServiceError::Closed), cx));
    })
    .detach();
}

/// Changes the lock, then prompts if that left the gate due.
fn update<R>(cx: &mut App, f: impl FnOnce(&mut AppLock) -> R) -> R {
    let lock = cx.default_global::<AppLock>();
    let result = f(lock);
    let due = lock.gate == Gate::Due && lock.should_lock() && lock.prompt.is_none() && !lock.hidden;
    cx.refresh_windows();
    if due {
        unlock_app(cx).detach();
    }
    result
}

fn read<R: Default>(cx: &App, f: impl FnOnce(&AppLock) -> R) -> R {
    cx.try_global::<AppLock>().map(f).unwrap_or_default()
}

pub fn runtime(cx: &App) -> Option<RuntimeHandle> {
    read(cx, |lock| lock.runtime.clone())
}

/// Device authentication can run, so locks are offered (`state.available`).
pub fn available(cx: &App) -> bool {
    read(cx, |lock| lock.available)
}

/// `refreshAvailability`: device authentication may have been set up since launch.
pub fn refresh_availability(cx: &mut App) -> bool {
    let available = device_auth::available(cx);
    update(cx, |lock| lock.available = available);
    available
}

pub fn authenticating(cx: &App) -> bool {
    read(cx, |lock| lock.prompt.is_some())
}

/// The library failed to open: its error can show, since no note was read.
pub fn library_failed(cx: &mut App) {
    update(cx, |lock| lock.library_failed = true);
}

pub fn app_locked(cx: &App) -> bool {
    read(cx, |lock| lock.should_lock() && lock.gate != Gate::Unlocked)
}

pub fn note_access(id: &SessionId, cx: &App) -> NoteAccess {
    let Some(lock) = cx.try_global::<AppLock>() else {
        return NoteAccess::Open;
    };
    match &lock.locked_notes {
        None => NoteAccess::Unknown,
        Some(locked) if locked.contains(id) && !lock.revealed.contains(id) => NoteAccess::Locked,
        Some(_) => NoteAccess::Open,
    }
}

/// `Some(revealed)` for a locked note.
pub fn note_locked(id: &SessionId, cx: &App) -> Option<bool> {
    let lock = cx.try_global::<AppLock>()?;
    lock.locked_notes
        .as_ref()
        .is_some_and(|locked| locked.contains(id))
        .then(|| lock.revealed.contains(id))
}

pub fn note_lock_known(cx: &App) -> bool {
    read(cx, |lock| lock.locked_notes.is_some())
}

/// One prompt at a time; resolves to whether the owner approved what `prompt` opens.
fn authenticate_then(reason: &'static str, prompt: Prompt, cx: &mut App) -> Task<bool> {
    if authenticating(cx) || !update(cx, |lock| lock.on(Event::Prompt(prompt.clone()))) {
        return Task::ready(false);
    }
    let reply = device_auth::authenticate(reason, cx);
    cx.spawn(async move |cx| {
        let authenticated = reply.await.unwrap_or(false);
        cx.update(|cx| {
            let opened = update(cx, |lock| lock.on(Event::Answered(authenticated)));
            sync_access(&[], cx);
            match prompt {
                Prompt::Unlock if opened => resume_pending_recoveries(cx),
                Prompt::Reveal(id) if opened => resume_deferred_recovery(id, cx),
                _ => {}
            }
            opened
        })
    })
}

pub fn authenticate(reason: &'static str, cx: &mut App) -> Task<bool> {
    authenticate_then(reason, Prompt::Confirm, cx)
}

pub fn unlock_app(cx: &mut App) -> Task<bool> {
    authenticate_then(OPEN_APP, Prompt::Unlock, cx)
}

/// Turning the lock on applies at once instead of when the settings watch reads the write
/// back, so a failed or older read cannot leave the app open.
pub fn turn_on(cx: &mut App) {
    lock_app(cx);
    update(cx, |lock| lock.on(Event::TurnOn));
}

/// The owner turned the lock off again, so the next read of the stored setting applies.
pub fn cancel_turn_on(cx: &mut App) {
    update(cx, |lock| lock.on(Event::CancelTurnOn));
}

/// A `lock_app` write failed. Only a failed turn-on falls back to the setting as last read: a
/// failed turn-off leaves the stored setting on, and a newer turn-on stays pending. The
/// fallback holds even when the owner turned the lock off while the turn-on was saving, since
/// that turn-off waited behind the failed write and was dropped with it.
pub fn save_failed(value: &Value, cx: &mut App) {
    if *value == Value::Bool(true) {
        update(cx, |lock| lock.on(Event::SaveFailed));
        set_enabled(None, cx);
    }
}

pub fn lock_app(cx: &mut App) {
    super::toasts::hide_for_lock(cx);
    let (revealed, locked_notes) = update(cx, |lock| {
        lock.on(Event::Lock);
        let locked_notes = lock.locked_notes.clone();
        (lock.revealed.drain().collect::<Vec<_>>(), locked_notes)
    });
    sync_access(&revealed, cx);
    for id in revealed {
        // Only dismiss recovery toasts for notes that actually relock; permanently unlocked
        // notes remain accessible after app authentication and must keep their Discard action.
        let becomes_locked = locked_notes
            .as_ref()
            .is_none_or(|locked| locked.contains(&id));
        if becomes_locked && !capturing(&id, cx) {
            super::toasts::dismiss(&super::recovery_toast_id(&id), cx);
        }
    }
}

/// Shipping's capture keeps writing when its note locks, so that note stays open to meeting
/// work until the capture ends, as do notes whose earlier recordings are still saving.
fn capturing(id: &SessionId, cx: &App) -> bool {
    cx.try_global::<crate::meeting::MeetingServices>()
        .is_some_and(|services| services.capture.is_active(id))
}

/// The one writer of the meeting access set: revealed notes open, and every locked note and
/// each of `closing` closes once neither revealed nor capturing. A capture end the app missed
/// therefore still closes its note on the next call.
fn sync_access(closing: &[SessionId], cx: &App) {
    let Some(lock) = cx.try_global::<AppLock>() else {
        return;
    };
    for id in closing.iter().chain(lock.locked_notes.iter().flatten()) {
        if !lock.revealed.contains(id) && !capturing(id, cx) {
            access::close(&id.0);
        }
    }
    for id in &lock.revealed {
        access::open(&id.0);
    }
}

/// A finished capture's note closes to meeting work unless it is still revealed.
pub fn capture_ended(id: &SessionId, cx: &App) {
    sync_access(std::slice::from_ref(id), cx);
}

/// `revealLockedNote`: shows a locked note until the app locks again, and resumes any
/// interrupted-capture recovery that startup deferred while the note was locked.
pub fn reveal_note(id: SessionId, cx: &mut App) -> Task<bool> {
    if read(cx, |lock| lock.revealed.contains(&id)) {
        return Task::ready(true);
    }
    authenticate_then(OPEN_APP, Prompt::Reveal(id), cx)
}

/// Records a lock change before the watch reports it, so the note reacts at once.
pub fn note_lock_changed(id: SessionId, locked: bool, cx: &mut App) {
    let session = id.clone();
    update(cx, |lock| {
        let notes = lock.locked_notes.get_or_insert_default();
        if locked {
            notes.insert(id.clone());
            lock.revealed.remove(&id);
            lock.pending_recoveries.remove(&id);
        } else {
            notes.remove(&id);
            lock.revealed.insert(id);
        }
    });
    sync_access(&[], cx);
    if locked {
        if !capturing(&session, cx) {
            super::toasts::dismiss(&super::recovery_toast_id(&session), cx);
        }
    } else {
        resume_deferred_recovery(session, cx);
    }
}

/// Removes a confirmed-deleted note from the deferred recovery queue so finalized deletions
/// are not retried once meeting services install.
pub(crate) fn cancel_deferred_recovery(session: &SessionId, cx: &mut App) {
    if cx.has_global::<AppLock>() {
        cx.update_global::<AppLock, _>(|lock, _| {
            lock.pending_recoveries.remove(session);
        });
    }
}

/// Resumes deferred recovery for locked notes revealed and notes restored by Undo before
/// meeting services were installed.
pub(crate) fn resume_deferred_recoveries(cx: &mut App) {
    if !cx.has_global::<AppLock>() {
        return;
    }
    let sessions: Vec<_> = cx.update_global::<AppLock, _>(|lock, _| {
        let mut sessions: Vec<SessionId> = lock.pending_recoveries.drain().collect();
        for id in &lock.revealed {
            if !sessions.contains(id) {
                sessions.push(id.clone());
            }
        }
        sessions
    });
    for session in sessions {
        resume_deferred_recovery(session, cx);
    }
}

fn resume_pending_recoveries(cx: &mut App) {
    if !cx.has_global::<AppLock>() {
        return;
    }
    let sessions: Vec<_> =
        cx.update_global::<AppLock, _>(|lock, _| lock.pending_recoveries.drain().collect());
    for session in sessions {
        resume_deferred_recovery(session, cx);
    }
}

fn defer_recovery(session: &SessionId, cx: &mut App) -> bool {
    let access = note_access(session, cx);
    if access == NoteAccess::Locked {
        return true;
    }
    let services_ready = cx.has_global::<crate::meeting::MeetingServices>()
        && cx.has_global::<crate::meeting::config::ProviderServices>();
    if !services_ready || access == NoteAccess::Unknown || app_locked(cx) {
        if cx.has_global::<AppLock>() {
            cx.update_global::<AppLock, _>(|lock, _| {
                lock.pending_recoveries.insert(session.clone());
            });
        }
        return true;
    }
    false
}

pub(crate) fn resume_deferred_recovery(session: SessionId, cx: &mut App) {
    if !defer_recovery(&session, cx)
        && let Some(runtime) = runtime(cx)
    {
        recover_interrupted(runtime, vec![session], cx);
    }
}

pub(super) fn recover_interrupted(runtime: RuntimeHandle, sessions: Vec<SessionId>, cx: &mut App) {
    if sessions.is_empty() {
        return;
    }
    let Some(services) = cx.try_global::<crate::meeting::MeetingServices>().cloned() else {
        return;
    };
    let Some(providers) = cx
        .try_global::<crate::meeting::config::ProviderServices>()
        .cloned()
    else {
        return;
    };
    let vault = services.vault.clone();
    let activities = services.capture.activities.clone();
    let resolver = providers.recovery_resolver();
    let queue = &mut cx.default_global::<AppLock>().recovery_queue;
    let running = !queue.is_empty();
    for session in sessions {
        if !queue.contains(&session) {
            queue.push_back(session);
        }
    }
    if running {
        return;
    }
    cx.spawn(async move |cx| {
        while let Some(session) = cx.update(|cx| read(cx, |lock| lock.recovery_queue.front().cloned())) {
            let work = runtime.clone();
            let work_vault = vault.clone();
            let resolver = resolver.clone();
            let result = async {
                let activity = activities.acquire_for_recovery(&session).await?;
                runtime.service(move |services| async move {
                    tokio::select! {
                        _ = services.shutdown_requested.cancelled() => Err(ServiceError::Closed),
                        capture = crate::meeting::recovery::recover_session(
                            &work, work_vault, activity, resolver,
                        ) => capture,
                    }
                })?.receive().await
            }.await;
            match result {
                Ok(Some(capture)) if capture.result.is_err() => {
                    if !cx.update(|cx| defer_recovery(&session, cx)) {
                        let notice = (!capture.retries_next_launch).then(|| capture.transcript.clone());
                        cx.update(|cx| {
                            super::offer_discard(runtime.clone(), vault.clone(), activities.clone(), capture, cx)
                        });
                        if let Some(transcript) = notice
                            && let Err(error) = crate::meeting::recovery::acknowledge_notice(
                                &runtime, &activities, session, transcript,
                            ).await
                        {
                            tracing::warn!(%error, "could not acknowledge interrupted recording notice");
                        }
                    }
                }
                Ok(Some(_)) => {
                    cx.update(|cx| {
                        super::toasts::dismiss(&super::recovery_toast_id(&session), cx);
                        cx.refresh_windows();
                    });
                }
                Ok(None) => {}
                Err(ServiceError::Closed) => {
                    cx.update(|cx| cx.global_mut::<AppLock>().recovery_queue.clear());
                    break;
                }
                Err(error) => {
                    tracing::error!(session_id = %session.0, %error, "interrupted capture recovery failed");
                    cx.update(|cx| super::toasts::error(format!("Interrupted recording recovery failed: {error}"), cx));
                }
            }
            cx.update(|cx| {
                cx.global_mut::<AppLock>().recovery_queue.pop_front();
            });
        }
    })
    .detach();
}

/// Applies a read of the setting. `None`, once the runtime closed, keeps the last value, so a
/// setting never read keeps the gate closed.
fn set_enabled(enabled: Option<bool>, cx: &mut App) {
    update(cx, |lock| lock.on(Event::Read(enabled)));
    if read(cx, |lock| !lock.pending_recoveries.is_empty()) && !app_locked(cx) {
        resume_pending_recoveries(cx);
    }
}

fn set_locked_notes(locked: HashSet<SessionId>, cx: &mut App) {
    let has_pending = update(cx, |lock| {
        lock.locked_notes = Some(locked);
        !lock.pending_recoveries.is_empty()
    });
    if has_pending {
        resume_pending_recoveries(cx);
    }
}

/// Closing or hiding the main window locks the app without prompting.
pub fn main_hidden(cx: &mut App) {
    if update(cx, |lock| lock.on(Event::Hidden)) {
        lock_app(cx);
    }
}

/// Showing the main window again prompts at once, or once a prompt still open settles.
pub fn main_shown(cx: &mut App) {
    update(cx, |lock| lock.on(Event::Shown));
}

/// Whether the app lock gate currently hides the main window content.
pub fn is_gated(cx: &App) -> bool {
    read(cx, |lock| lock.enabled.is_none() && !lock.library_failed) || app_locked(cx)
}

/// The lock is on here, whether gated now or unlocked for this session. Content that can outlive
/// the session, such as a posted notification, stays generic while this holds.
pub fn enforced(cx: &App) -> bool {
    is_gated(cx) || read(cx, |lock| lock.should_lock())
}

/// Replaces the main window's content while locked, or while the setting is still unknown.
pub fn gate(window: &Window, cx: &App) -> Option<Div> {
    let lock = cx.try_global::<AppLock>()?;
    let colors = theme(window);
    let root = div()
        .size_full()
        .bg(colors.background)
        .text_color(colors.foreground);
    if lock.enabled.is_none() && !lock.library_failed {
        return Some(root);
    }
    app_locked(cx).then(|| {
        let locale = crate::i18n::current_locale(cx);
        let title = crate::i18n::t_resolved_for(locale, "Anarlog is Locked");
        root.child(screen_for_locale(
            "app-lock",
            title.text,
            title.locale,
            "View Anarlog",
            lock.prompt.is_some(),
            locale,
            colors,
            |_, _, cx| unlock_app(cx).detach(),
        ))
    })
}

/// `useDeviceAuthHint`.
pub fn hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Use Touch ID or enter your password to view."
    } else if cfg!(target_os = "windows") {
        "Use Windows Hello face, PIN, or password to view."
    } else {
        "Authenticate to continue."
    }
}

/// `LockScreen`: the lock mark, title, hint and unlock button, centered.
pub fn screen(
    id: &'static str,
    title: impl Into<SharedString>,
    action: &'static str,
    authenticating: bool,
    colors: Theme,
    on_unlock: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let locale = crate::i18n::active_locale();
    let title = title.into();
    let (resolved_title, title_locale) = if title.as_ref() == "Note is Locked" {
        let resolved = crate::i18n::t_resolved_for(locale, "Note is Locked");
        (SharedString::new_static(resolved.text), resolved.locale)
    } else if title.as_ref() == "Anarlog is Locked" {
        let resolved = crate::i18n::t_resolved_for(locale, "Anarlog is Locked");
        (SharedString::new_static(resolved.text), resolved.locale)
    } else {
        (title, crate::i18n::SOURCE_LOCALE)
    };
    screen_for_locale(
        id,
        resolved_title,
        title_locale,
        action,
        authenticating,
        locale,
        colors,
        on_unlock,
    )
}

fn screen_for_locale(
    id: &'static str,
    title: impl Into<SharedString>,
    title_locale: &'static str,
    action: &'static str,
    authenticating: bool,
    locale: &'static str,
    colors: Theme,
    on_unlock: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let title = title.into();
    let hint_text = crate::i18n::t_resolved_for(locale, hint());
    let button_label = if authenticating {
        crate::i18n::t_resolved_for(locale, "Authenticating…")
    } else {
        crate::i18n::t_resolved_for(locale, action)
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, window, _| {
            crate::platform::windows::start_window_move(window)
        })
        .child(
            div()
                .max_w(px(384.))
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .child(
                    div()
                        .size(px(56.))
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(colors.muted)
                        .child(
                            svg()
                                .path("editor/LockPasswordIcon.svg")
                                .size(px(24.))
                                .text_color(colors.foreground),
                        ),
                )
                .child(
                    div()
                        .id("lock-title")
                        .a11y_heading(title.clone(), 1)
                        .a11y_language(title_locale)
                        .mt_5()
                        .text_size(px(18.))
                        .line_height(px(28.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .id("lock-hint")
                        .a11y_text(hint_text.text)
                        .a11y_language(hint_text.locale)
                        .mt_2()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(hint_text.text),
                )
                .child(
                    div()
                        .id(id)
                        .a11y_button(button_label.text)
                        .a11y_disabled_language(authenticating, button_label.locale)
                        .mt_6()
                        .h(px(36.))
                        .px_4()
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(colors.primary)
                        .text_color(colors.primary_foreground)
                        .shadow_xs()
                        .text_sm()
                        .font_weight(MEDIUM)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(button_label.text)
                        .when(authenticating, |view| view.opacity(0.5))
                        .when(!authenticating, |view| {
                            view.cursor_pointer()
                                .hover(|style| style.bg(colors.primary.opacity(0.9)))
                                .on_click(on_unlock)
                        }),
                ),
        )
}

/// Whether the main window was taken off screen (closed to the background or hidden), rather
/// than covered, minimized or hidden with the rest of the app, which shipping does not lock on.
mod presence {
    use gpui::Window;

    #[cfg(target_os = "macos")]
    pub fn ordered_out(window: &Window) -> bool {
        use objc2::{
            class, msg_send,
            runtime::{AnyObject, Bool},
        };
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return false;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return false;
        };
        let view = handle.ns_view.as_ptr().cast::<AnyObject>();
        // SAFETY: the view belongs to this open window; these are read-only AppKit getters.
        unsafe {
            let ns_window: *mut AnyObject = msg_send![view, window];
            if ns_window.is_null() {
                return false;
            }
            let visible: Bool = msg_send![ns_window, isVisible];
            let minimized: Bool = msg_send![ns_window, isMiniaturized];
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let app_hidden: Bool = msg_send![app, isHidden];
            !visible.as_bool() && !minimized.as_bool() && !app_hidden.as_bool()
        }
    }

    #[cfg(target_os = "windows")]
    pub fn ordered_out(window: &Window) -> bool {
        crate::platform::windows::is_hidden(window)
    }

    #[cfg(target_os = "linux")]
    pub fn ordered_out(window: &Window) -> bool {
        crate::platform::windows::is_withdrawn(window)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    pub fn ordered_out(_window: &Window) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) fn install_for_test(
    runtime: RuntimeHandle,
    locked_notes: HashSet<SessionId>,
    cx: &mut App,
) {
    cx.set_global(AppLock {
        runtime: Some(runtime),
        available: true,
        enabled: Some(false),
        locked_notes: Some(locked_notes),
        ..Default::default()
    });
}

/// Turns the lock on over device authentication that answers every prompt with the returned
/// flag, so the app stays locked until a test sets it and calls [`unlock_app`].
#[cfg(test)]
pub(crate) fn lock_for_test(cx: &mut App) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Answer(Arc<AtomicBool>);

    impl device_auth::DeviceAuth for Answer {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, _: &str) -> futures::channel::oneshot::Receiver<bool> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            let _ = sender.send(self.0.load(Ordering::SeqCst));
            receiver
        }
    }

    let approve = Arc::new(AtomicBool::new(false));
    cx.set_global(device_auth::Installed(Arc::new(Answer(approve.clone()))));
    refresh_availability(cx);
    turn_on(cx);
    approve
}

#[cfg(test)]
mod tests;
