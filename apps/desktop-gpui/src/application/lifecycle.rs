//! Shipping's app lifecycle (`plugins/windows` close→hide, `plugins/tray`):
//! closing the main window hides it and the app keeps running; Quit (shortcut,
//! app menu, or tray) quits immediately through [`ApplicationView::request_quit`].

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use desktop_runtime::{
    CancellationToken, ServiceError, SessionId,
    updater::{InstallConditions, NativeUpdater, ResolvedRelease, VerifiedUpdate},
};
use gpui::{App, AsyncApp, ClipboardItem, Context, Task, WeakEntity, Window};
use serde_json::{Value, json};

#[cfg(target_os = "macos")]
mod quit;
#[cfg(target_os = "macos")]
pub use quit::{QuitKeys, QuitSignal};

use super::ApplicationView;
use crate::{
    contracts::{MeetingIntent, ProductRoute, ReadyUpdate},
    meeting::capture::Phase,
    platform::{
        tray::{ScheduleEvent, TrayAction, TrayModel, TrayState, UpdateMenu},
        updater::{NativeInstaller, pending},
        windows::Restart,
    },
    product::settings,
};

const SCHEDULE_HORIZON_DAYS: i64 = 7;
/// Shipping's `UPDATE_CHECK_INTERVAL_MS`.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// How long an install waits for the feed to confirm it still offers the downloaded release.
const INSTALL_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const UNTITLED: [&str; 4] = [
    "untitled",
    "untitled event",
    "untitled meeting",
    "untitled note",
];

/// A native alert like shipping's `tauri-plugin-dialog` message (also rfd's NSAlert).
/// Returns whether the first button was chosen.
async fn alert(title: &str, message: &str, buttons: Option<(&str, &str)>) -> bool {
    if crate::platform::os::headless() {
        return false;
    }
    let buttons = match buttons {
        Some((ok, cancel)) => rfd::MessageButtons::OkCancelCustom(ok.into(), cancel.into()),
        None => rfd::MessageButtons::Ok,
    };
    let ok = match &buttons {
        rfd::MessageButtons::OkCancelCustom(ok, _) => Some(ok.clone()),
        _ => None,
    };
    let result = crate::platform::os::message_dialog()
        .set_level(rfd::MessageLevel::Info)
        .set_title(title)
        .set_description(message)
        .set_buttons(buttons)
        .show()
        .await;
    match result {
        rfd::MessageDialogResult::Ok => true,
        rfd::MessageDialogResult::Custom(label) => Some(label) == ok,
        _ => false,
    }
}

fn notify(title: &'static str, message: String, cx: &mut App) {
    cx.foreground_executor()
        .spawn(async move {
            alert(title, &message, None).await;
        })
        .detach();
}

/// Shipping's feed for this build's channel and package (`platform/updater.rs`), in a channel
/// run.
fn updater(cx: &App) -> desktop_runtime::Result<Arc<NativeUpdater>> {
    let channel_run = crate::shipping_store::ShippingStore::get(cx).is_some();
    NativeUpdater::new(crate::platform::updater::config(channel_run)?).map(Arc::new)
}

/// With `ANARLOG_QUIT_TIMING` set, a debug build prints when a quit request reaches the one quit
/// path, so every entry point is timed from the same place. Release builds have no hook.
#[cfg(debug_assertions)]
fn mark_quit_requested() {
    if std::env::var_os("ANARLOG_QUIT_TIMING").is_some() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        eprintln!("QUIT_TIMING {ms:.1} quit requested");
    }
}

/// Who asked to install: the tray's dialogs, or the update toast or Settings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Tray,
    Toast,
}

/// "Automatically install updates" once preferences have loaded, which happens right after
/// startup; preferences that never load leave the feed to manual updates.
async fn automatic_updates(this: &WeakEntity<ApplicationView>, cx: &mut AsyncApp) -> Option<bool> {
    for _ in 0..30 {
        let automatic = this
            .read_with(cx, |this, _| this.notifications.automatic_updates())
            .ok()?;
        if automatic.is_some() {
            return automatic;
        }
        cx.background_executor().timer(Duration::from_secs(1)).await;
    }
    Some(false)
}

/// One pass of shipping's `plugins/updater2` loop; `None` once the app is gone. Every pass
/// checks the feed, which also withdraws a downloaded update the feed no longer offers. With
/// automatic updates on, a pass outside a meeting also downloads in the background, quietly: the
/// update installs as the app quits, or at the next launch before its window opens, and never
/// restarts the app while it's in use.
async fn update_pass(
    this: &WeakEntity<ApplicationView>,
    updater: &Arc<NativeUpdater>,
    cx: &mut AsyncApp,
) -> Option<()> {
    let _ = automatic_updates(this, cx).await?;
    let check = this
        .update(cx, |this, cx| {
            let busy = matches!(this.lifecycle.update, UpdateMenu::Downloading(..));
            (!busy && !this.lifecycle.checking && !this.lifecycle.installing && !this.closing)
                .then(|| this.check_feed(updater.clone(), cx))
        })
        .ok()?;
    if let Some(check) = check {
        match check.await {
            Ok(Some(_)) => {}
            Ok(None) => return Some(()),
            Err(error) => {
                tracing::warn!(%error, "update check failed");
                return Some(());
            }
        }
    }
    // Never download while a meeting is captured.
    let download = this
        .update(cx, |this, cx| {
            (this.notifications.automatic_updates() == Some(true) && !this.meeting_live())
                .then(|| this.start_download(false, cx))
                .flatten()
        })
        .ok()?;
    if let Some(download) = download {
        download.await;
    }
    Some(())
}

/// Timed calendar events for the tray, like shipping's `TrayScheduleSync` (all-day and ignored
/// events excluded).
const SCHEDULE_QUERY: &str = "SELECT e.id, substr(e.title,1,4096) AS title, e.meeting_link,
        e.started_at, e.ended_at, e.is_all_day
    FROM events e WHERE e.deleted_at IS NULL
    AND NOT EXISTS(
        SELECT 1 FROM app_settings a,
            json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
        WHERE e.tracking_id_event <> '' AND ignored.type = 'object' AND (
            (a.id = 'ignored_events' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
            OR (a.id = 'ignored_recurring_series' AND e.recurrence_series_id <> ''
                AND json_extract(ignored.value,'$.id') = e.recurrence_series_id)))
    AND julianday(COALESCE(NULLIF(e.ended_at,''), e.started_at)) > julianday('now')
    AND julianday(e.started_at) < julianday('now','+7 days')
    ORDER BY e.started_at, e.id LIMIT 200";

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

fn local_time(date: DateTime<Utc>, timezone: Option<Tz>) -> DateTime<FixedOffset> {
    match timezone {
        Some(timezone) => date.with_timezone(&timezone).fixed_offset(),
        None => date.with_timezone(&Local).fixed_offset(),
    }
}

fn midnight(date: NaiveDate, timezone: Option<Tz>) -> Option<f64> {
    let naive = date.and_hms_opt(0, 0, 0)?;
    let start = match timezone {
        Some(timezone) => timezone
            .from_local_datetime(&naive)
            .earliest()?
            .with_timezone(&Utc),
        None => Local
            .from_local_datetime(&naive)
            .earliest()?
            .with_timezone(&Utc),
    };
    Some(start.timestamp_millis() as f64)
}

pub fn build_schedule(
    rows: &[Value],
    now: DateTime<Utc>,
    timezone: Option<Tz>,
    use_24_hour_time: bool,
) -> Arc<[ScheduleEvent]> {
    let format = if use_24_hour_time {
        "%H:%M"
    } else {
        "%-I:%M %p"
    };
    let time = |at: DateTime<Utc>| local_time(at, timezone).format(format).to_string();
    let horizon = now + chrono::Duration::days(SCHEDULE_HORIZON_DAYS);
    let mut events = rows
        .iter()
        .filter(|row| row["is_all_day"].as_i64() != Some(1))
        .filter_map(|row| {
            let text = |key: &str| row[key].as_str().unwrap_or_default();
            let start = parse_time(text("started_at"))?;
            let end = parse_time(text("ended_at")).filter(|end| *end > start);
            if end.map_or(start <= now, |end| end <= now) || start > horizon {
                return None;
            }
            let day = local_time(start, timezone).date_naive();
            let title = text("title").trim();
            Some(ScheduleEvent {
                id: text("id").into(),
                title: if title.is_empty() {
                    "Untitled event".into()
                } else {
                    title.into()
                },
                meeting_link: Some(text("meeting_link"))
                    .filter(|link| !link.is_empty())
                    .map(Into::into),
                starts_at_ms: start.timestamp_millis() as f64,
                ends_at_ms: end.map(|end| end.timestamp_millis() as f64),
                day_start_ms: midnight(day, timezone)?,
                previous_day_start_ms: midnight(day.pred_opt()?, timezone)?,
                time_label: match end {
                    Some(end) => format!("{} – {}", time(start), time(end)),
                    None => time(start),
                }
                .into(),
            })
        })
        .collect::<Vec<_>>();
    events.sort_by(|a, b| {
        a.starts_at_ms
            .total_cmp(&b.starts_at_ms)
            .then_with(|| a.title.cmp(&b.title))
    });
    events.into()
}

/// Where "Show events in menu bar" persists: shipping's tray scope of `store.json` in a
/// channel run, this profile's `tray.json` in a sandbox.
#[derive(Clone)]
pub(crate) enum TraySettings {
    File(PathBuf),
    Shipping(Arc<anlg_desktop_identity::store_json::StoreJson>),
}

impl TraySettings {
    /// Blocks on the file system.
    pub(crate) fn show_events(&self) -> bool {
        use crate::shipping_store::{SHOW_EVENTS_IN_MENU_BAR, TRAY};
        let stored = match self {
            Self::File(path) => std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|value| value[SHOW_EVENTS_IN_MENU_BAR].as_bool()),
            Self::Shipping(store) => match store.get(TRAY, SHOW_EVENTS_IN_MENU_BAR) {
                Ok(value) => value.and_then(|value| value.as_bool()),
                Err(error) => {
                    tracing::warn!(%error, "failed to load tray event visibility");
                    None
                }
            },
        };
        stored.unwrap_or(true)
    }

    /// Blocks on the file system.
    pub(crate) fn set_show_events(&self, show: bool) -> std::io::Result<()> {
        use crate::shipping_store::{SHOW_EVENTS_IN_MENU_BAR, TRAY};
        match self {
            Self::File(path) => {
                std::fs::write(path, json!({ SHOW_EVENTS_IN_MENU_BAR: show }).to_string())
            }
            Self::Shipping(store) => store.set(TRAY, SHOW_EVENTS_IN_MENU_BAR, json!(show)),
        }
    }
}

/// Lifecycle state owned by the application view.
pub(super) struct Lifecycle {
    tray_settings: TraySettings,
    show_events: bool,
    schedule: Arc<[ScheduleEvent]>,
    recording_title: Option<(SessionId, Option<Arc<str>>)>,
    title_task: Option<Task<()>>,
    schedule_task: Option<Task<()>>,
    update_task: Option<Task<()>>,
    update: UpdateMenu,
    checking: bool,
    installing: bool,
    /// The release the last check found, which Download and Retry fetch.
    release: Option<(Arc<NativeUpdater>, ResolvedRelease)>,
    ready: Option<VerifiedUpdate>,
    /// Where the downloaded update waits for the next launch (`updater::pending`).
    pending_dir: PathBuf,
    /// The last save or removal of the pending update; each waits for the one before it.
    pending_task: Option<futures::future::Shared<Task<()>>>,
    /// The "Stop recording and quit?" alert while it is open.
    quit_confirm: Option<Task<()>>,
    /// Quit hid every window while a recording finalizes.
    pub(super) quit_hidden: bool,
}

impl Lifecycle {
    pub(super) fn new(tray_settings: TraySettings, pending_dir: PathBuf) -> Self {
        Self {
            tray_settings,
            show_events: true,
            schedule: Arc::from([]),
            recording_title: None,
            title_task: None,
            schedule_task: None,
            update_task: None,
            update: UpdateMenu::default(),
            checking: false,
            installing: false,
            release: None,
            ready: None,
            pending_dir,
            pending_task: None,
            quit_confirm: None,
            quit_hidden: false,
        }
    }
}

impl ApplicationView {
    fn capture_phase(&self) -> Option<(Phase, Option<SessionId>, bool)> {
        let update = self.services.as_ref()?.capture.take_update(u64::MAX);
        Some((update.phase, update.session, update.degraded.is_some()))
    }

    pub fn update_menu(&self) -> UpdateMenu {
        self.lifecycle.update.clone()
    }

    /// Restart was chosen and the install is running.
    pub(super) fn update_installing(&self) -> bool {
        self.lifecycle.installing
    }

    /// Tests and the screens harness: an update downloaded and ready to install, without a feed.
    #[cfg(any(test, debug_assertions))]
    pub fn show_ready_update(&mut self, version: &str, cx: &mut Context<Self>) {
        self.lifecycle.update = UpdateMenu::RestartToApply(version.into());
        cx.notify();
    }

    /// Publishes the update a restart would install, for Settings.
    pub(super) fn publish_ready_update(&mut self, cx: &mut Context<Self>) {
        let ready = match &self.lifecycle.update {
            UpdateMenu::RestartToApply(version) if !self.lifecycle.installing => {
                Some(version.clone())
            }
            _ => None,
        };
        if cx.try_global::<ReadyUpdate>().map(|published| &published.0) != Some(&ready) {
            cx.set_global(ReadyUpdate(ready));
        }
    }

    /// Capture is starting or live.
    pub(super) fn recording_in_progress(&self) -> bool {
        self.capture_phase()
            .is_some_and(|(phase, ..)| matches!(phase, Phase::Loading | Phase::Listening))
    }

    /// Capture is starting, live or finalizing.
    pub(super) fn meeting_live(&self) -> bool {
        self.capture_phase().is_some_and(|(phase, ..)| {
            matches!(phase, Phase::Loading | Phase::Listening | Phase::Finalizing)
        })
    }

    /// The capture phase the Dock's recording badge follows.
    pub fn dock_phase(&self) -> Phase {
        self.capture_phase()
            .map_or(Phase::Idle, |(phase, ..)| phase)
    }

    /// The menu-bar tray, which a locked app keeps free of the recording note's title.
    pub fn tray_model(&self, cx: &App) -> TrayModel {
        let (phase, session, degraded) = self.capture_phase().unwrap_or((Phase::Idle, None, false));
        let recording = matches!(phase, Phase::Loading | Phase::Listening);
        let recording_title = self
            .lifecycle
            .recording_title
            .as_ref()
            .filter(|(id, _)| Some(id) == session.as_ref() && !super::lock::is_gated(cx))
            .and_then(|(_, title)| title.clone());
        let now_ms = Utc::now().timestamp_millis() as f64;
        TrayModel::new(
            &TrayState {
                recording,
                degraded: recording && degraded,
                update: self.lifecycle.update.clone(),
                show_events: self.lifecycle.show_events,
                schedule: self.lifecycle.schedule.clone(),
                recording_title,
            },
            now_ms,
        )
    }

    /// Shipping's main-window close: hide and keep running. A platform that cannot hide one
    /// window quits through the drain instead, as does a window whose startup refused the
    /// library; a hide that fails leaves the window open with the error rather than ending
    /// capture.
    pub fn close_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            if self.drain_timed_out {
                self.force_quit_after_drain(cx);
            }
            return;
        }
        if super::startup::refused(cx) {
            self.request_quit(cx);
            return;
        }
        self.main_window_hidden(cx);
        match crate::platform::windows::hide_main(window, cx) {
            Ok(()) => {
                self.main_window_active = false;
                self.sync_product_window_hidden(cx);
                super::lock::main_hidden(cx);
                self.sync_floating_bar(cx);
            }
            Err(ServiceError::Unsupported(_)) => self.request_quit(cx),
            Err(error) => self.status(&error.to_string(), cx),
        }
    }

    pub(super) fn show_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::telemetry::track("show_main_window", &[]);
        if let Err(error) = crate::platform::windows::show_main(window, cx) {
            tracing::warn!(%error, "Could not show the main window");
        }
        cx.activate(true);
        window.activate_window();
        super::lock::main_shown(cx);
    }

    /// Quitting stops an active recording, so it asks first, unless no dialog can be seen to
    /// answer it.
    pub(super) fn confirm_quit_while_recording(&mut self, cx: &mut Context<Self>) {
        if self.lifecycle.quit_confirm.is_some() {
            return;
        }
        if !crate::platform::os::message_dialogs_available() {
            self.request_quit_inner(false, cx);
            return;
        }
        let title = crate::i18n::t("A recording is in progress", cx);
        let message = crate::i18n::t("Stop recording and quit? What was recorded is saved.", cx);
        let stop = crate::i18n::t("Stop and Quit", cx);
        let keep = crate::i18n::t("Keep Recording", cx);
        self.lifecycle.quit_confirm = Some(cx.spawn(async move |this, cx| {
            let confirmed = alert(title, message, Some((stop, keep))).await;
            let _ = this.update(cx, |this, cx| {
                this.lifecycle.quit_confirm = None;
                if confirmed {
                    this.request_quit_inner(false, cx);
                }
                this.answer_stopped_quit();
            });
        }));
    }

    /// While a recording finalizes, quit shows no windows rather than a frozen one.
    pub(super) fn hide_windows_for_quit(&mut self, cx: &mut Context<Self>) {
        self.lifecycle.quit_hidden = true;
        cx.defer(|cx| {
            for window in cx.windows() {
                let _ = window.update(cx, |_, window, cx| {
                    crate::platform::windows::hide_main(window, cx)
                });
            }
        });
    }

    /// Brings back the windows a quit hid when that quit stops, so its reason shows.
    pub(super) fn show_windows_after_quit_stopped(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.lifecycle.quit_hidden) {
            return;
        }
        self.sync_floating_bar(cx);
        let main = self.window;
        let app = cx.entity();
        cx.defer(move |cx| {
            for window in cx.windows().into_iter().filter(|window| *window != main) {
                let _ = window.update(cx, |_, window, cx| {
                    if let Err(error) = crate::platform::windows::show_main(window, cx) {
                        tracing::warn!(%error, "Could not show a window after quit stopped");
                    }
                    window.activate_window();
                });
            }
            let _ = main.update(cx, |_, window, cx| {
                app.update(cx, |app, cx| app.show_main(window, cx));
            });
        });
    }

    /// A real quit. When a draft or pending save holds it back, the main window shows why.
    pub(super) fn quit_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(debug_assertions)]
        mark_quit_requested();
        self.request_quit(cx);
        self.answer_stopped_quit();
        if !self.closing && !self.drained {
            self.show_main(window, cx);
        }
    }

    /// A quit that stopped without a question still open cancels the quit Apple Events it held.
    fn answer_stopped_quit(&self) {
        if !self.closing && self.lifecycle.quit_confirm.is_none() {
            crate::native_events::answer_quit_events(false);
        }
    }

    pub(super) fn lifecycle_action(
        &mut self,
        action: TrayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            TrayAction::Open => self.show_main(window, cx),
            TrayAction::StartMeeting => {
                self.show_main(window, cx);
                if self.writers_paused || self.closing {
                    self.status("Finish pending work before starting capture.", cx);
                } else {
                    self.workspace.update(cx, |view, cx| view.create(true, cx));
                }
            }
            TrayAction::Settings => {
                self.show_main(window, cx);
                self.open_product(ProductRoute::Settings, window, cx);
            }
            TrayAction::ToggleShowEvents => {
                let show = !self.lifecycle.show_events;
                self.lifecycle.show_events = show;
                let settings = self.lifecycle.tray_settings.clone();
                cx.background_executor()
                    .spawn(async move {
                        if let Err(error) = settings.set_show_events(show) {
                            tracing::warn!(%error, "failed to persist tray event visibility");
                        }
                    })
                    .detach();
            }
            TrayAction::CheckUpdate => self.check_for_updates(cx),
            TrayAction::Hide => {
                self.main_window_hidden(cx);
                match crate::platform::windows::hide_main(window, cx) {
                    Ok(()) => {
                        self.main_window_active = false;
                        self.sync_product_window_hidden(cx);
                        super::lock::main_hidden(cx);
                        self.sync_floating_bar(cx);
                    }
                    Err(error) => self.status(&error.to_string(), cx),
                }
            }
            TrayAction::Quit => self.quit_now(window, cx),
            TrayAction::Agenda(id) => self.open_agenda_event(id, window, cx),
        }
    }

    pub(super) fn show_about(&mut self, cx: &mut Context<Self>) {
        let message = format!(
            "- App Name: Anarlog\n- App Version: {}\n- SHA:\n  {}",
            crate::platform::package::VERSION,
            env!("ANARLOG_GIT_SHA")
        );
        let title = crate::i18n::t("About Anarlog", cx);
        let copy = crate::i18n::t("Copy", cx);
        let cancel = crate::i18n::t("Cancel", cx);
        cx.spawn(async move |_, cx| {
            if alert(title, &message, Some((copy, cancel))).await {
                cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(message)));
            }
        })
        .detach();
    }

    /// Shipping's agenda item: a note for the event that starts recording, plus its link.
    fn open_agenda_event(&mut self, id: Arc<str>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(link) = self
            .lifecycle
            .schedule
            .iter()
            .find(|event| event.id == id)
            .map(|event| event.meeting_link.clone())
        else {
            return;
        };
        self.show_main(window, cx);
        if let Some(link) = link.filter(|link| !link.trim().is_empty()) {
            cx.open_url(&link);
        }
        if self.writers_paused || self.closing {
            self.status("Finish pending work before starting capture.", cx);
            return;
        }
        let viewer = self
            .native
            .as_ref()
            .and_then(|native| native.cloud.service.as_ref())
            .and_then(|cloud| cloud.scope().account_id.clone());
        let reply = crate::workspace::calendar::open_event(&self.runtime, id, viewer);
        cx.spawn_in(window, async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(session) => {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.open_session(session.clone(), cx)
                    });
                    this.open_meeting(
                        MeetingIntent::Start {
                            session_id: session,
                        },
                        window,
                        cx,
                    );
                }
                Err(error) => this.status(&format!("Note not created: {error}"), cx),
            });
        })
        .detach();
    }

    /// Follows the recording note's title for the menu-bar title (`tray-recording.tsx`).
    pub(super) fn sync_recording_title(&mut self, cx: &mut Context<Self>) {
        let session = self
            .capture_phase()
            .filter(|(phase, ..)| matches!(phase, Phase::Loading | Phase::Listening))
            .and_then(|(_, session, _)| session);
        if self.lifecycle.recording_title.as_ref().map(|(id, _)| id) == session.as_ref() {
            return;
        }
        self.lifecycle.title_task = None;
        self.lifecycle.recording_title = session.clone().map(|id| (id, None));
        let Some(session) = session else {
            return;
        };
        let reply = self.runtime.watch_query(
            "SELECT title FROM sessions WHERE id = ?1".into(),
            vec![json!(session.0)],
        );
        self.lifecycle.title_task = Some(cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                return;
            };
            loop {
                let title = watch
                    .snapshots
                    .borrow_and_update()
                    .rows
                    .first()
                    .and_then(|row| row["title"].as_str())
                    .map(str::trim)
                    .filter(|title| {
                        !title.is_empty() && !UNTITLED.contains(&title.to_lowercase().as_str())
                    })
                    .map(Arc::<str>::from);
                let applied = this.update(cx, |this, _| {
                    if let Some((id, current)) = &mut this.lifecycle.recording_title
                        && *id == session
                    {
                        *current = title;
                    }
                });
                if applied.is_err() || watch.snapshots.changed().await.is_err() {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        }));
    }

    /// Publishes the calendar schedule and "Show events in menu bar" to the tray.
    pub(super) fn start_lifecycle(&mut self, cx: &mut Context<Self>) {
        let settings = self.lifecycle.tray_settings.clone();
        cx.spawn(async move |this, cx| {
            let show = cx
                .background_executor()
                .spawn(async move { settings.show_events() })
                .await;
            let _ = this.update(cx, |this, _| this.lifecycle.show_events = show);
        })
        .detach();
        let runtime = self.runtime.clone();
        let events = runtime.watch_query(SCHEDULE_QUERY.into(), vec![]);
        let preferences = settings::watch(&runtime);
        self.lifecycle.schedule_task = Some(cx.spawn(async move |this, cx| {
            let watches = async {
                Ok::<_, ServiceError>((events?.receive().await?, preferences?.receive().await?))
            }
            .await;
            let (mut events, mut preferences) = match watches {
                Ok(watches) => watches,
                Err(error) => {
                    tracing::warn!(%error, "tray schedule is unavailable");
                    return;
                }
            };
            let mut loaded: Option<Instant> = None;
            loop {
                let (changed, preferences_changed) = (
                    events.snapshots.has_changed(),
                    preferences.snapshots.has_changed(),
                );
                if changed.is_err()
                    || preferences_changed.is_err()
                    || events.terminal_error().is_some()
                {
                    break;
                }
                // The query is bounded by "now", so it is also re-read every few minutes.
                let stale = loaded.is_none_or(|at| at.elapsed() >= Duration::from_secs(300));
                if stale || changed.is_ok_and(|c| c) || preferences_changed.is_ok_and(|c| c) {
                    events.snapshots.mark_unchanged();
                    let rows = preferences.snapshots.borrow_and_update().rows.clone();
                    let snapshot = settings::decode(&rows).unwrap_or_default();
                    let use_24_hour_time = snapshot
                        .get("use_24_hour_time")
                        .and_then(|setting| setting.value.as_bool())
                        .unwrap_or(false);
                    let timezone = snapshot
                        .get("timezone")
                        .and_then(|setting| setting.value.as_str())
                        .and_then(|timezone| timezone.parse::<Tz>().ok());
                    let read = runtime.read(CancellationToken::new(), move |services| async move {
                        services
                            .executor
                            .execute(SCHEDULE_QUERY.into(), vec![])
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    });
                    match async { read?.receive().await }.await {
                        Ok(rows) => {
                            let schedule =
                                build_schedule(&rows, Utc::now(), timezone, use_24_hour_time);
                            if this
                                .update(cx, |this, _| this.lifecycle.schedule = schedule)
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) => tracing::warn!(%error, "tray schedule read failed"),
                    }
                    loaded = Some(Instant::now());
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
            let _ = events.unsubscribe().await;
            let _ = preferences.unsubscribe().await;
        }));
    }

    /// One feed check, from startup, the 30-minute timer or the tray. A found release becomes
    /// `Available` unless a download, ready update or same-version failure owns the state, like
    /// shipping's update events.
    fn check_feed(
        &mut self,
        updater: Arc<NativeUpdater>,
        cx: &mut Context<Self>,
    ) -> Task<desktop_runtime::Result<Option<Arc<str>>>> {
        self.lifecycle.checking = true;
        let reply = updater.check(&self.runtime, CancellationToken::new());
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            this.update(cx, |this, cx| {
                this.lifecycle.checking = false;
                let release = result?;
                let found = release.as_ref().map(release_version);
                let replace = !this.lifecycle.installing
                    && replaces_on_check(&this.lifecycle.update, found.as_ref());
                if replace {
                    if this.lifecycle.ready.take().is_some() {
                        this.clear_pending_update(cx);
                    }
                    this.lifecycle.update = found
                        .clone()
                        .map_or(UpdateMenu::CheckForUpdate, UpdateMenu::Available);
                    this.lifecycle.release = release.map(|release| (updater, release));
                    cx.notify();
                }
                Ok(found)
            })
            .map_err(|_| ServiceError::Closed)?
        })
    }

    /// Like shipping's updater, a build with a feed runs [`update_pass`] at startup and every
    /// 30 minutes. Starts once, whether or not native services start.
    pub(super) fn watch_updates(&mut self, cx: &mut Context<Self>) {
        if self.lifecycle.update_task.is_some() {
            return;
        }
        let updater = match updater(cx) {
            Ok(updater) => updater,
            Err(error) => {
                tracing::info!(%error, "updates are off");
                return;
            }
        };
        self.lifecycle.update_task = Some(cx.spawn(async move |this, cx| {
            while update_pass(&this, &updater, cx).await.is_some() {
                cx.background_executor().timer(UPDATE_CHECK_INTERVAL).await;
            }
        }));
    }

    /// Shipping's "Check for Updates" item (`tray_check_update.rs`) and its dialogs.
    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        match self.lifecycle.update {
            UpdateMenu::Downloading(..) => return,
            UpdateMenu::RestartToApply(_) => return self.apply_update(true, cx),
            _ if self.lifecycle.checking || self.closing => return,
            _ => {}
        }
        let updater = match updater(cx) {
            Ok(updater) => updater,
            Err(error) => {
                return notify(
                    "Update Check Failed",
                    format!("Failed to check for updates: {error}"),
                    cx,
                );
            }
        };
        let check = self.check_feed(updater, cx);
        let check_title = crate::i18n::t("Check for Updates", cx);
        let download = crate::i18n::t("Download", cx);
        cx.spawn(async move |this, cx| {
            let version = match check.await {
                Ok(Some(version)) => version,
                Ok(None) => {
                    alert(
                        check_title,
                        "There are currently no updates available.",
                        None,
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    alert(
                        "Update Check Failed",
                        &format!("Failed to check for updates: {error}"),
                        None,
                    )
                    .await;
                    return;
                }
            };
            let accepted = alert(
                "Update Available",
                &format!("Update v{version} is available!"),
                Some((download, "Later")),
            )
            .await;
            if accepted {
                let _ = this.update(cx, |this, cx| this.download_update(true, cx));
            }
        })
        .detach();
    }

    /// Downloads the release the last check found: the tray dialog's Download and the toast's
    /// Download and Retry.
    pub(super) fn download_update(&mut self, from_tray: bool, cx: &mut Context<Self>) {
        if let Some(download) = self.start_download(from_tray, cx) {
            download.detach();
        }
    }

    /// The download, which resolves to whether it verified; `None` when nothing starts.
    fn start_download(&mut self, from_tray: bool, cx: &mut Context<Self>) -> Option<Task<bool>> {
        let busy = matches!(
            self.lifecycle.update,
            UpdateMenu::Downloading(..) | UpdateMenu::RestartToApply(_)
        );
        if busy || self.lifecycle.installing || self.closing {
            return None;
        }
        let (updater, release) = self.lifecycle.release.clone()?;
        let version = release_version(&release);
        let progress = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
        let reply = {
            let progress = progress.clone();
            updater.download_with_progress(
                &self.runtime,
                release,
                CancellationToken::new(),
                move |chunk, total| {
                    progress.0.fetch_add(chunk as u64, Ordering::Relaxed);
                    progress.1.store(total.unwrap_or(0), Ordering::Relaxed);
                },
            )
        };
        self.lifecycle.update = UpdateMenu::Downloading(version.clone(), None);
        cx.notify();
        Some(cx.spawn(async move |this, cx| {
            let download = async { reply?.receive().await };
            futures::pin_mut!(download);
            // Chunks arrive on the runtime; the percentage is published every 250 ms.
            let result = loop {
                let tick = cx.background_executor().timer(Duration::from_millis(250));
                futures::pin_mut!(tick);
                match futures::future::select(download.as_mut(), tick).await {
                    futures::future::Either::Left((result, _)) => break result,
                    futures::future::Either::Right(_) => {
                        let percent = download_percent(
                            progress.0.load(Ordering::Relaxed),
                            progress.1.load(Ordering::Relaxed),
                        );
                        let alive = this.update(cx, |this, cx| {
                            if let UpdateMenu::Downloading(_, shown) = &mut this.lifecycle.update
                                && *shown != percent
                            {
                                *shown = percent;
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            return false;
                        }
                    }
                }
            };
            let failed = this.update(cx, |this, cx| {
                cx.notify();
                match result {
                    Ok(update) => {
                        this.lifecycle.ready = Some(update);
                        this.lifecycle.update = UpdateMenu::RestartToApply(version);
                        this.save_pending_update(cx);
                        None
                    }
                    Err(error) => {
                        crate::telemetry::track(
                            "update_failed",
                            &crate::telemetry::failure_properties(&error, "download"),
                        );
                        // Shipping's toast shows the download error; its tray, a dialog.
                        let message = if from_tray {
                            "Failed to download update.".into()
                        } else {
                            error.to_string().into()
                        };
                        this.lifecycle.update = UpdateMenu::Failed(version, message);
                        Some(error)
                    }
                }
            });
            if from_tray && let Ok(Some(error)) = &failed {
                alert(
                    "Update Failed",
                    &format!("Failed to download update: {error}"),
                    None,
                )
                .await;
            }
            matches!(failed, Ok(None))
        }))
    }

    /// Shipping's Restart (toast) and "Restart to Apply Update" (tray).
    pub(super) fn apply_update(&mut self, from_tray: bool, cx: &mut Context<Self>) {
        let source = if from_tray {
            Source::Tray
        } else {
            Source::Toast
        };
        if let Some(install) = self.install_update(source, cx) {
            install.detach();
        }
    }

    /// Installs the downloaded update, then quits through the drain into it: the new package
    /// relaunches, or on Windows the NSIS installer runs and relaunches it. The install
    /// resolves to whether it succeeded; `None` when it doesn't start. Nothing installs while
    /// a meeting is captured.
    fn install_update(&mut self, source: Source, cx: &mut Context<Self>) -> Option<Task<bool>> {
        if self.lifecycle.installing || self.closing || self.drained || self.shutdown_begun() {
            return None;
        }
        let installer = NativeUpdater::permit_install(InstallConditions {
            meeting_active: self.meeting_live(),
            ..Default::default()
        })
        .and_then(|()| NativeInstaller::current());
        let installer = match installer {
            Ok(installer) => installer,
            Err(error) => {
                let message = format!("Failed to install update: {error}");
                match source {
                    Source::Tray => notify("Update Failed", message, cx),
                    Source::Toast => super::toasts::error(message, cx),
                }
                return None;
            }
        };
        if self
            .product
            .as_ref()
            .is_some_and(|view| !view.update(cx, |view, cx| view.can_close(cx)))
        {
            return None;
        }
        let Some(update) = self.lifecycle.ready.take() else {
            self.lifecycle.update = UpdateMenu::CheckForUpdate;
            return None;
        };
        let Some((updater, _)) = self.lifecycle.release.clone() else {
            self.lifecycle.update = UpdateMenu::CheckForUpdate;
            return None;
        };
        let version = release_version(&update.release);
        self.lifecycle.installing = true;
        cx.notify();
        let runtime = self.runtime.clone();
        let updater_for_check = updater.clone();
        let runtime_for_check = runtime.clone();
        let executor = cx.background_executor().clone();
        Some(cx.spawn(async move |this, cx| {
            // `Withdrawn` when the feed no longer offers the downloaded release.
            let expected = update.release.version.clone();
            let outcome = install_if_still_offered(
                &expected,
                update,
                cx,
                || {
                    let updater = updater_for_check.clone();
                    let runtime = runtime_for_check.clone();
                    // A quit waits on this check, so a feed that doesn't answer fails it.
                    let timeout = executor.timer(INSTALL_CHECK_TIMEOUT);
                    async move {
                        let check = async {
                            updater
                                .check(&runtime, CancellationToken::new())?
                                .receive()
                                .await
                                .map(|offered| offered.map(|offered| offered.version))
                        };
                        futures::pin_mut!(check, timeout);
                        match futures::future::select(check, timeout).await {
                            futures::future::Either::Left((offered, _)) => offered,
                            futures::future::Either::Right(_) => Err(ServiceError::Failed(
                                "The update feed didn't answer in time.".into(),
                            )),
                        }
                    }
                },
                |cx| {
                    this.update(cx, |this, cx| {
                        this.can_install_now(cx).then(|| this.pause_writers(cx))
                    })
                    .map_err(|_| ServiceError::Closed)
                },
                |cx| {
                    this.update(cx, |this, cx| this.can_install_now(cx))
                        .map_err(|_| ServiceError::Closed)
                },
                |update| async move {
                    runtime
                        .service(move |_| async move { installer.install(update).await })?
                        .receive()
                        .await
                },
            )
            .await;
            let outcome = this.update(cx, |this, cx| {
                this.lifecycle.installing = false;
                cx.notify();
                match outcome {
                    Ok(InstallOutcome::Installed(restart)) => {
                        crate::platform::windows::request_restart(restart);
                        this.request_quit_after_update(cx);
                        (true, None)
                    }
                    Ok(InstallOutcome::Deferred(update)) => {
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                        this.lifecycle.ready = Some(update);
                        (false, None)
                    }
                    Ok(InstallOutcome::Withdrawn) => {
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                        this.lifecycle.update = UpdateMenu::CheckForUpdate;
                        this.lifecycle.release = None;
                        this.clear_pending_update(cx);
                        (
                            false,
                            Some(ServiceError::Unsupported(
                                "This update is no longer available.".into(),
                            )),
                        )
                    }
                    Err(error) => {
                        crate::telemetry::track(
                            "update_failed",
                            &crate::telemetry::failure_properties(&error, "install"),
                        );
                        // The verified bytes were consumed; Retry downloads the release again.
                        this.lifecycle.update =
                            UpdateMenu::Failed(version, error.to_string().into());
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                        (false, Some(error))
                    }
                }
            });
            if source == Source::Tray
                && let Ok((_, Some(error))) = &outcome
            {
                alert(
                    "Update Failed",
                    &format!("Failed to install update: {error}"),
                    None,
                )
                .await;
            }
            // Automatic updates hide the update toast that would otherwise report this.
            if source == Source::Toast
                && let Ok((_, Some(error))) = &outcome
            {
                let message = format!("Failed to install update: {error}");
                let _ = this.update(cx, |this, cx| {
                    if this.notifications.automatic_updates() == Some(true) {
                        super::toasts::error(message, cx);
                    }
                });
            }
            matches!(outcome, Ok((true, _)))
        }))
    }

    /// The guards every install re-checks before pausing writers and again right before it
    /// installs.
    fn can_install_now(&mut self, cx: &mut Context<Self>) -> bool {
        !(self.closing
            || self.drained
            || self.shutdown_begun()
            || self.meeting_live()
            || self
                .product
                .as_ref()
                .is_some_and(|view| !view.update(cx, |view, cx| view.can_close(cx))))
    }

    /// Keeps the downloaded update on disk, so the next launch installs it before its window
    /// opens unless Restart installs it first. A download that finishes once quit has begun
    /// isn't kept, so no save outlives the quit; the next run downloads it again.
    pub(super) fn save_pending_update(&mut self, cx: &mut Context<Self>) {
        if self.closing || self.drained {
            return;
        }
        let Some(update) = self.lifecycle.ready.clone() else {
            return;
        };
        if self.notifications.automatic_updates() != Some(true)
            || !crate::platform::updater::installs_automatically()
        {
            return;
        }
        let dir = self.lifecycle.pending_dir.clone();
        self.pending_update_task(cx, move || {
            let version = release_version(&update.release);
            if let Err(error) = pending::save(&dir, &version, update.bytes()) {
                tracing::warn!(%error, "the downloaded update was not kept for the next launch");
            }
        });
    }

    /// Drops the update the next launch would install: withdrawn, replaced, or automatic
    /// updates turned off.
    pub(super) fn clear_pending_update(&mut self, cx: &mut Context<Self>) {
        let dir = self.lifecycle.pending_dir.clone();
        self.pending_update_task(cx, move || pending::clear(&dir));
    }

    /// Before quit exits: every save asked for so far finishes, also across a refused quit, and a
    /// kept download is dropped when the stored setting turns automatic updates off, even before
    /// the settings observer has run. A library too busy to answer within 2 seconds keeps it.
    pub(super) fn settle_pending_update(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let previous = self.lifecycle.pending_task.clone();
        let dir = self.lifecycle.pending_dir.clone();
        let runtime = self.runtime.clone();
        let executor = cx.background_executor().clone();
        cx.background_executor().spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            if pending::find(&dir).is_none() {
                return;
            }
            let timeout = executor.timer(Duration::from_secs(2));
            let read = std::pin::pin!(crate::meeting::config::preferences(&runtime));
            if let futures::future::Either::Left((Ok(settings), _)) =
                futures::future::select(read, std::pin::pin!(timeout)).await
                && settings.value("automatic_updates") == &Value::Bool(false)
            {
                pending::clear(&dir);
            }
        })
    }

    /// Saves and removals run in the order they were asked for, so the last one wins.
    fn pending_update_task(&mut self, cx: &mut Context<Self>, run: impl FnOnce() + Send + 'static) {
        let previous = self.lifecycle.pending_task.take();
        let task = cx.background_executor().spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            run();
        });
        self.lifecycle.pending_task = Some(futures::FutureExt::shared(task));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InstallOutcome<U> {
    Installed(Restart),
    Withdrawn,
    Deferred(U),
}

/// Re-checks the feed and install eligibility before pausing writers and again right before
/// installing, dropping downloaded bytes if the release was withdrawn or replaced (a rollback) or
/// restoring them if a UI/meeting guard defers installation.
async fn install_if_still_offered<
    C,
    V,
    U,
    FCheck,
    FCheckFut,
    FPause,
    FPauseFut,
    FCanInstall,
    FInstall,
    FInstallFut,
>(
    expected: &V,
    update: U,
    cx: &mut C,
    mut check: FCheck,
    pause: FPause,
    mut can_install: FCanInstall,
    install: FInstall,
) -> desktop_runtime::Result<InstallOutcome<U>>
where
    V: PartialEq,
    FCheck: FnMut() -> FCheckFut,
    FCheckFut: std::future::Future<Output = desktop_runtime::Result<Option<V>>>,
    FPause: FnOnce(&mut C) -> desktop_runtime::Result<Option<FPauseFut>>,
    FPauseFut: std::future::Future<Output = desktop_runtime::Result<()>>,
    FCanInstall: FnMut(&mut C) -> desktop_runtime::Result<bool>,
    FInstall: FnOnce(U) -> FInstallFut,
    FInstallFut: std::future::Future<Output = desktop_runtime::Result<Restart>>,
{
    let offered = check().await?;
    if offered.is_none_or(|offered| &offered != expected) {
        return Ok(InstallOutcome::Withdrawn);
    }
    let Some(pause) = pause(cx)? else {
        return Ok(InstallOutcome::Deferred(update));
    };
    pause.await?;
    let offered = check().await?;
    if offered.is_none_or(|offered| &offered != expected) {
        return Ok(InstallOutcome::Withdrawn);
    }
    if !can_install(cx)? {
        return Ok(InstallOutcome::Deferred(update));
    }
    install(update).await.map(InstallOutcome::Installed)
}

/// Whether a check's result replaces the update state, like shipping's update events: a found
/// release becomes `Available` unless a download, a ready update or a same-version failure owns
/// the state. A ready update the feed no longer offers, withdrawn or replaced (a rollback), is
/// dropped rather than installed.
fn replaces_on_check(current: &UpdateMenu, found: Option<&Arc<str>>) -> bool {
    match current {
        UpdateMenu::CheckForUpdate | UpdateMenu::Available(_) => true,
        UpdateMenu::Failed(version, _) => found.is_some_and(|found| found != version),
        UpdateMenu::RestartToApply(version) => found != Some(version),
        UpdateMenu::Downloading(..) => false,
    }
}

fn release_version(release: &ResolvedRelease) -> Arc<str> {
    release.version.to_string().into()
}

/// Shipping's `Math.round(progress * 100)`, or `None` until the content length is known.
fn download_percent(downloaded: u64, total: u64) -> Option<u8> {
    (total > 0).then(|| ((downloaded as f64 / total as f64).clamp(0., 1.) * 100.).round() as u8)
}
#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Focusable as _};

    use super::*;

    #[test]
    fn a_ready_update_the_feed_no_longer_offers_is_dropped() {
        let (ready, newer) = (Arc::<str>::from("1.5.0"), Arc::<str>::from("1.5.1"));
        let restart = UpdateMenu::RestartToApply(ready.clone());
        assert!(replaces_on_check(&restart, None));
        assert!(!replaces_on_check(&restart, Some(&ready)));
        assert!(replaces_on_check(&restart, Some(&newer)));
        let failed = UpdateMenu::Failed(ready.clone(), "offline".into());
        assert!(!replaces_on_check(&failed, Some(&ready)));
        assert!(replaces_on_check(&failed, Some(&newer)));
        assert!(!replaces_on_check(
            &UpdateMenu::Downloading(ready.clone(), None),
            None
        ));
    }

    #[test]
    fn install_recheck_skips_withdrawn_or_replaced_release_before_pausing_writers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        use futures::executor::block_on;

        for offered in [None, Some("1.4.9")] {
            let paused = AtomicBool::new(false);
            let installed = AtomicBool::new(false);
            let mut state = ();
            let result = block_on(install_if_still_offered(
                &"1.5.0",
                "bytes",
                &mut state,
                || async move { Ok(offered) },
                |_| {
                    paused.store(true, Ordering::SeqCst);
                    Ok(Some(async { Ok(()) }))
                },
                |_| Ok(true),
                |_| {
                    installed.store(true, Ordering::SeqCst);
                    async { Ok(Restart::App) }
                },
            ))
            .unwrap();
            assert_eq!(result, InstallOutcome::Withdrawn);
            assert!(!paused.load(Ordering::SeqCst));
            assert!(!installed.load(Ordering::SeqCst));
        }

        let checks = AtomicUsize::new(0);
        let installed = AtomicBool::new(false);
        let mut state = ();
        let deferred = block_on(install_if_still_offered(
            &"1.5.0",
            "bytes",
            &mut state,
            || {
                checks.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some("1.5.0")) }
            },
            |_| Ok(None::<std::future::Ready<desktop_runtime::Result<()>>>),
            |_| Ok(true),
            |_| {
                installed.store(true, Ordering::SeqCst);
                async { Ok(Restart::App) }
            },
        ))
        .unwrap();
        assert_eq!(deferred, InstallOutcome::Deferred("bytes"));
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        assert!(!installed.load(Ordering::SeqCst));

        let checks = AtomicUsize::new(0);
        let paused = AtomicBool::new(false);
        let installed = AtomicBool::new(false);
        let mut state = ();
        let withdrawn_after_pause = block_on(install_if_still_offered(
            &"1.5.0",
            "bytes",
            &mut state,
            || {
                let first = checks.fetch_add(1, Ordering::SeqCst) == 0;
                async move { Ok(first.then_some("1.5.0")) }
            },
            |_| {
                paused.store(true, Ordering::SeqCst);
                Ok(Some(async { Ok(()) }))
            },
            |_| Ok(true),
            |_| {
                installed.store(true, Ordering::SeqCst);
                async { Ok(Restart::App) }
            },
        ))
        .unwrap();
        assert_eq!(withdrawn_after_pause, InstallOutcome::Withdrawn);
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert!(paused.load(Ordering::SeqCst));
        assert!(!installed.load(Ordering::SeqCst));

        let checks = AtomicUsize::new(0);
        let paused = AtomicBool::new(false);
        let installed = AtomicBool::new(false);
        let mut state = ();
        let deferred_after_recheck = block_on(install_if_still_offered(
            &"1.5.0",
            "bytes",
            &mut state,
            || {
                checks.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some("1.5.0")) }
            },
            |_| {
                paused.store(true, Ordering::SeqCst);
                Ok(Some(async { Ok(()) }))
            },
            |_| Ok(false),
            |_| {
                installed.store(true, Ordering::SeqCst);
                async { Ok(Restart::App) }
            },
        ))
        .unwrap();
        assert_eq!(deferred_after_recheck, InstallOutcome::Deferred("bytes"));
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert!(paused.load(Ordering::SeqCst));
        assert!(!installed.load(Ordering::SeqCst));

        let checks = AtomicUsize::new(0);
        let paused = AtomicBool::new(false);
        let mut state = ();
        let result = block_on(install_if_still_offered(
            &"1.5.0",
            "bytes",
            &mut state,
            || {
                checks.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some("1.5.0")) }
            },
            |_| {
                paused.store(true, Ordering::SeqCst);
                Ok(Some(async { Ok(()) }))
            },
            |_| Ok(true),
            |payload| async move {
                assert_eq!(payload, "bytes");
                Ok(Restart::App)
            },
        ))
        .unwrap();
        assert_eq!(result, InstallOutcome::Installed(Restart::App));
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert!(paused.load(Ordering::SeqCst));
    }

    #[test]
    fn channel_tray_toggle_lives_in_shipping_store_json() {
        let root = tempfile::tempdir().unwrap();
        let store = Arc::new(anlg_desktop_identity::store_json::StoreJson::at(
            root.path().join("store.json"),
        ));
        let settings = TraySettings::Shipping(store.clone());
        assert!(settings.show_events());
        store
            .set("tray", "show_events_in_menu_bar", json!(false))
            .unwrap();
        assert!(!settings.show_events());

        settings.set_show_events(true).unwrap();
        assert_eq!(
            store.get("tray", "show_events_in_menu_bar").unwrap(),
            Some(json!(true))
        );
    }

    #[test]
    fn tray_schedule_skips_all_day_and_finished_events_and_labels_local_days() {
        let now = DateTime::parse_from_rfc3339("2026-11-17T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rows = [
            json!({"id":"later","title":"  ","started_at":"2026-11-18T01:00:00Z","ended_at":"","is_all_day":0,"meeting_link":"https://meet.example/x"}),
            json!({"id":"standup","title":"Standup","started_at":"2026-11-17T09:00:00Z","ended_at":"2026-11-17T09:30:00Z","is_all_day":0,"meeting_link":""}),
            json!({"id":"done","title":"Done","started_at":"2026-11-17T06:00:00Z","ended_at":"2026-11-17T07:00:00Z","is_all_day":0}),
            json!({"id":"holiday","title":"Holiday","started_at":"2026-11-17T00:00:00Z","ended_at":"2026-11-18T00:00:00Z","is_all_day":1}),
        ];
        let seoul: Tz = "Asia/Seoul".parse().unwrap();
        let schedule = build_schedule(&rows, now, Some(seoul), false);
        let ids = schedule.iter().map(|event| &*event.id).collect::<Vec<_>>();
        assert_eq!(ids, ["standup", "later"]);
        assert_eq!(&*schedule[0].time_label, "6:00 PM – 6:30 PM");
        assert_eq!(&*schedule[1].title, "Untitled event");
        assert_eq!(
            schedule[1].meeting_link.as_deref(),
            Some("https://meet.example/x")
        );
        // 2026-11-18T01:00Z is 10:00 on the 18th in Seoul: "Tomorrow" from 17:00 local time.
        let sections =
            crate::platform::tray::agenda_sections(&schedule, now.timestamp_millis() as f64, true);
        assert_eq!(
            sections
                .iter()
                .map(|section| section.label)
                .collect::<Vec<_>>(),
            ["Today", "Tomorrow"]
        );
    }

    fn wait_until(
        cx: &mut gpui::TestAppContext,
        mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
    ) {
        for _ in 0..2000 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition did not become true before timeout");
    }

    fn try_edit(
        window: gpui::AnyWindowHandle,
        editor: &gpui::Entity<crate::editor::EditorPane>,
        text: &str,
        cx: &mut gpui::TestAppContext,
    ) -> bool {
        cx.update(|cx| {
            cx.update_window(window, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    gpui::EntityInputHandler::replace_text_in_range(editor, None, text, window, cx);
                    editor.is_dirty()
                })
            })
            .unwrap()
        })
    }

    fn flush_editor(
        editor: &gpui::Entity<crate::editor::EditorPane>,
        cx: &mut gpui::TestAppContext,
    ) {
        let flush = cx.update(|cx| editor.update(cx, |editor, _| editor.flush()));
        let (tx, mut rx) = futures::channel::oneshot::channel();
        cx.spawn(async move |_| {
            let _ = tx.send(flush.await);
        })
        .detach();
        wait_until(cx, |_| {
            rx.try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .transpose()
                .unwrap()
                .is_some()
        });
        wait_until(cx, |cx| !cx.read(|cx| editor.read(cx).is_dirty()));
    }

    static QUIT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct DetachedNoteFixture {
        _quit_guard: std::sync::MutexGuard<'static, ()>,
        _profile: tempfile::TempDir,
        runtime: desktop_runtime::RuntimeHandle,
        main_window: gpui::AnyWindowHandle,
        app_entity: gpui::Entity<ApplicationView>,
        session_id: SessionId,
        main_memo: gpui::Entity<crate::editor::EditorPane>,
        main_summary: gpui::Entity<crate::editor::EditorPane>,
        detached_window: gpui::AnyWindowHandle,
        detached_memo: gpui::Entity<crate::editor::EditorPane>,
        detached_summary: gpui::Entity<crate::editor::EditorPane>,
    }

    fn verify_editable_and_flush(
        app: &DetachedNoteFixture,
        marker: &str,
        cx: &mut gpui::TestAppContext,
    ) {
        let _ = cx.update(|cx| {
            let _ = cx.update_window(app.main_window, |_, window, cx| {
                cx.focus_handle().focus(window, cx)
            });
            cx.update_window(app.detached_window, |_, window, cx| {
                cx.focus_handle().focus(window, cx)
            })
        });
        cx.run_until_parked();
        let memo_tag = format!(" {marker}-memo");
        let detached_tag = format!(" {marker}-detached");
        let summary_tag = format!(" {marker}-summary");
        assert!(try_edit(app.main_window, &app.main_memo, &memo_tag, cx));
        flush_editor(&app.main_memo, cx);
        wait_until(cx, |cx| {
            cx.read(|cx| {
                app.detached_memo
                    .read(cx)
                    .init
                    .document
                    .body
                    .contains(memo_tag.trim())
            })
        });
        assert!(try_edit(
            app.detached_window,
            &app.detached_memo,
            &detached_tag,
            cx
        ));
        flush_editor(&app.detached_memo, cx);
        wait_until(cx, |cx| {
            cx.read(|cx| {
                app.main_memo
                    .read(cx)
                    .init
                    .document
                    .body
                    .contains(detached_tag.trim())
            })
        });
        assert!(try_edit(
            app.main_window,
            &app.main_summary,
            &summary_tag,
            cx
        ));
        flush_editor(&app.main_summary, cx);
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let note = app.app_entity.read(cx).workspace.read(cx).note().read(cx);
                !note.has_unsaved_title(cx) && !note.has_unsaved_summary(cx)
            })
        });
    }

    fn open_app_with_detached_note(cx: &mut gpui::TestAppContext) -> DetachedNoteFixture {
        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let created = futures::executor::block_on(
            runtime
                .create_note("Quit drain note".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_id = created.summary.id;
        let summary_sid = session_id.0.clone();
        let summary_body = json!({
            "type": "doc",
            "content": [
                {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Quit drain note"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Summary body"}]}
            ]
        })
        .to_string();
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                             VALUES ('quit-summary', ?, 'summary', '', 'prosemirror_json', ?, 0)"
                                .into(),
                            vec![json!(summary_sid), json!(summary_body)],
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = runtime.clone();
        let root_path = profile.path().to_path_buf();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                rt,
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root_path.clone(),
                    database_dir: root_path.clone(),
                    pointer: Some(root_path.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let main_window: gpui::AnyWindowHandle = window.into();
        let app_entity = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| app_entity.read(cx).native_ready())
        });
        let sid = session_id.clone();
        window
            .update(cx, |app, _, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(
                        crate::workspace::navigation::Route::Session(sid.clone()),
                        false,
                        cx,
                    );
                    cx.emit(crate::workspace::WorkspaceAction::OpenNoteWindow(sid));
                });
            })
            .unwrap();
        let sid = session_id.clone();
        for _ in 0..2000 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            let _ = cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| window.draw(cx).clear(cx))
            });
            let detached_handle = cx.read(|cx| {
                app_entity
                    .read(cx)
                    .note_windows
                    .get(&sid)
                    .copied()
                    .map(gpui::AnyWindowHandle::from)
            });
            if let Some(detached_window) = detached_handle {
                let _ = cx.update(|cx| {
                    cx.update_window(detached_window, |_, window, cx| window.draw(cx).clear(cx))
                });
            }
            let ready = cx.read(|cx| {
                let app = app_entity.read(cx);
                let note = app.workspace.read(cx).note().read(cx);
                app.editor.as_ref().is_some_and(|e| e.read(cx).is_loaded())
                    && note
                        .summary_editors()
                        .first()
                        .is_some_and(|e| e.read(cx).is_loaded())
                    && app
                        .note_windows
                        .get(&sid)
                        .and_then(|w| w.read(cx).ok())
                        .is_some_and(|w| {
                            w.is_editor_loaded(cx)
                                && w.note()
                                    .read(cx)
                                    .summary_editors()
                                    .first()
                                    .is_some_and(|e| e.read(cx).is_loaded())
                        })
            });
            if ready {
                let (main_memo, main_summary, detached_window, detached_memo, detached_summary) =
                    cx.read(|cx| {
                        let app = app_entity.read(cx);
                        let main_memo = app.editor.clone().unwrap();
                        let main_summary =
                            app.workspace.read(cx).note().read(cx).summary_editors()[0].clone();
                        let note_window = app.note_windows[&session_id];
                        let view = note_window.read(cx).unwrap();
                        let detached_memo = view.editor().unwrap();
                        let detached_summary = view.note().read(cx).summary_editors()[0].clone();
                        (
                            main_memo,
                            main_summary,
                            note_window.into(),
                            detached_memo,
                            detached_summary,
                        )
                    });
                return DetachedNoteFixture {
                    _quit_guard,
                    _profile: profile,
                    runtime,
                    main_window,
                    app_entity,
                    session_id,
                    main_memo,
                    main_summary,
                    detached_window,
                    detached_memo,
                    detached_summary,
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let state = cx.read(|cx| {
            let app = app_entity.read(cx);
            let note = app.workspace.read(cx).note().read(cx);
            format!(
                "native={} product={} lock_known={} lock_locked={} main_editor={:?} note_sid={:?} shown_summary={:?} summaries={} detached={}",
                app.native_ready(),
                app.product.is_some(),
                crate::application::lock::note_lock_known(cx),
                crate::application::lock::app_locked(cx),
                app.editor.as_ref().map(|e| e.read(cx).is_loaded()),
                note.session_id(),
                note.shown_summary(),
                note.summary_editors().len(),
                app.note_windows.contains_key(&sid),
            )
        });
        panic!("detached note setup timed out: {state}");
    }

    #[gpui::test]
    fn deferred_update_during_quit_keeps_detached_note_window_locked(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        use futures::channel::oneshot;

        // Case 1: update deferral during an active quit drain keeps both windows locked.
        {
            let fixture = open_app_with_detached_note(cx);
            let (flush_started_tx, mut flush_started_rx) = oneshot::channel::<()>();
            let (release_flush, held_flush) = oneshot::channel::<()>();
            let flush_started_tx = Arc::new(Mutex::new(Some(flush_started_tx)));
            futures::executor::block_on(
                fixture
                    .runtime
                    .register_flush(Box::new(move || {
                        let started = flush_started_tx.clone();
                        let held = held_flush;
                        Box::pin(async move {
                            let tx = started.lock().unwrap().take();
                            if let Some(tx) = tx {
                                let _ = tx.send(());
                            }
                            let _ = held.await;
                            Ok(())
                        })
                    }))
                    .unwrap()
                    .receive(),
            )
            .unwrap();

            assert!(try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " pending-summary",
                cx
            ));
            assert!(cx.read(|cx| {
                fixture
                    .app_entity
                    .read(cx)
                    .workspace
                    .read(cx)
                    .note()
                    .read(cx)
                    .has_unsaved_summary(cx)
            }));

            let (check2_started_tx, mut check2_started_rx) = oneshot::channel::<()>();
            let (check2_release_tx, check2_release_rx) = oneshot::channel::<()>();
            let check2_started_tx = Arc::new(Mutex::new(Some(check2_started_tx)));
            let check2_release_rx = Arc::new(Mutex::new(Some(check2_release_rx)));
            let checks = Arc::new(AtomicUsize::new(0));
            let install_done = Arc::new(AtomicBool::new(false));
            let install_done_flag = install_done.clone();
            let app_for_task = fixture.app_entity.downgrade();

            let _install_task = cx.spawn(async move |mut cx| {
                let outcome = install_if_still_offered(
                    &"1.5.0",
                    "bytes",
                    &mut cx,
                    || {
                        let attempt = checks.fetch_add(1, Ordering::SeqCst);
                        let started = check2_started_tx.clone();
                        let release = check2_release_rx.clone();
                        async move {
                            if attempt == 0 {
                                Ok(Some("1.5.0"))
                            } else {
                                let tx = started.lock().unwrap().take();
                                if let Some(tx) = tx {
                                    let _ = tx.send(());
                                }
                                let rx = release.lock().unwrap().take();
                                if let Some(rx) = rx {
                                    let _ = rx.await;
                                }
                                Ok(Some("1.5.0"))
                            }
                        }
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| {
                                this.can_install_now(cx).then(|| this.pause_writers(cx))
                            })
                            .map_err(|_| ServiceError::Closed)
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| this.can_install_now(cx))
                            .map_err(|_| ServiceError::Closed)
                    },
                    |_| async { panic!("update install must defer while quit drains") },
                )
                .await
                .unwrap();
                assert_eq!(outcome, InstallOutcome::Deferred("bytes"));
                app_for_task
                    .update(&mut cx, |this, cx| {
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                    })
                    .unwrap();
                install_done_flag.store(true, Ordering::SeqCst);
            });

            wait_until(cx, |_| {
                check2_started_rx.try_recv().ok().flatten().is_some()
            });
            cx.read(|cx| {
                let note = fixture
                    .app_entity
                    .read(cx)
                    .workspace
                    .read(cx)
                    .note()
                    .read(cx);
                assert!(!fixture.main_summary.read(cx).is_dirty());
                assert!(!note.has_unsaved_summary(cx));
                assert!(!note.has_unsaved_title(cx));
                assert!(
                    fixture
                        .main_summary
                        .read(cx)
                        .init
                        .document
                        .body
                        .contains("pending-summary")
                );
            });
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_memo,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " dropped",
                cx
            ));

            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.request_quit(cx);
                    assert!(app.closing);
                });
            });
            wait_until(cx, |_| flush_started_rx.try_recv().ok().flatten().is_some());

            check2_release_tx.send(()).unwrap();
            wait_until(cx, |_| install_done.load(Ordering::SeqCst));

            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_memo,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " dropped",
                cx
            ));

            release_flush.send(()).unwrap();
            wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }

        // Case 2: pre-shutdown quit failure restores editing in both orderings.
        {
            let fixture = open_app_with_detached_note(cx);

            // Ordering A: updater resumes writers while quit is closing, then quit fails pre-shutdown.
            let pause = cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.pause_writers(cx))
            });
            let (pause_tx, mut pause_rx) = oneshot::channel();
            cx.spawn(async move |_| {
                let _ = pause_tx.send(pause.await);
            })
            .detach();
            wait_until(cx, |_| {
                pause_rx
                    .try_recv()
                    .ok()
                    .flatten()
                    .transpose()
                    .unwrap()
                    .is_some()
            });
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |ws, cx| {
                        ws.set_recording(fixture.session_id.clone(), true, cx)
                    });
                    app.request_quit(cx);
                    assert!(app.closing);
                    app.resume_writers(cx);
                });
            });
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_memo,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " dropped",
                cx
            ));

            wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
            cx.read(|cx| assert!(!fixture.app_entity.read(cx).shutdown_begun()));
            verify_editable_and_flush(&fixture, "recovered", cx);

            // Ordering B: quit fails pre-shutdown while updater still holds pause, then updater resumes.
            let pause = cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |ws, cx| {
                        ws.set_recording(fixture.session_id.clone(), false, cx)
                    });
                    app.pause_writers(cx)
                })
            });
            let (pause_tx, mut pause_rx) = oneshot::channel();
            cx.spawn(async move |_| {
                let _ = pause_tx.send(pause.await);
            })
            .detach();
            wait_until(cx, |_| {
                pause_rx
                    .try_recv()
                    .ok()
                    .flatten()
                    .transpose()
                    .unwrap()
                    .is_some()
            });
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |ws, cx| {
                        ws.set_recording(fixture.session_id.clone(), true, cx)
                    });
                    app.request_quit(cx);
                    assert!(app.closing);
                });
            });
            wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
            cx.read(|cx| assert!(!fixture.app_entity.read(cx).shutdown_begun()));
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_memo,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " dropped",
                cx
            ));
            assert!(!try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " dropped",
                cx
            ));

            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.resume_writers(cx);
                });
            });
            verify_editable_and_flush(&fixture, "resumed", cx);
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |ws, cx| {
                        ws.set_recording(fixture.session_id.clone(), false, cx)
                    });
                });
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn pause_writers_waits_for_summary_rename_before_installing(cx: &mut gpui::TestAppContext) {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        use futures::channel::oneshot;

        use crate::{contracts::EditorEvent, platform::windows::Restart};

        // Case A: an in-flight summary rename holds installation until it persists, then quits cleanly.
        {
            let fixture = open_app_with_detached_note(cx);
            assert!(try_edit(
                fixture.main_window,
                &fixture.main_summary,
                "Renamed ",
                cx
            ));

            let (rename_gate_started_tx, mut rename_gate_started_rx) = oneshot::channel::<()>();
            let (rename_gate_release_tx, rename_gate_release_rx) = oneshot::channel::<()>();
            let rename_gate_started_tx = Arc::new(Mutex::new(Some(rename_gate_started_tx)));
            let rename_gate_release_rx = Arc::new(Mutex::new(Some(rename_gate_release_rx)));
            let runtime_for_gate = fixture.runtime.clone();
            let _gate_sub = fixture.app_entity.update(cx, |_, cx| {
                cx.subscribe(
                    &fixture.main_summary,
                    move |_, _, event: &EditorEvent, _| {
                        if matches!(event, EditorEvent::Dirty { dirty: false, .. })
                            && let Some(release) = rename_gate_release_rx.lock().unwrap().take()
                        {
                            let started = rename_gate_started_tx.clone();
                            let _ = runtime_for_gate.submit(move |_| async move {
                                if let Some(tx) = started.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                let _ = release.await;
                                Ok(())
                            });
                        }
                    },
                )
            });

            let checks = Arc::new(AtomicUsize::new(0));
            let installed = Arc::new(AtomicBool::new(false));
            let checks_for_task = checks.clone();
            let installed_for_task = installed.clone();
            let app_for_task = fixture.app_entity.downgrade();
            let runtime_for_check = fixture.runtime.clone();
            let session_id = fixture.session_id.clone();

            let _install_task = cx.spawn(async move |mut cx| {
                let outcome = install_if_still_offered(
                    &"1.5.0",
                    "bytes",
                    &mut cx,
                    || {
                        checks_for_task.fetch_add(1, Ordering::SeqCst);
                        async { Ok(Some("1.5.0")) }
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| {
                                this.can_install_now(cx).then(|| this.pause_writers(cx))
                            })
                            .map_err(|_| ServiceError::Closed)
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| this.can_install_now(cx))
                            .map_err(|_| ServiceError::Closed)
                    },
                    |_| {
                        let installed = installed_for_task.clone();
                        async move {
                            installed.store(true, Ordering::SeqCst);
                            Ok(Restart::App)
                        }
                    },
                )
                .await
                .unwrap();
                assert_eq!(outcome, InstallOutcome::Installed(Restart::App));
                let saved = runtime_for_check
                    .open_session(session_id, CancellationToken::new())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                assert!(
                    saved.summary.title.contains("Renamed "),
                    "{}",
                    saved.summary.title
                );
                app_for_task
                    .update(&mut cx, |this, cx| this.request_quit(cx))
                    .unwrap();
            });

            wait_until(cx, |_| {
                rename_gate_started_rx.try_recv().ok().flatten().is_some()
            });
            for _ in 0..20 {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(5));
            }
            cx.read(|cx| {
                let note = fixture
                    .app_entity
                    .read(cx)
                    .workspace
                    .read(cx)
                    .note()
                    .read(cx);
                assert!(note.is_renaming());
                assert_eq!(checks.load(Ordering::SeqCst), 1);
                assert!(!installed.load(Ordering::SeqCst));
            });

            rename_gate_release_tx.send(()).unwrap();
            wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
            assert_eq!(checks.load(Ordering::SeqCst), 2);
            assert!(installed.load(Ordering::SeqCst));
            drop(_gate_sub);
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }

        // Case B: a failed summary rename aborts installation and resumes editing.
        {
            let fixture = open_app_with_detached_note(cx);
            assert!(try_edit(
                fixture.main_window,
                &fixture.main_summary,
                "Conflict ",
                cx
            ));

            let injected = Arc::new(AtomicBool::new(false));
            let runtime_for_conflict = fixture.runtime.clone();
            let conflict_sid = fixture.session_id.0.clone();
            let _conflict_sub = fixture.app_entity.update(cx, |_, cx| {
                cx.subscribe(
                    &fixture.main_summary,
                    move |_, _, event: &EditorEvent, _| {
                        if matches!(event, EditorEvent::Dirty { dirty: false, .. })
                            && !injected.swap(true, Ordering::SeqCst)
                        {
                            let sid = conflict_sid.clone();
                            let _ = runtime_for_conflict.submit(move |services| async move {
                                services
                                    .executor
                                    .execute(
                                        "UPDATE sessions SET title = 'External title', updated_at = '2099-01-01T00:00:00.000Z' WHERE id = ?".into(),
                                        vec![serde_json::json!(sid)],
                                    )
                                    .await
                                    .map(|_| ())
                                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
                            });
                        }
                    },
                )
            });

            let done = Arc::new(AtomicBool::new(false));
            let done_flag = done.clone();
            let app_for_task = fixture.app_entity.downgrade();
            let _install_task = cx.spawn(async move |mut cx| {
                let outcome = install_if_still_offered(
                    &"1.5.0",
                    "bytes",
                    &mut cx,
                    || async { Ok(Some("1.5.0")) },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| {
                                this.can_install_now(cx).then(|| this.pause_writers(cx))
                            })
                            .map_err(|_| ServiceError::Closed)
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| this.can_install_now(cx))
                            .map_err(|_| ServiceError::Closed)
                    },
                    |_| async { panic!("update install must abort on rename failure") },
                )
                .await;
                assert!(outcome.is_err());
                app_for_task
                    .update(&mut cx, |this, cx| {
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                    })
                    .unwrap();
                done_flag.store(true, Ordering::SeqCst);
            });

            wait_until(cx, |_| done.load(Ordering::SeqCst));
            assert!(try_edit(
                fixture.main_window,
                &fixture.main_memo,
                " resumed-memo",
                cx
            ));
            assert!(try_edit(
                fixture.main_window,
                &fixture.main_summary,
                " resumed-summary",
                cx
            ));
            assert!(try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " resumed-detached",
                cx
            ));
            drop(_conflict_sub);
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }

        // Case C: an in-flight detached summary rename holds installation until it persists, then quits cleanly.
        {
            let fixture = open_app_with_detached_note(cx);
            let (main_note, detached_note) = cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                (
                    app.workspace.read(cx).note().clone(),
                    app.note_windows[&fixture.session_id]
                        .read(cx)
                        .unwrap()
                        .note(),
                )
            });
            assert!(try_edit(
                fixture.detached_window,
                &fixture.detached_summary,
                "Detached ",
                cx
            ));
            cx.read(|cx| {
                assert!(detached_note.read(cx).has_unsaved_summary(cx));
                assert!(!main_note.read(cx).has_unsaved_summary(cx));
            });

            let (rename_gate_started_tx, mut rename_gate_started_rx) = oneshot::channel::<()>();
            let (rename_gate_release_tx, rename_gate_release_rx) = oneshot::channel::<()>();
            let rename_gate_started_tx = Arc::new(Mutex::new(Some(rename_gate_started_tx)));
            let rename_gate_release_rx = Arc::new(Mutex::new(Some(rename_gate_release_rx)));
            let runtime_for_gate = fixture.runtime.clone();
            let _gate_sub = fixture.app_entity.update(cx, |_, cx| {
                cx.subscribe(
                    &fixture.detached_summary,
                    move |_, _, event: &EditorEvent, _| {
                        if matches!(event, EditorEvent::Dirty { dirty: false, .. })
                            && let Some(release) = rename_gate_release_rx.lock().unwrap().take()
                        {
                            let started = rename_gate_started_tx.clone();
                            let _ = runtime_for_gate.submit(move |_| async move {
                                if let Some(tx) = started.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                let _ = release.await;
                                Ok(())
                            });
                        }
                    },
                )
            });

            let checks = Arc::new(AtomicUsize::new(0));
            let installed = Arc::new(AtomicBool::new(false));
            let checks_for_task = checks.clone();
            let installed_for_task = installed.clone();
            let app_for_task = fixture.app_entity.downgrade();
            let runtime_for_check = fixture.runtime.clone();
            let session_id = fixture.session_id.clone();

            let _install_task = cx.spawn(async move |mut cx| {
                let outcome = install_if_still_offered(
                    &"1.5.0",
                    "bytes",
                    &mut cx,
                    || {
                        checks_for_task.fetch_add(1, Ordering::SeqCst);
                        async { Ok(Some("1.5.0")) }
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| {
                                this.can_install_now(cx).then(|| this.pause_writers(cx))
                            })
                            .map_err(|_| ServiceError::Closed)
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| this.can_install_now(cx))
                            .map_err(|_| ServiceError::Closed)
                    },
                    |_| {
                        let installed = installed_for_task.clone();
                        async move {
                            installed.store(true, Ordering::SeqCst);
                            Ok(Restart::App)
                        }
                    },
                )
                .await
                .unwrap();
                assert_eq!(outcome, InstallOutcome::Installed(Restart::App));
                let saved = runtime_for_check
                    .open_session(session_id, CancellationToken::new())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                assert!(
                    saved.summary.title.contains("Detached "),
                    "{}",
                    saved.summary.title
                );
                app_for_task
                    .update(&mut cx, |this, cx| this.request_quit(cx))
                    .unwrap();
            });

            wait_until(cx, |_| {
                rename_gate_started_rx.try_recv().ok().flatten().is_some()
            });
            for _ in 0..20 {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(5));
            }
            cx.read(|cx| {
                assert!(detached_note.read(cx).is_renaming());
                assert_eq!(checks.load(Ordering::SeqCst), 1);
                assert!(!installed.load(Ordering::SeqCst));
            });

            rename_gate_release_tx.send(()).unwrap();
            wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
            assert_eq!(checks.load(Ordering::SeqCst), 2);
            assert!(installed.load(Ordering::SeqCst));
            drop(_gate_sub);
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }

        // Case D: unlocked flush_drafts finishes without hanging on a later failing edit, and pause_writers surfaces the error.
        {
            let fixture = open_app_with_detached_note(cx);
            let detached_note = cx.read(|cx| {
                fixture.app_entity.read(cx).note_windows[&fixture.session_id]
                    .read(cx)
                    .unwrap()
                    .note()
            });

            let rev2_injected = Arc::new(AtomicBool::new(false));
            let rev2_injected_cb = rev2_injected.clone();
            let runtime_for_conflict = fixture.runtime.clone();
            let summary_for_sub = fixture.detached_summary.clone();
            let _rev2_sub = cx.update(|cx| {
                cx.update_window(fixture.detached_window, |_, window, cx| {
                    fixture.app_entity.update(cx, |_, cx| {
                        cx.subscribe_in(
                            &summary_for_sub,
                            window,
                            move |_, editor, event: &EditorEvent, window, cx| {
                                if matches!(event, EditorEvent::Saved(_))
                                    && !rev2_injected_cb.swap(true, Ordering::SeqCst)
                                {
                                    runtime_for_conflict
                                        .submit(|services| async move {
                                            services
                                                .executor
                                                .execute(
                                                    "UPDATE session_documents SET updated_at = '2099-01-01T00:00:00.000Z' WHERE id = 'quit-summary'".into(),
                                                    vec![],
                                                )
                                                .await
                                                .map(|_| ())
                                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                                        })
                                        .unwrap();
                                    let dirty = editor.update(cx, |editor, cx| {
                                        gpui::EntityInputHandler::replace_text_in_range(
                                            editor,
                                            None,
                                            "Rev2 ",
                                            window,
                                            cx,
                                        );
                                        editor.is_dirty()
                                    });
                                    assert!(dirty);
                                }
                            },
                        )
                    })
                })
                .unwrap()
            });

            assert!(try_edit(
                fixture.detached_window,
                &fixture.detached_summary,
                "Rev1 ",
                cx
            ));
            let flush = cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.flush_drafts(cx))
            });
            assert!(!rev2_injected.load(Ordering::SeqCst));

            let dirty_on_flush_return = Arc::new(AtomicBool::new(false));
            let dirty_on_flush_return_task = dirty_on_flush_return.clone();
            let summary_for_flush = fixture.detached_summary.clone();
            let (flush_tx, mut flush_rx) = oneshot::channel();
            cx.spawn(async move |cx| {
                let result = flush.await;
                dirty_on_flush_return_task.store(
                    cx.update(|cx| summary_for_flush.read(cx).is_dirty()),
                    Ordering::SeqCst,
                );
                let _ = flush_tx.send(result);
            })
            .detach();

            let mut flushed = None;
            wait_until(cx, |_| {
                flushed = flush_rx.try_recv().ok().flatten();
                flushed.is_some()
            });
            assert!(matches!(flushed, Some(Ok(()))), "{flushed:?}");
            assert!(dirty_on_flush_return.load(Ordering::SeqCst));

            wait_until(cx, |cx| {
                rev2_injected.load(Ordering::SeqCst)
                    && !cx.read(|cx| detached_note.read(cx).has_unsaved_title(cx))
            });
            cx.read(|cx| {
                assert!(
                    fixture
                        .detached_summary
                        .read(cx)
                        .init
                        .document
                        .body
                        .contains("Rev1 ")
                );
                assert!(fixture.detached_summary.read(cx).is_dirty());
            });
            drop(_rev2_sub);

            let pause = cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.pause_writers(cx))
            });
            let (pause_tx, mut pause_rx) = oneshot::channel();
            cx.spawn(async move |_| {
                let _ = pause_tx.send(pause.await);
            })
            .detach();
            let mut paused = None;
            wait_until(cx, |_| {
                paused = pause_rx.try_recv().ok().flatten();
                paused.is_some()
            });
            assert!(
                matches!(paused, Some(Err(ServiceError::Conflict))),
                "{paused:?}"
            );
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    if app.writers_paused {
                        app.resume_writers(cx);
                    }
                });
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    struct GatedCapture {
        capture: crate::meeting::capture::CaptureService,
        resolver_calls: Arc<std::sync::atomic::AtomicUsize>,
        resolver_started_rx: futures::channel::oneshot::Receiver<()>,
        resolver_release_tx: Option<futures::channel::oneshot::Sender<()>>,
    }

    fn install_gated_capture(
        fixture: &DetachedNoteFixture,
        cx: &mut gpui::TestAppContext,
    ) -> GatedCapture {
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        use futures::channel::oneshot;

        let resolver_calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let calls_for_resolver = resolver_calls.clone();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let resolver: crate::meeting::capture::StartResolver = Arc::new(move |_| {
            let calls = calls_for_resolver.clone();
            let started = started_tx.clone();
            let release = release_rx.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let tx = started.lock().unwrap().take();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                let rx = release.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                Err(ServiceError::Cancelled)
            })
        });
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            resolver,
        )
        .unwrap();
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());
        GatedCapture {
            capture,
            resolver_calls,
            resolver_started_rx: started_rx,
            resolver_release_tx: Some(release_tx),
        }
    }

    #[gpui::test]
    fn capture_guards_block_start_during_pause_or_quit_and_defer_manual_update(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        use futures::channel::oneshot;

        // Subcase 1: capture requests are ignored/blocked while writers are paused, closing, or drained.
        {
            let fixture = open_app_with_detached_note(cx);
            let mut gated = install_gated_capture(&fixture, cx);

            let pause = cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.pause_writers(cx))
            });
            let (pause_tx, mut pause_rx) = oneshot::channel();
            cx.spawn(async move |_| {
                let _ = pause_tx.send(pause.await);
            })
            .detach();
            wait_until(cx, |_| {
                pause_rx
                    .try_recv()
                    .ok()
                    .flatten()
                    .transpose()
                    .unwrap()
                    .is_some()
            });

            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, window, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.automation_request(
                            &crate::meeting::automation::Request::OpenSession {
                                session: fixture.session_id.clone(),
                                listen: true,
                            },
                            window,
                            cx,
                        );
                    });
                })
                .unwrap();
            });
            let mut devices_rx = gated.capture.devices().unwrap();
            wait_until(cx, |_| devices_rx.try_recv().is_ok());
            assert_eq!(gated.resolver_calls.load(Ordering::SeqCst), 0);
            cx.read(|cx| assert!(!fixture.app_entity.read(cx).meeting_live()));

            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.resume_writers(cx));
            });

            let (flush_started_tx, mut flush_started_rx) = oneshot::channel::<()>();
            let (release_flush, held_flush) = oneshot::channel::<()>();
            let flush_started_tx = Arc::new(Mutex::new(Some(flush_started_tx)));
            futures::executor::block_on(
                fixture
                    .runtime
                    .register_flush(Box::new(move || {
                        let started = flush_started_tx.clone();
                        let held = held_flush;
                        Box::pin(async move {
                            let tx = started.lock().unwrap().take();
                            if let Some(tx) = tx {
                                let _ = tx.send(());
                            }
                            let _ = held.await;
                            Ok(())
                        })
                    }))
                    .unwrap()
                    .receive(),
            )
            .unwrap();

            let (save_gate_started_tx, mut save_gate_started_rx) = oneshot::channel::<()>();
            let (save_gate_release_tx, save_gate_release_rx) = oneshot::channel::<()>();
            fixture
                .runtime
                .submit(move |_| async move {
                    let _ = save_gate_started_tx.send(());
                    let _ = save_gate_release_rx.await;
                    Ok(())
                })
                .unwrap();
            wait_until(cx, |_| {
                save_gate_started_rx.try_recv().ok().flatten().is_some()
            });

            assert!(try_edit(
                fixture.detached_window,
                &fixture.detached_memo,
                " quit-draft",
                cx
            ));
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.request_quit(cx);
                    assert!(
                        app.closing && !app.shutdown_begun() && !app.writers_paused && !app.drained
                    );
                });
            });

            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, window, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.automation_request(
                            &crate::meeting::automation::Request::OpenSession {
                                session: fixture.session_id.clone(),
                                listen: true,
                            },
                            window,
                            cx,
                        );
                        app.open_meeting(
                            MeetingIntent::Start {
                                session_id: fixture.session_id.clone(),
                            },
                            window,
                            cx,
                        );
                    });
                })
                .unwrap();
            });
            let mut devices_rx = gated.capture.devices().unwrap();
            wait_until(cx, |_| devices_rx.try_recv().is_ok());
            assert_eq!(gated.resolver_calls.load(Ordering::SeqCst), 0);
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                assert!(!app.meeting_live());
                assert!(app.closing && !app.shutdown_begun());
            });

            save_gate_release_tx.send(()).unwrap();
            wait_until(cx, |_| flush_started_rx.try_recv().ok().flatten().is_some());
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                assert!(app.closing && app.shutdown_begun());
            });

            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, window, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.automation_request(
                            &crate::meeting::automation::Request::OpenSession {
                                session: fixture.session_id.clone(),
                                listen: true,
                            },
                            window,
                            cx,
                        );
                        app.open_meeting(
                            MeetingIntent::Start {
                                session_id: fixture.session_id.clone(),
                            },
                            window,
                            cx,
                        );
                    });
                })
                .unwrap();
            });
            let mut devices_rx = gated.capture.devices().unwrap();
            wait_until(cx, |_| devices_rx.try_recv().is_ok());
            assert_eq!(gated.resolver_calls.load(Ordering::SeqCst), 0);
            cx.read(|cx| assert!(!fixture.app_entity.read(cx).meeting_live()));

            release_flush.send(()).unwrap();
            wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));

            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, window, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.open_meeting(
                            MeetingIntent::Start {
                                session_id: fixture.session_id.clone(),
                            },
                            window,
                            cx,
                        );
                    });
                })
                .unwrap();
            });
            let mut devices_rx = gated.capture.devices().unwrap();
            wait_until(cx, |_| devices_rx.try_recv().is_ok());
            assert_eq!(gated.resolver_calls.load(Ordering::SeqCst), 0);
            cx.read(|cx| assert!(!fixture.app_entity.read(cx).meeting_live()));

            drop(gated.resolver_release_tx.take());
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }

        // Subcase 2: manual install defers and preserves update bytes if capture starts during feed recheck.
        {
            let fixture = open_app_with_detached_note(cx);
            let mut gated = install_gated_capture(&fixture, cx);

            let (check2_started_tx, mut check2_started_rx) = oneshot::channel::<()>();
            let (check2_release_tx, check2_release_rx) = oneshot::channel::<()>();
            let check2_started_tx = Arc::new(Mutex::new(Some(check2_started_tx)));
            let check2_release_rx = Arc::new(Mutex::new(Some(check2_release_rx)));
            let checks = Arc::new(AtomicUsize::new(0));
            let done = Arc::new(AtomicBool::new(false));
            let done_flag = done.clone();
            let app_for_task = fixture.app_entity.downgrade();

            let _install_task = cx.spawn(async move |mut cx| {
                let outcome = install_if_still_offered(
                    &"1.5.0",
                    "bytes",
                    &mut cx,
                    || {
                        let attempt = checks.fetch_add(1, Ordering::SeqCst);
                        let started = check2_started_tx.clone();
                        let release = check2_release_rx.clone();
                        async move {
                            if attempt == 0 {
                                Ok(Some("1.5.0"))
                            } else {
                                let tx = started.lock().unwrap().take();
                                if let Some(tx) = tx {
                                    let _ = tx.send(());
                                }
                                let rx = release.lock().unwrap().take();
                                if let Some(rx) = rx {
                                    let _ = rx.await;
                                }
                                Ok(Some("1.5.0"))
                            }
                        }
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| {
                                this.can_install_now(cx).then(|| this.pause_writers(cx))
                            })
                            .map_err(|_| ServiceError::Closed)
                    },
                    |cx| {
                        app_for_task
                            .update(cx, |this, cx| this.can_install_now(cx))
                            .map_err(|_| ServiceError::Closed)
                    },
                    |_| async { panic!("manual install must defer when capture goes live") },
                )
                .await
                .unwrap();
                assert_eq!(outcome, InstallOutcome::Deferred("bytes"));
                app_for_task
                    .update(&mut cx, |this, cx| {
                        if this.writers_paused {
                            this.resume_writers(cx);
                        }
                    })
                    .unwrap();
                done_flag.store(true, Ordering::SeqCst);
            });

            wait_until(cx, |_| {
                check2_started_rx.try_recv().ok().flatten().is_some()
            });
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| assert!(app.can_install_now(cx)));
            });

            let mut start_rx = gated.capture.start(fixture.session_id.clone()).unwrap();
            wait_until(cx, |cx| {
                gated
                    .resolver_started_rx
                    .try_recv()
                    .ok()
                    .flatten()
                    .is_some()
                    && cx.read(|cx| fixture.app_entity.read(cx).meeting_live())
            });
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    assert!(!app.can_install_now(cx));
                });
            });

            check2_release_tx.send(()).unwrap();
            wait_until(cx, |_| done.load(Ordering::SeqCst));

            if let Some(release) = gated.resolver_release_tx.take() {
                let _ = release.send(());
            }
            wait_until(cx, |cx| {
                matches!(start_rx.try_recv(), Ok(Err(_)))
                    && !cx.read(|cx| fixture.app_entity.read(cx).meeting_live())
            });
            verify_editable_and_flush(&fixture, "manual-defer", cx);
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn retried_quit_after_failed_drain_runs_pending_macos_restart(cx: &mut gpui::TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        struct ClearRestart(PathBuf);
        impl Drop for ClearRestart {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = crate::platform::windows::run_requested_restart();
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("relaunch.sh");
        let marker = dir.path().join("restarted");
        std::fs::write(&script, "#!/bin/sh\n: > \"$(dirname \"$0\")/restarted\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _clear = ClearRestart(script.clone());

        let fixture = open_app_with_detached_note(cx);
        futures::executor::block_on(
            fixture
                .runtime
                .register_flush(Box::new(|| {
                    Box::pin(async { Err(ServiceError::Failed("simulated drain failure".into())) })
                }))
                .unwrap()
                .receive(),
        )
        .unwrap();

        crate::platform::windows::request_restart(Restart::Installer(script));
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained && !app.closing
            })
        });
        assert!(!marker.exists());

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |_| marker.exists());
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn an_update_launch_offers_whats_new_without_opening_it_and_settings_restart_installs(
        cx: &mut gpui::TestAppContext,
    ) {
        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "INSERT INTO app_settings (id, value_json) VALUES (?, 'false'), ('gpui_last_seen_version', '\"0.0.1\"')",
                    )
                    .bind(crate::product::onboarding::NEEDED_KEY)
                    .execute(services.db.pool())
                    .await
                    .map(|_| ())
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let root = profile.path().to_path_buf();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                runtime.clone(),
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root.clone(),
                    database_dir: root.clone(),
                    pointer: Some(root.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();

        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| app.read(cx).notifications.updated.is_some())
        });
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(
                app.notifications.updated,
                Some(crate::workspace::changelog::current_version())
            );
            assert_ne!(
                app.workspace.read(cx).current_route(),
                crate::workspace::navigation::Route::Changelog,
                "What's new waits for the notice's link"
            );
        });

        // A downloaded update is offered in Settings, whose Restart takes the manual install
        // path; this test build has no package to replace, so it reports why.
        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                cx.try_global::<ReadyUpdate>(),
                Some(&ReadyUpdate(Some("9.9.9".into())))
            )
        });
        window
            .update(cx, |app, window, cx| {
                app.open_product(ProductRoute::Settings, window, cx)
            })
            .unwrap();
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| app.read(cx).product.is_some())
        });
        cx.update(|cx| {
            let product = app.read(cx).product.clone().unwrap();
            product.update(cx, |_, cx| cx.emit(crate::product::RestartToUpdate));
        });
        let failed = format!(
            "Failed to install update: {}",
            NativeInstaller::current().unwrap_err()
        );
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(&failed, cx))
        });

        cx.update(|cx| {
            app.update(cx, |app, cx| {
                crate::application::release_notes::open_whats_new(app, cx)
            })
        });
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(app.product.is_none(), "What's new leaves Settings");
            assert_eq!(
                app.workspace.read(cx).current_route(),
                crate::workspace::navigation::Route::Changelog
            );
            assert_eq!(app.notifications.updated, None);
        });

        let main_window: gpui::AnyWindowHandle = window.into();
        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn the_automatic_update_toast_counts_as_shown_once_it_times_out(cx: &mut gpui::TestAppContext) {
        use crate::application::toasts::is_showing;

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let root = profile.path().to_path_buf();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                runtime.clone(),
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root.clone(),
                    database_dir: root.clone(),
                    pointer: Some(root.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        // With no transcription set up, the registry's next notice asks for a provider.
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| is_showing("missing-stt", cx))
        });
        assert_eq!(
            cx.read(|cx| app.read(cx).notifications.automatic_updates()),
            Some(true)
        );

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        wait_until(cx, |cx| {
            cx.read(|cx| is_showing("desktop-update:9.9.9:ready", cx))
        });
        assert!(
            cx.read(|cx| !is_showing("missing-stt", cx)),
            "one at a time"
        );

        // It times out like other toasts; that counts as shown for 9.9.9 and frees its slot.
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| {
                !is_showing("desktop-update:9.9.9:ready", cx) && is_showing("missing-stt", cx)
            })
        });
        let saved = futures::executor::block_on(crate::product::local::data::setting_value(
            &runtime,
            "gpui_toast_dismissals".into(),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(saved["shown_update"], "9.9.9");

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        cx.run_until_parked();
        assert!(cx.read(|cx| !is_showing("desktop-update:9.9.9:ready", cx)));

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.10.0", cx)));
        wait_until(cx, |cx| {
            cx.read(|cx| {
                is_showing("desktop-update:9.10.0:ready", cx) && !is_showing("missing-stt", cx)
            })
        });

        // Restart counts down before it installs; this test build has no package to replace,
        // so an install reports why.
        let main_window: gpui::AnyWindowHandle = window.into();
        let restart = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    crate::application::toasts::trigger_action(
                        "desktop-update:9.10.0:ready",
                        window,
                        cx,
                    )
                })
                .unwrap()
            })
        };
        let failed = format!(
            "Failed to install update: {}",
            NativeInstaller::current().unwrap_err()
        );
        assert!(restart(cx));

        // The lock screen draws no toasts, so the toast waits past its timeout for the unlock,
        // and the countdown stops without installing.
        let approve = cx.update(crate::application::lock::lock_for_test);
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            assert!(cx.read(|cx| !is_showing("desktop-update:9.10.0:ready", cx)));
            assert!(cx.read(|cx| !is_showing(&failed, cx)));
            std::thread::sleep(Duration::from_millis(100));
        }
        approve.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|cx| crate::application::lock::unlock_app(cx).detach());
        wait_until(cx, |cx| {
            cx.read(|cx| is_showing("desktop-update:9.10.0:ready", cx))
        });

        // Its gauge fills, then the install runs.
        assert!(restart(cx));
        cx.run_until_parked();
        assert!(cx.read(|cx| !is_showing(&failed, cx)));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| is_showing(&failed, cx))
        });
        assert!(cx.read(|cx| !is_showing("desktop-update:9.10.0:ready", cx)));

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn settings_requested_before_native_ready_opens_section_unless_dismissed(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);

        let start_app = |cx: &mut gpui::TestAppContext| {
            let profile = tempfile::tempdir().unwrap();
            let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
                database: profile.path().join("library.sqlite"),
            })
            .unwrap();
            let mut state = runtime.state();
            while matches!(
                *state.borrow_and_update(),
                desktop_runtime::RuntimeState::Starting
            ) {
                futures::executor::block_on(state.changed()).unwrap();
            }
            futures::executor::block_on(
                runtime
                    .submit(|services| async move {
                        sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                            .bind(crate::product::onboarding::NEEDED_KEY)
                            .execute(services.db.pool())
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                        let pinned = crate::workspace::pins::encode(&[
                            crate::workspace::navigation::Route::settings("general"),
                            crate::workspace::navigation::Route::Calendar,
                        ])
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                        sqlx::query(
                            "INSERT INTO app_settings (id, value_json) VALUES ('gpui_pinned_tabs', ?)",
                        )
                        .bind(pinned)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            let rt = runtime.clone();
            let root_path = profile.path().to_path_buf();
            let window = cx.add_window(|window, cx| {
                ApplicationView::new(
                    rt,
                    ready,
                    crate::launch::Storage {
                        channel: None,
                        root: root_path.clone(),
                        database_dir: root_path.clone(),
                        pointer: Some(root_path.join("storage.json")),
                    },
                    window,
                    cx,
                )
            });
            let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();
            (profile, runtime, window, app)
        };

        // Case 1: requested Settings section opens once native startup finishes.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (_profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    assert!(!app.native_ready());
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            cx.read(|cx| {
                let app = app.read(cx);
                assert!(app.product.is_none());
                assert!(app.pending_product.is_some());
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| {
                    let app = app.read(cx);
                    app.pins_revision.is_some() && app.native_ready() && app.product.is_some()
                })
            });
            cx.read(|cx| {
                let app = app.read(cx);
                let product = app.product.as_ref().unwrap().read(cx);
                assert_eq!(product.active_section(), "transcription");
                assert_eq!(
                    app.workspace.read(cx).current_route(),
                    crate::workspace::navigation::Route::settings("ai")
                );
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        // Case 2: dismissing loading Settings with Escape cancels pending_product so it stays closed.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (_profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    assert!(!app.native_ready());
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            cx.read(|cx| {
                assert!(app.read(cx).pending_product.is_some());
            });
            let _ = cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    let workspace = app.read(cx).workspace.clone();
                    workspace.update(cx, |workspace, cx| {
                        workspace.dismiss_overlay(
                            &gpui::KeyDownEvent {
                                keystroke: gpui::Keystroke::parse("escape").unwrap(),
                                is_held: false,
                                prefer_character_input: false,
                            },
                            window,
                            cx,
                        );
                    });
                })
            });
            cx.read(|cx| {
                let app = app.read(cx);
                assert!(!app.native_ready());
                assert_eq!(
                    app.workspace.read(cx).current_route(),
                    crate::workspace::navigation::Route::Home
                );
                assert!(app.pending_product.is_none());
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.read(cx).native_ready())
            });
            cx.run_until_parked();
            cx.read(|cx| {
                assert!(app.read(cx).product.is_none());
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        // Case 3: tray-origin Settings requested from Route::Home cancels if the user navigates away.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (_profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            let _ = cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    app.update(cx, |app, cx| {
                        assert!(!app.native_ready());
                        app.open_product(crate::contracts::ProductRoute::Settings, window, cx);
                        assert!(app.pending_product.is_some());
                        app.workspace.update(cx, |workspace, cx| {
                            workspace.open_route(
                                crate::workspace::navigation::Route::Calendar,
                                false,
                                cx,
                            );
                        });
                    });
                })
            });
            cx.read(|cx| {
                assert!(app.read(cx).pending_product.is_none());
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.read(cx).native_ready())
            });
            cx.run_until_parked();
            cx.read(|cx| {
                assert!(app.read(cx).product.is_none());
                assert_eq!(
                    app.read(cx).workspace.read(cx).current_route(),
                    crate::workspace::navigation::Route::Calendar
                );
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        // Case 4: startup release notes do not cancel or overwrite a queued Settings section.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (_profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    assert!(!app.native_ready());
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            cx.read(|cx| {
                assert!(app.read(cx).pending_product.is_some());
            });
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    crate::application::release_notes::open_changelog_route(app, cx);
                });
            });
            cx.read(|cx| {
                let app = app.read(cx);
                assert_eq!(
                    app.workspace.read(cx).current_route(),
                    crate::workspace::navigation::Route::Changelog
                );
                assert!(app.pending_product.is_some());
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| {
                    let app = app.read(cx);
                    app.native_ready() && app.product.is_some()
                })
            });
            cx.read(|cx| {
                let app = app.read(cx);
                let product = app.product.as_ref().unwrap().read(cx);
                assert_eq!(product.active_section(), "transcription");
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        // Case 5: the update notice's What's new cancels a queued Settings section.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (_profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    assert!(!app.native_ready());
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            cx.read(|cx| {
                assert!(app.read(cx).pending_product.is_some());
            });
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    crate::application::release_notes::open_whats_new(app, cx);
                });
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.read(cx).native_ready())
            });
            cx.read(|cx| {
                let app = app.read(cx);
                assert!(app.product.is_none() && app.pending_product.is_none());
                assert_eq!(
                    app.workspace.read(cx).current_route(),
                    crate::workspace::navigation::Route::Changelog
                );
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        let retry_shown = |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            visual.run_until_parked();
            visual.debug_bounds("native-startup-retry").is_some()
        };

        // Case 5: a failed native startup shows its error and Retry instead of loading forever.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (release, held) = futures::channel::oneshot::channel();
            cx.update(|cx| {
                cx.set_global(crate::application::HeldStartup(std::sync::Mutex::new(
                    Some(held),
                )))
            });
            let (_profile, runtime, window, app) = start_app(cx);
            // The window stays blank until the lock setting is read.
            wait_until(cx, |cx| {
                cx.read(|cx| !crate::application::lock::is_gated(cx))
            });
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            assert!(!retry_shown(main_window, cx));
            release
                .send(Err(ServiceError::Failed("disk is full".into())))
                .unwrap();
            wait_until(cx, |cx| cx.read(|cx| app.read(cx).startup_error.is_some()));
            cx.read(|cx| {
                let app = app.read(cx);
                assert!(!app.native_ready());
                assert!(app.product.is_none());
            });
            assert!(retry_shown(main_window, cx));
            let retry_focused = cx
                .update(|cx| {
                    cx.update_window(main_window, |_, window, cx| {
                        app.read(cx)
                            .workspace
                            .read(cx)
                            .startup_retry
                            .is_focused(window)
                    })
                })
                .unwrap();
            assert!(retry_focused, "keyboard users land on Retry");
            // Automatic updates still apply, so a build that can't start can update itself.
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.read(cx).notifications.automatic_updates().is_some())
            });
            retry_shown(main_window, cx);
            assert!(
                !cx.read(|cx| crate::application::toasts::is_showing("missing-stt", cx)),
                "setup nudges don't bury the startup error"
            );
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        // Case 6: a stalled native startup turns into an error with Retry once it times out, and
        // still opens the requested Settings section if it finishes later.
        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (release, held) = futures::channel::oneshot::channel();
            cx.update(|cx| {
                cx.set_global(crate::application::HeldStartup(std::sync::Mutex::new(
                    Some(held),
                )))
            });
            let (_profile, runtime, window, app) = start_app(cx);
            // The window stays blank until the lock setting is read.
            wait_until(cx, |cx| {
                cx.read(|cx| !crate::application::lock::is_gated(cx))
            });
            let main_window: gpui::AnyWindowHandle = window.into();
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("ai"),
                            false,
                            cx,
                        );
                    });
                });
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(crate::application::NATIVE_STARTUP_TIMEOUT);
            wait_until(cx, |cx| cx.read(|cx| app.read(cx).startup_error.is_some()));
            assert!(retry_shown(main_window, cx));
            assert!(cx.read(|cx| {
                crate::application::toasts::is_showing(crate::application::STARTUP_FAILED_TOAST, cx)
            }));
            release.send(Ok(())).unwrap();
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| {
                    let app = app.read(cx);
                    app.native_ready() && app.product.is_some()
                })
            });
            cx.read(|cx| {
                let app = app.read(cx);
                assert!(app.startup_error.is_none());
                assert!(!crate::application::toasts::is_showing(
                    crate::application::STARTUP_FAILED_TOAST,
                    cx
                ));
                let product = app.product.as_ref().unwrap().read(cx);
                assert_eq!(product.active_section(), "transcription");
            });
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }

        {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let provider = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", provider.local_addr().unwrap());
            let (requested, request) = std::sync::mpsc::channel();
            let (answer, unanswered) = std::sync::mpsc::channel::<()>();
            let provider = std::thread::spawn(move || {
                let held = provider.accept();
                let _ = requested.send(());
                let _ = unanswered.recv();
                drop(held);
            });
            let (release, held) = futures::channel::oneshot::channel();
            cx.update(|cx| {
                cx.set_global(crate::application::HeldStartup(std::sync::Mutex::new(
                    Some(held),
                )))
            });
            let (profile, runtime, window, app) = start_app(cx);
            let main_window: gpui::AnyWindowHandle = window.into();
            let session = futures::executor::block_on(
                runtime.create_note("Interrupted".into()).unwrap().receive(),
            )
            .unwrap()
            .summary
            .id;
            let transcript = uuid::Uuid::new_v4().to_string();
            let marker = format!("capture_lifecycle_pending:{}", session.0);
            let settings = [
                ("current_stt_provider".to_owned(), json!("custom")),
                ("current_stt_model".to_owned(), json!("nova-3")),
                ("spoken_languages".to_owned(), json!("[\"en\"]")),
                (
                    "ai_provider:stt:custom".to_owned(),
                    json!({ "base_url": url }),
                ),
                (
                    marker.clone(),
                    json!({
                        "version": 1,
                        "sessionId": session,
                        "transcriptId": transcript,
                        "retainAudio": true,
                        "startedAt": 1000,
                    }),
                ),
            ];
            let note = session.0.to_string();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        let failed = |error: sqlx::Error| ServiceError::Failed(error.to_string().into());
                        for (id, value) in settings {
                            sqlx::query(
                                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
                            )
                            .bind(id)
                            .bind(value.to_string())
                            .execute(services.db.pool())
                            .await
                            .map_err(failed)?;
                        }
                        sqlx::query(
                            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, 1000)",
                        )
                        .bind(transcript)
                        .bind(note)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(failed)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            let chunks = profile
                .path()
                .join("vault/sessions")
                .join(session.0.as_ref())
                .join("audio-recovery");
            std::fs::create_dir_all(&chunks).unwrap();
            let chunk = chunks.join("1000-0-1000-0.mp3");
            let mut writer = hound::WavWriter::create(
                &chunk,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for sample in 0..32_000 {
                writer
                    .write_sample((sample % 64 - 32) as i16 * 256)
                    .unwrap();
            }
            writer.finalize().unwrap();

            release.send(Ok(())).unwrap();
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| {
                    let app = app.read(cx);
                    app.native_ready() && app.services.is_some()
                })
            });
            request
                .recv_timeout(Duration::from_secs(30))
                .expect("recovery sends the chunk to its provider");
            wait_until(cx, |cx| cx.read(crate::application::lock::note_lock_known));
            for _ in 0..5 {
                cx.update(|cx| {
                    crate::application::lock::resume_deferred_recovery(session.clone(), cx)
                });
                cx.run_until_parked();
            }
            use crate::product::services::{ProductServices, RequestGate, Surface};
            let mut gate = RequestGate::default();
            let mut panel = cx.read(|cx| {
                app.read(cx)
                    .native
                    .as_ref()
                    .unwrap()
                    .local
                    .load(Surface::Storage, gate.next(Default::default()))
            });
            wait_until(cx, |_| {
                futures::FutureExt::now_or_never(panel.as_mut()).is_some_and(|panel| {
                    panel.expect("Settings loads while the provider is held");
                    true
                })
            });
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(
                            crate::workspace::navigation::Route::settings("general"),
                            false,
                            cx,
                        );
                    });
                });
            });
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.read(cx).product.is_some())
            });
            cx.read(|cx| assert!(app.read(cx).startup_error.is_none()));
            assert!(chunk.exists());
            let pending = futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT id FROM app_settings WHERE id = ?".into(),
                                vec![json!(marker)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            assert_eq!(pending.len(), 1);
            drop(answer);
            provider.join().unwrap();
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn floating_bar_hides_while_main_window_is_active_and_reopens_on_deactivate(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let activate = |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| {
            let _ = cx.update(|cx| cx.update_window(window, |_, win, _| win.activate_window()));
            cx.run_until_parked();
        };

        activate(fixture.main_window, cx);
        cx.read(|cx| assert!(fixture.app_entity.read(cx).main_window_active));

        cx.update(|cx| {
            let live = fixture.app_entity.read(cx).meeting_host.live().clone();
            live.update(cx, |state, cx| {
                state.set(
                    Some(crate::meeting::live::LiveMeeting::new(
                        fixture.session_id.clone(),
                        crate::meeting::live::SessionMode::Active,
                    )),
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.read(|cx| assert!(!fixture.app_entity.read(cx).meeting_host.floating_open()));

        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let _subscription = cx.update(|cx| {
            let closed = closed.clone();
            cx.on_window_closed(move |_, _| closed.set(true))
        });
        cx.update(|cx| {
            for window in [fixture.detached_window, fixture.main_window] {
                cx.update_window(window, |_, window, _| window.activate_window())
                    .unwrap();
            }
        });
        cx.run_until_parked();
        assert!(!closed.get(), "a stale blur must not flash a floating bar");
        cx.read(|cx| assert!(!fixture.app_entity.read(cx).meeting_host.floating_open()));

        activate(fixture.detached_window, cx);
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.main_window_active);
            assert!(app.meeting_host.floating_open());
            assert_eq!(app.meeting_host.floating_expanded(cx), Some(false));
        });

        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.meeting_host.set_floating_expanded(true, cx)
            });
        });
        cx.run_until_parked();
        let (expanded_bounds, expected_display_id) = cx.update(|cx| {
            let expanded = fixture
                .app_entity
                .read(cx)
                .meeting_host
                .floating_expanded(cx);
            assert_eq!(expanded, Some(true));
            let bounds = fixture
                .app_entity
                .update(cx, |app, cx| app.meeting_host.floating_bounds(cx))
                .expect("floating bounds while open");
            let display_id = fixture
                .app_entity
                .update(cx, |app, cx| app.meeting_host.floating_display_id(cx));
            (bounds, display_id)
        });

        activate(fixture.main_window, cx);
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(app.main_window_active);
            assert!(!app.meeting_host.floating_open());
        });

        activate(fixture.detached_window, cx);
        cx.update(|cx| {
            let (main_active, open, expanded) = {
                let app = fixture.app_entity.read(cx);
                (
                    app.main_window_active,
                    app.meeting_host.floating_open(),
                    app.meeting_host.floating_expanded(cx),
                )
            };
            assert!(!main_active);
            assert!(open);
            assert_eq!(expanded, Some(true));
            let bounds = fixture
                .app_entity
                .update(cx, |app, cx| app.meeting_host.floating_bounds(cx));
            let display_id = fixture
                .app_entity
                .update(cx, |app, cx| app.meeting_host.floating_display_id(cx));
            assert_eq!(bounds, Some(expanded_bounds));
            assert_eq!(display_id, expected_display_id);
        });

        activate(fixture.main_window, cx);
        cx.update(|cx| {
            let session = fixture.session_id.clone();
            fixture.app_entity.update(cx, |app, _| {
                app.meeting_host.save_floating_for_test(
                    session,
                    Some(gpui::DisplayId::new(u64::MAX)),
                    gpui::point(gpui::px(9999.), gpui::px(9999.)),
                    true,
                );
            });
        });

        activate(fixture.detached_window, cx);
        cx.update(|cx| {
            let bounds = fixture
                .app_entity
                .update(cx, |app, cx| app.meeting_host.floating_bounds(cx))
                .expect("reopened on default display");
            assert_ne!(bounds.origin, gpui::point(gpui::px(9999.), gpui::px(9999.)));
            assert_eq!(
                fixture
                    .app_entity
                    .read(cx)
                    .meeting_host
                    .floating_expanded(cx),
                Some(true)
            );
        });

        activate(fixture.main_window, cx);
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(app.main_window_active);
            assert!(!app.meeting_host.floating_open());
        });

        cx.update(|cx| {
            let workspace = fixture.app_entity.read(cx).workspace.clone();
            workspace.update(cx, |_, cx| {
                cx.emit(crate::workspace::WorkspaceAction::OpenFloatingPanel);
            });
        });
        cx.run_until_parked();
        cx.read(|cx| assert!(fixture.app_entity.read(cx).meeting_host.floating_open()));

        activate(fixture.main_window, cx);
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(app.main_window_active);
            assert!(!app.meeting_host.floating_open());
        });

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn capture_stop_runs_auto_summary_after_standalone_close_and_dispatches_note_enhanced(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        use futures::{SinkExt, StreamExt, channel::oneshot};
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header, method},
        };

        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let delivered = Arc::new(AtomicUsize::new(0));
        let delivered_hook = delivered.clone();
        let closing_session = SessionId("closing-eligible-session".into());
        let finalized_sentence = "We agreed to ship the pricing update next Tuesday after legal and finance finish signing off on every enterprise billing clause across all regions and notify customers immediately after launch.";
        let closing_transcript = json!(
            finalized_sentence
                .split(' ')
                .enumerate()
                .map(|(index, word)| {
                    let start = (index as i64) * 200;
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": start,
                        "end_ms": start + 150,
                        "channel": 0
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();

        let audio_received = Arc::new(AtomicBool::new(false));
        let audio_received_ws = audio_received.clone();
        let (heard, heard_audio) = std::sync::mpsc::channel();
        let finalized_sent = Arc::new(AtomicBool::new(false));
        let finalized_sent_ws = finalized_sent.clone();
        let closing_sid = closing_session.clone();

        let (server, stt_url, _stt_task) = futures::executor::block_on(
            fixture
                .runtime
                .service(move |services| async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    let stt_url = format!("http://{}", listener.local_addr().unwrap());
                    let stt_task = tokio::spawn(async move {
                        while let Ok((stream, _)) = listener.accept().await {
                            let audio_received = audio_received_ws.clone();
                            let heard = heard.clone();
                            let finalized_sent = finalized_sent_ws.clone();
                            tokio::spawn(async move {
                                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await
                                else {
                                    return;
                                };
                                let mut sent_initial = false;
                                while let Some(Ok(message)) = socket.next().await {
                                    if message.is_binary() && !sent_initial {
                                        sent_initial = true;
                                        audio_received.store(true, Ordering::SeqCst);
                                        // Emit only 2 words during live listening (below summary
                                        // thresholds); the eligible transcript only arrives on
                                        // Finalize during capture stop.
                                        let initial = json!({
                                            "type": "Results",
                                            "start": 0.0,
                                            "duration": 1.0,
                                            "is_final": true,
                                            "speech_final": true,
                                            "from_finalize": false,
                                            "channel_index": [0, 2],
                                            "channel": {
                                                "alternatives": [{
                                                    "transcript": "Opening remarks",
                                                    "confidence": 1.0,
                                                    "words": [
                                                        {"word": "Opening", "start": 0.0, "end": 0.4, "confidence": 1.0, "speaker": 0},
                                                        {"word": "remarks", "start": 0.4, "end": 1.0, "confidence": 1.0, "speaker": 0}
                                                    ]
                                                }]
                                            },
                                            "metadata": {
                                                "request_id": "fixture",
                                                "model_uuid": "fixture",
                                                "model_info": {"name": "fixture", "version": "1", "arch": "test"}
                                            }
                                        });
                                        let _ = socket
                                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                                initial.to_string().into(),
                                            ))
                                            .await;
                                        let _ = heard.send(());
                                    }
                                    if message
                                        .to_text()
                                        .is_ok_and(|text| text.contains("Finalize"))
                                    {
                                        if !finalized_sent.swap(true, Ordering::SeqCst) {
                                            let words: Vec<_> = finalized_sentence
                                                .split(' ')
                                                .enumerate()
                                                .map(|(index, word)| {
                                                    let start = 2.0 + (index as f64) * 0.2;
                                                    json!({
                                                        "word": word,
                                                        "start": start,
                                                        "end": start + 0.15,
                                                        "confidence": 1.0,
                                                        "speaker": 0
                                                    })
                                                })
                                                .collect();
                                            let duration = (words.len() as f64) * 0.2;
                                            let finalized = json!({
                                                "type": "Results",
                                                "start": 2.0,
                                                "duration": duration,
                                                "is_final": true,
                                                "speech_final": true,
                                                "from_finalize": false,
                                                "channel_index": [0, 2],
                                                "channel": {
                                                    "alternatives": [{
                                                        "transcript": finalized_sentence,
                                                        "confidence": 1.0,
                                                        "words": words
                                                    }]
                                                },
                                                "metadata": {
                                                    "request_id": "fixture",
                                                    "model_uuid": "fixture",
                                                    "model_info": {"name": "fixture", "version": "1", "arch": "test"}
                                                }
                                            });
                                            let _ = socket
                                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                                    finalized.to_string().into(),
                                                ))
                                                .await;
                                        }
                                        for channel in 0..2 {
                                            let flush = json!({
                                                "type": "Results",
                                                "start": 10.0,
                                                "duration": 0.0,
                                                "is_final": true,
                                                "speech_final": true,
                                                "from_finalize": true,
                                                "channel_index": [channel, 2],
                                                "channel": {
                                                    "alternatives": [{
                                                        "transcript": "",
                                                        "confidence": 1.0,
                                                        "words": []
                                                    }]
                                                },
                                                "metadata": {
                                                    "request_id": "fixture",
                                                    "model_uuid": "fixture",
                                                    "model_info": {"name": "fixture", "version": "1", "arch": "test"}
                                                }
                                            });
                                            let _ = socket
                                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                                    flush.to_string().into(),
                                                ))
                                                .await;
                                        }
                                    }
                                    if message.is_close() {
                                        break;
                                    }
                                }
                            });
                        }
                    });

                    services
                        .executor
                        .execute(
                            "DELETE FROM session_documents WHERE id = 'quit-summary'".into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES (?, 'Closing eligible note')"
                                .into(),
                            vec![json!(closing_sid)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-closing', ?, ?)"
                                .into(),
                            vec![json!(closing_sid), json!(closing_transcript)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    let deepgram_config = json!({"base_url": stt_url}).to_string();
                    services
                        .executor
                        .execute(
                            "INSERT OR REPLACE INTO app_settings (id, value_json)
                             VALUES ('current_llm_provider', '\"openai\"'),
                                    ('current_llm_model', '\"gpt-5\"'),
                                    ('current_stt_provider', '\"deepgram\"'),
                                    ('current_stt_model', '\"nova-3\"'),
                                    ('spoken_languages', '[\"en\"]'),
                                    ('audio_retention', '\"none\"'),
                                    ('ai_provider:stt:deepgram', ?)"
                                .into(),
                            vec![json!(deepgram_config)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;

                    let server = MockServer::start().await;
                    Mock::given(method("POST"))
                        .and(header("x-anarlog-event", "note.enhanced"))
                        .respond_with(move |_: &wiremock::Request| {
                            delivered_hook.fetch_add(1, Ordering::SeqCst);
                            ResponseTemplate::new(204)
                        })
                        .mount(&server)
                        .await;
                    let secret = anlg_db_app::generate_webhook_secret();
                    anlg_db_app::insert_webhook_endpoint(
                        services.db.pool(),
                        "hook-note-enhanced",
                        &server.uri(),
                        &secret,
                        r#"["note.enhanced"]"#,
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok((server, stt_url, AbortOnDrop(stt_task)))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let provider_services = crate::meeting::config::ProviderServices {
            runtime: fixture.runtime.clone(),
            api_url: stt_url.clone(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Ok(crate::meeting::config::CloudAccess {
                        access_token: "fixture-token".into(),
                        user_id: "fixture-owner".into(),
                        is_paid: true,
                    })
                })
            }),
            local: Arc::new(move |_| {
                let url = stt_url.clone();
                Box::pin(async move { Ok(url) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            provider_services.start_resolver(),
        )
        .unwrap();
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());

        struct ControlledProvider {
            calls: Arc<AtomicUsize>,
            prompts: Arc<Mutex<Vec<String>>>,
            started: Mutex<Option<oneshot::Sender<()>>>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl crate::meeting::ai::ProviderAdapter for ControlledProvider {
            fn stream(
                &self,
                request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<
                        'static,
                        desktop_runtime::Result<crate::meeting::ai::ProviderEvent>,
                    >,
                >,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let prompt = request
                    .messages
                    .iter()
                    .flat_map(|message| message.parts.iter())
                    .filter_map(|part| match part {
                        crate::meeting::ai::Part::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.prompts.lock().unwrap().push(prompt);
                let started = self.started.lock().unwrap().take();
                let release = self.release.lock().unwrap().take();
                Box::pin(async move {
                    let first = futures::stream::once(async move {
                        if let Some(tx) = started {
                            let _ = tx.send(());
                        }
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "# Summary\n\n".into(),
                        ))
                    });
                    let second = futures::stream::once(async move {
                        if let Some(rx) = release {
                            let _ = rx.await;
                        }
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "- Key decision after closing standalone window".into(),
                        ))
                    });
                    Ok(first.chain(second).boxed())
                })
            }
        }

        let provider_calls = Arc::new(AtomicUsize::new(0));
        let captured_prompts = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, mut started_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(ControlledProvider {
            calls: provider_calls.clone(),
            prompts: captured_prompts.clone(),
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let transcribed_events = Arc::new(Mutex::new(Vec::<SessionId>::new()));
        let transcribed_events_sub = transcribed_events.clone();
        let capture_for_ai = capture.clone();
        let _uploads_sub = cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
            let existing = cx
                .global::<crate::meeting::ai_view::AiViewServices>()
                .clone();
            let ai = Arc::new(
                crate::meeting::ai::AiServices::new(
                    fixture.runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider.clone();
                        Box::pin(async move { Ok(provider) })
                    }),
                    existing.ai.execute.clone(),
                    Arc::new(move |session| capture_for_ai.is_active(session)),
                )
                .unwrap(),
            );
            cx.set_global(crate::meeting::ai_view::AiViewServices {
                ai,
                context: existing.context,
                approvals: existing.approvals,
            });
            let uploads = crate::meeting::upload::Uploads::global(cx);
            cx.subscribe(&uploads, move |_, event, _| {
                if let crate::meeting::upload::UploadEvent::Transcribed(session) = event {
                    transcribed_events_sub.lock().unwrap().push(session.clone());
                }
            })
        });

        // Closing skips enqueueing an automatic summary even for an eligible session; observe the
        // Transcribed event stream, SummaryJobs, and provider calls directly rather than relying on
        // `claim_summary` after normal subscribers could have already drained the slot.
        let ended = crate::meeting::capture::CaptureEvent::Ended {
            session: closing_session.clone(),
            setup: None,
            background: false,
            outcome: Ok(None),
        };
        fixture.app_entity.update(cx, |app, cx| {
            app.closing = true;
            app.capture_event(&ended, cx);
            app.closing = false;
        });
        for _ in 0..20 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
        }
        assert!(
            transcribed_events.lock().unwrap().is_empty(),
            "closing must suppress capture_transcribed before any subscriber can claim it"
        );
        assert!(cx.read(|cx| {
            crate::workspace::SummaryJobs::try_global(cx)
                .is_none_or(|jobs| !jobs.read(cx).has_job(&closing_session))
        }));
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

        // Start a real live capture where only 2 words arrive while listening and the full
        // eligible transcript arrives on Finalize during stop.
        let mut start_rx = capture.start(fixture.session_id.clone()).unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(start_rx.try_recv(), Ok(Ok(())))
        });
        let store = crate::meeting::store::TranscriptStore(fixture.runtime.clone());
        let live_mode =
            |cx: &gpui::App| crate::meeting::live::LiveState::mode(cx, &fixture.session_id);
        // The first audio reaches the mock STT on real threads, however loaded the machine is.
        heard_audio
            .recv_timeout(Duration::from_secs(120))
            .expect("the mock STT never heard the capture's audio");
        let mut live_ready = false;
        for _ in 0..1000 {
            cx.run_until_parked();
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            let update = capture.take_update(u64::MAX);
            assert_ne!(
                update.phase,
                crate::meeting::capture::Phase::Failed,
                "capture failed while listening: {:?}",
                update.error
            );
            if audio_received.load(Ordering::SeqCst)
                && update.phase == crate::meeting::capture::Phase::Listening
                && cx.read(|cx| live_mode(cx) == crate::meeting::live::SessionMode::Active)
                && futures::executor::block_on(
                    store
                        .load(fixture.session_id.clone(), CancellationToken::new())
                        .unwrap()
                        .receive(),
                )
                .is_ok_and(|loaded| {
                    loaded.transcripts.iter().any(|transcript| {
                        transcript
                            .words
                            .iter()
                            .any(|word| word.text.trim() == "Opening")
                    })
                })
            {
                live_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            live_ready,
            "capture did not reach live listening with journaled initial words: audio_received={}, phase={:?}, error={:?}, live_mode={:?}, loaded={:?}",
            audio_received.load(Ordering::SeqCst),
            capture.take_update(u64::MAX).phase,
            capture.take_update(u64::MAX).error,
            cx.read(live_mode),
            futures::executor::block_on(
                store
                    .load(fixture.session_id.clone(), CancellationToken::new())
                    .unwrap()
                    .receive()
            )
            .map(|l| l
                .transcripts
                .into_iter()
                .map(|t| t.words.into_iter().map(|w| w.text).collect::<Vec<_>>())
                .collect::<Vec<_>>())
        );
        assert!(transcribed_events.lock().unwrap().is_empty());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        assert!(!finalized_sent.load(Ordering::SeqCst));

        // Stop the real capture: finalization persists the Finalize transcript before transitioning
        // to Idle, then native_tick triggers auto-summary which reads that finalized transcript.
        let mut stop_rx = capture.stop().unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(stop_rx.try_recv(), Ok(Ok(())))
        });
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            let update = capture.take_update(u64::MAX);
            assert_ne!(
                update.phase,
                crate::meeting::capture::Phase::Failed,
                "capture failed while finalizing: {:?}",
                update.error
            );
            started_rx.try_recv().ok().flatten().is_some()
        });
        assert!(finalized_sent.load(Ordering::SeqCst));
        assert_eq!(
            transcribed_events.lock().unwrap().as_slice(),
            std::slice::from_ref(&fixture.session_id)
        );
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert!(
            captured_prompts
                .lock()
                .unwrap()
                .iter()
                .any(|prompt| prompt.contains("enterprise billing clause across all regions")),
            "auto-summary must read the final transcript persisted during capture stop finalization"
        );
        let ended_rows = futures::executor::block_on(
            fixture
                .runtime
                .read(CancellationToken::new(), {
                    let sid = fixture.session_id.clone();
                    move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT ended_at_ms FROM transcripts WHERE session_id = ? AND deleted_at IS NULL"
                                    .into(),
                                vec![json!(sid)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(
            ended_rows
                .iter()
                .any(|row| row["ended_at_ms"].as_i64().is_some()),
            "transcript must be finalized before auto-summary starts"
        );

        let _ = cx.update(|cx| {
            cx.update_window(fixture.detached_window, |_, win, _| win.remove_window())
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                fixture
                    .detached_window
                    .downcast::<crate::note_window::NoteWindow>()
                    .is_none_or(|w| w.read(cx).is_err())
            })
        });

        let _ = release_tx.send(());
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            if delivered.load(Ordering::SeqCst) != 1 {
                return false;
            }
            let sid = fixture.session_id.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .read(CancellationToken::new(), move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT body FROM session_documents
                                 WHERE session_id = ? AND kind IN ('summary', 'template_output') AND deleted_at IS NULL"
                                    .into(),
                                vec![json!(sid)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .is_ok_and(|rows| {
                rows.iter().any(|row| {
                    row["body"]
                        .as_str()
                        .is_some_and(|body| body.contains("Key decision after closing standalone window"))
                })
            })
        });
        assert_eq!(delivered.load(Ordering::SeqCst), 1);

        drop(server);
        let _ =
            cx.update(|cx| cx.update_window(fixture.main_window, |_, win, _| win.remove_window()));
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn a_failed_recording_without_transcription_drops_its_audio_saved_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{capture::CaptureEvent, config::Setup};

        let fixture = open_app_with_detached_note(cx);
        let session = fixture.session_id.clone();
        let started = CaptureEvent::Started {
            session: session.clone(),
            provider: "deepgram".into(),
            setup: Some(Setup::Provider),
            substituted: None,
        };
        fixture
            .app_entity
            .update(cx, |app, cx| app.capture_event(&started, cx));
        cx.run_until_parked();
        assert!(cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let failed = CaptureEvent::Ended {
            session,
            setup: Some(Setup::Provider),
            background: false,
            outcome: Err(("recording", ServiceError::Failed("recording failed".into()))),
        };
        fixture
            .app_entity
            .update(cx, |app, cx| app.capture_event(&failed, cx));
        cx.run_until_parked();
        assert!(!cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    /// A start the capture cleans up before it records ends without its setup, and its
    /// no-transcript notice still goes away.
    #[gpui::test]
    fn a_start_cleaned_up_before_it_records_drops_its_no_transcript_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{capture::CaptureEvent, config::Setup};

        let fixture = open_app_with_detached_note(cx);
        let session = fixture.session_id.clone();
        let started = CaptureEvent::Started {
            session: session.clone(),
            provider: "deepgram".into(),
            setup: Some(Setup::Provider),
            substituted: None,
        };
        fixture
            .app_entity
            .update(cx, |app, cx| app.capture_event(&started, cx));
        cx.run_until_parked();
        assert!(cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let failed = CaptureEvent::Ended {
            session,
            setup: None,
            background: false,
            outcome: Err((
                "start",
                ServiceError::Failed("Capture ended before starting.".into()),
            )),
        };
        fixture
            .app_entity
            .update(cx, |app, cx| app.capture_event(&failed, cx));
        cx.run_until_parked();
        assert!(!cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    /// A retry in the same note that fails before it records keeps the last recording's notice
    /// that its audio saved without a transcript.
    #[gpui::test]
    fn a_retry_that_fails_to_start_keeps_the_last_recordings_saved_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{capture::CaptureEvent, config::Setup};

        let fixture = open_app_with_detached_note(cx);
        let session = fixture.session_id.clone();
        let saved = [
            CaptureEvent::Started {
                session: session.clone(),
                provider: "deepgram".into(),
                setup: Some(Setup::Provider),
                substituted: None,
            },
            CaptureEvent::Ended {
                session: session.clone(),
                setup: Some(Setup::Provider),
                background: false,
                outcome: Ok(None),
            },
        ];
        for event in &saved {
            fixture
                .app_entity
                .update(cx, |app, cx| app.capture_event(event, cx));
            cx.run_until_parked();
        }
        assert!(cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let retry_failed = CaptureEvent::Ended {
            session,
            setup: None,
            background: false,
            outcome: Err((
                "start",
                ServiceError::Failed("Recording could not start.".into()),
            )),
        };
        fixture
            .app_entity
            .update(cx, |app, cx| app.capture_event(&retry_failed, cx));
        cx.run_until_parked();
        assert!(cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx)));

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn recording_without_transcription_setup_keeps_its_audio_to_transcribe_once_set_up(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{config::Setup, live::CaptureMode};
        use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let session = fixture.session_id.clone();
        let provider_services = crate::meeting::config::ProviderServices {
            runtime: fixture.runtime.clone(),
            api_url: "http://127.0.0.1:9".into(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Err(ServiceError::Failed(
                        crate::meeting::config::SIGN_IN_FOR_AI.into(),
                    ))
                })
            }),
            local: Arc::new(|_| {
                Box::pin(async { Err(ServiceError::Unsupported("No on-device engine.".into())) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            provider_services.start_resolver(),
        )
        .unwrap();
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });

        // With no transcription provider, Record still records and says how to get a transcript.
        let mut start_rx = capture.start(session.clone()).unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(start_rx.try_recv(), Ok(Ok(())))
        });
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            cx.read(|cx| crate::application::toasts::is_showing("capture-setup", cx))
        });
        cx.read(|cx| {
            let live = crate::meeting::live::LiveState::global(cx).unwrap();
            assert_eq!(
                live.read(cx).session(&session).map(|live| live.capture),
                Some(CaptureMode::SetupRequired(Setup::Provider))
            );
            // Settings can't open mid-recording, so the toast offers nothing to click yet.
            assert!(
                !fixture
                    .app_entity
                    .read(cx)
                    .toasts
                    .read(cx)
                    .has_active_action("capture-setup")
            );
        });

        let mut stop_rx = capture.stop().unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(stop_rx.try_recv(), Ok(Ok(())))
        });
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            capture.take_update(u64::MAX).phase == crate::meeting::capture::Phase::Idle
        });
        assert!(capture.take_update(u64::MAX).error.is_none());
        let audio =
            futures::executor::block_on(capture.audio_path(session.clone()).unwrap()).unwrap();
        assert!(audio.unwrap().is_file(), "the recording keeps its audio");

        // Once it ends, the toast's action opens the transcription settings.
        wait_until(cx, |cx| {
            cx.read(|cx| {
                fixture
                    .app_entity
                    .read(cx)
                    .toasts
                    .read(cx)
                    .has_active_action("capture-setup")
            })
        });
        let triggered = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, cx| {
                crate::application::toasts::trigger_action("capture-setup", window, cx)
            })
            .unwrap()
        });
        assert!(triggered);
        wait_until(cx, |cx| {
            cx.read(|cx| {
                fixture
                    .app_entity
                    .read(cx)
                    .product
                    .as_ref()
                    .is_some_and(|product| product.read(cx).active_section() == "transcription")
            })
        });

        // Once transcription is set up, "Transcribe now" transcribes the kept audio.
        let transcriber: crate::meeting::upload::Transcriber = Arc::new(|_, _, _, _, _| {
            let words = ["Kept", "audio."]
                .iter()
                .enumerate()
                .map(|(index, text)| Word {
                    word: text.to_lowercase(),
                    start: index as f64 * 0.5,
                    end: index as f64 * 0.5 + 0.4,
                    confidence: 1.,
                    channel: 0,
                    speaker: Some(0),
                    punctuated_word: Some((*text).into()),
                })
                .collect();
            Box::pin(async move {
                Ok(crate::meeting::upload::Transcription {
                    response: Response {
                        metadata: json!({}),
                        results: Results {
                            channels: vec![Channel {
                                alternatives: vec![Alternatives {
                                    transcript: "Kept audio.".into(),
                                    confidence: 1.,
                                    words,
                                }],
                            }],
                        },
                    },
                    provider: "deepgram".into(),
                    model: "nova-3".into(),
                    coverage: None,
                })
            })
        });
        let transcribed = Arc::new(std::sync::Mutex::new(Vec::<SessionId>::new()));
        let transcribed_sink = transcribed.clone();
        let _uploads_sub = cx.update(|cx| {
            cx.set_global(crate::meeting::upload::TranscriberGlobal(transcriber));
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.retranscribe(&fixture.runtime, session.clone(), cx)
            });
            cx.subscribe(&uploads, move |_, event, _| {
                if let crate::meeting::upload::UploadEvent::Transcribed(session) = event {
                    transcribed_sink.lock().unwrap().push(session.clone());
                }
            })
        });
        let store = crate::meeting::store::TranscriptStore(fixture.runtime.clone());
        wait_until(cx, |_| {
            futures::executor::block_on(
                store
                    .load(session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive(),
            )
            .is_ok_and(|loaded| {
                loaded.transcripts.iter().any(|transcript| {
                    transcript
                        .words
                        .iter()
                        .any(|word| word.text.trim() == "Kept")
                })
            })
        });
        // The summary request follows, as after any recording.
        wait_until(cx, |_| transcribed.lock().unwrap().contains(&session));

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn ui_stays_rendered_while_writers_paused_and_closing_and_allows_quit_shortcuts(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::channel::oneshot;

        let fixture = open_app_with_detached_note(cx);
        let draw_has_summary =
            |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| -> bool {
                let mut visual = gpui::VisualTestContext::from_window(window, cx);
                visual.update(|window, cx| window.draw(cx).clear(cx));
                visual.run_until_parked();
                visual.debug_bounds("summary-editor").is_some_and(|bounds| {
                    bounds.size.width > gpui::px(0.) && bounds.size.height > gpui::px(0.)
                })
            };

        assert!(
            draw_has_summary(fixture.main_window, cx),
            "baseline main window should render workspace summary editor"
        );
        assert!(
            draw_has_summary(fixture.detached_window, cx),
            "baseline detached note window should render summary editor"
        );

        // Pausing writers must keep both windows rendered (never blank white) while blocking edits.
        let pause = cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.pause_writers(cx))
        });
        let (pause_tx, mut pause_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_tx.send(pause.await);
        })
        .detach();
        wait_until(cx, |_| {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });
        cx.read(|cx| assert!(fixture.app_entity.read(cx).writers_paused));
        assert!(
            draw_has_summary(fixture.main_window, cx),
            "main window must keep workspace rendered while writers_paused"
        );
        assert!(
            draw_has_summary(fixture.detached_window, cx),
            "detached note window must stay rendered while writers_paused"
        );
        let dispatch_key = |window: gpui::AnyWindowHandle,
                            focus: gpui::FocusHandle,
                            keystroke: gpui::Keystroke,
                            cx: &mut gpui::TestAppContext|
         -> gpui::DispatchEventResult {
            cx.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    focus.focus(window, cx);
                    window.draw(cx).clear(cx);
                    window.dispatch_event(
                        gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                            keystroke,
                            is_held: false,
                            prefer_character_input: false,
                        }),
                        cx,
                    )
                })
                .unwrap()
            })
        };
        let main_focus = cx.read(|cx| fixture.main_summary.focus_handle(cx));
        let detached_focus = cx.read(|cx| fixture.detached_summary.focus_handle(cx));
        let quit_key = if cfg!(target_os = "macos") {
            "cmd-q"
        } else {
            "ctrl-q"
        };

        assert!(!try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " blocked",
            cx
        ));
        assert!(
            !dispatch_key(
                fixture.main_window,
                main_focus.clone(),
                gpui::Keystroke::parse("a").unwrap(),
                cx,
            )
            .propagate,
            "non-quit keystroke must be blocked on main window while writers_paused"
        );
        assert!(
            dispatch_key(
                fixture.main_window,
                main_focus.clone(),
                gpui::Keystroke::parse(quit_key).unwrap(),
                cx,
            )
            .propagate,
            "quit shortcut must propagate on focused main window while writers_paused"
        );
        assert!(
            dispatch_key(
                fixture.detached_window,
                detached_focus.clone(),
                gpui::Keystroke::parse(quit_key).unwrap(),
                cx,
            )
            .propagate,
            "quit shortcut must propagate on focused detached window while writers_paused"
        );

        // Blocking shutdown drain must also keep the workspace rendered while `closing` is true.
        let (flush_started_tx, mut flush_started_rx) = oneshot::channel::<()>();
        let (release_flush, held_flush) = oneshot::channel::<()>();
        let flush_started_tx = Arc::new(std::sync::Mutex::new(Some(flush_started_tx)));
        futures::executor::block_on(
            fixture
                .runtime
                .register_flush(Box::new(move || {
                    let started = flush_started_tx.clone();
                    Box::pin(async move {
                        if let Some(tx) = started.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = held_flush.await;
                        Ok(())
                    })
                }))
                .unwrap()
                .receive(),
        )
        .unwrap();

        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.resume_writers(cx);
                app.request_quit(cx);
            });
        });
        wait_until(cx, |_| flush_started_rx.try_recv().ok().flatten().is_some());
        cx.read(|cx| assert!(fixture.app_entity.read(cx).closing));
        assert!(
            draw_has_summary(fixture.main_window, cx),
            "main window must keep workspace rendered while closing"
        );
        assert!(
            draw_has_summary(fixture.detached_window, cx),
            "detached note window must stay rendered while closing"
        );

        // Real GPUI key-down dispatch on focused windows must swallow non-quit input while
        // letting quit shortcuts propagate (on both main and detached windows).
        let letter_main = dispatch_key(
            fixture.main_window,
            main_focus.clone(),
            gpui::Keystroke::parse("a").unwrap(),
            cx,
        );
        assert!(
            !letter_main.propagate,
            "non-quit keystroke must be blocked on main window while closing"
        );
        let letter_detached = dispatch_key(
            fixture.detached_window,
            detached_focus.clone(),
            gpui::Keystroke::parse("a").unwrap(),
            cx,
        );
        assert!(
            !letter_detached.propagate,
            "non-quit keystroke must be blocked on detached note window while closing"
        );
        let quit_main = dispatch_key(
            fixture.main_window,
            main_focus.clone(),
            gpui::Keystroke::parse(quit_key).unwrap(),
            cx,
        );
        assert!(
            quit_main.propagate,
            "quit shortcut must propagate on focused main window during pre-deadline closing"
        );
        let quit_detached = dispatch_key(
            fixture.detached_window,
            detached_focus,
            gpui::Keystroke::parse(quit_key).unwrap(),
            cx,
        );
        assert!(
            quit_detached.propagate,
            "quit shortcut must propagate on focused detached note window while closing"
        );
        let alt_quit_key = if cfg!(target_os = "macos") {
            "cmd-shift-q"
        } else {
            "alt-f4"
        };
        let alt_quit_main = dispatch_key(
            fixture.main_window,
            main_focus,
            gpui::Keystroke::parse(alt_quit_key).unwrap(),
            cx,
        );
        assert!(
            alt_quit_main.propagate,
            "secondary quit shortcut must propagate on focused main window while closing"
        );

        let _ = release_flush.send(());
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn timed_out_quit_drain_allows_second_quit_and_quit_anyway_action(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::channel::oneshot;

        #[derive(Clone, Copy)]
        enum EscapeHatch {
            SecondQuit,
            ToastAction,
            MainQuitShortcutKeyDown,
            DetachedQuitShortcutKeyDown,
        }

        #[cfg(target_os = "macos")]
        struct ClearRestart {
            _dir: tempfile::TempDir,
            script: PathBuf,
        }
        #[cfg(target_os = "macos")]
        impl Drop for ClearRestart {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.script);
                let _ = crate::platform::windows::run_requested_restart();
            }
        }

        let native_events = crate::native_events::NativeEvents::default();
        cx.update(|cx| native_events.install_menu_actions(cx));

        let quit_key = if cfg!(target_os = "macos") {
            "cmd-q"
        } else {
            "ctrl-q"
        };

        for hatch in [
            EscapeHatch::SecondQuit,
            EscapeHatch::ToastAction,
            EscapeHatch::MainQuitShortcutKeyDown,
            EscapeHatch::DetachedQuitShortcutKeyDown,
        ] {
            #[cfg(target_os = "macos")]
            let (script, marker, _clear) = {
                use std::os::unix::fs::PermissionsExt;
                let dir = tempfile::tempdir().unwrap();
                let script = dir.path().join("relaunch.sh");
                let marker = dir.path().join("restarted");
                std::fs::write(&script, "#!/bin/sh\n: > \"$(dirname \"$0\")/restarted\"\n")
                    .unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                let clear = ClearRestart {
                    _dir: dir,
                    script: script.clone(),
                };
                (script, marker, clear)
            };

            let fixture = open_app_with_detached_note(cx);
            let (flush_started_tx, mut flush_started_rx) = oneshot::channel::<()>();
            let (release_flush, held_flush) = oneshot::channel::<()>();
            let flush_started_tx = Arc::new(std::sync::Mutex::new(Some(flush_started_tx)));
            futures::executor::block_on(
                fixture
                    .runtime
                    .register_flush(Box::new(move || {
                        let started = flush_started_tx.clone();
                        Box::pin(async move {
                            if let Some(tx) = started.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            let _ = held_flush.await;
                            Ok(())
                        })
                    }))
                    .unwrap()
                    .receive(),
            )
            .unwrap();

            #[cfg(target_os = "macos")]
            crate::platform::windows::request_restart(Restart::Installer(script));

            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.request_quit(cx));
            });
            wait_until(cx, |_| flush_started_rx.try_recv().ok().flatten().is_some());

            // Before the 12s deadline, a second quit does not prematurely bypass the drain.
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.request_quit(cx));
            });
            cx.run_until_parked();
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                assert!(app.closing && !app.drain_timed_out && !app.drained);
            });
            #[cfg(target_os = "macos")]
            assert!(!marker.exists());

            // Once the 12s drain deadline elapses, finish_drain exposes the escape hatch.
            cx.executor().advance_clock(Duration::from_secs(13));
            wait_until(cx, |cx| {
                cx.read(|cx| {
                    let app = fixture.app_entity.read(cx);
                    app.closing && app.drain_timed_out && !app.drained
                })
            });
            cx.read(|cx| {
                assert!(
                    fixture
                        .app_entity
                        .read(cx)
                        .toasts
                        .read(cx)
                        .has_active_action("quit"),
                    "timed-out quit drain must expose an actionable quit toast"
                );
            });

            match hatch {
                EscapeHatch::ToastAction => {
                    let triggered = cx.update(|cx| {
                        cx.update_window(fixture.main_window, |_, window, cx| {
                            crate::application::toasts::trigger_action("quit", window, cx)
                        })
                        .unwrap()
                    });
                    assert!(triggered, "quit toast escape-hatch action should trigger");
                }
                EscapeHatch::SecondQuit => {
                    cx.update(|cx| {
                        fixture
                            .app_entity
                            .update(cx, |app, cx| app.request_quit(cx));
                    });
                }
                EscapeHatch::MainQuitShortcutKeyDown | EscapeHatch::DetachedQuitShortcutKeyDown => {
                    let (target_window, child_focus) = match hatch {
                        EscapeHatch::MainQuitShortcutKeyDown => (
                            fixture.main_window,
                            cx.read(|cx| fixture.main_summary.focus_handle(cx)),
                        ),
                        EscapeHatch::DetachedQuitShortcutKeyDown => (
                            fixture.detached_window,
                            cx.read(|cx| fixture.detached_summary.focus_handle(cx)),
                        ),
                        _ => unreachable!(),
                    };
                    let dispatch_quit = |window: gpui::AnyWindowHandle,
                                         focus: Option<gpui::FocusHandle>,
                                         is_held: bool,
                                         cx: &mut gpui::TestAppContext|
                     -> gpui::DispatchEventResult {
                        cx.update(|cx| {
                            cx.update_window(window, |_, window, cx| {
                                match focus {
                                    Some(focus) => {
                                        focus.focus(window, cx);
                                        window.draw(cx).clear(cx);
                                    }
                                    None => window.blur(cx),
                                }
                                window.dispatch_event(
                                    gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                                        keystroke: gpui::Keystroke::parse(quit_key).unwrap(),
                                        is_held,
                                        prefer_character_input: false,
                                    }),
                                    cx,
                                )
                            })
                            .unwrap()
                        })
                    };
                    // Held auto-repeat key-downs (e.g. holding Ctrl+Q across the deadline on
                    // Wayland) must be ignored and swallowed without force-quitting, both when a
                    // child is focused and when the window falls back to root focus.
                    for focus in [Some(child_focus), None] {
                        let held = dispatch_quit(target_window, focus, true, cx);
                        assert!(
                            !held.propagate,
                            "held quit shortcut repeat after drain deadline must be swallowed"
                        );
                        assert!(
                            native_events.next().is_none(),
                            "held quit shortcut repeat must not fire the Quit keybinding during timed-out drain"
                        );
                        cx.run_until_parked();
                        cx.read(|cx| {
                            let app = fixture.app_entity.read(cx);
                            assert!(
                                app.closing && app.drain_timed_out && !app.drained,
                                "held quit shortcut repeat must not force-quit after drain deadline"
                            );
                        });
                        #[cfg(target_os = "macos")]
                        assert!(!marker.exists());
                    }
                    // A fresh press (`is_held: false`) must force-quit even when window focus was
                    // cleared and falls back to the window root.
                    let fresh = dispatch_quit(target_window, None, false, cx);
                    assert!(
                        !fresh.propagate,
                        "fresh quit shortcut force-quit after drain deadline must stop propagation"
                    );
                    assert!(
                        native_events.next().is_none(),
                        "fresh quit shortcut must hand off to the repeat-aware handler during timed-out drain"
                    );
                }
            }

            wait_until(cx, |cx| {
                cx.read(|cx| {
                    let app = fixture.app_entity.read(cx);
                    app.drained && !app.closing && !app.drain_timed_out
                })
            });
            #[cfg(target_os = "macos")]
            wait_until(cx, |_| marker.exists());

            let _ = release_flush.send(());
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[test]
    fn a11y_actions_cannot_write_while_paused_and_quit_toast_stays_operable() {
        use futures::channel::oneshot;
        use gpui::accesskit;

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::platform::os::go_headless();

        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    sqlx::query(
                        "INSERT INTO humans (id, name, pinned, pin_order) VALUES ('contact-a11y', 'Ada Lovelace', 0, NULL)",
                    )
                    .execute(services.db.pool())
                    .await
                    .map(|_| ())
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let created = futures::executor::block_on(
            runtime
                .create_note("Original A11y Title".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_id = created.summary.id;

        let root_path = profile.path().to_path_buf();
        let rt = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(gpui::px(1200.), gpui::px(800.)),
            |cx| {
                cx.set_global(crate::i18n::LocaleState::default());
            },
            move |window, cx| {
                ApplicationView::new(
                    rt,
                    ready,
                    crate::launch::Storage {
                        channel: None,
                        root: root_path.clone(),
                        database_dir: root_path.clone(),
                        pointer: Some(root_path.join("storage.json")),
                    },
                    window,
                    cx,
                )
            },
        );

        let wait_a11y = |pred: &mut dyn FnMut() -> bool| {
            for _ in 0..4000 {
                window.platform.dispatcher.run_until_parked();
                if pred() {
                    return;
                }
                window
                    .platform
                    .dispatcher
                    .advance_clock(Duration::from_millis(5));
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("timed out waiting for a11y test condition");
        };

        wait_a11y(&mut || window.update_view(|app, _, _| app.native_ready()));

        // 1. Open Contacts so the contact's `a11y_press` Pin button is in the AccessKit tree.
        window.update_view(|app, _, cx| {
            app.workspace.update(cx, |workspace, cx| {
                workspace.open_route(crate::workspace::navigation::Route::Contacts, false, cx);
            });
        });
        let mut pin_node_id = None;
        wait_a11y(&mut || {
            let tree = window.draw_tree();
            if let Some(node) = tree.try_find(accesskit::Role::Button, "Pin contact") {
                pin_node_id = Some(node.id);
                true
            } else {
                false
            }
        });
        let pin_node_id = pin_node_id.expect("Pin contact a11y button should exist");

        // Pause writers and verify both stale (pre-redraw) and post-redraw a11y presses cannot
        // mutate the contact in SQLite.
        let pause_rx = {
            let pause = window.update_view(|app, _, cx| app.pause_writers(cx));
            let (tx, rx) = oneshot::channel();
            window.app.update(|cx| {
                cx.spawn(async move |_| {
                    let _ = tx.send(pause.await);
                })
                .detach();
            });
            rx
        };
        let mut pause_rx = pause_rx;
        wait_a11y(&mut || {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });

        // Pre-redraw stale AccessKit action: must be blocked immediately.
        window.press(pin_node_id);
        let paused_tree = window.draw_tree();
        assert!(
            paused_tree
                .all()
                .into_iter()
                .any(|node| node.role() == accesskit::Role::Group
                    && node.raw().is_hidden()
                    && node.raw().is_disabled()),
            "paused content scope must be hidden and disabled in AccessKit"
        );
        // Post-redraw AccessKit action: still blocked.
        window.press(pin_node_id);
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let pinned_after_pause: i64 = futures::executor::block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    let row = services
                        .executor
                        .execute(
                            "SELECT pinned FROM humans WHERE id = 'contact-a11y'".into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok(row[0]["pinned"].as_i64().unwrap_or(-1))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(
            pinned_after_pause, 0,
            "a11y press must not toggle contact pin while writers are paused"
        );

        // 2. Resume writers, open the note, capture its title TextInput node, pause again, and
        // verify AccessKit SetValue + Blur cannot write a title rename while paused.
        let sid = session_id.clone();
        window.update_view(move |app, _, cx| {
            app.resume_writers(cx);
            app.workspace.update(cx, |workspace, cx| {
                workspace.open_route(crate::workspace::navigation::Route::Session(sid), false, cx);
            });
        });
        let mut title_node_id = None;
        wait_a11y(&mut || {
            let tree = window.draw_tree();
            let editor_loaded = window.update_view(|app, _, cx| {
                app.editor
                    .as_ref()
                    .is_some_and(|editor| editor.read(cx).is_loaded())
            });
            if editor_loaded
                && let Some(node) = tree.try_find(accesskit::Role::TextInput, "Session title")
                && node.value() == Some("Original A11y Title")
            {
                title_node_id = Some(node.id);
                true
            } else {
                false
            }
        });
        let title_node_id = title_node_id.expect("Session title a11y input should exist");

        let mut pause_rx = {
            let pause = window.update_view(|app, _, cx| app.pause_writers(cx));
            let (tx, rx) = oneshot::channel();
            window.app.update(|cx| {
                cx.spawn(async move |_| {
                    let _ = tx.send(pause.await);
                })
                .detach();
            });
            rx
        };
        wait_a11y(&mut || {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });

        window.a11y_action(accesskit::ActionRequest {
            action: accesskit::Action::SetValue,
            target_tree: accesskit::TreeId::ROOT,
            target_node: title_node_id,
            data: Some(accesskit::ActionData::Value("Injected Title".into())),
        });
        window.a11y_action(accesskit::ActionRequest {
            action: accesskit::Action::Blur,
            target_tree: accesskit::TreeId::ROOT,
            target_node: title_node_id,
            data: None,
        });
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let check_sid = session_id.0.clone();
        let stored_title: String = futures::executor::block_on(
            runtime
                .read(CancellationToken::new(), move |services| async move {
                    let row = services
                        .executor
                        .execute(
                            "SELECT title FROM sessions WHERE id = ?".into(),
                            vec![json!(check_sid)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok(row[0]["title"].as_str().unwrap_or_default().to_owned())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(
            stored_title, "Original A11y Title",
            "a11y SetValue + Blur must not rename note while writers are paused"
        );

        // 3. During a timed-out quit drain, the quit toast's action button stays outside the
        // hidden content scope and remains operable via AccessKit Click.
        let (flush_started_tx, mut flush_started_rx) = oneshot::channel::<()>();
        let (release_flush, held_flush) = oneshot::channel::<()>();
        let flush_started_tx = Arc::new(std::sync::Mutex::new(Some(flush_started_tx)));
        futures::executor::block_on(
            runtime
                .register_flush(Box::new(move || {
                    let started = flush_started_tx.clone();
                    Box::pin(async move {
                        if let Some(tx) = started.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = held_flush.await;
                        Ok(())
                    })
                }))
                .unwrap()
                .receive(),
        )
        .unwrap();

        window.update_view(|app, _, cx| {
            app.resume_writers(cx);
            app.request_quit(cx);
        });
        wait_a11y(&mut || flush_started_rx.try_recv().ok().flatten().is_some());
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_secs(13));
        wait_a11y(&mut || window.update_view(|app, _, _| app.closing && app.drain_timed_out));

        let quit_tree = window.draw_tree();
        let alert = quit_tree
            .all()
            .into_iter()
            .find(|node| node.role() == accesskit::Role::Alert)
            .expect("timed-out quit toast should appear as an AccessKit Alert");
        assert!(
            !alert.raw().is_hidden() && !alert.disabled(),
            "quit toast must remain visible and enabled to screen readers"
        );
        let quit_action_button = alert
            .items(accesskit::Role::Button)
            .into_iter()
            .next()
            .expect("quit toast must expose its primary action button");
        window.press(quit_action_button.id);
        wait_a11y(&mut || window.update_view(|app, _, _| app.drained && !app.closing));

        let _ = release_flush.send(());
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn update_triggered_quit_abort_before_shutdown_resumes_writers(cx: &mut gpui::TestAppContext) {
        use futures::channel::oneshot;

        let fixture = open_app_with_detached_note(cx);

        // Case 1: async pre-shutdown abort (`workspace.can_close` fails) after update pause.
        let pause = cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.pause_writers(cx))
        });
        let (pause_tx, mut pause_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_tx.send(pause.await);
        })
        .detach();
        wait_until(cx, |_| {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                assert!(app.writers_paused);
                app.workspace.update(cx, |ws, cx| {
                    ws.set_recording(fixture.session_id.clone(), true, cx)
                });
                app.request_quit_after_update(cx);
                assert!(app.closing);
            });
        });
        wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.shutdown_begun());
            assert!(
                !app.writers_paused,
                "update-triggered quit abort before shutdown must resume writers"
            );
        });
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |ws, cx| {
                    ws.set_recording(fixture.session_id.clone(), false, cx)
                });
            });
        });
        verify_editable_and_flush(&fixture, "update-async-abort", cx);

        // Case 2: synchronous pre-shutdown bail (`pins_saving`) after update pause.
        let pause = cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.pause_writers(cx))
        });
        let (pause_tx, mut pause_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_tx.send(pause.await);
        })
        .detach();
        wait_until(cx, |_| {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                assert!(app.writers_paused);
                app.pins_saving = true;
                app.request_quit_after_update(cx);
                app.pins_saving = false;
                assert!(!app.closing);
                assert!(
                    !app.writers_paused,
                    "synchronous update-triggered quit bail must resume writers"
                );
            });
        });
        verify_editable_and_flush(&fixture, "update-sync-abort", cx);

        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn title_bar_drag_clicks_keep_chrome_shortcuts_active_and_unblocking_restores_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::channel::oneshot;

        let fixture = open_app_with_detached_note(cx);
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.force_window_chrome = true;
                cx.notify();
            });
        });
        // Linux draws the title row's drag area only where the desktop draws no title bar.
        cx.simulate_window_decorations_change(
            fixture.main_window,
            gpui::Decorations::Client {
                tiling: gpui::Tiling::default(),
            },
        );

        let main_summary_focus = cx.read(|cx| fixture.main_summary.focus_handle(cx));
        let detached_summary_focus = cx.read(|cx| fixture.detached_summary.focus_handle(cx));
        let workspace_focus = cx.read(|cx| fixture.app_entity.read(cx).workspace.focus_handle(cx));

        let draw_window = |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap();
            });
            cx.run_until_parked();
        };
        let has_file_menu =
            |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| -> bool {
                let mut visual = gpui::VisualTestContext::from_window(window, cx);
                visual.update(|window, cx| window.draw(cx).clear(cx));
                visual.run_until_parked();
                visual
                    .debug_bounds("application-menu-file")
                    .is_some_and(|bounds| {
                        bounds.size.width > gpui::px(0.) && bounds.size.height > gpui::px(0.)
                    })
            };
        let click_point = |window: gpui::AnyWindowHandle,
                           position: gpui::Point<gpui::Pixels>,
                           cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    window.dispatch_event(
                        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                            button: gpui::MouseButton::Left,
                            position,
                            modifiers: gpui::Modifiers::none(),
                            click_count: 1,
                            first_mouse: false,
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                            button: gpui::MouseButton::Left,
                            position,
                            modifiers: gpui::Modifiers::none(),
                            click_count: 1,
                        }),
                        cx,
                    );
                    window.draw(cx).clear(cx);
                })
                .unwrap();
            });
            cx.run_until_parked();
        };
        let dispatch_key = |window: gpui::AnyWindowHandle,
                            key: &'static str,
                            is_held: bool,
                            cx: &mut gpui::TestAppContext|
         -> gpui::DispatchEventResult {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    window.dispatch_event(
                        gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                            keystroke,
                            is_held,
                            prefer_character_input: false,
                        }),
                        cx,
                    )
                })
                .unwrap()
            })
        };
        let pause_and_wait = |cx: &mut gpui::TestAppContext| {
            let pause = cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.pause_writers(cx))
            });
            let (tx, mut rx) = oneshot::channel();
            cx.spawn(async move |_| {
                let _ = tx.send(pause.await);
            })
            .detach();
            wait_until(cx, |_| {
                rx.try_recv().ok().flatten().transpose().unwrap().is_some()
            });
        };

        // Active state: clicking the title-bar drag area must preserve editor focus so F11 and
        // File menu shortcuts keep working.
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, cx| {
                main_summary_focus.focus(window, cx);
            })
            .unwrap();
            cx.update_window(fixture.detached_window, |_, window, cx| {
                detached_summary_focus.focus(window, cx);
            })
            .unwrap();
        });
        let drag_center = {
            let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            visual.run_until_parked();
            visual
                .debug_bounds("window-drag")
                .expect("title bar drag area should render when window chrome is active")
                .center()
        };
        draw_window(fixture.detached_window, cx);
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| {
                assert!(main_summary_focus.is_focused(window));
            })
            .unwrap();
        });

        click_point(fixture.main_window, drag_center, cx);
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| {
                assert!(
                    main_summary_focus.is_focused(window),
                    "clicking the title-bar drag area while active must preserve editor focus"
                );
            })
            .unwrap();
        });
        let is_fullscreen =
            |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| -> bool {
                cx.update(|cx| {
                    cx.update_window(window, |_, window, _| window.is_fullscreen())
                        .unwrap()
                })
            };
        assert!(!is_fullscreen(fixture.main_window, cx));
        assert!(
            !dispatch_key(fixture.main_window, "f11", false, cx).propagate,
            "F11 must reach chrome_key after clicking the title-bar drag area"
        );
        assert!(
            is_fullscreen(fixture.main_window, cx),
            "F11 must toggle fullscreen after clicking the title-bar drag area"
        );
        if crate::application::chrome::DRAWS_MENUS {
            assert!(
                !dispatch_key(fixture.main_window, "alt-f", false, cx).propagate,
                "Alt+F must reach chrome_key after clicking the title-bar drag area"
            );
            assert!(
                has_file_menu(fixture.main_window, cx),
                "Alt+F must visibly open the File menu"
            );
            assert!(!dispatch_key(fixture.main_window, "escape", false, cx).propagate);
            assert!(
                !has_file_menu(fixture.main_window, cx),
                "Escape must dismiss the File menu"
            );
            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, window, _| {
                    assert!(
                        main_summary_focus.is_focused(window),
                        "closing the File menu must keep editor focus"
                    );
                })
                .unwrap();
            });
        } else {
            dispatch_key(fixture.main_window, "alt-f", false, cx);
            assert!(
                !has_file_menu(fixture.main_window, cx),
                "Linux has no File menu for Alt+F to open"
            );
        }

        // While paused (input-blocked), chrome shortcuts stay blocked even after clicking the drag
        // area; resuming writers must restore prior content focus so shortcuts work immediately.
        pause_and_wait(cx);
        draw_window(fixture.main_window, cx);
        draw_window(fixture.detached_window, cx);
        click_point(fixture.main_window, drag_center, cx);
        cx.update(|cx| {
            cx.update_window(fixture.detached_window, |_, window, cx| {
                window.blur(cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
        });
        assert!(!dispatch_key(fixture.main_window, "f11", false, cx).propagate);
        assert!(
            is_fullscreen(fixture.main_window, cx),
            "F11 must stay blocked while writers are paused"
        );
        assert!(!dispatch_key(fixture.main_window, "alt-f", false, cx).propagate);
        assert!(
            !has_file_menu(fixture.main_window, cx),
            "File menu must stay closed while writers are paused"
        );

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.resume_writers(cx));
        });
        // Dispatch immediately after resuming (before any extra draw) to prove unblocking restores
        // content focus on the synchronous pre-dispatch render.
        if crate::application::chrome::DRAWS_MENUS {
            assert!(
                !dispatch_key(fixture.main_window, "alt-f", false, cx).propagate,
                "Alt+F must work immediately after resuming writers"
            );
            assert!(
                has_file_menu(fixture.main_window, cx),
                "File menu must visibly open immediately after resuming writers"
            );
            assert!(!dispatch_key(fixture.main_window, "escape", false, cx).propagate);
            assert!(!has_file_menu(fixture.main_window, cx));
        } else {
            assert!(
                !dispatch_key(fixture.main_window, "f11", false, cx).propagate,
                "F11 must work immediately after resuming writers"
            );
            assert!(!is_fullscreen(fixture.main_window, cx));
            assert!(!dispatch_key(fixture.main_window, "f11", false, cx).propagate);
            assert!(is_fullscreen(fixture.main_window, cx));
        }
        draw_window(fixture.detached_window, cx);
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| {
                assert!(main_summary_focus.is_focused(window));
            })
            .unwrap();
            cx.update_window(fixture.detached_window, |_, window, _| {
                assert!(
                    detached_summary_focus.is_focused(window),
                    "detached note window must restore prior content focus after unblocking"
                );
            })
            .unwrap();
        });

        // If no content was focused when blocking began, unblocking falls back to workspace focus
        // so both workspace and title-bar chrome shortcuts work again.
        let pause = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, cx| {
                window.blur(cx);
            })
            .unwrap();
            fixture
                .app_entity
                .update(cx, |app, cx| app.pause_writers(cx))
        });
        let (pause_tx, mut pause_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_tx.send(pause.await);
        })
        .detach();
        wait_until(cx, |_| {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });
        draw_window(fixture.main_window, cx);
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.resume_writers(cx));
        });
        draw_window(fixture.main_window, cx);
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| {
                assert!(workspace_focus.is_focused(window));
            })
            .unwrap();
        });
        click_point(fixture.main_window, drag_center, cx);
        assert!(
            !dispatch_key(fixture.main_window, "f11", false, cx).propagate,
            "F11 must still work after unblocking and clicking the drag area"
        );
        assert!(
            !is_fullscreen(fixture.main_window, cx),
            "F11 must toggle fullscreen back off after unblocking and clicking the drag area"
        );

        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn tray_quit_and_native_quit_begin_drain_immediately_without_confirmation(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::native_events::NativeEvent;

        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);

        for event in [NativeEvent::Action(TrayAction::Quit), NativeEvent::Quit] {
            let _quit_guard = QUIT_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let profile = tempfile::tempdir().unwrap();
            let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
                database: profile.path().join("library.sqlite"),
            })
            .unwrap();
            let mut state = runtime.state();
            while matches!(
                *state.borrow_and_update(),
                desktop_runtime::RuntimeState::Starting
            ) {
                futures::executor::block_on(state.changed()).unwrap();
            }
            let rt = runtime.clone();
            let root_path = profile.path().to_path_buf();
            let window = cx.add_window(|window, cx| {
                ApplicationView::new(
                    rt,
                    ready,
                    crate::launch::Storage {
                        channel: None,
                        root: root_path.clone(),
                        database_dir: root_path.clone(),
                        pointer: Some(root_path.join("storage.json")),
                    },
                    window,
                    cx,
                )
            });
            let main_window: gpui::AnyWindowHandle = window.into();
            let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();

            let _ = cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    app.update(cx, |app, cx| app.native_event(event, window, cx));
                })
            });
            assert!(
                cx.read(|cx| {
                    let app = app.read(cx);
                    app.closing || app.drained
                }),
                "quit must start draining immediately without a confirmation dialog"
            );
            assert!(
                !cx.read(|cx| crate::application::toasts::is_showing("quit", cx)),
                "a routine quit must not show a progress toast"
            );
            wait_until(cx, |cx| cx.read(|cx| app.read(cx).drained));
            let _ = cx
                .update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn quit_right_after_typing_drains_instead_of_refusing_on_a_stale_dirty_flag(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " typed right before quitting",
            cx
        ));
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        assert!(
            cx.read(|cx| fixture.app_entity.read(cx).drained),
            "quit must drain once the typed edit is saved instead of refusing on a stale dirty flag"
        );
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    /// The Dock's Quit, logout or shutdown waits for its quit: one that stops answers it "User
    /// canceled", which cancels a logout, and one that goes ahead answers it with success.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn the_quit_apple_event_gets_the_quit_outcome(cx: &mut gpui::TestAppContext) {
        use crate::native_events::{
            NativeEvent, NativeEvents, answer_quit_events, quit_event_tests,
        };

        let fixture = open_app_with_detached_note(cx);
        let _handler = quit_event_tests::QUIT_EVENT_HANDLER
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let events = NativeEvents::default();
        quit_event_tests::install(&events);
        let (window, app) = (fixture.main_window, fixture.app_entity.clone());
        cx.update(|cx| {
            events.route_quits(cx, move |cx| {
                let _ = cx.update_window(window, |_, window, cx| {
                    app.update(cx, |app, cx| {
                        app.native_event(NativeEvent::Quit, window, cx)
                    })
                });
            })
        });
        let dispatch = || objc2::rc::autoreleasepool(|_| quit_event_tests::dispatch_quit());

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, _| app.pins_saving = true)
        });
        let stopped = dispatch();
        cx.run_until_parked();
        assert_eq!(quit_event_tests::error_number(&stopped), Some(-128));
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.closing && !app.drained, "a pin save stops the quit");
        });

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, _| app.pins_saving = false)
        });
        let quitting = dispatch();
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        // A stop after the quit went ahead finds nothing left to cancel.
        answer_quit_events(false);
        assert_eq!(quit_event_tests::error_number(&quitting), None);
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
    }

    #[gpui::test]
    fn quit_waits_for_a_download_still_being_kept_for_the_next_launch(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let dir = cx.read(|cx| fixture.app_entity.read(cx).lifecycle.pending_dir.clone());
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                let dir = dir.clone();
                let save = cx.background_executor().spawn(async move {
                    let _ = release_rx.await;
                    pending::save(&dir, "9.9.9", b"package").unwrap();
                });
                app.lifecycle.pending_task = Some(futures::FutureExt::shared(save));
                app.request_quit(cx);
            });
        });
        for _ in 0..100 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !cx.read(|cx| fixture.app_entity.read(cx).drained),
            "quit must not exit while the download is still being saved"
        );

        release_tx.send(()).unwrap();
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        assert!(cx.read(|cx| fixture.app_entity.read(cx).drained));
        assert_eq!(
            pending::find(&dir).map(|(version, _)| version).as_deref(),
            Some("9.9.9")
        );
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
    }

    #[gpui::test]
    fn a_retried_quit_still_waits_for_a_download_save_that_outlived_the_first(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let dir = cx.read(|cx| fixture.app_entity.read(cx).lifecycle.pending_dir.clone());
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                let dir = dir.clone();
                let save = cx.background_executor().spawn(async move {
                    let _ = release_rx.await;
                    pending::save(&dir, "9.9.9", b"package").unwrap();
                });
                app.lifecycle.pending_task = Some(futures::FutureExt::shared(save));
                app.request_quit(cx);
            });
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(11));
        cx.run_until_parked();
        assert!(
            !cx.read(|cx| fixture.app_entity.read(cx).closing),
            "a save past the drain cap refuses the first quit"
        );

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        for _ in 0..100 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !cx.read(|cx| fixture.app_entity.read(cx).drained),
            "the retry must still wait for the save"
        );
        release_tx.send(()).unwrap();
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        assert_eq!(
            pending::find(&dir).map(|(version, _)| version).as_deref(),
            Some("9.9.9")
        );
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
    }

    #[gpui::test]
    fn quit_drops_a_kept_download_once_automatic_updates_are_stored_off(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let dir = cx.read(|cx| fixture.app_entity.read(cx).lifecycle.pending_dir.clone());
        pending::save(&dir, "9.9.9", b"package").unwrap();
        // Stored but not yet seen by the settings observer, as when quit follows the toggle.
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    sqlx::query(
                        "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('automatic_updates', 'false')",
                    )
                    .execute(services.db.pool())
                    .await
                    .map(|_| ())
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        assert!(
            pending::find(&dir).is_none(),
            "a download kept with automatic updates off must not install at the next launch"
        );
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "opens a real dialog, so it needs a Windows desktop session (FAS-478)"]
    fn windows_quit_confirm_buttons_say_stop_and_quit_and_keep_recording() {
        use windows::{
            Win32::{
                Foundation::{HWND, LPARAM, WPARAM},
                UI::WindowsAndMessaging::{
                    BM_CLICK, EnumChildWindows, FindWindowW, GetClassNameW, GetWindowTextW,
                    PostMessageW,
                },
            },
            core::{BOOL, HSTRING, w},
        };

        unsafe extern "system" fn collect_button(hwnd: HWND, buttons: LPARAM) -> BOOL {
            let mut class = [0u16; 32];
            let len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
            if String::from_utf16_lossy(&class[..len]) == "Button" {
                let mut text = [0u16; 128];
                let len = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
                let buttons = unsafe { &mut *(buttons.0 as *mut Vec<(HWND, String)>) };
                buttons.push((hwnd, String::from_utf16_lossy(&text[..len])));
            }
            true.into()
        }

        let title = "A recording is in progress";
        for (pick, confirmed) in [("Stop and Quit", true), ("Keep Recording", false)] {
            let answer = std::thread::spawn(move || {
                futures::executor::block_on(alert(
                    title,
                    "Stop recording and quit? What was recorded is saved.",
                    Some(("Stop and Quit", "Keep Recording")),
                ))
            });
            let mut buttons = Vec::<(HWND, String)>::new();
            for _ in 0..200 {
                buttons.clear();
                if let Ok(dialog) = unsafe { FindWindowW(w!("#32770"), &HSTRING::from(title)) } {
                    let _ = unsafe {
                        EnumChildWindows(
                            Some(dialog),
                            Some(collect_button),
                            LPARAM(&mut buttons as *mut Vec<(HWND, String)> as isize),
                        )
                    };
                    if !buttons.is_empty() {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut labels: Vec<&str> = buttons.iter().map(|(_, label)| label.as_str()).collect();
            labels.sort_unstable();
            assert_eq!(labels, ["Keep Recording", "Stop and Quit"]);
            let (button, _) = buttons.iter().find(|(_, label)| label == pick).unwrap();
            unsafe { PostMessageW(Some(*button), BM_CLICK, WPARAM(0), LPARAM(0)) }.unwrap();
            assert_eq!(answer.join().unwrap(), confirmed, "clicked {pick}");
        }
    }

    #[gpui::test]
    fn quit_during_a_recording_keeps_it_unless_stopping_it_is_confirmed(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let mut gated = install_gated_capture(&fixture, cx);
        let _start = gated.capture.start(fixture.session_id.clone()).unwrap();
        wait_until(cx, |_| {
            gated
                .resolver_started_rx
                .try_recv()
                .ok()
                .flatten()
                .is_some()
        });
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).recording_in_progress())
        });

        // Headless, the confirmation answers "Keep Recording".
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).lifecycle.quit_confirm.is_none())
        });
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(
                !app.closing && !app.drained,
                "keeping the recording must not start quitting"
            );
            assert!(
                app.recording_in_progress(),
                "keeping the recording must leave it running"
            );
        });

        // "Stop and Quit" stops the recording, then quits.
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit_inner(false, cx));
        });
        if let Some(release) = gated.resolver_release_tx.take() {
            let _ = release.send(());
        }
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        assert!(!cx.read(|cx| fixture.app_entity.read(cx).meeting_live()));
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn stop_and_quit_quits_once_the_recording_saves_without_waiting_for_a_tick(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let session = fixture.session_id.clone();
        let provider_services = crate::meeting::config::ProviderServices {
            runtime: fixture.runtime.clone(),
            api_url: "http://127.0.0.1:9".into(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Err(ServiceError::Failed(
                        crate::meeting::config::SIGN_IN_FOR_AI.into(),
                    ))
                })
            }),
            local: Arc::new(|_| {
                Box::pin(async { Err(ServiceError::Unsupported("No on-device engine.".into())) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            provider_services.start_resolver(),
        )
        .unwrap();
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });

        // The native loop's tick marks the note as recording.
        let mut start_rx = capture.start(session.clone()).unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(start_rx.try_recv(), Ok(Ok(())))
        });
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            cx.read(|cx| {
                crate::meeting::live::LiveState::global(cx)
                    .unwrap()
                    .read(cx)
                    .session(&session)
                    .is_some_and(|live| live.live())
            })
        });

        // "Stop and Quit", with no tick between the capture stopping and the quit's checks.
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit_inner(false, cx));
        });
        // Short steps keep the fake clock under the quit's 30 s capture cap.
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(10));
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(
                app.drained,
                "a confirmed Stop and Quit must quit once the recording is saved"
            );
            assert!(!app.meeting_live());
        });
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    /// Filing a note moves its folder on disk. A recording still saving after a newer one
    /// started is no longer marked as recording, so filing it moved the folder under its save.
    #[gpui::test]
    fn moving_a_note_that_still_saves_in_the_background_is_refused(cx: &mut gpui::TestAppContext) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let saving = fixture.session_id.clone();
        let next = futures::executor::block_on(
            fixture
                .runtime
                .create_note("Next meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let provider_services = crate::meeting::config::ProviderServices {
            runtime: fixture.runtime.clone(),
            api_url: "http://127.0.0.1:9".into(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Err(ServiceError::Failed(
                        crate::meeting::config::SIGN_IN_FOR_AI.into(),
                    ))
                })
            }),
            local: Arc::new(|_| {
                Box::pin(async { Err(ServiceError::Unsupported("No on-device engine.".into())) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            provider_services.start_resolver(),
        )
        .unwrap();
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });
        let record = |session: &SessionId, cx: &mut gpui::TestAppContext| {
            let mut started = capture.start(session.clone()).unwrap();
            wait_until(cx, |cx| {
                fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
                matches!(started.try_recv(), Ok(Ok(())))
            });
            wait_until(cx, |cx| {
                fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
                cx.read(|cx| {
                    crate::meeting::live::LiveState::global(cx)
                        .unwrap()
                        .read(cx)
                        .session(session)
                        .is_some_and(|live| live.live())
                })
            });
        };

        // Record, Stop with the save held, then Record the next meeting.
        record(&saving, cx);
        let release = capture.hold_finish();
        let mut stopped = capture.stop().unwrap();
        wait_until(cx, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
        record(&next, cx);
        assert_eq!(capture.saving_in_background(), vec![saving.clone()]);

        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Move {
                            ids: Arc::from([saving.clone()]),
                            folder: "Clients".into(),
                            create: true,
                        },
                        cx,
                    )
                })
            })
        });
        cx.run_until_parked();
        futures::executor::block_on(fixture.runtime.flush().unwrap().receive()).unwrap();
        cx.run_until_parked();
        let folder = |session: &SessionId| {
            let session = session.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT folder_path FROM sessions WHERE id = ?".into(),
                                vec![serde_json::json!(session)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()[0]["folder_path"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(folder(&saving), "", "a note still saving was filed");

        // The held save then completes where it started.
        drop(release);
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            !capture.is_active(&saving)
        });
        let audio = capture.audio_path(saving.clone()).unwrap();
        let audio = futures::executor::block_on(audio).unwrap().unwrap();
        assert!(audio.exists(), "{audio:?}");

        let mut stopped = capture.stop().unwrap();
        wait_until(cx, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            !capture.is_active(&next)
        });
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn a_locked_app_replaces_the_detached_note_window_title(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let title = |cx: &mut gpui::TestAppContext| {
            gpui::VisualTestContext::from_window(fixture.detached_window, cx).window_title()
        };
        assert_eq!(title(cx).as_deref(), Some("Quit drain note"));

        let approve = cx.update(crate::application::lock::lock_for_test);
        cx.run_until_parked();
        assert_eq!(title(cx).as_deref(), Some("Anarlog"));

        approve.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|cx| crate::application::lock::unlock_app(cx).detach());
        cx.run_until_parked();
        assert_eq!(title(cx).as_deref(), Some("Quit drain note"));

        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn a_locked_app_keeps_the_recording_title_out_of_the_tray(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let mut gated = install_gated_capture(&fixture, cx);
        let _start = gated.capture.start(fixture.session_id.clone()).unwrap();
        let tray_title = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.native_tick(cx);
                    app.tray_model(cx).title
                })
            })
        };
        wait_until(cx, |cx| {
            tray_title(cx).as_deref() == Some("Quit drain note")
        });

        let approve = cx.update(crate::application::lock::lock_for_test);
        cx.run_until_parked();
        assert_eq!(tray_title(cx), None);

        approve.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|cx| crate::application::lock::unlock_app(cx).detach());
        cx.run_until_parked();
        assert_eq!(tray_title(cx).as_deref(), Some("Quit drain note"));

        if let Some(release) = gated.resolver_release_tx.take() {
            let _ = release.send(());
        }
        wait_until(cx, |cx| {
            cx.read(|cx| !fixture.app_entity.read(cx).recording_in_progress())
        });
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn floating_bar_stays_closed_while_quit_hides_windows(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let activate = |window: gpui::AnyWindowHandle, cx: &mut gpui::TestAppContext| {
            let _ = cx.update(|cx| cx.update_window(window, |_, win, _| win.activate_window()));
            cx.run_until_parked();
        };
        activate(fixture.main_window, cx);
        cx.update(|cx| {
            let live = fixture.app_entity.read(cx).meeting_host.live().clone();
            live.update(cx, |state, cx| {
                state.set(
                    Some(crate::meeting::live::LiveMeeting::new(
                        fixture.session_id.clone(),
                        crate::meeting::live::SessionMode::Active,
                    )),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.hide_windows_for_quit(cx));
        });
        activate(fixture.detached_window, cx);
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.main_window_active);
            assert!(
                !app.meeting_host.floating_open(),
                "quit keeps the floating bar closed while it hides windows"
            );
        });

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.show_windows_after_quit_stopped(cx));
        });
        activate(fixture.detached_window, cx);
        cx.read(|cx| assert!(fixture.app_entity.read(cx).meeting_host.floating_open()));
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn quit_drain_timing_out_before_the_runtime_reports_draining_keeps_quitting(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::channel::oneshot;

        let fixture = open_app_with_detached_note(cx);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let held = fixture
            .runtime
            .submit(move |_| async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(started_rx).unwrap();

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit_inner(false, cx));
        });
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.read(|cx| fixture.app_entity.read(cx).drain_timed_out)
        });
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(
                !app.shutdown_begun(),
                "the runtime still reports Ready while its queue finishes an operation"
            );
            assert!(app.closing, "a started drain must not hand editing back");
        });

        let _ = release_tx.send(());
        futures::executor::block_on(held.receive()).unwrap();
        wait_until(cx, |cx| cx.read(|cx| fixture.app_entity.read(cx).drained));
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    /// Renaming a folder moves its directory on disk and deleting one moves its notes to the
    /// library root, so either moved a recording, live or still saving, out from under its save.
    #[gpui::test]
    fn renaming_or_deleting_a_folder_never_moves_a_note_still_recording_or_saving(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let saving = fixture.session_id.clone();
        let live = futures::executor::block_on(
            fixture
                .runtime
                .create_note("Next meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        for (session, folder) in [(&saving, "Clients"), (&live, "Partners")] {
            futures::executor::block_on(crate::workspace::folder_picker::move_notes(
                &fixture.runtime,
                Arc::from([session.clone()]),
                folder.into(),
                true,
            ))
            .unwrap();
        }
        let provider_services = crate::meeting::config::ProviderServices {
            runtime: fixture.runtime.clone(),
            api_url: "http://127.0.0.1:9".into(),
            cloud: Arc::new(|| {
                Box::pin(async {
                    Err(ServiceError::Failed(
                        crate::meeting::config::SIGN_IN_FOR_AI.into(),
                    ))
                })
            }),
            local: Arc::new(|_| {
                Box::pin(async { Err(ServiceError::Unsupported("No on-device engine.".into())) })
            }),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let storage = Arc::new(super::super::ProfileStorage {
            root: fixture._profile.path().to_path_buf(),
            vault: fixture._profile.path().to_path_buf(),
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            storage,
            provider_services.start_resolver(),
        )
        .unwrap();
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx, |_| ready_rx.try_recv().is_ok());
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });
        let record = |session: &SessionId, cx: &mut gpui::TestAppContext| {
            let mut started = capture.start(session.clone()).unwrap();
            wait_until(cx, |cx| {
                fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
                matches!(started.try_recv(), Ok(Ok(())))
            });
            wait_until(cx, |cx| {
                fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
                cx.read(|cx| {
                    crate::meeting::live::LiveState::global(cx)
                        .unwrap()
                        .read(cx)
                        .session(session)
                        .is_some_and(|live| live.live())
                })
            });
        };

        // Record, Stop with the save held, then Record the note in the other folder.
        record(&saving, cx);
        let release = capture.hold_finish();
        let mut stopped = capture.stop().unwrap();
        wait_until(cx, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
        record(&live, cx);
        assert_eq!(capture.saving_in_background(), vec![saving.clone()]);

        let renamed = futures::executor::block_on(
            crate::workspace::folders::rename(
                &fixture.runtime,
                "Clients".into(),
                "Customers".into(),
                Some(capture.clone()),
            )
            .unwrap()
            .receive(),
        );
        let deleted = futures::executor::block_on(
            crate::workspace::folders::delete(
                &fixture.runtime,
                "Partners".into(),
                Some(capture.clone()),
            )
            .unwrap()
            .receive(),
        );
        let folder = |session: &SessionId| {
            let session = session.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT folder_path FROM sessions WHERE id = ?".into(),
                                vec![serde_json::json!(session)],
                            )
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()[0]["folder_path"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(
            folder(&saving),
            "Clients",
            "a folder holding a note still saving was renamed"
        );
        assert_eq!(
            folder(&live),
            "Partners",
            "a folder holding a live recording was deleted"
        );
        assert!(renamed.is_err() && deleted.is_err());

        // The held save then completes where it started.
        drop(release);
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            !capture.is_active(&saving)
        });
        let audio = capture.audio_path(saving.clone()).unwrap();
        let audio = futures::executor::block_on(audio).unwrap().unwrap();
        assert!(audio.exists(), "{audio:?}");

        let mut stopped = capture.stop().unwrap();
        wait_until(cx, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            !capture.is_active(&live)
        });
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn quit_past_the_capture_cap_still_keeps_an_unsaved_title(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let mut gated = install_gated_capture(&fixture, cx);
        let _start = gated.capture.start(fixture.session_id.clone()).unwrap();
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).recording_in_progress())
        });
        let note = cx.read(|cx| {
            fixture
                .app_entity
                .read(cx)
                .workspace
                .read(cx)
                .note()
                .clone()
        });
        cx.update(|cx| {
            note.update(cx, |note, cx| {
                note.edit_title_draft("Unsaved title".into(), cx)
            });
        });

        // The capture never finishes stopping, so quit reaches its cap.
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit_inner(false, cx));
        });
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.read(|cx| !fixture.app_entity.read(cx).closing)
        });
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.drained, "an unsaved title must stop the quit");
            assert!(
                !app.lifecycle.quit_hidden,
                "a stopped quit must show its windows again"
            );
            assert!(note.read(cx).has_unsaved_title(cx));
        });

        if let Some(release) = gated.resolver_release_tx.take() {
            let _ = release.send(());
        }
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.app_entity.read(cx).meeting_live())
        });
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn note_editor_manual_generate_summary_dispatches_note_enhanced(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures::StreamExt as _;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header, method},
        };

        struct ManualSummaryProvider;
        impl crate::meeting::ai::ProviderAdapter for ManualSummaryProvider {
            fn stream(
                &self,
                _request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<
                        'static,
                        desktop_runtime::Result<crate::meeting::ai::ProviderEvent>,
                    >,
                >,
            > {
                Box::pin(async {
                    Ok(
                        futures::stream::iter(vec![Ok(crate::meeting::ai::ProviderEvent::Text(
                            "# Summary\n\nCustomer agreed to pilot.".into(),
                        ))])
                        .boxed(),
                    )
                })
            }
        }

        let fixture = open_app_with_detached_note(cx);
        let delivered = Arc::new(AtomicUsize::new(0));
        let delivered_hook = delivered.clone();
        let sid = fixture.session_id.clone();
        let sentence = "We reviewed the enterprise security checklist and confirmed the pilot launch timeline with legal and engineering leads across all regions for next week and agreed to notify customer teams immediately after sign-off.";
        let transcript_words = json!(
            sentence
                .split(' ')
                .enumerate()
                .map(|(index, word)| json!({
                    "id": format!("mw-{index}"),
                    "text": word,
                    "start_ms": (index as i64) * 200,
                    "end_ms": (index as i64) * 200 + 150,
                    "channel": 0
                }))
                .collect::<Vec<_>>()
        )
        .to_string();

        let _server = futures::executor::block_on(
            fixture
                .runtime
                .service(move |services| async move {
                    services
                        .executor
                        .execute(
                            "DELETE FROM session_documents WHERE id = 'quit-summary'".into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-manual', ?, ?)"
                                .into(),
                            vec![json!(sid), json!(transcript_words)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT OR REPLACE INTO app_settings (id, value_json)
                             VALUES ('current_llm_provider', '\"openai\"'),
                                    ('current_llm_model', '\"gpt-5\"')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    let server = MockServer::start().await;
                    Mock::given(method("POST"))
                        .and(header("x-anarlog-event", "note.enhanced"))
                        .respond_with(move |_: &wiremock::Request| {
                            delivered_hook.fetch_add(1, Ordering::SeqCst);
                            ResponseTemplate::new(204)
                        })
                        .mount(&server)
                        .await;
                    let secret = anlg_db_app::generate_webhook_secret();
                    anlg_db_app::insert_webhook_endpoint(
                        services.db.pool(),
                        "hook-manual-note-enhanced",
                        &server.uri(),
                        &secret,
                        r#"["note.enhanced"]"#,
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok(server)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        cx.update(|cx| {
            let existing = cx
                .global::<crate::meeting::ai_view::AiViewServices>()
                .clone();
            let ai = Arc::new(
                crate::meeting::ai::AiServices::new(
                    fixture.runtime.clone(),
                    Arc::new(|_| {
                        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
                            Arc::new(ManualSummaryProvider);
                        Box::pin(async move { Ok(provider) })
                    }),
                    existing.ai.execute.clone(),
                    Arc::new(|_| false),
                )
                .unwrap(),
            );
            cx.set_global(crate::meeting::ai_view::AiViewServices {
                ai,
                context: existing.context,
                approvals: existing.approvals,
            });
        });

        let note = cx.read(|cx| {
            fixture
                .app_entity
                .read(cx)
                .workspace
                .read(cx)
                .note()
                .clone()
        });
        note.update(cx, |note, cx| note.generate_summary(None, None, cx));

        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            delivered.load(Ordering::SeqCst) >= 1
        });
        assert_eq!(delivered.load(Ordering::SeqCst), 1);

        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn hiding_main_window_cancels_shortcut_capture_and_resumes_recording_shortcut(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::RefCell, rc::Rc, sync::Mutex};

        use crate::{
            native_events::NativeEvent,
            platform::shortcuts::{ReplaceOutcome, Shortcut},
            recording_shortcut::{
                RecordingPort, RecordingShortcut, RecordingShortcutStatus, ShortcutBackend,
                ShortcutHub,
            },
        };

        type RecordedBindings = Vec<(String, String)>;

        #[derive(Clone, Default)]
        struct SpyBackend {
            calls: Arc<Mutex<Vec<RecordedBindings>>>,
        }

        impl SpyBackend {
            fn last(&self) -> Option<RecordedBindings> {
                self.calls.lock().unwrap().last().cloned()
            }
        }

        impl ShortcutBackend for SpyBackend {
            fn replace_with_outcome(
                &mut self,
                bindings: &[Shortcut],
                _force: bool,
            ) -> desktop_runtime::Result<ReplaceOutcome> {
                self.calls.lock().unwrap().push(
                    bindings
                        .iter()
                        .map(|b| (b.id.to_string(), b.accelerator.to_string()))
                        .collect(),
                );
                Ok(ReplaceOutcome::Applied { confirmed: None })
            }

            fn uses_portal(&self) -> bool {
                false
            }
        }

        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(async {
            let watch = crate::product::settings::watch(&runtime)
                .unwrap()
                .receive()
                .await
                .unwrap();
            let snapshot =
                crate::product::settings::decode(&watch.snapshots.borrow().rows).unwrap();
            let _ = watch.unsubscribe().await;
            crate::product::settings::save(
                &runtime,
                "recording_shortcut".into(),
                snapshot["recording_shortcut"].clone(),
                serde_json::json!("Control+Alt+KeyR"),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        });

        let rt = runtime.clone();
        let root_path = profile.path().to_path_buf();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                rt,
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root_path.clone(),
                    database_dir: root_path.clone(),
                    pointer: Some(root_path.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let main_window: gpui::AnyWindowHandle = window.into();
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();

        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| app.read(cx).native_ready())
        });

        let recording_status = cx.read(|cx| RecordingShortcutStatus::global(cx).unwrap());
        let dictation_status = cx.read(|cx| crate::dictation::DictationStatus::global(cx).unwrap());
        let backend = SpyBackend::default();
        let hub = Rc::new(RefCell::new(ShortcutHub::new(backend.clone(), None, None)));
        let spy_controller = cx.new(|cx| {
            RecordingShortcut::new(
                runtime.clone(),
                Box::new(RecordingPort::new(hub)),
                None,
                recording_status.clone(),
                cx,
            )
        });
        wait_until(cx, |_| {
            backend.last().as_deref()
                == Some(&[("record".to_owned(), "Control+Alt+KeyR".to_owned())])
        });

        // Open Settings -> Shortcuts and start capturing a new recording shortcut.
        let _ = cx.update(|cx| {
            cx.update_window(main_window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.open_product(crate::contracts::ProductRoute::Settings, window, cx);
                    if let Some(product) = &app.product {
                        product.update(cx, |product, cx| {
                            product.navigate_section("shortcuts", cx);
                            product.start_recording_shortcut_capture(cx);
                        });
                    }
                });
            })
        });
        wait_until(cx, |_| backend.last().as_deref() == Some(&[]));
        cx.read(|cx| {
            assert!(recording_status.read(cx).capturing_shortcut);
            assert!(dictation_status.read(cx).capturing_shortcut);
            let product = app.read(cx).product.as_ref().unwrap().read(cx);
            assert_eq!(product.active_section(), "shortcuts");
            assert!(product.is_capturing_shortcut(cx));
        });

        // Hiding the main window (tray Hide / close-to-hide) must exit shortcut capture,
        // resume global shortcuts, and preserve the open Settings section.
        let _ = cx.update(|cx| {
            cx.update_window(main_window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.native_event(NativeEvent::Action(TrayAction::Hide), window, cx);
                });
            })
        });
        wait_until(cx, |_| {
            backend.last().as_deref()
                == Some(&[("record".to_owned(), "Control+Alt+KeyR".to_owned())])
        });
        cx.read(|cx| {
            assert!(!recording_status.read(cx).capturing_shortcut);
            assert!(!dictation_status.read(cx).capturing_shortcut);
            let product = app.read(cx).product.as_ref().unwrap().read(cx);
            assert_eq!(product.active_section(), "shortcuts");
            assert!(!product.is_capturing_shortcut(cx));
        });

        drop(spy_controller);
        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }
}
