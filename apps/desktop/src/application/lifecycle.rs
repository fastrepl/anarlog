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
    workspace::timeline,
};

const SCHEDULE_HORIZON_DAYS: i64 = 7;
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
const INSTALL_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const FEED_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const UNTITLED: [&str; 4] = [
    "untitled",
    "untitled event",
    "untitled meeting",
    "untitled note",
];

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

fn update_error(msgid: &str, error: &ServiceError) -> (String, &'static str) {
    let locale = crate::i18n::active_locale();
    let (error, _) = crate::i18n::service_error_for(locale, error);
    crate::i18n::tf_resolved_for(locale, msgid, &[("error", &error)])
}

fn notify(title: &'static str, message: String, cx: &mut App) {
    cx.foreground_executor()
        .spawn(async move {
            alert(title, &message, None).await;
        })
        .detach();
}

fn updater(cx: &App) -> desktop_runtime::Result<Arc<NativeUpdater>> {
    let channel_run = crate::shipping_store::ShippingStore::get(cx).is_some();
    NativeUpdater::new(crate::platform::updater::config(channel_run)?).map(Arc::new)
}

#[cfg(debug_assertions)]
fn mark_quit_requested() {
    if std::env::var_os("ANARLOG_QUIT_TIMING").is_some() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        eprintln!("QUIT_TIMING {ms:.1} quit requested");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Tray,
    Toast,
}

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

async fn within_feed_limit<T>(
    check: impl Future<Output = desktop_runtime::Result<T>>,
    timeout: impl Future<Output = ()>,
    cancel: CancellationToken,
) -> desktop_runtime::Result<T> {
    futures::pin_mut!(check, timeout);
    match futures::future::select(check, timeout).await {
        futures::future::Either::Left((result, _)) => result,
        futures::future::Either::Right(_) => {
            cancel.cancel();
            Err(ServiceError::Failed(
                "The update feed didn't answer in time.".into(),
            ))
        }
    }
}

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

#[derive(Clone)]
pub(crate) enum TraySettings {
    File(PathBuf),
    Shipping(Arc<anlg_desktop_identity::store_json::StoreJson>),
}

impl TraySettings {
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

pub(super) struct Lifecycle {
    tray_settings: TraySettings,
    show_events: bool,
    pub(super) schedule: Arc<[ScheduleEvent]>,
    recording_title: Option<(SessionId, Option<Arc<str>>)>,
    title_task: Option<Task<()>>,
    schedule_task: Option<Task<()>>,
    update_task: Option<Task<()>>,
    update: UpdateMenu,
    checking: bool,
    installing: bool,
    release: Option<(Arc<NativeUpdater>, ResolvedRelease)>,
    ready: Option<VerifiedUpdate>,
    pending_dir: PathBuf,
    pending_task: Option<futures::future::Shared<Task<()>>>,
    quit_confirm: Option<Task<()>>,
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

    pub(super) fn update_installing(&self) -> bool {
        self.lifecycle.installing
    }

    #[cfg(any(test, debug_assertions))]
    pub fn show_ready_update(&mut self, version: &str, cx: &mut Context<Self>) {
        self.lifecycle.update = UpdateMenu::RestartToApply(version.into());
        cx.notify();
    }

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

    pub(super) fn recording_in_progress(&self) -> bool {
        self.capture_phase()
            .is_some_and(|(phase, ..)| matches!(phase, Phase::Loading | Phase::Listening))
    }

    pub(super) fn meeting_live(&self) -> bool {
        self.capture_phase().is_some_and(|(phase, ..)| {
            matches!(phase, Phase::Loading | Phase::Listening | Phase::Finalizing)
        })
    }

    pub fn dock_phase(&self) -> Phase {
        self.capture_phase()
            .map_or(Phase::Idle, |(phase, ..)| phase)
    }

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
            Err(error) => self.status_error(&error, cx),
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

    pub(super) fn hide_windows_for_quit(&mut self, cx: &mut Context<Self>) {
        self.lifecycle.quit_hidden = true;
        cx.defer(|cx| {
            for window in cx.windows() {
                let _ = window.update(cx, |_, window, cx| {
                    if window.is_fullscreen() {
                        return Ok(());
                    }
                    crate::platform::windows::hide_main(window, cx)
                });
            }
        });
    }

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

    pub(super) fn quit_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(debug_assertions)]
        mark_quit_requested();
        self.request_quit(cx);
        self.answer_stopped_quit();
        if !self.closing && !self.drained {
            self.show_main(window, cx);
        }
    }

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
                self.new_recording(cx);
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
                    Err(error) => self.status_error(&error, cx),
                }
            }
            TrayAction::Quit => self.quit_now(window, cx),
            TrayAction::Agenda(id) => self.open_agenda_event(id, window, cx),
        }
    }

    pub(super) fn toggle_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.capture_phase() {
            Some((Phase::Loading | Phase::Listening, Some(session), _))
                if !self.workspace.read(cx).undo_offered(&session) =>
            {
                self.open_meeting(
                    MeetingIntent::Stop {
                        sessions: vec![session],
                    },
                    window,
                    cx,
                )
            }
            _ => self.lifecycle_action(TrayAction::StartMeeting, window, cx),
        }
    }

    pub(super) fn new_recording(&mut self, cx: &mut Context<Self>) {
        if self.writers_paused || self.closing {
            self.status(
                crate::i18n::t_resolved("Finish pending work before starting capture.", cx),
                cx,
            );
            return;
        }
        if self.product.is_some() {
            self.leave_product(crate::workspace::navigation::Route::Home, cx);
        }
        if self.product.is_none() {
            self.workspace.update(cx, |view, cx| view.new_recording(cx));
        }
    }

    pub(super) fn show_about(&mut self, cx: &mut Context<Self>) {
        let version = crate::platform::package::VERSION;
        let sha = env!("ANARLOG_GIT_SHA");
        let details = format!("- App Name: Anarlog\n- App Version: {version}\n- SHA:\n  {sha}");
        let message = format!(
            "- {}\n- {}\n- SHA:\n  {sha}",
            crate::i18n::tf("App Name: {name}", &[("name", "Anarlog")], cx),
            crate::i18n::tf("App Version: {version}", &[("version", version)], cx),
        );
        let title = crate::i18n::t("About Anarlog", cx);
        let copy = crate::i18n::t("Copy", cx);
        let cancel = crate::i18n::t("Cancel", cx);
        cx.spawn(async move |_, cx| {
            if alert(title, &message, Some((copy, cancel))).await {
                cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(details)));
            }
        })
        .detach();
    }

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
            self.status(
                crate::i18n::t_resolved("Finish pending work before starting capture.", cx),
                cx,
            );
            return;
        }
        let viewer = self
            .native
            .as_ref()
            .and_then(|native| native.cloud.service.as_ref())
            .and_then(|cloud| cloud.scope().account_id.clone());
        let reply = crate::workspace::calendar::open_event(&self.runtime, id, viewer);
        let times_gated = super::lock::times_gated(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(session) => {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.open_session(session.clone(), cx)
                    });
                    if super::lock::times_gated(cx) != times_gated {
                        return this.start_missed_by_lock(cx);
                    }
                    this.open_meeting(
                        MeetingIntent::Start {
                            session_id: session,
                        },
                        window,
                        cx,
                    );
                }
                Err(error) => {
                    let (error, _) = crate::i18n::action_error(&error, cx);
                    this.status(
                        crate::i18n::tf_resolved(
                            "Note not created: {error}",
                            &[("error", &error)],
                            cx,
                        ),
                        cx,
                    )
                }
            });
        })
        .detach();
    }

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
        let events = runtime.watch_changes(crate::workspace::calendar::ITEM_CHANGES.into(), vec![]);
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
                let stale = loaded.is_none_or(|at| at.elapsed() >= Duration::from_secs(300));
                if stale || changed.is_ok_and(|c| c) || preferences_changed.is_ok_and(|c| c) {
                    events.snapshots.mark_unchanged();
                    let rows = preferences.snapshots.borrow_and_update().rows.clone();
                    let snapshot = settings::decode(&rows).unwrap_or_default();
                    let settings::Timeline {
                        use_24_hour_time,
                        timezone,
                        upcoming_meetings_only,
                        ..
                    } = settings::Timeline::new(&snapshot);
                    let read = runtime.read(CancellationToken::new(), move |services| async move {
                        let mut rows = services
                            .executor
                            .execute_for_display(timeline::MENU_BAR_QUERY.into(), vec![], "title")
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                        timeline::read_links_and_people(
                            services.db.pool(),
                            &mut rows,
                            upcoming_meetings_only,
                        )
                        .await?;
                        Ok(rows)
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

    fn check_feed(
        &mut self,
        updater: Arc<NativeUpdater>,
        cx: &mut Context<Self>,
    ) -> Task<desktop_runtime::Result<Option<Arc<str>>>> {
        self.lifecycle.checking = true;
        let cancel = CancellationToken::new();
        let reply = updater.check(&self.runtime, cancel.clone());
        let timeout = cx.background_executor().timer(FEED_CHECK_TIMEOUT);
        cx.spawn(async move |this, cx| {
            let result = within_feed_limit(async { reply?.receive().await }, timeout, cancel).await;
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
                    crate::i18n::t("Update Check Failed", cx),
                    update_error("Failed to check for updates: {error}", &error).0,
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
                        crate::i18n::t_static(
                            crate::i18n::active_locale(),
                            "There are currently no updates available.",
                        ),
                        None,
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    alert(
                        crate::i18n::t_static(crate::i18n::active_locale(), "Update Check Failed"),
                        &update_error("Failed to check for updates: {error}", &error).0,
                        None,
                    )
                    .await;
                    return;
                }
            };
            let locale = crate::i18n::active_locale();
            let accepted = alert(
                crate::i18n::t_static(locale, "Update Available"),
                &crate::i18n::tf_for(
                    locale,
                    "Update v{version} is available!",
                    &[("version", version.as_ref())],
                ),
                Some((download, crate::i18n::t_static(locale, "Later"))),
            )
            .await;
            if accepted {
                let _ = this.update(cx, |this, cx| this.download_update(true, cx));
            }
        })
        .detach();
    }

    pub(super) fn download_update(&mut self, from_tray: bool, cx: &mut Context<Self>) {
        if let Some(download) = self.start_download(from_tray, cx) {
            download.detach();
        }
    }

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
                    crate::i18n::t_static(crate::i18n::active_locale(), "Update Failed"),
                    &update_error("Failed to download update: {error}", error).0,
                    None,
                )
                .await;
            }
            matches!(failed, Ok(None))
        }))
    }

    pub(super) fn restart_for_ready_update(
        &mut self,
        version: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let ready = matches!(
            &self.lifecycle.update,
            UpdateMenu::RestartToApply(current) if Some(current.as_ref()) == version
        );
        if ready
            && !self.lifecycle.installing
            && !self.closing
            && !self.writers_paused
            && self.main_window_active
            && !self.meeting_live()
            && self.notifications.restart_for_updates()
        {
            self.hold_automatic_restart();
            self.apply_update(false, cx);
        }
        cx.notify();
    }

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
                let message = update_error("Failed to install update: {error}", &error);
                match source {
                    Source::Tray => notify(crate::i18n::t("Update Failed", cx), message.0, cx),
                    Source::Toast => super::toasts::localized_error(message, cx),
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
            let expected = update.release.version.clone();
            let outcome = install_if_still_offered(
                &expected,
                update,
                cx,
                || {
                    let updater = updater_for_check.clone();
                    let runtime = runtime_for_check.clone();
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
                    crate::i18n::t_static(crate::i18n::active_locale(), "Update Failed"),
                    &update_error("Failed to install update: {error}", error).0,
                    None,
                )
                .await;
            }
            if source == Source::Toast
                && let Ok((_, Some(error))) = &outcome
            {
                let message = update_error("Failed to install update: {error}", error);
                let _ = this.update(cx, |this, cx| {
                    if this.notifications.automatic_updates() == Some(true) {
                        super::toasts::localized_error(message, cx);
                    }
                });
            }
            matches!(outcome, Ok((true, _)))
        }))
    }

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

    pub(super) fn clear_pending_update(&mut self, cx: &mut Context<Self>) {
        let dir = self.lifecycle.pending_dir.clone();
        self.pending_update_task(cx, move || pending::clear(&dir));
    }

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
    match pause.await {
        Err(ServiceError::Busy) => return Ok(InstallOutcome::Deferred(update)),
        paused => paused?,
    }
    let offered = check().await?;
    if offered.is_none_or(|offered| &offered != expected) {
        return Ok(InstallOutcome::Withdrawn);
    }
    if !can_install(cx)? {
        return Ok(InstallOutcome::Deferred(update));
    }
    install(update).await.map(InstallOutcome::Installed)
}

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

    #[track_caller]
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

    fn change_title_elsewhere(fixture: &DetachedNoteFixture, title: &'static str) {
        let id = fixture.session_id.0.clone();
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "UPDATE sessions SET title = ? WHERE id = ?".into(),
                            vec![json!(title), json!(id)],
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn stored_title(runtime: &desktop_runtime::RuntimeHandle, id: &SessionId) -> String {
        let id = id.0.clone();
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT title FROM sessions WHERE id = ?".into(),
                            vec![json!(id)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap()[0]["title"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn detached_note(
        fixture: &DetachedNoteFixture,
        cx: &mut gpui::TestAppContext,
    ) -> gpui::Entity<crate::workspace::NoteView> {
        cx.read(|cx| {
            fixture.app_entity.read(cx).note_windows[&fixture.session_id]
                .read(cx)
                .unwrap()
                .note()
        })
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

        {
            let fixture = open_app_with_detached_note(cx);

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

    #[test]
    fn a_silent_update_feed_is_dropped_at_its_limit_so_the_next_check_reaches_it() {
        let profile = tempfile::tempdir().unwrap();
        let (runtime, _ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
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

        let silent_feed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = url::Url::parse(&format!(
            "https://{}/update",
            silent_feed.local_addr().unwrap()
        ))
        .unwrap();
        let updater = NativeUpdater::new(desktop_runtime::updater::UpdateConfig::new(
            vec![endpoint],
            "1.0.0".parse().unwrap(),
            "linux-x86_64",
            "test-key",
        ))
        .unwrap();
        let (accepted_tx, accepted) = std::sync::mpsc::channel::<()>();
        let (closed_tx, closed) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            while let Ok((mut connection, _)) = silent_feed.accept() {
                let _ = accepted_tx.send(());
                let mut buffer = [0; 4096];
                while matches!(std::io::Read::read(&mut connection, &mut buffer), Ok(read) if read > 0)
                {
                }
                let _ = closed_tx.send(());
            }
        });

        for attempt in 1..=2 {
            let cancel = CancellationToken::new();
            let reply = updater.check(&runtime, cancel.clone());
            accepted
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("check {attempt} never reached the feed"));
            let (expire, expired) = futures::channel::oneshot::channel::<()>();
            expire.send(()).unwrap();
            let result = futures::executor::block_on(within_feed_limit(
                async { reply?.receive().await },
                async {
                    let _ = expired.await;
                },
                cancel,
            ));
            assert!(
                matches!(&result, Err(ServiceError::Failed(message)) if message.contains("didn't answer in time")),
                "check {attempt} ended with {result:?}"
            );
            closed
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("check {attempt} kept its request open"));
        }

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    fn open_app_with_settings(
        settings: &'static [(&'static str, &'static str)],
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        desktop_runtime::RuntimeHandle,
        gpui::WindowHandle<ApplicationView>,
        gpui::Entity<ApplicationView>,
    ) {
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
                .submit(move |services| async move {
                    for (id, value) in [(crate::product::onboarding::NEEDED_KEY, "false")]
                        .iter()
                        .chain(settings)
                    {
                        sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                            .bind(id)
                            .bind(value)
                            .execute(services.db.pool())
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    }
                    Ok(())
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
        gpui::VisualTestContext::from_window(window.into(), cx)
            .update(|window, _| window.activate_window());
        (profile, runtime, window, app)
    }

    fn open_update_app(
        settings: &'static [(&'static str, &'static str)],
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        desktop_runtime::RuntimeHandle,
        gpui::WindowHandle<ApplicationView>,
        gpui::Entity<ApplicationView>,
    ) {
        let opened = open_app_with_settings(settings, cx);
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| crate::application::toasts::is_showing("missing-stt", cx))
        });
        opened
    }

    #[gpui::test]
    fn a_setup_prompt_does_not_cover_the_pinned_tabs_warning(cx: &mut gpui::TestAppContext) {
        use crate::application::{
            PINS_FAILED_TOAST,
            toasts::{dismiss, is_showing},
        };

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_profile, runtime, window, app) =
            open_app_with_settings(&[("gpui_pinned_tabs", "{synthetic")], cx);
        let main_window: gpui::AnyWindowHandle = window.into();
        wait_until(cx, |cx| cx.read(|cx| is_showing(PINS_FAILED_TOAST, cx)));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| app.read(cx).notifications.automatic_updates().is_some())
        });
        cx.update_window(main_window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            cx.read(|cx| !(is_showing(PINS_FAILED_TOAST, cx) && is_showing("missing-stt", cx))),
            "one at a time"
        );

        cx.update(|cx| dismiss(PINS_FAILED_TOAST, cx));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| is_showing("missing-stt", cx))
        });

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn the_ready_update_toast_stays_until_later_and_then_waits_for_a_newer_version(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::application::toasts::is_showing;

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_profile, runtime, window, app) = open_update_app(&[], cx);
        assert_eq!(
            cx.read(|cx| app.read(cx).notifications.automatic_updates()),
            Some(true)
        );
        assert!(cx.read(|cx| !app.read(cx).notifications.restart_for_updates()));

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        wait_until(cx, |cx| {
            cx.read(|cx| is_showing("desktop-update:9.9.9:ready", cx))
        });
        assert!(
            cx.read(|cx| !is_showing("missing-stt", cx)),
            "one at a time"
        );

        for _ in 0..120 {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        }
        assert!(
            cx.read(|cx| is_showing("desktop-update:9.9.9:ready", cx)),
            "without the restart opt-in the ready toast stays until it is dismissed"
        );
        let installing = cx.read(|cx| app.read(cx).update_installing());
        assert!(!installing, "nothing restarts on its own");

        {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            let later = visual.debug_bounds("toast-dismiss").unwrap();
            visual.simulate_click(later.center(), Default::default());
        }
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| {
                !is_showing("desktop-update:9.9.9:ready", cx) && is_showing("missing-stt", cx)
            })
        });
        wait_until(cx, |_| {
            futures::executor::block_on(crate::product::local::data::setting_value(
                &runtime,
                "gpui_toast_dismissals".into(),
            ))
            .ok()
            .flatten()
            .is_some_and(|saved| saved["shown_update"] == "9.9.9")
        });

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        cx.run_until_parked();
        assert!(cx.read(|cx| !is_showing("desktop-update:9.9.9:ready", cx)));

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.10.0", cx)));
        wait_until(cx, |cx| {
            cx.read(|cx| {
                is_showing("desktop-update:9.10.0:ready", cx) && !is_showing("missing-stt", cx)
            })
        });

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

        assert!(restart(cx));
        cx.run_until_parked();
        assert!(cx.read(|cx| !is_showing(&failed, cx)));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| is_showing(&failed, cx))
        });
        wait_until(cx, |cx| {
            cx.read(|cx| is_showing("desktop-update:9.10.0:ready", cx))
        });
        let shown = futures::executor::block_on(crate::product::local::data::setting_value(
            &runtime,
            "gpui_toast_dismissals".into(),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            shown["shown_update"], "9.9.9",
            "a restart that could not install is not a dismissal"
        );
        assert!(restart(cx), "the ready toast offers Restart again");

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn a_restart_that_cannot_install_brings_back_the_ready_toast_without_automatic_downloads(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::application::toasts::{is_showing, trigger_action};

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_profile, runtime, window, app) =
            open_update_app(&[("automatic_updates", "false")], cx);
        let ready = "desktop-update:9.9.9:ready";
        let failed = format!(
            "Failed to install update: {}",
            NativeInstaller::current().unwrap_err()
        );
        let main_window: gpui::AnyWindowHandle = window.into();
        let restart = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.update_window(main_window, |_, window, cx| {
                    trigger_action(ready, window, cx)
                })
                .unwrap()
            })
        };

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(restart(cx));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| is_showing(&failed, cx))
        });
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(restart(cx), "the ready toast offers Restart again");

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn the_restart_opt_in_counts_down_restarts_once_and_starts_over_after_a_pause(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::application::toasts::{dismiss, is_showing};

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_profile, runtime, window, app) =
            open_update_app(&[("restart_for_updates", "true")], cx);
        assert!(cx.read(|cx| app.read(cx).notifications.restart_for_updates()));
        let ready = "desktop-update:9.9.9:ready";
        let failed = format!(
            "Failed to install update: {}",
            NativeInstaller::current().unwrap_err()
        );
        let counting = |cx: &mut gpui::TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            visual.debug_bounds("record-countdown").is_some()
        };
        let wait = |seconds: u64, cx: &mut gpui::TestAppContext| {
            for _ in 0..seconds * 2 {
                cx.executor().advance_clock(Duration::from_millis(500));
                cx.run_until_parked();
            }
        };

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(counting(cx), "the opt-in shows a countdown");
        wait(20, cx);
        assert!(cx.read(|cx| !is_showing(&failed, cx)));

        let approve = cx.update(crate::application::lock::lock_for_test);
        wait_until(cx, |cx| cx.read(|cx| !is_showing(ready, cx)));
        wait(40, cx);
        assert!(
            cx.read(|cx| !is_showing(&failed, cx)),
            "a paused countdown never restarts"
        );
        approve.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|cx| crate::application::lock::unlock_app(cx).detach());
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(counting(cx));
        wait(20, cx);
        assert!(
            cx.read(|cx| !is_showing(&failed, cx)),
            "the countdown starts over from 30 seconds"
        );

        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.read(|cx| is_showing(&failed, cx))
        });
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(
            !counting(cx),
            "a blocked restart falls back to the Restart button"
        );
        cx.update(|cx| dismiss(&failed, cx));
        wait(60, cx);
        assert!(
            cx.read(|cx| !is_showing(&failed, cx)),
            "no second automatic attempt for the same version"
        );
        assert!(cx.read(|cx| is_showing(ready, cx)));

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.10.0", cx)));
        wait_until(cx, |cx| {
            cx.read(|cx| is_showing("desktop-update:9.10.0:ready", cx))
        });
        assert!(counting(cx), "a newer version counts down again");
        {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            let later = visual.debug_bounds("cancel-countdown").unwrap();
            visual.simulate_click(later.center(), Default::default());
        }
        wait(60, cx);
        assert!(cx.read(|cx| !is_showing("desktop-update:9.10.0:ready", cx)));
        assert!(
            cx.read(|cx| !is_showing(&failed, cx)),
            "Later cancels the countdown"
        );

        let main_window: gpui::AnyWindowHandle = window.into();
        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn a_language_change_keeps_a_pressed_restart_counting(cx: &mut gpui::TestAppContext) {
        use crate::{
            application::toasts::{is_showing, message, trigger_action},
            i18n::{LocaleState, tf_for},
        };

        let _quit_guard = QUIT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_profile, runtime, window, app) = open_update_app(&[], cx);
        let main_window: gpui::AnyWindowHandle = window.into();
        let ready = "desktop-update:9.9.9:ready";
        let failed = format!(
            "Failed to install update: {}",
            NativeInstaller::current().unwrap_err()
        );

        cx.update(|cx| app.update(cx, |app, cx| app.show_ready_update("9.9.9", cx)));
        wait_until(cx, |cx| cx.read(|cx| is_showing(ready, cx)));
        assert!(cx.update(|cx| {
            cx.update_window(main_window, |_, window, cx| {
                trigger_action(ready, window, cx)
            })
            .unwrap()
        }));
        cx.update(|cx| {
            cx.set_global(LocaleState::new("ko"));
            cx.refresh_windows();
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read(|cx| message(ready, cx)),
            Some(tf_for(
                "ko",
                "Anarlog {0} is ready to install",
                &[("0", "9.9.9")]
            ))
        );
        assert!(cx.read(|cx| !is_showing(&failed, cx)));
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.read(|cx| is_showing(&failed, cx))
        });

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

        let mut start_rx = capture.start(fixture.session_id.clone()).unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(start_rx.try_recv(), Ok(Ok(())))
        });
        let store = crate::meeting::store::TranscriptStore(fixture.runtime.clone());
        let live_mode =
            |cx: &gpui::App| crate::meeting::live::LiveState::mode(cx, &fixture.session_id);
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

        let mut start_rx = capture.start(session.clone()).unwrap();
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            matches!(start_rx.try_recv(), Ok(Ok(())))
        });
        wait_until(cx, |cx| {
            fixture.app_entity.update(cx, |app, cx| app.native_tick(cx));
            cx.read(|cx| {
                crate::application::toasts::is_showing("capture-setup", cx)
                    && crate::meeting::live::LiveState::global(cx)
                        .unwrap()
                        .read(cx)
                        .session(&session)
                        .is_some()
            })
        });
        cx.read(|cx| {
            let live = crate::meeting::live::LiveState::global(cx).unwrap();
            assert_eq!(
                live.read(cx).session(&session).map(|live| live.capture),
                Some(CaptureMode::SetupRequired(Setup::Provider))
            );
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
                uploads.retranscribe(&fixture.runtime, session.clone(), None, cx)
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
    fn narrow_docked_note_and_chat_share_a_row_clear_of_window_controls(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
        visual.simulate_resize(gpui::size(gpui::px(820.), gpui::px(620.)));
        visual.simulate_window_decorations_change(
            fixture.main_window,
            gpui::Decorations::Client {
                tiling: Default::default(),
            },
        );
        visual.update(|window, cx| {
            let chat = fixture
                .app_entity
                .read(cx)
                .workspace
                .read(cx)
                .chat()
                .clone();
            chat.update(cx, |chat, cx| {
                chat.event(crate::chat::state::ChatEvent::OpenRightPanel, window, cx)
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
        let more = visual.debug_bounds("note-more").unwrap();
        let close = visual.debug_bounds("chat-close").unwrap();
        assert!(more.right() <= close.left() && close.right() <= gpui::px(820.));
        assert!((more.center().y - close.center().y).abs() <= gpui::px(1.));
        if cfg!(target_os = "macos") {
            assert!(visual.debug_bounds("window-drag").is_none());
            assert!(more.top() < gpui::px(32.));
        } else {
            let drag = visual.debug_bounds("window-drag").unwrap();
            assert_eq!(drag.top(), gpui::px(0.));
            assert!(drag.contains(&gpui::point(gpui::px(410.), gpui::px(16.))));
            assert!(drag.bottom() <= more.top() && drag.bottom() <= close.top());
            if cfg!(target_os = "windows") {
                assert!(drag.left() > gpui::px(0.) && drag.right() < close.left());
            }
        }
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
    fn an_accepted_quit_hides_windows_at_once_and_a_stopped_one_shows_them_again(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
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
        change_title_elsewhere(&fixture, "Renamed elsewhere");

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.meeting_live());
            assert!(app.closing);
            assert!(
                app.lifecycle.quit_hidden,
                "an accepted quit hides its windows before the drain finishes"
            );
        });
        wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(!app.drained, "an unsaved title must stop the quit");
            assert!(
                !app.lifecycle.quit_hidden,
                "a stopped quit must show its windows again"
            );
        });
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn a_stopped_quit_leaves_a_full_screen_window_full_screen(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| {
                window.toggle_fullscreen()
            })
        });
        cx.run_until_parked();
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
        change_title_elsewhere(&fixture, "Renamed elsewhere");

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
        assert!(!cx.read(|cx| fixture.app_entity.read(cx).drained));
        let full_screen = cx
            .update(|cx| {
                cx.update_window(fixture.main_window, |_, window, _| window.is_fullscreen())
            })
            .unwrap();
        assert!(
            full_screen,
            "a stopped quit must not take the main window out of full screen"
        );
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn quit_saves_a_title_still_being_typed_in_any_note_window(cx: &mut gpui::TestAppContext) {
        for (detached, enter_pressed) in [(false, false), (true, false), (false, true)] {
            let fixture = open_app_with_detached_note(cx);
            let note = if detached {
                detached_note(&fixture, cx)
            } else {
                cx.read(|cx| {
                    fixture
                        .app_entity
                        .read(cx)
                        .workspace
                        .read(cx)
                        .note()
                        .clone()
                })
            };
            cx.update(|cx| {
                note.update(cx, |note, cx| {
                    note.edit_title_draft("Typed before quitting".into(), cx);
                    if enter_pressed {
                        note.rename(cx);
                    }
                });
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
                "quit must save the title instead of pausing (detached: {detached}, enter: {enter_pressed})"
            );
            let _ = cx.update(|cx| {
                let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
                cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
            let (reopened, _ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
                database: fixture._profile.path().join("library.sqlite"),
            })
            .unwrap();
            let mut state = reopened.state();
            while matches!(
                *state.borrow_and_update(),
                desktop_runtime::RuntimeState::Starting
            ) {
                futures::executor::block_on(state.changed()).unwrap();
            }
            assert_eq!(
                stored_title(&reopened, &fixture.session_id),
                "Typed before quitting"
            );
            let _ = futures::executor::block_on(reopened.shutdown());
        }
    }

    #[gpui::test]
    fn a_title_that_cannot_save_at_quit_pauses_the_quit_and_keeps_every_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let main_note = cx.read(|cx| {
            fixture
                .app_entity
                .read(cx)
                .workspace
                .read(cx)
                .note()
                .clone()
        });
        let detached = detached_note(&fixture, cx);
        cx.update(|cx| {
            main_note.update(cx, |note, cx| {
                note.edit_title_draft("Main draft".into(), cx)
            });
            detached.update(cx, |note, cx| {
                note.edit_title_draft("Detached draft".into(), cx)
            });
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx));
        });
        wait_until(cx, |cx| cx.read(|cx| !fixture.app_entity.read(cx).closing));
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            assert!(
                !app.drained,
                "a title that fails to save must stop the quit"
            );
            assert!(
                !app.lifecycle.quit_hidden,
                "a stopped quit must show its windows again"
            );
            assert!(
                detached.read(cx).has_unsaved_title(cx),
                "the draft that lost the save race must be kept"
            );
        });
        assert_eq!(
            stored_title(&fixture.runtime, &fixture.session_id),
            "Main draft"
        );
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn an_update_install_waits_for_an_unsaved_title_and_keeps_the_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let detached = detached_note(&fixture, cx);
        cx.update(|cx| {
            detached.update(cx, |note, cx| {
                note.edit_title_draft("Detached draft".into(), cx)
            })
        });
        let app = fixture.app_entity.downgrade();
        let outcome = Arc::new(std::sync::Mutex::new(None));
        let result = outcome.clone();
        cx.spawn(async move |mut cx| {
            let outcome = install_if_still_offered(
                &"1.5.0",
                "bytes",
                &mut cx,
                || async { Ok(Some("1.5.0")) },
                |cx| {
                    app.update(cx, |this, cx| {
                        this.can_install_now(cx).then(|| this.pause_writers(cx))
                    })
                    .map_err(|_| ServiceError::Closed)
                },
                |cx| {
                    app.update(cx, |this, cx| this.can_install_now(cx))
                        .map_err(|_| ServiceError::Closed)
                },
                |_| async { panic!("an unsaved title must defer the install") },
            )
            .await;
            *result.lock().unwrap() = Some(outcome);
        })
        .detach();
        wait_until(cx, |_| outcome.lock().unwrap().is_some());
        assert_eq!(
            outcome.lock().unwrap().take().unwrap().unwrap(),
            InstallOutcome::Deferred("bytes")
        );
        assert!(cx.read(|cx| detached.read(cx).has_unsaved_title(cx)));
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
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

    const LEFT_NOTE_UNSAVED: &str = "A note you left was not saved; reopen it to retry.";

    fn run_sql(runtime: &desktop_runtime::RuntimeHandle, sql: String) -> Vec<serde_json::Value> {
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql, Vec::new())
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn stored_memo(runtime: &desktop_runtime::RuntimeHandle, id: &SessionId) -> String {
        run_sql(
            runtime,
            format!(
                "SELECT body FROM session_documents WHERE session_id = '{}' AND kind = 'note'",
                id.0
            ),
        )
        .first()
        .and_then(|row| row["body"].as_str())
        .unwrap_or_default()
        .to_owned()
    }

    fn refuse_memo_saves(runtime: &desktop_runtime::RuntimeHandle, refuse: bool) {
        for event in ["INSERT", "UPDATE"] {
            run_sql(
                runtime,
                if refuse {
                    format!(
                        "CREATE TRIGGER refuse_memo_{event} BEFORE {event} ON session_documents
                         WHEN NEW.kind = 'note' BEGIN SELECT RAISE(ABORT, 'disk is full'); END"
                    )
                } else {
                    format!("DROP TRIGGER IF EXISTS refuse_memo_{event}")
                },
            );
        }
    }

    fn hold_queue(runtime: &desktop_runtime::RuntimeHandle) -> impl FnOnce() + use<> {
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        move || {
            release.send(()).unwrap();
            futures::executor::block_on(hold.receive()).unwrap();
        }
    }

    #[gpui::test]
    fn pins_that_are_not_saved_show_a_plain_reason(cx: &mut gpui::TestAppContext) {
        use crate::{application::toasts, i18n, workspace::navigation::Route};

        const RETRY: &str = "Something went wrong. Try again.";
        let denied = if cfg!(windows) {
            "Access is denied. (os error 5)"
        } else {
            "Permission denied (os error 13)"
        };
        for locale in ["en", "ko"] {
            let fixture = open_app_with_detached_note(cx);
            cx.update(|cx| i18n::set_locale(locale, cx));
            wait_until(cx, |cx| {
                cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
            });
            let save = |route: Route, cx: &mut gpui::TestAppContext| {
                cx.update(|cx| {
                    fixture
                        .app_entity
                        .update(cx, |app, cx| app.save_pins([route].into(), cx))
                })
            };
            let shows = |reason: &str, cx: &mut gpui::TestAppContext| {
                wait_until(cx, |cx| {
                    cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
                });
                let shown = i18n::tf_for(
                    locale,
                    "Pins not saved: {error}",
                    &[("error", &i18n::t_for(locale, reason))],
                );
                cx.update(|cx| {
                    assert!(toasts::is_showing(&shown, cx), "{shown}");
                    toasts::dismiss(&shown, cx);
                    assert!(fixture.app_entity.read(cx).pins_pending.is_some());
                });
            };

            let (started, running) = futures::channel::oneshot::channel::<()>();
            let (release, held) = futures::channel::oneshot::channel::<()>();
            let hold = fixture
                .runtime
                .submit(move |_| async move {
                    let _ = started.send(());
                    let _ = held.await;
                    Ok(())
                })
                .unwrap();
            futures::executor::block_on(running).unwrap();
            let queued = std::iter::from_fn(|| fixture.runtime.submit(|_| async { Ok(()) }).ok())
                .collect::<Vec<_>>();
            save(Route::Calendar, cx);
            shows(RETRY, cx);
            release.send(()).unwrap();
            for queued in std::iter::once(hold).chain(queued) {
                futures::executor::block_on(queued.receive()).unwrap();
            }

            for (raw, reason) in [
                ("no such column: synthetic".into(), RETRY),
                (
                    format!("{denied} at path \"synthetic\""),
                    "Anarlog can't use its data folder. Check the folder's permissions, then try again.",
                ),
                (
                    "database or disk is full".into(),
                    "Your disk is full. Free up some space, then try again.",
                ),
            ] {
                run_sql(
                    &fixture.runtime,
                    format!(
                        "CREATE TRIGGER refuse_pins BEFORE INSERT ON app_settings
                         BEGIN SELECT RAISE(ABORT, '{raw}'); END"
                    ),
                );
                save(Route::Calendar, cx);
                shows(reason, cx);
                run_sql(&fixture.runtime, "DROP TRIGGER refuse_pins".into());
            }

            save(Route::Edit("x".repeat(64 * 1024).into()), cx);
            shows("Pinned tabs exceed the 64 KiB limit.", cx);

            run_sql(
                &fixture.runtime,
                "INSERT INTO app_settings (id, value_json) VALUES ('gpui_pinned_tabs', '[]')"
                    .into(),
            );
            save(Route::Calendar, cx);
            shows(
                "The record changed or was removed. Reload before saving.",
                cx,
            );
            close(fixture, cx);
        }
        cx.update(|cx| i18n::set_locale("en", cx));
    }

    #[gpui::test]
    fn a_failed_recording_check_claims_no_recording_and_shows_no_raw_error(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{
            application::{lock, toasts},
            i18n,
            meeting::{resend, upload::Uploads},
        };

        const CHECK: &str = "Anarlog couldn't finish checking for interrupted recordings. It will check again the next time you open it.";
        const FULL: &str = "Your disk is full. Free up some space, then try again.";
        let denied = if cfg!(windows) {
            "Access is denied. (os error 5)"
        } else {
            "Permission denied (os error 13)"
        };
        let failed = |raw: &str| ServiceError::Failed(raw.into());
        for locale in ["en", "ko"] {
            let fixture = open_app_with_detached_note(cx);
            let note = fixture.session_id.clone();
            cx.update(|cx| {
                i18n::set_locale(locale, cx);
                cx.set_global(crate::meeting::config::ProviderServices {
                    runtime: fixture.runtime.clone(),
                    api_url: String::new(),
                    cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                    local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                    on_device: Arc::new(|| Box::pin(async { Default::default() })),
                    secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
                    secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                    subscription_coordinator: Default::default(),
                    antigravity: None,
                });
            });
            wait_until(cx, |cx| cx.read(lock::note_lock_known));
            let shown = i18n::t_for(locale, CHECK);
            for broken in [false, true] {
                if broken {
                    run_sql(
                        &fixture.runtime,
                        "ALTER TABLE app_settings RENAME TO synthetic".into(),
                    );
                }
                cx.update(|cx| lock::resume_deferred_recovery(note.clone(), cx));
                assert!(cx.read(|cx| lock::recovering(&note, cx)));
                wait_until(cx, |cx| !cx.read(|cx| lock::recovering(&note, cx)));
                assert_eq!(cx.read(|cx| toasts::is_showing(&shown, cx)), broken);
            }
            let retry_failed = i18n::tf_for(
                locale,
                "Interrupted recording recovery failed: {error}",
                &[(
                    "error",
                    &i18n::t_for(locale, "Something went wrong. Try again."),
                )],
            );
            assert!(!cx.read(|cx| toasts::is_showing(&retry_failed, cx)));
            resend::sent(&note, "synthetic");
            resend::hold(&fixture.runtime, &note);
            cx.update(|cx| {
                Uploads::global(cx).update(cx, |uploads, cx| {
                    uploads.retry(&fixture.runtime, note.clone(), cx)
                });
                assert!(resend::retrying(&note));
                lock::resume_deferred_recovery(note.clone(), cx);
            });
            wait_until(cx, |cx| {
                cx.read(|cx| toasts::is_showing(&retry_failed, cx) && !lock::recovering(&note, cx))
            });
            resend::forget(&note);
            cx.read(|cx| {
                assert_eq!(
                    i18n::recording_check_error(&failed("database or disk is full"), cx).0,
                    format!(
                        "{} {shown}",
                        i18n::t_for(locale, "Your disk is full. Free up some space.")
                    )
                );
                assert_eq!(i18n::recording_check_error(&failed(denied), cx).0, shown);
                for (raw, reason) in [
                    (
                        "error returned from database: (code: 4874) disk I/O error",
                        "Something went wrong. Try again.",
                    ),
                    (
                        "Could not load the whisper.cpp model: synthetic",
                        "Something went wrong. Try again.",
                    ),
                    ("database or disk is full", FULL),
                    ("Provider returned HTTP 401.", "Provider returned HTTP 401."),
                ] {
                    let (reason, _) = i18n::message_resolved(reason, cx);
                    assert_eq!(
                        i18n::recording_retry_error(&failed(raw), cx).0,
                        i18n::tf_for(
                            locale,
                            "Interrupted recording recovery failed: {error}",
                            &[("error", &reason)],
                        ),
                        "{raw}"
                    );
                }
                #[cfg(target_os = "linux")]
                for error in [
                    keyring::Error::PlatformFailure("synthetic".into()),
                    keyring::Error::NoStorageAccess("synthetic".into()),
                ] {
                    let raw = anlg_desktop_identity::secure_store::error_message(error);
                    let (reason, resolved) = i18n::message_resolved(&raw, cx);
                    assert_eq!(resolved, locale, "{raw}");
                    assert_eq!(
                        i18n::recording_retry_error(&failed(&raw), cx).0,
                        i18n::tf_for(
                            locale,
                            "Interrupted recording recovery failed: {error}",
                            &[("error", &reason)],
                        )
                    );
                }
            });
            close(fixture, cx);
        }
        cx.update(|cx| i18n::set_locale("en", cx));
    }

    fn new_note(fixture: &DetachedNoteFixture, title: &str) -> SessionId {
        futures::executor::block_on(fixture.runtime.create_note(title.into()).unwrap().receive())
            .unwrap()
            .summary
            .id
    }

    fn move_to(
        fixture: &DetachedNoteFixture,
        route: crate::workspace::navigation::Route,
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace
                    .update(cx, |workspace, cx| workspace.open_route(route, false, cx))
            })
        });
    }

    fn shown(
        fixture: &DetachedNoteFixture,
        cx: &mut gpui::TestAppContext,
    ) -> (crate::workspace::navigation::Route, Option<SessionId>) {
        cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            (
                app.workspace.read(cx).current_route(),
                app.editor
                    .as_ref()
                    .map(|editor| editor.read(cx).init.session_id.clone()),
            )
        })
    }

    fn left(fixture: &DetachedNoteFixture, id: &SessionId, cx: &mut gpui::TestAppContext) -> bool {
        cx.read(|cx| {
            fixture
                .app_entity
                .read(cx)
                .workspace
                .read(cx)
                .saving
                .contains_key(id)
        })
    }

    fn close(fixture: DetachedNoteFixture, cx: &mut gpui::TestAppContext) -> tempfile::TempDir {
        let _ = cx.update(|cx| {
            let _ = cx.update_window(fixture.detached_window, |_, window, _| {
                window.remove_window()
            });
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
        fixture._profile
    }

    #[gpui::test]
    fn leaving_right_after_typing_moves_before_the_memo_saves(cx: &mut gpui::TestAppContext) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let release = hold_queue(&fixture.runtime);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " typed before leaving",
            cx
        ));
        move_to(&fixture, Route::Home, cx);
        cx.run_until_parked();
        let (route, _) = shown(&fixture, cx);
        let unsaved = cx.read(|cx| fixture.main_memo.read(cx).is_dirty());
        release();
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                fixture
                    .detached_memo
                    .read(cx)
                    .init
                    .document
                    .body
                    .contains("typed before leaving")
            })
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        close(fixture, cx);
        assert_eq!(route, Route::Home, "the move is not held by the memo save");
        assert!(unsaved, "the memo was still saving when Home showed");
        assert!(stored.contains("typed before leaving"));
    }

    #[gpui::test]
    fn settings_open_during_a_recording_and_while_a_memo_is_unsaved(cx: &mut gpui::TestAppContext) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let record = |active: bool, cx: &mut gpui::TestAppContext| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.set_recording(fixture.session_id.clone(), active, cx)
                })
            })
        };
        let open = |cx: &mut gpui::TestAppContext| {
            cx.run_until_parked();
            cx.read(|cx| fixture.app_entity.read(cx).product.is_some())
        };

        record(true, cx);
        move_to(&fixture, Route::settings("meetings"), cx);
        let while_recording = open(cx);
        let (close_allowed, quit_allowed) = fixture.app_entity.update(cx, |app, cx| {
            app.workspace.update(cx, |workspace, cx| {
                (
                    workspace.can_close(cx),
                    workspace.can_flush_to_close(None, cx),
                )
            })
        });

        fixture.app_entity.update(cx, |app, cx| {
            app.leave_product(Route::Session(fixture.session_id.clone()), cx)
        });
        wait_until(cx, |cx| {
            shown(&fixture, cx)
                == (
                    Route::Session(fixture.session_id.clone()),
                    Some(fixture.session_id.clone()),
                )
        });
        let release = hold_queue(&fixture.runtime);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " typed before settings",
            cx
        ));
        move_to(&fixture, Route::settings("meetings"), cx);
        let while_saving = open(cx);
        release();
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let saved = stored_memo(&fixture.runtime, &fixture.session_id);

        let reopen_note = |cx: &mut gpui::TestAppContext| {
            fixture.app_entity.update(cx, |app, cx| {
                app.leave_product(Route::Session(fixture.session_id.clone()), cx)
            });
            wait_until(cx, |cx| {
                shown(&fixture, cx).0 == Route::Session(fixture.session_id.clone())
            });
        };
        reopen_note(cx);
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " kept after a failed save",
            cx
        ));
        move_to(&fixture, Route::settings("meetings"), cx);
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx))
        });
        let after_failure = open(cx);
        fixture
            .app_entity
            .update(cx, |app, cx| app.leave_product(Route::Home, cx));
        move_to(&fixture, Route::settings("meetings"), cx);
        let reopened = open(cx);
        record(false, cx);
        let close_with_draft = fixture.app_entity.update(cx, |app, cx| {
            app.workspace
                .update(cx, |workspace, cx| workspace.can_close(cx))
        });
        reopen_note(cx);
        refuse_memo_saves(&fixture.runtime, false);
        cx.update(|cx| fixture.main_memo.update(cx, |memo, cx| memo.retry_save(cx)));
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let retried = stored_memo(&fixture.runtime, &fixture.session_id);
        close(fixture, cx);
        assert!(while_recording, "Settings opens during a recording");
        assert!(!close_allowed && !quit_allowed, "closing still waits");
        assert!(while_saving, "Settings does not wait for the memo to save");
        assert!(saved.contains("typed before settings"));
        assert!(
            after_failure && reopened,
            "a failed save leaves Settings usable"
        );
        assert!(!close_with_draft, "the unsaved draft still blocks closing");
        assert!(retried.contains("kept after a failed save"));
    }

    #[gpui::test]
    fn opening_another_note_right_after_typing_shows_it_while_the_memo_saves(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " typed before switching",
            cx
        ));
        move_to(&fixture, Route::Session(other.clone()), cx);
        let release = hold_queue(&fixture.runtime);
        wait_until(cx, |cx| {
            shown(&fixture, cx) == (Route::Session(other.clone()), Some(other.clone()))
        });
        let unsaved = cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
            && left(&fixture, &fixture.session_id, cx);
        release();
        wait_until(cx, |cx| !left(&fixture, &fixture.session_id, cx));
        wait_until(cx, |cx| {
            cx.read(|cx| {
                fixture
                    .detached_memo
                    .read(cx)
                    .init
                    .document
                    .body
                    .contains("typed before switching")
            })
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        let clean = !cx.read(|cx| fixture.main_memo.read(cx).is_dirty());
        close(fixture, cx);
        assert!(
            unsaved,
            "the other note showed while the left memo was still saving"
        );
        assert!(clean && stored.contains("typed before switching"));
    }

    #[gpui::test]
    fn a_left_memo_whose_save_fails_keeps_its_draft_and_reopens_with_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " kept after a failed save",
            cx
        ));
        move_to(&fixture, Route::Session(other.clone()), cx);
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx))
        });
        let moved = shown(&fixture, cx) == (Route::Session(other.clone()), Some(other));
        let kept = left(&fixture, &fixture.session_id, cx)
            && cx.read(|cx| fixture.main_memo.read(cx).is_dirty());
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx).0 == Route::Session(fixture.session_id.clone())
        });
        let (reused, body) = cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            (
                app.editor.as_ref() == Some(&fixture.main_memo),
                fixture
                    .main_memo
                    .read(cx)
                    .document_body()
                    .unwrap_or_default(),
            )
        });
        let stale = stored_memo(&fixture.runtime, &fixture.session_id);
        refuse_memo_saves(&fixture.runtime, false);
        cx.update(|cx| fixture.main_memo.update(cx, |memo, cx| memo.retry_save(cx)));
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        close(fixture, cx);
        assert!(moved, "a failed background save does not undo the move");
        assert!(kept, "the failed save keeps the left draft");
        assert!(reused, "reopening mounts the editor holding the draft");
        assert!(body.contains("kept after a failed save"));
        assert!(!stale.contains("kept after a failed save"));
        assert!(stored.contains("kept after a failed save"));
    }

    #[gpui::test]
    fn a_stale_save_completion_does_not_drop_a_newer_memo_edit(cx: &mut gpui::TestAppContext) {
        use crate::{contracts::EditorEvent, workspace::navigation::Route};

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " first",
            cx
        ));
        let stale = cx.read(|cx| fixture.main_memo.read(cx).init.document.clone());
        let complete_stale = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture
                    .main_memo
                    .update(cx, |_, cx| cx.emit(EditorEvent::Saved(stale.clone())))
            })
        };
        move_to(&fixture, Route::Session(other.clone()), cx);
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx))
        });
        complete_stale(cx);
        cx.run_until_parked();
        let kept_while_left = left(&fixture, &fixture.session_id, cx);
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx)
                == (
                    Route::Session(fixture.session_id.clone()),
                    Some(fixture.session_id.clone()),
                )
        });
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " newer",
            cx
        ));
        complete_stale(cx);
        cx.run_until_parked();
        let (dirty, body) = cx.read(|cx| {
            let memo = fixture.main_memo.read(cx);
            (memo.is_dirty(), memo.document_body().unwrap_or_default())
        });
        let blocked = cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace
                    .update(cx, |workspace, cx| !workspace.can_flush_to_close(None, cx))
            })
        });
        refuse_memo_saves(&fixture.runtime, false);
        cx.update(|cx| fixture.main_memo.update(cx, |memo, cx| memo.retry_save(cx)));
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        close(fixture, cx);
        assert!(kept_while_left, "a stale completion keeps the left draft");
        assert!(dirty && body.contains("first") && body.contains("newer"));
        assert!(blocked, "a stale completion keeps the note marked unsaved");
        assert!(stored.contains("first") && stored.contains("newer"));
    }

    #[gpui::test]
    fn deleting_a_left_note_whose_memo_is_unsaved_is_refused(cx: &mut gpui::TestAppContext) {
        use crate::workspace::{OpenNote, navigation::Route};

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " kept when deleting",
            cx
        ));
        move_to(&fixture, Route::Session(other), cx);
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx))
        });
        let ids: std::sync::Arc<[SessionId]> = [fixture.session_id.clone()].into();
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(&OpenNote::Delete(ids), cx)
                })
            })
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                crate::application::toasts::is_showing(
                    "Could not save this note's latest edits, so it was not deleted.",
                    cx,
                )
            })
        });
        let kept = left(&fixture, &fixture.session_id, cx)
            && cx.read(|cx| {
                fixture
                    .main_memo
                    .read(cx)
                    .document_body()
                    .is_some_and(|body| body.contains("kept when deleting"))
            });
        close(fixture, cx);
        assert!(kept, "the refused delete keeps the left draft");
    }

    #[gpui::test]
    fn a_late_save_of_a_left_memo_does_not_cancel_a_newer_move(cx: &mut gpui::TestAppContext) {
        use crate::{contracts::EditorEvent, workspace::navigation::Route};

        let fixture = open_app_with_detached_note(cx);
        let second = new_note(&fixture, "Second note");
        let third = new_note(&fixture, "Third note");
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " left behind",
            cx
        ));
        move_to(&fixture, Route::Session(second), cx);
        wait_until(cx, |cx| {
            cx.read(|cx| crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx))
        });
        move_to(&fixture, Route::Session(third.clone()), cx);
        let stale = cx.read(|cx| fixture.main_memo.read(cx).init.document.clone());
        cx.update(|cx| {
            fixture
                .main_memo
                .update(cx, |_, cx| cx.emit(EditorEvent::Saved(stale)))
        });
        wait_until(cx, |cx| shown(&fixture, cx).1 == Some(third.clone()));
        let route = shown(&fixture, cx).0;
        let kept = left(&fixture, &fixture.session_id, cx);
        close(fixture, cx);
        assert_eq!(
            route,
            Route::Session(third),
            "the newer move is not cancelled"
        );
        assert!(kept);
    }

    fn fail_while_offscreen(
        destination: crate::workspace::navigation::Route,
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{contracts::EditorEvent, workspace::navigation::Route};

        const UNSAVED: &str = "Save or restore unsaved edits before closing or changing tabs.";
        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        let failures = std::rc::Rc::new(std::cell::Cell::new(0));
        let _failures = cx.update(|cx| {
            let failures = failures.clone();
            cx.subscribe(&fixture.main_memo, move |_, event: &EditorEvent, _| {
                if matches!(event, EditorEvent::SaveFailed { .. }) {
                    failures.set(failures.get() + 1);
                }
            })
        });
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " typed before an offscreen failure",
            cx
        ));
        move_to(&fixture, destination.clone(), cx);
        let moved = shown(&fixture, cx).0 == destination;
        wait_until(cx, |_| failures.get() == 1);
        cx.run_until_parked();
        let (notified, refused, still_mounted) = cx.read(|cx| {
            (
                crate::application::toasts::is_showing(LEFT_NOTE_UNSAVED, cx),
                crate::application::toasts::is_showing(UNSAVED, cx),
                fixture.app_entity.read(cx).editor.as_ref() == Some(&fixture.main_memo),
            )
        });
        move_to(&fixture, Route::Session(other.clone()), cx);
        let stale = cx.read(|cx| fixture.main_memo.read(cx).init.session_id.clone());
        cx.update(|cx| {
            fixture.main_memo.update(cx, |_, cx| {
                cx.emit(EditorEvent::SaveFailed {
                    session_id: stale,
                    error: ServiceError::Failed("disk is full".into()),
                })
            })
        });
        wait_until(cx, |cx| shown(&fixture, cx).1 == Some(other.clone()));
        let newer_move = shown(&fixture, cx).0 == Route::Session(other);
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx)
                == (
                    Route::Session(fixture.session_id.clone()),
                    Some(fixture.session_id.clone()),
                )
        });
        let (reused, dirty, body) = cx.read(|cx| {
            let memo = fixture.main_memo.read(cx);
            (
                fixture.app_entity.read(cx).editor.as_ref() == Some(&fixture.main_memo),
                memo.is_dirty(),
                memo.document_body().unwrap_or_default(),
            )
        });
        refuse_memo_saves(&fixture.runtime, false);
        cx.update(|cx| fixture.main_memo.update(cx, |memo, cx| memo.retry_save(cx)));
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        close(fixture, cx);
        assert!(
            moved && still_mounted,
            "the move goes through with the memo still mounted"
        );
        assert!(notified, "a failure while the note is offscreen is shown");
        assert!(!refused, "the failure is shown once, not as a refusal too");
        assert!(newer_move, "the failure does not cancel a newer move");
        assert!(reused && dirty && body.contains("typed before an offscreen failure"));
        assert!(stored.contains("typed before an offscreen failure"));
    }

    #[gpui::test]
    fn returning_to_a_note_whose_updates_stopped_shows_its_latest_text(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        flush_editor(&fixture.main_memo, cx);
        for statement in [
            "ALTER TABLE session_documents RENAME TO interrupted",
            "CREATE TABLE session_documents (unreadable)",
            "INSERT INTO session_documents VALUES (1)",
        ] {
            run_sql(&fixture.runtime, statement.into());
        }
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.read(|cx| fixture.main_memo.read(cx).is_watch_stopped_message())
        });
        let body = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Written meanwhile"}]}
        ]});
        for statement in [
            "DROP TABLE session_documents".into(),
            "ALTER TABLE interrupted RENAME TO session_documents".into(),
            format!(
                "UPDATE session_documents SET body = '{body}', updated_at = '2099-01-01T00:00:00.000Z' WHERE kind = 'note'"
            ),
        ] {
            run_sql(&fixture.runtime, statement);
        }

        move_to(&fixture, Route::Home, cx);
        wait_until(cx, |cx| shown(&fixture, cx).0 == Route::Home);
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.read(|cx| {
                let memo = fixture.main_memo.read(cx);
                !memo.is_watch_stopped_message()
                    && memo.init.document.body.contains("Written meanwhile")
            })
        });
        let reused =
            cx.read(|cx| fixture.app_entity.read(cx).editor.as_ref() == Some(&fixture.main_memo));
        close(fixture, cx);
        assert!(reused);
    }

    #[gpui::test]
    fn a_note_that_never_loaded_holds_everything_but_closing_its_window_and_quitting(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let unreadable = new_note(&fixture, "Unreadable");
        run_sql(
            &fixture.runtime,
            format!(
                "UPDATE session_documents SET body_format = 'unreadable' WHERE session_id = '{}'",
                unreadable.0
            ),
        );
        let summary = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Summary"}]}
        ]});
        run_sql(
            &fixture.runtime,
            format!(
                "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                 VALUES ('unreadable-summary', '{}', 'summary', '', 'prosemirror_json', '{summary}', 0)",
                unreadable.0
            ),
        );
        let body = stored_memo(&fixture.runtime, &unreadable);
        let open = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |_, cx| {
                        cx.emit(crate::workspace::WorkspaceAction::OpenNoteWindow(
                            unreadable.clone(),
                        ))
                    })
                })
            });
            let mut opened = None;
            wait_until(cx, |cx| {
                let window = cx.read(|cx| {
                    fixture
                        .app_entity
                        .read(cx)
                        .note_windows
                        .get(&unreadable)
                        .copied()
                });
                let Some(window) = window else {
                    return false;
                };
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap();
                opened = cx.read(|cx| {
                    let view = window.read(cx).ok()?;
                    let summary = view.note().read(cx).summary_editors().first()?.clone();
                    (view.editor()?.read(cx).never_loaded() && summary.read(cx).is_loaded())
                        .then_some((window, summary))
                });
                opened.is_some()
            });
            opened.unwrap()
        };
        let close_window = |window: gpui::WindowHandle<crate::note_window::NoteWindow>,
                            cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |view, window, cx| view.close_for_test(window, cx))
                .unwrap()
        };
        let refuse_text = "CREATE TRIGGER refuse_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'no such column'); END";
        let (window, summary) = open(cx);

        let actions: [fn(&mut ApplicationView, &mut Context<ApplicationView>) -> _; 2] = [
            ApplicationView::flush_drafts,
            ApplicationView::pause_writers,
        ];
        for action in actions {
            let result = cx.update(|cx| fixture.app_entity.update(cx, action));
            let (tx, mut rx) = futures::channel::oneshot::channel();
            cx.spawn(async move |_| {
                let _ = tx.send(result.await);
            })
            .detach();
            let mut refused = None;
            wait_until(cx, |_| {
                refused = rx.try_recv().unwrap().map(|result| result.is_err());
                refused.is_some()
            });
            assert_eq!(refused, Some(true));
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.resume_writers(cx))
            });
        }

        run_sql(&fixture.runtime, refuse_text.into());
        assert!(try_edit(window.into(), &summary, "mine ", cx));
        close_window(window, cx);
        let warned = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| window.read(cx).unwrap().close_warning(cx).is_some())
        };
        wait_until(cx, |cx| warned(cx));
        run_sql(&fixture.runtime, "DROP TRIGGER refuse_text".into());
        cx.update(|cx| summary.update(cx, |editor, cx| editor.retry_save(cx)));
        wait_until(cx, |cx| !warned(cx));
        assert!(!cx.read(|cx| summary.read(cx).is_dirty()));
        close_window(window, cx);
        wait_until(cx, |cx| {
            !cx.update(|cx| cx.windows().contains(&window.into()))
        });

        open(cx);
        run_sql(&fixture.runtime, refuse_text.into());
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " kept",
            cx
        ));
        assert!(!quit_outcome(&fixture, cx));
        assert!(cx.read(|cx| fixture.main_memo.read(cx).is_dirty()));
        run_sql(&fixture.runtime, "DROP TRIGGER refuse_text".into());
        cx.update(|cx| {
            fixture
                .main_memo
                .update(cx, |editor, cx| editor.retry_save(cx))
        });
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        assert_eq!(stored_memo(&fixture.runtime, &unreadable), body);
        assert!(stored_memo(&fixture.runtime, &fixture.session_id).contains("kept"));
        assert!(quit_outcome(&fixture, cx));
        close(fixture, cx);
    }

    #[gpui::test]
    fn a_save_failing_after_leaving_for_home_is_shown(cx: &mut gpui::TestAppContext) {
        fail_while_offscreen(crate::workspace::navigation::Route::Home, cx);
    }

    #[gpui::test]
    fn a_save_failing_after_leaving_for_the_calendar_is_shown(cx: &mut gpui::TestAppContext) {
        fail_while_offscreen(crate::workspace::navigation::Route::Calendar, cx);
    }

    fn input(
        fixture: &DetachedNoteFixture,
        cx: &mut gpui::TestAppContext,
        update: impl FnOnce(
            &mut crate::editor::EditorPane,
            &mut gpui::Window,
            &mut gpui::Context<crate::editor::EditorPane>,
        ) -> bool,
    ) -> bool {
        cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, cx| {
                fixture
                    .main_memo
                    .update(cx, |editor, cx| update(editor, window, cx))
            })
            .unwrap()
        })
    }

    fn compose(fixture: &DetachedNoteFixture, text: &str, cx: &mut gpui::TestAppContext) {
        input(fixture, cx, |editor, window, cx| {
            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                editor, None, text, None, window, cx,
            );
            true
        });
    }

    fn composing(fixture: &DetachedNoteFixture, cx: &mut gpui::TestAppContext) -> bool {
        input(fixture, cx, |editor, window, cx| {
            gpui::EntityInputHandler::marked_text_range(editor, window, cx).is_some()
        })
    }

    fn commit(fixture: &DetachedNoteFixture, cx: &mut gpui::TestAppContext) {
        input(fixture, cx, |editor, window, cx| {
            gpui::EntityInputHandler::unmark_text(editor, window, cx);
            true
        });
    }

    fn quit_outcome(fixture: &DetachedNoteFixture, cx: &mut gpui::TestAppContext) -> bool {
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        cx.read(|cx| fixture.app_entity.read(cx).drained)
    }

    #[gpui::test]
    fn a_failed_pin_save_after_a_delete_stops_the_first_quit_only_if_pins_changed(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::{navigation::Route, pins};

        for pinned in [false, true] {
            let fixture = open_app_with_detached_note(cx);
            wait_until(cx, |cx| {
                cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
            });
            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            let deleted = Route::Session(fixture.session_id.clone());
            let pins = if pinned {
                vec![deleted, Route::Calendar]
            } else {
                vec![Route::Calendar]
            };
            workspace.update(cx, |workspace, cx| workspace.restore_pinned(&pins, cx));
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.save_pins(pins.into(), cx))
            });
            wait_until(cx, |cx| {
                cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
            });
            run_sql(
                &fixture.runtime,
                "CREATE TRIGGER refuse_pins BEFORE UPDATE ON app_settings
                 WHEN NEW.id = 'gpui_pinned_tabs'
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
                    .into(),
            );
            workspace.update(cx, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([fixture.session_id.clone()])),
                    cx,
                )
            });
            wait_until(cx, |cx| {
                let deleted = !run_sql(
                    &fixture.runtime,
                    "SELECT id FROM sessions WHERE deleted_at IS NOT NULL".into(),
                )
                .is_empty();
                deleted && !cx.read(|cx| fixture.app_entity.read(cx).pins_saving)
            });
            run_sql(&fixture.runtime, "DROP TRIGGER refuse_pins".into());
            assert_eq!(quit_outcome(&fixture, cx), !pinned, "pinned {pinned}");
            if pinned {
                wait_until(cx, |cx| {
                    cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
                });
                let stored = run_sql(
                    &fixture.runtime,
                    "SELECT value_json FROM app_settings WHERE id = 'gpui_pinned_tabs'".into(),
                );
                assert_eq!(
                    stored[0]["value_json"],
                    pins::encode(&[Route::Calendar]).unwrap()
                );
                assert!(quit_outcome(&fixture, cx));
            }
            close(fixture, cx);
        }
    }

    #[gpui::test]
    fn quit_waits_for_a_delete_even_when_the_queue_refuses_the_pin_save(
        cx: &mut gpui::TestAppContext,
    ) {
        for full in [false, true] {
            let fixture = open_app_with_detached_note(cx);
            wait_until(cx, |cx| {
                cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
            });
            let (started, running) = futures::channel::oneshot::channel::<()>();
            let (release, held) = futures::channel::oneshot::channel::<()>();
            let hold = fixture
                .runtime
                .submit(move |_| async move {
                    let _ = started.send(());
                    let _ = held.await;
                    Ok(())
                })
                .unwrap();
            futures::executor::block_on(running).unwrap();
            let queued = if full {
                desktop_runtime::QUEUE_CAPACITY - 1
            } else {
                0
            };
            let queued = (0..queued)
                .map(|_| fixture.runtime.submit(|_| async { Ok(()) }).unwrap())
                .collect::<Vec<_>>();
            cx.update(|cx| {
                fixture.app_entity.update(cx, |app, cx| {
                    app.workspace.update(cx, |workspace, cx| {
                        workspace.handle_note(
                            &crate::workspace::OpenNote::Delete(Arc::from([fixture
                                .session_id
                                .clone()])),
                            cx,
                        )
                    })
                })
            });
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                assert_eq!((app.pins_saving, app.pins_pending.is_some()), (!full, full));
            });
            assert!(!quit_outcome(&fixture, cx), "queue full {full}");
            release.send(()).unwrap();
            futures::executor::block_on(hold.receive()).unwrap();
            for queued in queued {
                futures::executor::block_on(queued.receive()).unwrap();
            }
            wait_until(cx, |cx| {
                cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
            });
            let deleted = run_sql(
                &fixture.runtime,
                "SELECT id FROM sessions WHERE deleted_at IS NOT NULL".into(),
            );
            assert_eq!(deleted.len(), 1, "queue full {full}");
            let quit = quit_outcome(&fixture, cx);
            wait_until(cx, |cx| {
                cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
            });
            assert!(quit || quit_outcome(&fixture, cx), "queue full {full}");
            close(fixture, cx);
        }
    }

    #[gpui::test]
    fn pins_changed_during_an_unchanged_save_are_stored_when_it_fails(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::{navigation::Route, pins};

        let fixture = open_app_with_detached_note(cx);
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
        });
        let save = |pins: &[Route], cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.save_pins(pins.into(), cx))
            });
        };
        let saved = |cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
            });
        };
        save(&[Route::Calendar, Route::Contacts], cx);
        saved(cx);
        run_sql(
            &fixture.runtime,
            "CREATE TRIGGER refuse_unchanged_pins BEFORE UPDATE ON app_settings
             WHEN NEW.id = 'gpui_pinned_tabs' AND NEW.value_json = OLD.value_json
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
                .into(),
        );
        let release = hold_queue(&fixture.runtime);
        save(&[Route::Calendar, Route::Contacts], cx);
        save(&[Route::Contacts], cx);
        release();
        saved(cx);
        let stored = run_sql(
            &fixture.runtime,
            "SELECT value_json FROM app_settings WHERE id = 'gpui_pinned_tabs'".into(),
        );
        assert_eq!(
            stored[0]["value_json"],
            pins::encode(&[Route::Contacts]).unwrap()
        );
        assert!(quit_outcome(&fixture, cx));
        close(fixture, cx);
    }

    #[gpui::test]
    fn a_failed_pin_save_never_replaces_a_newer_saved_one(cx: &mut gpui::TestAppContext) {
        use crate::workspace::{navigation::Route, pins};

        let fixture = open_app_with_detached_note(cx);
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
        });
        let save = |pins: &[Route], cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.save_pins(pins.into(), cx))
            });
            wait_until(cx, |cx| {
                cx.read(|cx| !fixture.app_entity.read(cx).pins_saving)
            });
        };
        save(&[Route::Calendar, Route::Contacts], cx);
        run_sql(
            &fixture.runtime,
            "CREATE TRIGGER refuse_pins BEFORE UPDATE ON app_settings
             WHEN NEW.id = 'gpui_pinned_tabs'
             BEGIN SELECT RAISE(ABORT, 'disk is full'); END"
                .into(),
        );
        save(&[Route::Contacts], cx);
        run_sql(&fixture.runtime, "DROP TRIGGER refuse_pins".into());
        save(&[], cx);
        let stored = run_sql(
            &fixture.runtime,
            "SELECT value_json FROM app_settings WHERE id = 'gpui_pinned_tabs'".into(),
        );
        assert_eq!(stored[0]["value_json"], pins::encode(&[]).unwrap());
        close(fixture, cx);
    }

    const QUIT_PAUSED_BY_PREEDIT: &str =
        "Quit paused: Finish composition and loading before flushing the editor";

    fn leave_during_preedit(
        destination: impl Fn(&SessionId) -> crate::workspace::navigation::Route,
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        for jamo in ["ㅎ", "하", "한"] {
            compose(&fixture, jamo, cx);
        }
        let destination = destination(&other);
        let mounted = match &destination {
            Route::Session(id) => id.clone(),
            _ => fixture.session_id.clone(),
        };
        move_to(&fixture, destination.clone(), cx);
        wait_until(cx, |cx| shown(&fixture, cx).1 == Some(mounted.clone()));
        let moved = shown(&fixture, cx).0 == destination;
        let quit_while_composing = quit_outcome(&fixture, cx);
        let quit_notice =
            cx.read(|cx| crate::application::toasts::is_showing(QUIT_PAUSED_BY_PREEDIT, cx));
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx)
                == (
                    Route::Session(fixture.session_id.clone()),
                    Some(fixture.session_id.clone()),
                )
        });
        let kept = composing(&fixture, cx)
            && cx.read(|cx| {
                fixture
                    .main_memo
                    .read(cx)
                    .document_body()
                    .is_some_and(|body| body.contains('한'))
            });
        let unsaved = !stored_memo(&fixture.runtime, &fixture.session_id).contains('한');
        commit(&fixture, cx);
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        let quit_after_commit = quit_outcome(&fixture, cx);
        close(fixture, cx);
        assert!(moved, "the move is not held by the preedit");
        assert!(!quit_while_composing && quit_notice, "quit refuses visibly");
        assert!(
            kept && unsaved,
            "returning shows the preedit, not committed or dropped"
        );
        assert!(stored.contains('한') && quit_after_commit);
    }

    #[gpui::test]
    fn leaving_for_home_during_a_korean_preedit_keeps_it(cx: &mut gpui::TestAppContext) {
        leave_during_preedit(|_| crate::workspace::navigation::Route::Home, cx);
    }

    #[gpui::test]
    fn opening_another_note_during_a_korean_preedit_keeps_it(cx: &mut gpui::TestAppContext) {
        leave_during_preedit(
            |other| crate::workspace::navigation::Route::Session(other.clone()),
            cx,
        );
    }

    fn quit_refused_while_another_note_opens(
        edit: impl FnOnce(&DetachedNoteFixture, &mut gpui::TestAppContext),
        cx: &mut gpui::TestAppContext,
    ) -> (bool, String) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        edit(&fixture, cx);
        move_to(&fixture, Route::Session(other.clone()), cx);
        let release = hold_queue(&fixture.runtime);
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        wait_until(cx, |cx| left(&fixture, &fixture.session_id, cx));
        release();
        wait_until(cx, |cx| !cx.read(|cx| fixture.app_entity.read(cx).closing));
        refuse_memo_saves(&fixture.runtime, false);
        move_to(&fixture, Route::Session(fixture.session_id.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx).1 == Some(fixture.session_id.clone())
        });
        commit(&fixture, cx);
        try_edit(fixture.main_window, &fixture.main_memo, " after quit", cx);
        cx.update(|cx| fixture.main_memo.update(cx, |memo, cx| memo.retry_save(cx)));
        wait_until(cx, |cx| {
            !cx.read(|cx| fixture.main_memo.read(cx).is_dirty())
        });
        let stored = stored_memo(&fixture.runtime, &fixture.session_id);
        let drained = quit_outcome(&fixture, cx);
        close(fixture, cx);
        (drained, stored)
    }

    #[gpui::test]
    fn a_quit_refused_while_another_note_opens_leaves_the_left_memo_editable(
        cx: &mut gpui::TestAppContext,
    ) {
        let (drained, stored) = quit_refused_while_another_note_opens(
            |fixture, cx| {
                refuse_memo_saves(&fixture.runtime, true);
                assert!(try_edit(
                    fixture.main_window,
                    &fixture.main_memo,
                    " first",
                    cx
                ));
            },
            cx,
        );
        assert!(drained && stored.contains("first") && stored.contains("after quit"));
    }

    #[gpui::test]
    fn a_quit_refused_by_a_preedit_while_another_note_opens_leaves_it_savable(
        cx: &mut gpui::TestAppContext,
    ) {
        let (drained, stored) = quit_refused_while_another_note_opens(
            |fixture, cx| {
                for jamo in ["ㅎ", "하", "한"] {
                    compose(fixture, jamo, cx);
                }
            },
            cx,
        );
        assert!(drained && stored.contains('한') && stored.contains("after quit"));
    }

    #[gpui::test]
    fn rapid_moves_keep_every_left_draft_until_quit_saves_them(cx: &mut gpui::TestAppContext) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let second = new_note(&fixture, "Second note");
        let third = new_note(&fixture, "Third note");
        refuse_memo_saves(&fixture.runtime, true);
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " first-draft",
            cx
        ));
        move_to(&fixture, Route::Session(second.clone()), cx);
        let second_memo = {
            wait_until(cx, |cx| {
                cx.read(|cx| {
                    fixture
                        .app_entity
                        .read(cx)
                        .editor
                        .as_ref()
                        .is_some_and(|editor| {
                            editor.read(cx).init.session_id == second && editor.read(cx).is_loaded()
                        })
                })
            });
            cx.read(|cx| fixture.app_entity.read(cx).editor.clone().unwrap())
        };
        assert!(try_edit(
            fixture.main_window,
            &second_memo,
            " second-draft",
            cx
        ));
        move_to(&fixture, Route::Session(third.clone()), cx);
        wait_until(cx, |cx| {
            shown(&fixture, cx) == (Route::Session(third.clone()), Some(third.clone()))
        });
        let kept = left(&fixture, &fixture.session_id, cx)
            && left(&fixture, &second, cx)
            && cx.read(|cx| {
                fixture.main_memo.read(cx).is_dirty() && second_memo.read(cx).is_dirty()
            });
        refuse_memo_saves(&fixture.runtime, false);
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        let drained = cx.read(|cx| fixture.app_entity.read(cx).drained);
        let saved = cx
            .read(|cx| !fixture.main_memo.read(cx).is_dirty() && !second_memo.read(cx).is_dirty());
        let session = fixture.session_id.clone();
        let profile = close(fixture, cx);
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let (first, second) = (
            stored_memo(&runtime, &session),
            stored_memo(&runtime, &second),
        );
        let _ = futures::executor::block_on(runtime.shutdown());
        assert!(kept, "every left draft is kept while its save fails");
        assert!(
            drained && saved,
            "quit saves every left draft before draining"
        );
        assert!(first.contains("first-draft") && second.contains("second-draft"));
    }

    #[gpui::test]
    fn quit_waits_for_a_left_memo_that_is_still_saving(cx: &mut gpui::TestAppContext) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        let other = new_note(&fixture, "Other note");
        assert!(try_edit(
            fixture.main_window,
            &fixture.main_memo,
            " saved at quit",
            cx
        ));
        move_to(&fixture, Route::Session(other.clone()), cx);
        let release = hold_queue(&fixture.runtime);
        wait_until(cx, |cx| shown(&fixture, cx).1 == Some(other.clone()));
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        cx.run_until_parked();
        let waiting = cx.read(|cx| {
            let app = fixture.app_entity.read(cx);
            app.closing
                && !app.drained
                && app
                    .workspace
                    .read(cx)
                    .saving
                    .contains_key(&fixture.session_id)
        });
        release();
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        let drained = cx.read(|cx| fixture.app_entity.read(cx).drained);
        let saved = !cx.read(|cx| fixture.main_memo.read(cx).is_dirty());
        let session = fixture.session_id.clone();
        let profile = close(fixture, cx);
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let stored = stored_memo(&runtime, &session);
        let _ = futures::executor::block_on(runtime.shutdown());
        assert!(waiting, "quit waits on the left memo save");
        assert!(drained && saved && stored.contains("saved at quit"));
    }

    #[gpui::test]
    fn a_quit_refused_by_an_unsaved_stored_draft_hides_the_storage_error(
        cx: &mut gpui::TestAppContext,
    ) {
        const NOT_SAVED: &str =
            "Quit paused: What you typed isn't saved yet. Copy it before you close Anarlog.";
        const CHANGED: &str =
            "Quit paused: The record changed or was removed. Reload before saving.";

        for draft in ["memo", "summary", "window memo", "window summary"] {
            let fixture = open_app_with_detached_note(cx);
            let (window, editor) = match draft {
                "memo" => (fixture.main_window, fixture.main_memo.clone()),
                "summary" => (fixture.main_window, fixture.main_summary.clone()),
                "window memo" => (fixture.detached_window, fixture.detached_memo.clone()),
                _ => (fixture.detached_window, fixture.detached_summary.clone()),
            };
            run_sql(
                &fixture.runtime,
                "CREATE TRIGGER refuse_text BEFORE UPDATE ON session_documents
                 BEGIN SELECT RAISE(ABORT, 'no such column'); END"
                    .into(),
            );
            assert!(try_edit(window, &editor, "kept draft", cx));
            assert!(!quit_outcome(&fixture, cx), "{draft}");
            let showing = |text: &str, cx: &mut gpui::TestAppContext| {
                cx.read(|cx| crate::application::toasts::is_showing(text, cx))
            };
            assert!(showing(NOT_SAVED, cx), "{draft}");
            assert!(cx.read(|cx| editor.read(cx).is_dirty()), "{draft}");
            if window == fixture.detached_window {
                let view = window.downcast::<crate::note_window::NoteWindow>().unwrap();
                let busy = cx.read(|cx| view.read(cx).unwrap().flush_error(ServiceError::Busy, cx));
                assert!(matches!(busy, ServiceError::Busy), "{draft}");
            }
            run_sql(&fixture.runtime, "DROP TRIGGER refuse_text".into());
            let id = cx.read(|cx| editor.read(cx).init.document.id.clone());
            if draft == "memo" {
                run_sql(
                    &fixture.runtime,
                    format!(
                        "UPDATE session_documents SET body = '{{\"type\":\"doc\",\"content\":[{{\"type\":\"paragraph\"}}]}}',
                           updated_at = '2099-01-01T00:00:00.000Z' WHERE id = '{}'",
                        id.0
                    ),
                );
                assert!(!quit_outcome(&fixture, cx));
                assert!(showing(CHANGED, cx));
                wait_until(cx, |cx| cx.read(|cx| editor.read(cx).save_conflict()));
                cx.update(|cx| editor.update(cx, |editor, cx| editor.keep_draft(cx)));
                wait_until(cx, |cx| !cx.read(|cx| editor.read(cx).is_dirty()));
            }
            assert!(quit_outcome(&fixture, cx), "{draft}");
            let profile = close(fixture, cx);
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: profile.path().join("library.sqlite"),
                })
                .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let stored = run_sql(
                &runtime,
                format!("SELECT body FROM session_documents WHERE id = '{}'", id.0),
            );
            let _ = futures::executor::block_on(runtime.shutdown());
            assert!(
                stored[0]["body"].as_str().unwrap().contains("kept draft"),
                "{draft}: {stored:?}"
            );
        }
    }

    fn quit_as_a_summary_heading_is_saved(
        detached: bool,
        saved_first: bool,
        cx: &mut gpui::TestAppContext,
    ) -> (
        DetachedNoteFixture,
        gpui::Entity<crate::workspace::NoteView>,
        impl FnOnce() + use<>,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let (window, editor, note) = if detached {
            (
                fixture.detached_window,
                fixture.detached_summary.clone(),
                detached_note(&fixture, cx),
            )
        } else {
            (
                fixture.main_window,
                fixture.main_summary.clone(),
                cx.read(|cx| {
                    fixture
                        .app_entity
                        .read(cx)
                        .workspace
                        .read(cx)
                        .note()
                        .clone()
                }),
            )
        };
        let quit = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                fixture
                    .app_entity
                    .update(cx, |app, cx| app.request_quit(cx))
            })
        };
        let flush = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| editor.update(cx, |editor, _| editor.flush()))
        };
        let release = hold_queue(&fixture.runtime);
        assert!(try_edit(window, &editor, "Renamed ", cx));
        if !saved_first {
            quit(cx);
        }
        let saved = flush(cx);
        release();
        futures::executor::block_on(saved).unwrap().unwrap();
        let release = hold_queue(&fixture.runtime);
        if saved_first {
            quit(cx);
        }
        (fixture, note, release)
    }

    #[gpui::test]
    fn quit_waits_for_the_title_from_a_summary_heading_to_be_stored(cx: &mut gpui::TestAppContext) {
        for (detached, saved_first) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let (fixture, note, release) =
                quit_as_a_summary_heading_is_saved(detached, saved_first, cx);
            wait_until(cx, |cx| {
                cx.read(|cx| {
                    note.read(cx).has_unsaved_title(cx) || !fixture.app_entity.read(cx).closing
                })
            });
            cx.run_until_parked();
            let waiting = cx
                .read(|cx| note.read(cx).is_renaming() && fixture.app_entity.read(cx).closing)
                && fixture.runtime.submit(|_| async { Ok(()) }).is_ok();
            release();
            let drained = quit_outcome(&fixture, cx);
            let session = fixture.session_id.clone();
            drop(note);
            let profile = close(fixture, cx);
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: profile.path().join("library.sqlite"),
                })
                .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let title = stored_title(&runtime, &session);
            let _ = futures::executor::block_on(runtime.shutdown());
            assert!(waiting, "detached: {detached}, saved first: {saved_first}");
            assert_eq!(
                (drained, title.as_str()),
                (true, "Renamed Quit drain note"),
                "detached: {detached}, saved first: {saved_first}"
            );
        }
    }

    #[gpui::test]
    fn a_heading_title_that_cannot_be_stored_pauses_quit_until_it_can(
        cx: &mut gpui::TestAppContext,
    ) {
        for detached in [false, true] {
            let (fixture, note, release) = quit_as_a_summary_heading_is_saved(detached, false, cx);
            release();
            run_sql(
                &fixture.runtime,
                "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions
                 BEGIN SELECT RAISE(ABORT, 'no such column'); END"
                    .into(),
            );
            let refused = !quit_outcome(&fixture, cx);
            let notice = format!("Quit paused: {}", crate::application::TITLE_UNSAVED_AT_QUIT);
            let noticed = cx.read(|cx| crate::application::toasts::is_showing(&notice, cx));
            let kept = cx.read(|cx| note.read(cx).has_unsaved_title(cx));
            run_sql(&fixture.runtime, "DROP TRIGGER refuse_title".into());
            let before = stored_title(&fixture.runtime, &fixture.session_id);
            let drained = quit_outcome(&fixture, cx);
            let session = fixture.session_id.clone();
            drop(note);
            let profile = close(fixture, cx);
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: profile.path().join("library.sqlite"),
                })
                .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let after = stored_title(&runtime, &session);
            let _ = futures::executor::block_on(runtime.shutdown());
            assert!(
                refused && noticed && kept,
                "detached: {detached} {refused} {noticed} {kept}"
            );
            assert_eq!(before, "Quit drain note", "detached: {detached}");
            assert_eq!(
                (drained, after.as_str()),
                (true, "Renamed Quit drain note"),
                "detached: {detached}"
            );
        }
    }

    #[gpui::test]
    fn closing_a_note_window_right_after_a_heading_edit_stores_the_title(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let view = fixture
            .detached_window
            .downcast::<crate::note_window::NoteWindow>()
            .unwrap();
        let note = detached_note(&fixture, cx);
        let is_open = |cx: &mut gpui::TestAppContext| view.update(cx, |_, _, _| ()).is_ok();
        let close_window = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, window, cx| view.close_for_test(window, cx))
                .unwrap();
        };
        run_sql(
            &fixture.runtime,
            "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions
             BEGIN SELECT RAISE(ABORT, 'no such column'); END"
                .into(),
        );
        assert!(try_edit(
            fixture.detached_window,
            &fixture.detached_summary,
            "Renamed ",
            cx
        ));
        close_window(cx);
        wait_until(cx, |cx| {
            !is_open(cx)
                || cx.read(|cx| {
                    let note = note.read(cx);
                    note.has_unsaved_title(cx) && !note.is_renaming()
                })
        });
        let kept = is_open(cx)
            && try_edit(
                fixture.detached_window,
                &fixture.detached_summary,
                "again ",
                cx,
            );
        run_sql(&fixture.runtime, "DROP TRIGGER refuse_title".into());
        if kept {
            close_window(cx);
            wait_until(cx, |cx| !is_open(cx));
        }
        let title = stored_title(&fixture.runtime, &fixture.session_id);
        drop(note);
        close(fixture, cx);
        assert_eq!(
            (kept, title.as_str()),
            (true, "Renamed again Quit drain note")
        );
    }

    #[gpui::test]
    fn quitting_while_a_closing_note_window_stores_its_title_still_quits(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let view = fixture
            .detached_window
            .downcast::<crate::note_window::NoteWindow>()
            .unwrap();
        let note = detached_note(&fixture, cx);
        let release = hold_queue(&fixture.runtime);
        assert!(try_edit(
            fixture.detached_window,
            &fixture.detached_summary,
            "Renamed ",
            cx
        ));
        view.update(cx, |view, window, cx| view.close_for_test(window, cx))
            .unwrap();
        let saved = cx.update(|cx| {
            fixture
                .detached_summary
                .update(cx, |editor, _| editor.flush())
        });
        release();
        futures::executor::block_on(saved).unwrap().unwrap();
        let release = hold_queue(&fixture.runtime);
        wait_until(cx, |cx| {
            cx.read(|cx| note.read(cx).is_renaming()) || view.update(cx, |_, _, _| ()).is_err()
        });
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        release();
        wait_until(cx, |cx| {
            cx.read(|cx| {
                let app = fixture.app_entity.read(cx);
                app.drained || !app.closing
            })
        });
        let drained = cx.read(|cx| fixture.app_entity.read(cx).drained);
        let session = fixture.session_id.clone();
        drop(note);
        let profile = close(fixture, cx);
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let title = stored_title(&runtime, &session);
        let _ = futures::executor::block_on(runtime.shutdown());
        assert_eq!((drained, title.as_str()), (true, "Renamed Quit drain note"));
    }

    fn save_heading_unseen(
        fixture: &DetachedNoteFixture,
        text: &str,
        cx: &mut gpui::TestAppContext,
    ) {
        let editor = &fixture.detached_summary;
        assert!(try_edit(fixture.detached_window, editor, text, cx));
        let saved = cx.update(|cx| editor.update(cx, |editor, _| editor.flush()));
        futures::executor::block_on(saved).unwrap().unwrap();
    }

    #[gpui::test]
    async fn closing_a_note_window_waits_for_a_title_that_starts_saving_as_it_locks(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::StreamExt;

        let fixture = open_app_with_detached_note(cx);
        let view = fixture
            .detached_window
            .downcast::<crate::note_window::NoteWindow>()
            .unwrap();
        let note = detached_note(&fixture, cx);
        let close_window = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, window, cx| view.close_for_test(window, cx))
                .unwrap();
        };
        run_sql(
            &fixture.runtime,
            "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions
             BEGIN SELECT RAISE(ABORT, 'no such column'); END"
                .into(),
        );
        let mut events = cx.events::<crate::workspace::NoteEvent, _>(&note);
        save_heading_unseen(&fixture, "Renamed ", cx);
        close_window(cx);
        while !matches!(
            events.next().await.unwrap(),
            crate::workspace::NoteEvent::RenameFailed
        ) {}
        assert_eq!(
            view.update(cx, |view, _, cx| view.close_warning(cx))
                .unwrap()
                .as_deref(),
            Some("Close paused; the title was not saved.")
        );

        run_sql(&fixture.runtime, "DROP TRIGGER refuse_title".into());
        save_heading_unseen(&fixture, "again ", cx);
        let window = view.entity(cx).unwrap();
        let mut open = cx.notifications(&window);
        drop(window);
        close_window(cx);
        while open.next().await.is_some() {}
        assert_eq!(
            stored_title(&fixture.runtime, &fixture.session_id),
            "Renamed again Quit drain note"
        );
        drop(note);
        close(fixture, cx);
    }

    #[gpui::test]
    async fn quitting_while_close_waits_for_a_title_that_started_saving_still_quits(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::StreamExt;

        let fixture = open_app_with_detached_note(cx);
        let view = fixture
            .detached_window
            .downcast::<crate::note_window::NoteWindow>()
            .unwrap();
        save_heading_unseen(&fixture, "Renamed ", cx);
        let release = hold_queue(&fixture.runtime);
        view.update(cx, |view, window, cx| view.close_for_test(window, cx))
            .unwrap();
        let mut changes = cx.notifications(&fixture.app_entity);
        let mut state = fixture.runtime.state();
        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit(cx))
        });
        release();
        let refused = cx.to_async();
        let refused = async {
            while refused.read_entity(&fixture.app_entity, |app, _| app.closing || app.drained) {
                changes.next().await.unwrap();
            }
        };
        let quit =
            state.wait_for(|state| matches!(state, desktop_runtime::RuntimeState::Closed(Ok(()))));
        let quit = matches!(
            futures::future::select(std::pin::pin!(quit), std::pin::pin!(refused)).await,
            futures::future::Either::Left((Ok(_), _))
        );
        assert!(quit);
        close(fixture, cx);
    }

    #[gpui::test]
    fn a_quit_refused_by_an_unsaved_title_hides_the_storage_error(cx: &mut gpui::TestAppContext) {
        for (detached, locale, not_saved, changed) in [
            (
                false,
                "en",
                "Quit paused: What you typed isn't saved yet. Copy it before you close Anarlog.",
                "Quit paused: The record changed or was removed. Reload before saving.",
            ),
            (
                true,
                "ko",
                "종료를 중단했어요: 입력한 내용이 아직 저장되지 않았어요. Anarlog를 닫기 전에 복사해 두세요.",
                "종료를 중단했어요: 항목이 변경되었거나 삭제되었어요. 저장하기 전에 다시 불러오세요.",
            ),
        ] {
            let fixture = open_app_with_detached_note(cx);
            cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new(locale)));
            let note = if detached {
                detached_note(&fixture, cx)
            } else {
                cx.read(|cx| {
                    let app = fixture.app_entity.read(cx);
                    app.workspace.read(cx).note().clone()
                })
            };
            run_sql(
                &fixture.runtime,
                "CREATE TRIGGER refuse_title BEFORE UPDATE OF title ON sessions
                 BEGIN SELECT RAISE(ABORT, 'no such column'); END"
                    .into(),
            );
            cx.update(|cx| {
                note.update(cx, |note, cx| {
                    note.edit_title_draft("Kept draft".into(), cx)
                })
            });
            let showing = |text: &str, cx: &mut gpui::TestAppContext| {
                cx.read(|cx| crate::application::toasts::is_showing(text, cx))
            };
            assert!(!quit_outcome(&fixture, cx), "{locale}");
            assert!(showing(not_saved, cx), "{locale}");
            assert!(cx.read(|cx| note.read(cx).has_unsaved_title(cx)));
            run_sql(&fixture.runtime, "DROP TRIGGER refuse_title".into());
            change_title_elsewhere(&fixture, "Renamed elsewhere");
            assert!(!quit_outcome(&fixture, cx), "{locale}");
            assert!(showing(changed, cx), "{locale}");
            change_title_elsewhere(&fixture, "Quit drain note");
            assert!(quit_outcome(&fixture, cx), "{locale}");
            let session_id = fixture.session_id.clone();
            let profile = close(fixture, cx);
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: profile.path().join("library.sqlite"),
                })
                .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let stored = stored_title(&runtime, &session_id);
            let _ = futures::executor::block_on(runtime.shutdown());
            assert_eq!(stored, "Kept draft", "{locale}");
        }
    }

    #[gpui::test]
    fn the_first_quit_works_after_an_empty_note_was_not_stored(cx: &mut gpui::TestAppContext) {
        use crate::workspace::navigation::Route;

        let fixture = open_app_with_detached_note(cx);
        wait_until(cx, |cx| {
            cx.read(|cx| fixture.app_entity.read(cx).pins_revision.is_some())
        });
        move_to(&fixture, Route::Home, cx);
        wait_until(cx, |cx| shown(&fixture, cx).0 == Route::Home);
        for table in ["sessions", "app_settings"] {
            run_sql(
                &fixture.runtime,
                format!(
                    "CREATE TRIGGER refuse_{table} BEFORE INSERT ON {table}
                     BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
                ),
            );
        }
        let release = hold_queue(&fixture.runtime);
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.create_note(false, None, "".into(), cx)
                })
            })
        });
        wait_until(cx, |cx| matches!(shown(&fixture, cx).0, Route::Session(_)));
        release();
        wait_until(cx, |cx| {
            shown(&fixture, cx).0 == Route::Home
                && !cx.read(|cx| fixture.app_entity.read(cx).pins_saving)
        });
        for table in ["sessions", "app_settings"] {
            run_sql(&fixture.runtime, format!("DROP TRIGGER refuse_{table}"));
        }
        assert!(quit_outcome(&fixture, cx));
        close(fixture, cx);
    }

    #[gpui::test]
    fn text_typed_while_a_new_note_cannot_be_stored_saves_once_it_is(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::navigation::Route;

        for leaves in [false, true] {
            let fixture = open_app_with_detached_note(cx);
            run_sql(
                &fixture.runtime,
                "CREATE TRIGGER refuse_note BEFORE INSERT ON sessions
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END"
                    .into(),
            );
            let release = hold_queue(&fixture.runtime);
            cx.update(|cx| {
                cx.update_window(fixture.main_window, |_, _, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.workspace.update(cx, |workspace, cx| {
                            workspace.create_note(false, None, "".into(), cx)
                        })
                    })
                })
                .unwrap()
            });
            wait_until(cx, |cx| {
                shown(&fixture, cx)
                    .1
                    .is_some_and(|id| id != fixture.session_id)
            });
            let id = shown(&fixture, cx).1.unwrap();
            let memo = cx.read(|cx| fixture.app_entity.read(cx).editor.clone().unwrap());
            wait_until(cx, |cx| cx.read(|cx| memo.read(cx).is_loaded()));
            assert!(try_edit(fixture.main_window, &memo, "typed first", cx));
            release();
            wait_until(cx, |cx| cx.read(|cx| memo.read(cx).shows_retry_save()));
            assert!(try_edit(fixture.main_window, &memo, " then more", cx));
            if leaves {
                move_to(&fixture, Route::Home, cx);
                wait_until(cx, |cx| shown(&fixture, cx).0 == Route::Home);
            }
            assert!(!quit_outcome(&fixture, cx), "leaves: {leaves}");
            assert!(
                cx.read(|cx| crate::application::toasts::is_showing(
                    "Quit paused: What you typed isn't saved yet. Copy it before you close Anarlog.",
                    cx
                )),
                "leaves: {leaves}"
            );
            run_sql(&fixture.runtime, "DROP TRIGGER refuse_note".into());
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(100));
                !cx.read(|cx| memo.read(cx).is_dirty())
            });
            let drained = quit_outcome(&fixture, cx);
            let profile = close(fixture, cx);
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: profile.path().join("library.sqlite"),
                })
                .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let stored = stored_memo(&runtime, &id);
            let _ = futures::executor::block_on(runtime.shutdown());
            assert!(drained, "leaves: {leaves}");
            assert!(
                stored.contains("typed first then more"),
                "leaves: {leaves}, stored: {stored}"
            );
        }
    }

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

        cx.update(|cx| {
            fixture
                .app_entity
                .update(cx, |app, cx| app.request_quit_inner(false, cx));
        });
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

    struct HeldTranscriber {
        url: String,
        requests: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<std::sync::atomic::AtomicUsize>,
        answer: Arc<std::sync::atomic::AtomicBool>,
        answer_one: Arc<std::sync::atomic::AtomicBool>,
        refuse: Arc<std::sync::atomic::AtomicBool>,
        cut: Arc<std::sync::atomic::AtomicBool>,
    }

    fn held_transcriber() -> HeldTranscriber {
        use std::io::{ErrorKind, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = HeldTranscriber {
            url: format!("http://{}", listener.local_addr().unwrap()),
            requests: Arc::default(),
            dropped: Arc::default(),
            answer: Arc::default(),
            answer_one: Arc::default(),
            refuse: Arc::default(),
            cut: Arc::default(),
        };
        let (requests, dropped, answer, answer_one, refuse, cut) = (
            held.requests.clone(),
            held.dropped.clone(),
            held.answer.clone(),
            held.answer_one.clone(),
            held.refuse.clone(),
            held.cut.clone(),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (requests, dropped, answer, answer_one, refuse, cut) = (
                    requests.clone(),
                    dropped.clone(),
                    answer.clone(),
                    answer_one.clone(),
                    refuse.clone(),
                    cut.clone(),
                );
                std::thread::spawn(move || {
                    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
                    loop {
                        let count = stream.read(&mut buffer).unwrap_or(0);
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                        else {
                            continue;
                        };
                        let length = String::from_utf8_lossy(&request[..end])
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")?.trim().parse().ok()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                    requests.fetch_add(1, Ordering::SeqCst);
                    stream
                        .set_read_timeout(Some(Duration::from_millis(10)))
                        .unwrap();
                    while !answer.load(Ordering::SeqCst)
                        && !answer_one.swap(false, Ordering::SeqCst)
                    {
                        match stream.read(&mut buffer) {
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::TimedOut
                                ) => {}
                            _ => {
                                dropped.fetch_add(1, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                    let body = json!({
                        "metadata": {},
                        "results": { "channels": [{ "alternatives": [{
                            "transcript": "transcribed",
                            "confidence": 1.0,
                            "words": [{ "word": "transcribed", "start": 0.0, "end": 0.2, "confidence": 1.0, "speaker": 0 }]
                        }] }] }
                    })
                    .to_string();
                    let body = if cut.load(Ordering::SeqCst) {
                        String::new()
                    } else {
                        body
                    };
                    let status = if refuse.load(Ordering::SeqCst) {
                        "401 Unauthorized"
                    } else {
                        "200 OK"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        held
    }

    fn install_capture(
        fixture: &DetachedNoteFixture,
        resolver: crate::meeting::capture::StartResolver,
        cx: &mut gpui::TestAppContext,
    ) -> crate::meeting::capture::CaptureService {
        let capture = crate::meeting::capture::CaptureService::spawn(
            fixture.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(super::super::ProfileStorage {
                root: fixture._profile.path().to_path_buf(),
                vault: cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone()),
            }),
            resolver,
        )
        .unwrap();
        let mut ready = capture.devices().unwrap();
        wait_until(cx, |_| ready.try_recv().is_ok());
        cx.update(|cx| {
            fixture.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });
        capture
    }

    fn listening(capture: &crate::meeting::capture::CaptureService) -> Option<SessionId> {
        let update = capture.take_update(u64::MAX);
        (update.phase == Phase::Listening)
            .then_some(update.session)
            .flatten()
    }

    #[gpui::test]
    fn a_recording_deleted_before_it_starts_never_records(cx: &mut gpui::TestAppContext) {
        use crate::meeting::capture::CaptureEvent;

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for (stored, queued, shortcut) in [
            (false, false, false),
            (true, false, false),
            (true, false, true),
            (true, true, false),
        ] {
            let fixture = open_app_with_detached_note(cx);
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let resolving = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let capture = install_capture(
                &fixture,
                {
                    let (gate, resolving) = (gate.clone(), resolving.clone());
                    Arc::new(move |session: SessionId| {
                        resolving.fetch_add(1, Ordering::SeqCst);
                        let gate = gate.clone();
                        Box::pin(async move {
                            gate.acquire().await.unwrap().forget();
                            Ok(crate::meeting::capture::CaptureConfig {
                                params: anlg_listener_core::actors::SessionParams {
                                    session_id: session.0.to_string(),
                                    retain_audio: Some(true),
                                    languages: Vec::new(),
                                    onboarding: false,
                                    transcription_mode:
                                        anlg_listener_core::TranscriptionMode::Batch,
                                    model: "fixture-batch".into(),
                                    base_url: "http://127.0.0.1:1".into(),
                                    api_key: String::new(),
                                    keywords: Vec::new(),
                                    mic_device: None,
                                    participant_human_ids: Vec::new(),
                                    self_human_id: None,
                                    speaker_assignments: Vec::new(),
                                    capture_started_at_ms: None,
                                    preserve_existing_archive: false,
                                },
                                provider: "fixture".into(),
                                retention: crate::meeting::model::Retention::Forever,
                                memo: String::new(),
                                recovery: None,
                                setup: None,
                                substituted: None,
                            })
                        })
                    })
                },
                cx,
            );
            let started = Arc::new(std::sync::Mutex::new(Vec::new()));
            cx.update(|cx| {
                let started = started.clone();
                let live = crate::meeting::live::LiveState::global(cx).unwrap();
                cx.subscribe(&live, move |_, event, _| {
                    if let CaptureEvent::Started { session, .. } = event {
                        started.lock().unwrap().push(session.clone());
                    }
                })
                .detach();
            });
            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            let requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
            cx.update(|cx| {
                let requested = requested.clone();
                cx.subscribe(&workspace, move |_, event, _| {
                    if let crate::contracts::WorkspaceEvent::Meeting(MeetingIntent::Start {
                        ..
                    }) = event
                    {
                        requested.store(true, Ordering::SeqCst);
                    }
                })
                .detach();
            });
            let held = queued.then(|| capture.start(fixture.session_id.clone()).unwrap());
            wait_until(cx, |_| {
                resolving.load(Ordering::SeqCst) == usize::from(queued)
            });
            let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
            let record = |cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.debug_bounds("chat-new-note")
            };
            let opened = |cx: &mut gpui::VisualTestContext| match workspace
                .read_with(cx, |workspace, _| workspace.current_route())
            {
                crate::workspace::navigation::Route::Session(id) => Some(id),
                _ => None,
            };
            workspace.update(&mut visual, |workspace, cx| {
                workspace.open_route(crate::workspace::navigation::Route::Home, false, cx)
            });
            workspace.update(&mut visual, |workspace, cx| workspace.new_recording(cx));
            let deleted = opened(&mut visual).unwrap();
            if stored {
                wait_until(&mut visual, |_| {
                    requested.load(Ordering::SeqCst) && resolving.load(Ordering::SeqCst) == 1
                });
            }
            workspace.update(&mut visual, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([deleted.clone()])),
                    cx,
                )
            });
            let record = record(&mut visual).expect("the first frame must offer Record");
            if shortcut {
                visual.update(|window, cx| {
                    fixture.app_entity.update(cx, |app, cx| {
                        app.native_event(
                            crate::native_events::NativeEvent::ToggleRecording,
                            window,
                            cx,
                        )
                    })
                });
            } else {
                visual.simulate_click(record.center(), gpui::Modifiers::default());
            }
            let next = opened(&mut visual).expect("Record must open the next note at once");
            assert_ne!(next, deleted);
            gate.add_permits(8);
            let recording = if queued { &fixture.session_id } else { &next };
            wait_until(&mut visual, |_| {
                listening(&capture).as_ref() == Some(recording)
            });
            wait_until(&mut visual, |_| !capture.is_active(&deleted));
            visual.run_until_parked();
            assert!(
                !started.lock().unwrap().contains(&deleted),
                "stored {stored}, queued {queued}"
            );
            assert!(visual.update(|window, cx| {
                crate::application::toasts::trigger_action(
                    &format!("undo-delete:{}", deleted.0),
                    window,
                    cx,
                )
            }));
            wait_until(&mut visual, |cx| {
                workspace.read_with(cx, |workspace, _| {
                    workspace.current_route()
                        == crate::workspace::navigation::Route::Session(deleted.clone())
                })
            });
            visual.run_until_parked();
            assert!(!capture.is_active(&deleted));
            assert_eq!(listening(&capture).as_ref(), Some(recording));
            drop(held);
            let mut stopped = capture.stop().unwrap();
            wait_until(&mut visual, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
            wait_until(&mut visual, |_| !(capture.active_probe())());
            visual.update(|window, _| window.remove_window());
            let _ = cx.update(|cx| {
                cx.update_window(fixture.detached_window, |_, window, _| {
                    window.remove_window()
                })
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn deleting_a_recording_note_closes_only_its_own_no_transcript_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::application::toasts;
        use crate::meeting::config::Setup;

        const NOTICE: &str = "capture-setup";

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for refused_before_deletion in [false, true] {
            let fixture = open_app_with_detached_note(cx);
            let recorded = fixture.session_id.clone();
            let [other, refused, next] = ["Other", "Refused", "Next"].map(|title| {
                futures::executor::block_on(
                    fixture.runtime.create_note(title.into()).unwrap().receive(),
                )
                .unwrap()
                .summary
                .id
            });
            let capture = install_capture(
                &fixture,
                {
                    let refused = refused.clone();
                    Arc::new(move |session: SessionId| {
                        let refuse = session == refused;
                        Box::pin(async move {
                            if refuse {
                                return Err(Setup::Provider.into());
                            }
                            Ok(crate::meeting::capture::CaptureConfig {
                                params: anlg_listener_core::actors::SessionParams {
                                    session_id: session.0.to_string(),
                                    retain_audio: Some(true),
                                    languages: Vec::new(),
                                    onboarding: false,
                                    transcription_mode:
                                        anlg_listener_core::TranscriptionMode::Batch,
                                    model: String::new(),
                                    base_url: String::new(),
                                    api_key: String::new(),
                                    keywords: Vec::new(),
                                    mic_device: None,
                                    participant_human_ids: Vec::new(),
                                    self_human_id: None,
                                    speaker_assignments: Vec::new(),
                                    capture_started_at_ms: None,
                                    preserve_existing_archive: false,
                                },
                                provider: String::new(),
                                retention: crate::meeting::model::Retention::Forever,
                                memo: String::new(),
                                recovery: None,
                                setup: Some(Setup::Provider),
                                substituted: None,
                            })
                        })
                    })
                },
                cx,
            );
            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            let start = |session: &SessionId, cx: &mut gpui::TestAppContext| {
                let session_id = session.clone();
                workspace.update(cx, |_, cx| {
                    cx.emit(crate::contracts::WorkspaceEvent::Meeting(
                        MeetingIntent::Start { session_id },
                    ))
                });
            };
            let delete = |session: &SessionId, cx: &mut gpui::TestAppContext| {
                let undo = format!("undo-delete:{}", session.0);
                workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Delete(Arc::from([session.clone()])),
                        cx,
                    )
                });
                wait_until(cx, |cx| cx.read(|cx| toasts::is_showing(&undo, cx)));
            };
            let refuse = |cx: &mut gpui::TestAppContext| {
                start(&refused, cx);
                wait_until(cx, |cx| {
                    cx.read(|cx| toasts::message(NOTICE, cx)).as_deref()
                        == Some(Setup::Provider.message())
                });
            };

            start(&recorded, cx);
            wait_until(cx, |cx| {
                listening(&capture).as_ref() == Some(&recorded)
                    && capture.take_update(u64::MAX).amplitude != (0, 0)
                    && cx.read(|cx| toasts::is_showing(NOTICE, cx))
            });
            delete(&other, cx);
            assert!(cx.read(|cx| toasts::is_showing(NOTICE, cx)));

            let saved = capture.hold_finish();
            if refused_before_deletion {
                drop(capture.stop().unwrap());
                wait_until(cx, |_| {
                    capture.take_update(u64::MAX).phase == Phase::Finalizing
                });
                refuse(cx);
                delete(&recorded, cx);
            } else {
                delete(&recorded, cx);
                assert!(!cx.read(|cx| toasts::is_showing(NOTICE, cx)));
                assert!(capture.is_active(&recorded));
                refuse(cx);
            }
            assert!(capture.is_active(&recorded));
            saved.send(()).unwrap();
            wait_until(cx, |_| !(capture.active_probe())());
            cx.run_until_parked();
            assert_eq!(
                cx.read(|cx| toasts::message(NOTICE, cx)).as_deref(),
                Some(Setup::Provider.message()),
                "refused before the deletion: {refused_before_deletion}"
            );

            start(&next, cx);
            wait_until(cx, |cx| {
                listening(&capture).as_ref() == Some(&next)
                    && cx.read(|cx| toasts::message(NOTICE, cx)).as_deref()
                        != Some(Setup::Provider.message())
            });
            drop(capture.stop().unwrap());
            wait_until(cx, |_| !(capture.active_probe())());

            let _ = cx.update(|cx| {
                let _ = cx.update_window(fixture.detached_window, |_, win, _| win.remove_window());
                cx.update_window(fixture.main_window, |_, win, _| win.remove_window())
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn deleting_a_note_being_transcribed_stops_it_and_lets_home_record_the_next_meeting(
        cx: &mut gpui::TestAppContext,
    ) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Ending {
            Undone,
            Expired,
            Rejected,
            UndoneWhileRecording,
            ExpiredWhileRecording,
        }

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for ending in [
            Ending::Undone,
            Ending::Expired,
            Ending::Rejected,
            Ending::UndoneWhileRecording,
            Ending::ExpiredWhileRecording,
        ] {
            let fixture = open_app_with_detached_note(cx);
            let note = fixture.session_id.clone();
            let provider = held_transcriber();
            let query = |sql: &'static str, params: Vec<serde_json::Value>| {
                futures::executor::block_on(
                    fixture
                        .runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), params)
                                .await
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            let rows = |sql: &'static str| query(sql, vec![json!(note)]);
            for (key, value) in [
                ("current_stt_provider", json!("deepgram")),
                ("current_stt_model", json!("nova-3")),
                (
                    "ai_provider:stt:deepgram",
                    json!({ "base_url": provider.url }),
                ),
            ] {
                query(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
                    vec![json!(key), json!(value.to_string())],
                );
            }
            let providers = crate::meeting::config::ProviderServices {
                runtime: fixture.runtime.clone(),
                api_url: provider.url.clone(),
                cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                on_device: Arc::new(|| Box::pin(async { Default::default() })),
                secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
                secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                subscription_coordinator: Default::default(),
                antigravity: None,
            };
            let resolver = providers.start_resolver();
            let recovery = providers.recovery_resolver();
            let capture = install_capture(
                &fixture,
                Arc::new(move |session| {
                    let config = resolver(session);
                    Box::pin(async move {
                        let mut config = config.await?;
                        config.params.transcription_mode =
                            anlg_listener_core::TranscriptionMode::Batch;
                        Ok(config)
                    })
                }),
                cx,
            );
            let transcribed = Arc::new(std::sync::Mutex::new(Vec::new()));
            cx.update(|cx| {
                cx.set_global(providers);
                let transcribed = transcribed.clone();
                let uploads = crate::meeting::upload::Uploads::global(cx);
                cx.subscribe(&uploads, move |_, event, _| {
                    if let crate::meeting::upload::UploadEvent::Transcribed(session) = event {
                        transcribed.lock().unwrap().push(session.clone());
                    }
                })
                .detach();
            });
            let mut started = capture.start(note.clone()).unwrap();
            wait_until(cx, |_| matches!(started.try_recv(), Ok(Ok(()))));
            wait_until(cx, |_| listening(&capture).as_ref() == Some(&note));
            wait_until(cx, |_| capture.take_update(u64::MAX).amplitude != (0, 0));
            let recording = matches!(
                ending,
                Ending::UndoneWhileRecording | Ending::ExpiredWhileRecording
            );
            let requests = usize::from(!recording);
            if !recording {
                let mut stopped = capture.stop().unwrap();
                wait_until(cx, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
                wait_until(cx, |_| provider.requests.load(Ordering::SeqCst) == 1);
            }

            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            workspace.update(cx, |workspace, cx| {
                workspace.open_route(crate::workspace::navigation::Route::Home, false, cx)
            });
            if ending == Ending::Rejected {
                query(
                    "CREATE TRIGGER reject_delete BEFORE UPDATE OF deleted_at ON sessions WHEN NEW.deleted_at IS NOT NULL BEGIN SELECT RAISE(ABORT, 'rejected'); END",
                    Vec::new(),
                );
            }
            let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
            let bounds = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.debug_bounds(selector)
            };
            assert!(
                bounds("chat-new-note", &mut visual).is_none(),
                "Home offers no Record while a note that still exists is saving"
            );
            if matches!(ending, Ending::Expired | Ending::ExpiredWhileRecording) {
                workspace.update(&mut visual, |workspace, cx| {
                    workspace.open_session(note.clone(), cx)
                });
                wait_until(&mut visual, |cx| {
                    workspace.read_with(cx, |workspace, cx| {
                        workspace.visible_session(cx).as_ref() == Some(&note)
                    })
                });
            }
            workspace.update(&mut visual, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                    cx,
                )
            });
            let record = bounds("chat-new-note", &mut visual)
                .expect("the first frame after deleting must offer Record");
            visual.update(|window, cx| {
                let position = record.center();
                for event in [
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                ] {
                    window.dispatch_event(event, cx);
                }
            });
            wait_until(&mut visual, |_| {
                listening(&capture).is_some_and(|session| session != note)
            });
            let next = listening(&capture).unwrap();
            wait_until(&mut visual, |_| {
                !capture.is_active(&note) && provider.dropped.load(Ordering::SeqCst) == requests
            });
            assert!(
                transcribed.lock().unwrap().is_empty(),
                "{ending:?}: a deleted note must not go on to its summary and automations"
            );

            let retry = format!("transcription-retry-{}", note.0);
            let undo = format!("undo-delete:{}", note.0);
            let press = |toast: &str, cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| {
                    crate::application::toasts::trigger_action(toast, window, cx)
                })
            };
            let delete = |cx: &mut gpui::VisualTestContext| {
                workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                        cx,
                    )
                })
            };
            let held = "SELECT id FROM app_settings WHERE id = 'capture_retry:' || ?";
            let retrying = |cx: &mut gpui::VisualTestContext| {
                cx.update(|_, cx| {
                    crate::meeting::upload::Uploads::global(cx)
                        .read(cx)
                        .retrying(&note)
                })
            };
            let waits_for_retry = |cx: &mut gpui::VisualTestContext| {
                wait_until(cx, |cx| {
                    cx.read(|cx| crate::application::toasts::is_showing(&retry, cx))
                });
                let sent = provider.requests.load(Ordering::SeqCst);
                crate::meeting::resend::forget(&note);
                let services = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().clone());
                let (runtime, recovery, session) =
                    (fixture.runtime.clone(), recovery.clone(), note.clone());
                futures::executor::block_on(
                    fixture
                        .runtime
                        .service(move |_| async move {
                            let activity = services
                                .capture
                                .activities
                                .acquire_for_recovery(&session)
                                .await?;
                            crate::meeting::recovery::recover_session(
                                &runtime,
                                services.vault,
                                activity,
                                recovery,
                                desktop_runtime::CancellationToken::new(),
                            )
                            .await
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap();
                cx.run_until_parked();
                assert_eq!(provider.requests.load(Ordering::SeqCst), sent, "{ending:?}");
                assert_eq!(rows(held).len(), 1, "{ending:?}");
            };
            assert_eq!(rows(held).len(), requests, "{ending:?}");
            if ending == Ending::Undone {
                for _ in 0..2 {
                    assert!(press(&undo, &mut visual));
                    waits_for_retry(&mut visual);
                    delete(&mut visual);
                }
                assert!(press(&undo, &mut visual));
                waits_for_retry(&mut visual);
                for released in [false, true] {
                    let sent = provider.requests.load(Ordering::SeqCst);
                    assert!(press(&retry, &mut visual));
                    if released {
                        wait_until(&mut visual, |_| {
                            !futures::executor::block_on(crate::meeting::resend::waiting(
                                &fixture.runtime,
                                &note,
                            ))
                            .unwrap()
                        });
                    }
                    delete(&mut visual);
                    assert!(press(&undo, &mut visual));
                    waits_for_retry(&mut visual);
                    assert!(released || provider.requests.load(Ordering::SeqCst) == sent);
                }
                assert!(!retrying(&mut visual));
                let sent = provider.requests.load(Ordering::SeqCst);
                assert!(press(&retry, &mut visual));
                wait_until(&mut visual, |_| {
                    provider.requests.load(Ordering::SeqCst) == sent + 1
                });
                assert_eq!(rows(held).len(), 1);
                assert!(retrying(&mut visual));
                delete(&mut visual);
                assert!(!retrying(&mut visual));
                wait_until(&mut visual, |_| {
                    provider.dropped.load(Ordering::SeqCst) == sent + 1
                });
                assert_eq!(rows(held).len(), 1);
                assert!(transcribed.lock().unwrap().is_empty());
            }
            provider
                .answer
                .store(ending != Ending::UndoneWhileRecording, Ordering::SeqCst);
            let transcript = "SELECT words_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL AND words_json LIKE '%transcribed%'";
            let marker = "SELECT id FROM app_settings WHERE id = 'capture_lifecycle_pending:' || ?";
            if matches!(ending, Ending::Expired | Ending::ExpiredWhileRecording) {
                assert_eq!(rows(marker).len(), 1);
                wait_until(&mut visual, |cx| {
                    cx.executor().advance_clock(Duration::from_millis(250));
                    rows(marker).is_empty()
                });
                assert_eq!(provider.requests.load(Ordering::SeqCst), requests);
                assert!(rows(transcript).is_empty());
                assert!(rows(held).is_empty(), "{ending:?}");
                assert!(transcribed.lock().unwrap().is_empty());
            } else {
                if ending != Ending::Rejected {
                    assert!(press(&undo, &mut visual));
                }
                if ending == Ending::UndoneWhileRecording {
                    wait_until(&mut visual, |_| {
                        provider.requests.load(Ordering::SeqCst) == 1
                    });
                    wait_until(&mut visual, |cx| {
                        cx.update(|cx| {
                            crate::meeting::upload::Uploads::global(cx)
                                .read(cx)
                                .retrying(&note)
                        })
                    });
                    provider.answer.store(true, Ordering::SeqCst);
                } else {
                    waits_for_retry(&mut visual);
                    assert!(transcribed.lock().unwrap().is_empty());
                    assert!(press(&retry, &mut visual));
                }
                wait_until(&mut visual, |_| !transcribed.lock().unwrap().is_empty());
                assert_eq!(
                    *transcribed.lock().unwrap(),
                    std::slice::from_ref(&note),
                    "{ending:?}"
                );
                assert_eq!(rows(transcript).len(), 1, "{ending:?}");
                assert!(rows(marker).is_empty(), "{ending:?}");
                assert!(rows(held).is_empty(), "{ending:?}");
                wait_until(&mut visual, |cx| {
                    cx.update(|cx| {
                        !crate::meeting::upload::Uploads::global(cx)
                            .read(cx)
                            .retrying(&note)
                    })
                });
            }
            if ending == Ending::Rejected {
                provider.answer.store(false, Ordering::SeqCst);
                let requests = provider.requests.load(Ordering::SeqCst);
                let dropped = provider.dropped.load(Ordering::SeqCst);
                visual.update(|_, cx| {
                    crate::meeting::upload::Uploads::global(cx).update(cx, |uploads, cx| {
                        uploads.retranscribe(&fixture.runtime, note.clone(), None, cx)
                    })
                });
                wait_until(&mut visual, |_| {
                    provider.requests.load(Ordering::SeqCst) == requests + 1
                });
                workspace.update(&mut visual, |workspace, cx| {
                    crate::meeting::upload::Uploads::global(cx).update(cx, |uploads, cx| {
                        uploads.retranscribe(&fixture.runtime, note.clone(), None, cx)
                    });
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                        cx,
                    );
                    workspace.confirm_pending_deletions(cx);
                });
                let mut looked_up = capture.audio_path(note.clone()).unwrap();
                wait_until(&mut visual, |_| looked_up.try_recv().is_ok());
                wait_until(&mut visual, |_| {
                    provider.dropped.load(Ordering::SeqCst) == dropped + 1
                });
                waits_for_retry(&mut visual);
                provider.answer.store(true, Ordering::SeqCst);
                assert!(press(&retry, &mut visual));
                wait_until(&mut visual, |_| transcribed.lock().unwrap().len() == 2);
                assert!(rows(held).is_empty());

                query("DROP TRIGGER reject_delete", Vec::new());
                let requests = provider.requests.load(Ordering::SeqCst);
                workspace.update(&mut visual, |workspace, cx| {
                    crate::meeting::upload::Uploads::global(cx).update(cx, |uploads, cx| {
                        uploads.retranscribe(&fixture.runtime, note.clone(), None, cx)
                    });
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                        cx,
                    );
                });
                let mut looked_up = capture.audio_path(note.clone()).unwrap();
                wait_until(&mut visual, |_| looked_up.try_recv().is_ok());
                visual.run_until_parked();
                assert_eq!(
                    visual.update(|_, cx| {
                        crate::meeting::upload::Uploads::global(cx)
                            .read(cx)
                            .job(&note)
                            .cloned()
                    }),
                    None,
                    "a deleted note must not start the transcription it was about to"
                );
                assert_eq!(provider.requests.load(Ordering::SeqCst), requests);
                assert!(visual.update(|window, cx| {
                    crate::application::toasts::trigger_action(
                        &format!("undo-delete:{}", note.0),
                        window,
                        cx,
                    )
                }));
                wait_until(&mut visual, |_| transcribed.lock().unwrap().len() == 3);
                assert_eq!(provider.requests.load(Ordering::SeqCst), requests + 1);
            }
            assert_eq!(
                listening(&capture),
                Some(next.clone()),
                "{ending:?}: the next recording must keep running"
            );
            if matches!(ending, Ending::Expired | Ending::ExpiredWhileRecording) {
                assert_eq!(
                    workspace.read_with(&visual, |workspace, cx| workspace.visible_session(cx)),
                    Some(next),
                    "{ending:?}: the deleted note must not come back into view"
                );
            }

            let mut stopped = capture.stop().unwrap();
            wait_until(&mut visual, |_| matches!(stopped.try_recv(), Ok(Ok(()))));
            wait_until(&mut visual, |_| !(capture.active_probe())());
            visual.update(|window, _| window.remove_window());
            let _ = cx.update(|cx| {
                cx.update_window(fixture.detached_window, |_, window, _| {
                    window.remove_window()
                })
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn an_on_device_transcription_resumed_by_undo_or_retry_runs_once(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{
            resend,
            upload::{Job, Uploads},
        };

        if crate::product::local::whisper::unavailable().is_some() {
            return;
        }

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for undone in [true, false] {
            let fixture = open_app_with_detached_note(cx);
            let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
            let engine = held_transcriber();
            engine.cut.store(true, Ordering::SeqCst);
            for (key, value) in [
                ("current_stt_provider", "local_file"),
                ("current_stt_model", "whisper-small"),
            ] {
                let params = vec![json!(key), json!(json!(value).to_string())];
                futures::executor::block_on(
                    runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(
                                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)".into(),
                                    params,
                                )
                                .await
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap();
            }
            install_capture(
                &fixture,
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                cx,
            );
            let uploads = cx.update(|cx| {
                let url = engine.url.clone();
                cx.set_global(crate::meeting::config::ProviderServices {
                    runtime: runtime.clone(),
                    api_url: engine.url.clone(),
                    cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                    local: Arc::new(move |_| {
                        let url = url.clone();
                        Box::pin(async move { Ok(url) })
                    }),
                    on_device: Arc::new(|| Box::pin(async { Default::default() })),
                    secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
                    secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                    subscription_coordinator: Default::default(),
                    antigravity: None,
                });
                Uploads::global(cx)
            });
            let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
            let directory = crate::meeting::retention::session_directory(&vault, &note).unwrap();
            std::fs::create_dir_all(&directory).unwrap();
            let mut wav = hound::WavWriter::create(
                directory.join("audio.wav"),
                hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for _ in 0..3_200 {
                wav.write_sample(0i16).unwrap();
            }
            wav.finalize().unwrap();

            let requests = || engine.requests.load(Ordering::SeqCst);
            let earlier = usize::from(undone);
            if undone {
                uploads.update(cx, |uploads, cx| {
                    uploads.retranscribe(&runtime, note.clone(), None, cx)
                });
                wait_until(cx, |_| requests() == 1);
                let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
                workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(
                        &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                        cx,
                    )
                });
                wait_until(cx, |_| engine.dropped.load(Ordering::SeqCst) == 1);
                let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
                assert!(visual.update(|window, cx| {
                    crate::application::toasts::trigger_action(
                        &format!("undo-delete:{}", note.0),
                        window,
                        cx,
                    )
                }));
            } else {
                resend::sent(&note, resend::SAVED_AUDIO);
                resend::hold(&runtime, &note);
                uploads.update(cx, |uploads, cx| uploads.retry(&runtime, note.clone(), cx));
            }
            wait_until(cx, |_| requests() == earlier + 1);
            engine.answer.store(true, Ordering::SeqCst);
            wait_until(cx, |cx| {
                uploads.read_with(cx, |uploads, _| {
                    uploads.job(&note)
                        == Some(&Job::Failed(
                            "Progressive batch stream stopped without reporting completion.".into(),
                        ))
                })
            });
            assert_eq!(requests(), earlier + 1, "undone {undone}");

            let _ = cx.update(|cx| {
                let _ = cx.update_window(fixture.detached_window, |_, window, _| {
                    window.remove_window()
                });
                cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
            });
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn undoing_a_delete_restarts_an_import_only_if_its_audio_never_left_the_device(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::upload::{TranscriberGlobal, Transcription, UploadEvent, Uploads};

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for (on_device, importing) in [(false, false), (false, true), (true, false)] {
            let fixture = open_app_with_detached_note(cx);
            let note = fixture.session_id.clone();
            let provider = held_transcriber();
            let rows = |sql: &'static str, params: Vec<Value>| {
                futures::executor::block_on(
                    fixture
                        .runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), params)
                                .await
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            for (key, value) in [
                ("current_stt_provider", json!("deepgram")),
                ("current_stt_model", json!("nova-3")),
                (
                    "ai_provider:stt:deepgram",
                    json!({ "base_url": provider.url }),
                ),
            ] {
                rows(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
                    vec![json!(key), json!(value.to_string())],
                );
            }
            install_capture(
                &fixture,
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                cx,
            );
            let transcribed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let audio_changed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let uploads = cx.update(|cx| {
                if on_device {
                    let (requests, answer) = (provider.requests.clone(), provider.answer.clone());
                    cx.set_global(TranscriberGlobal(Arc::new(
                        move |_, _, _, _, cancellation| {
                            let answer = answer.clone();
                            requests.fetch_add(1, Ordering::SeqCst);
                            Box::pin(async move {
                                if !answer.load(Ordering::SeqCst) {
                                    cancellation.cancelled().await;
                                    return Err(ServiceError::Cancelled);
                                }
                                Ok(Transcription {
                                    response: serde_json::from_value(json!({
                                        "metadata": {},
                                        "results": { "channels": [{ "alternatives": [{
                                            "transcript": "transcribed",
                                            "confidence": 1.0,
                                            "words": [{ "word": "transcribed", "start": 0.0, "end": 0.2, "confidence": 1.0, "speaker": 0 }]
                                        }] }] }
                                    }))
                                    .unwrap(),
                                    provider: "local_file".into(),
                                    model: "local-file".into(),
                                    coverage: None,
                                })
                            })
                        },
                    )));
                } else {
                    cx.set_global(crate::meeting::config::ProviderServices {
                        runtime: fixture.runtime.clone(),
                        api_url: provider.url.clone(),
                        cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                        local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                        on_device: Arc::new(|| Box::pin(async { Default::default() })),
                        secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
                        secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                        subscription_coordinator: Default::default(),
                        antigravity: None,
                    });
                }
                let (transcribed, audio_changed) = (transcribed.clone(), audio_changed.clone());
                let uploads = Uploads::global(cx);
                cx.subscribe(&uploads, move |_, event, _| {
                    match event {
                        UploadEvent::Transcribed(_) => &transcribed,
                        UploadEvent::AudioChanged(_) => &audio_changed,
                    }
                    .fetch_add(1, Ordering::SeqCst);
                })
                .detach();
                uploads
            });
            let source = fixture._profile.path().join("interview.wav");
            let mut wav = hound::WavWriter::create(
                &source,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for _ in 0..3_200 {
                wav.write_sample(0i16).unwrap();
            }
            wav.finalize().unwrap();
            let (deleted, held) = tokio::sync::oneshot::channel::<()>();
            if importing {
                let _ = fixture
                    .runtime
                    .submit(move |_| async move {
                        let _ = held.await;
                        Ok(())
                    })
                    .unwrap();
            }
            uploads.update(cx, |uploads, cx| {
                uploads.drop_audio(&fixture.runtime, note.clone(), source, cx)
            });
            if !importing {
                wait_until(cx, |_| provider.requests.load(Ordering::SeqCst) == 1);
            }

            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
            let press = |toast: String, cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| {
                    crate::application::toasts::trigger_action(&toast, window, cx)
                })
            };
            workspace.update(&mut visual, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                    cx,
                )
            });
            drop(deleted);
            if importing {
                wait_until(&mut visual, |_| audio_changed.load(Ordering::SeqCst) == 2);
            }
            provider
                .answer
                .store(on_device || importing, Ordering::SeqCst);
            assert!(press(format!("undo-delete:{}", note.0), &mut visual));
            let retry = format!("transcription-retry-{}", note.0);
            let held = "SELECT id FROM app_settings WHERE id = 'capture_retry:' || ?";
            if !on_device && !importing {
                wait_until(&mut visual, |cx| {
                    cx.read(|cx| crate::application::toasts::is_showing(&retry, cx))
                        && provider.dropped.load(Ordering::SeqCst) == 1
                });
                visual.run_until_parked();
                assert_eq!(rows(held, vec![json!(note)]).len(), 1);
                assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
                assert_eq!(transcribed.load(Ordering::SeqCst), 0);
                visual.update(|_, cx| {
                    crate::application::toasts::dismiss(&retry, cx);
                    uploads.update(cx, |uploads, cx| {
                        uploads.offer_retry(&fixture.runtime, note.clone(), cx);
                        uploads.abandon(std::slice::from_ref(&note), cx);
                    });
                });
                assert_eq!(rows(held, vec![json!(note)]).len(), 1);
                visual.run_until_parked();
                assert!(!visual.read(|cx| crate::application::toasts::is_showing(&retry, cx)));
                uploads.update(&mut visual, |uploads, cx| {
                    uploads.offer_retry(&fixture.runtime, note.clone(), cx)
                });
                let shown = |selector: &'static str, cx: &mut gpui::TestAppContext| {
                    let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
                    visual.update(|window, cx| window.draw(cx).clear(cx));
                    visual.debug_bounds(selector)
                };
                let view = workspace.read_with(&visual, |workspace, _| workspace.note().clone());
                wait_until(&mut visual, |cx| {
                    view.read_with(cx, |view, _| view.session_id() == Some(&note))
                        && shown("toast-dismiss", cx).is_some()
                });
                view.update(&mut visual, |view, cx| view.select_transcript_tab(cx));
                wait_until(&mut visual, |cx| {
                    shown("transcript-retry", cx).is_some() && shown("toast-dismiss", cx).is_none()
                });
                view.update(&mut visual, |view, cx| view.select_memos_tab(cx));
                wait_until(&mut visual, |cx| {
                    shown("transcript-retry", cx).is_none() && shown("toast-dismiss", cx).is_some()
                });
                view.update(&mut visual, |view, cx| view.select_transcript_tab(cx));
                wait_until(&mut visual, |cx| shown("transcript-retry", cx).is_some());
                let inline = shown("transcript-retry", &mut visual).unwrap().center();
                provider.answer.store(true, Ordering::SeqCst);
                assert!(press(retry.clone(), &mut visual));
                for _ in 0..2 {
                    visual.simulate_click(inline, gpui::Modifiers::default());
                }
            }
            wait_until(&mut visual, |_| transcribed.load(Ordering::SeqCst) == 1);
            assert_eq!(
                provider.requests.load(Ordering::SeqCst),
                if importing { 1 } else { 2 }
            );
            let archive = "SELECT id FROM session_attachments WHERE id = 'session-audio:' || ? AND deleted_at IS NULL";
            assert_eq!(rows(archive, vec![json!(note)]).len(), 1);
            assert!(rows(held, vec![json!(note)]).is_empty());
            assert!(!visual.read(|cx| crate::application::toasts::is_showing(&retry, cx)));

            visual.update(|window, _| window.remove_window());
            let _ = cx.update(|cx| {
                cx.update_window(fixture.detached_window, |_, window, _| {
                    window.remove_window()
                })
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_much_shorter_retranscription_is_explained_in_the_note_window_that_asked(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::upload::{Job, TranscriberGlobal, Transcription, Uploads};

        const SHORTER: &str = "The new transcription returned much less text. Your saved transcript and recording were kept. Try transcribing again.";
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
        install_capture(
            &fixture,
            Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            cx,
        );
        let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
        let directory = crate::meeting::retention::session_directory(&vault, &note).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("audio.wav"), b"synthetic").unwrap();
        let rows = |sql: &'static str, params: Vec<Value>| {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let words = (0..80)
            .map(|index| {
                json!({ "id": format!("w{index}"), "text": " kept", "start_ms": index * 90, "end_ms": index * 90 + 80, "channel": 0 })
            })
            .collect::<Vec<_>>();
        rows(
            "INSERT INTO transcripts (id, session_id, started_at_ms, words_json) VALUES ('kept', ?, 1000, ?)",
            vec![json!(note), json!(json!(words).to_string())],
        );
        let kept = || {
            rows(
                "SELECT id, words_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL",
                vec![json!(note)],
            )
        };
        let saved = kept();

        let answers = Arc::new(tokio::sync::Semaphore::new(0));
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
        cx.update(|cx| {
            let (answers, refuse) = (answers.clone(), refuse.clone());
            cx.set_global(TranscriberGlobal(Arc::new(move |_, _, _, _, _| {
                let (answers, refuse) = (answers.clone(), refuse.clone());
                Box::pin(async move {
                    answers.acquire().await.unwrap().forget();
                    if refuse.load(Ordering::SeqCst) {
                        return Err(ServiceError::Failed(SHORTER.into()));
                    }
                    Ok(Transcription {
                        response: serde_json::from_value(json!({
                            "metadata": {},
                            "results": { "channels": [{ "alternatives": [{
                                "transcript": "short",
                                "confidence": 1.0,
                                "words": [{ "word": "short", "start": 0.0, "end": 0.2, "confidence": 1.0 }]
                            }] }] }
                        }))
                        .unwrap(),
                        provider: "custom".into(),
                        model: "synthetic".into(),
                        coverage: None,
                    })
                })
            })));
        });

        let notice = format!("transcript-regenerate-failed-{}", note.0);
        let in_main = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| crate::application::toasts::is_showing(&notice, cx))
        };
        let in_note_window = |cx: &mut gpui::TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(fixture.detached_window, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            visual.debug_bounds("toast-dismiss").is_some()
        };
        let view = fixture
            .detached_window
            .downcast::<crate::note_window::NoteWindow>()
            .unwrap()
            .read_with(cx, |window, _| window.note())
            .unwrap();
        view.update(cx, |view, cx| view.select_transcript_tab(cx));
        wait_until(cx, |cx| {
            in_note_window(cx);
            view.read_with(cx, |view, _| view.transcript().is_some())
        });
        let transcript = view.read_with(cx, |view, _| view.transcript().unwrap());
        let uploads = cx.update(Uploads::global);
        let started = |cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                uploads.read_with(cx, |uploads, _| uploads.running(&note))
            });
        };
        let ask = |cx: &mut gpui::TestAppContext| {
            transcript.update(cx, |view, cx| view.retranscribe_for_test(cx));
            started(cx);
        };

        let source = fixture._profile.path().join("second.wav");
        let mut wav = hound::WavWriter::create(
            &source,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..3_200 {
            wav.write_sample(0i16).unwrap();
        }
        wav.finalize().unwrap();
        uploads.update(cx, |uploads, cx| {
            uploads.drop_audio(&runtime, note.clone(), source, cx)
        });
        answers.add_permits(1);
        wait_until(cx, |cx| {
            uploads.read_with(cx, |uploads, _| {
                matches!(uploads.job(&note), Some(Job::Failed(reason)) if reason == SHORTER)
                    && !uploads.running(&note)
            })
        });
        cx.run_until_parked();
        assert!(
            !in_main(cx) && !in_note_window(cx),
            "a rejected import never says the recording was kept"
        );

        refuse.store(true, Ordering::SeqCst);
        ask(cx);
        answers.add_permits(1);
        wait_until(cx, |cx| in_main(cx));
        assert!(
            !in_note_window(cx),
            "a provider's identical text keeps the main window"
        );

        refuse.store(false, Ordering::SeqCst);
        ask(cx);
        answers.add_permits(1);
        wait_until(cx, |cx| in_note_window(cx));
        assert!(
            !in_main(cx),
            "the newer notice replaces the one in the main window"
        );

        ask(cx);
        let other =
            futures::executor::block_on(runtime.create_note("Other".into()).unwrap().receive())
                .unwrap();
        view.update(cx, |view, cx| view.show(other, cx));
        answers.add_permits(1);
        wait_until(cx, |cx| in_main(cx));
        assert!(!cx.read(|cx| {
            crate::application::toasts::is_showing_in(fixture.detached_window, &notice, cx)
        }));
        cx.update(|cx| crate::application::toasts::dismiss(&notice, cx));

        uploads.update(cx, |uploads, cx| {
            uploads.retranscribe(&runtime, note.clone(), Some(fixture.detached_window), cx)
        });
        started(cx);
        let _ = cx.update(|cx| {
            cx.update_window(fixture.detached_window, |_, window, _| {
                window.remove_window()
            })
        });
        answers.add_permits(1);
        wait_until(cx, |cx| in_main(cx));
        assert_eq!(kept(), saved);

        let _ = cx.update(|cx| {
            cx.update_window(fixture.main_window, |_, window, _| window.remove_window())
        });
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn transcribing_by_hand_after_undo_sends_once_and_retry_waits_for_a_locked_note(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::{
            resend,
            upload::{TranscriberGlobal, Transcription, UploadEvent, Uploads},
        };

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for sent_before_delete in [false, true] {
            let fixture = open_app_with_detached_note(cx);
            let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
            install_capture(
                &fixture,
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                cx,
            );
            let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
            let directory = crate::meeting::retention::session_directory(&vault, &note).unwrap();
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("audio.wav"), b"synthetic").unwrap();

            let jobs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let transcribed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stopped = Arc::new(tokio::sync::Semaphore::new(0));
            let answers = Arc::new(tokio::sync::Semaphore::new(0));
            let uploads = cx.update(|cx| {
                let (jobs, requests) = (jobs.clone(), requests.clone());
                let (stopped, answers) = (stopped.clone(), answers.clone());
                cx.set_global(TranscriberGlobal(Arc::new(
                    move |session, _, _, _, cancellation| {
                        let first = jobs.fetch_add(1, Ordering::SeqCst) == 0;
                        let (requests, stopped) = (requests.clone(), stopped.clone());
                        let answers = answers.clone();
                        Box::pin(async move {
                            if first && !sent_before_delete {
                                stopped.acquire().await.unwrap().forget();
                                return Err(ServiceError::Cancelled);
                            }
                            resend::sent(&session, resend::SAVED_AUDIO);
                            requests.fetch_add(1, Ordering::SeqCst);
                            tokio::select! {
                                _ = cancellation.cancelled() => return Err(ServiceError::Cancelled),
                                answer = answers.acquire() => answer.unwrap().forget(),
                            }
                            Ok(Transcription {
                                response: serde_json::from_value(json!({
                                    "metadata": {},
                                    "results": { "channels": [{ "alternatives": [{
                                        "transcript": "transcribed",
                                        "confidence": 1.0,
                                        "words": [{ "word": "transcribed", "start": 0.0, "end": 0.2, "confidence": 1.0, "speaker": 0 }]
                                    }] }] }
                                }))
                                .unwrap(),
                                provider: "custom".into(),
                                model: "synthetic".into(),
                                coverage: None,
                            })
                        })
                    },
                )));
                let (transcribed, finished) = (transcribed.clone(), finished.clone());
                let uploads = Uploads::global(cx);
                cx.subscribe(&uploads, move |_, event, _| {
                    match event {
                        UploadEvent::Transcribed(_) => &transcribed,
                        UploadEvent::AudioChanged(_) => &finished,
                    }
                    .fetch_add(1, Ordering::SeqCst);
                })
                .detach();
                uploads
            });
            let transcribe = |cx: &mut gpui::TestAppContext| {
                uploads.update(cx, |uploads, cx| {
                    uploads.retranscribe(&runtime, note.clone(), None, cx)
                })
            };
            let retry = |cx: &mut gpui::TestAppContext| {
                uploads.update(cx, |uploads, cx| uploads.retry(&runtime, note.clone(), cx))
            };
            let waiting = || futures::executor::block_on(resend::waiting(&runtime, &note)).unwrap();
            transcribe(cx);
            wait_until(cx, |_| jobs.load(Ordering::SeqCst) == 1);

            let workspace = cx.read(|cx| fixture.app_entity.read(cx).workspace.clone());
            workspace.update(cx, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([note.clone()])),
                    cx,
                )
            });
            let mut visual = gpui::VisualTestContext::from_window(fixture.main_window, cx);
            assert!(visual.update(|window, cx| {
                crate::application::toasts::trigger_action(
                    &format!("undo-delete:{}", note.0),
                    window,
                    cx,
                )
            }));
            if sent_before_delete {
                let offered = format!("transcription-retry-{}", note.0);
                wait_until(&mut visual, |cx| {
                    cx.read(|cx| crate::application::toasts::is_showing(&offered, cx))
                });
                visual.update(|_, cx| {
                    crate::application::lock::note_lock_changed(note.clone(), true, cx)
                });
                retry(&mut visual);
                assert!(waiting());
                visual.run_until_parked();
                assert!(!uploads.read_with(&visual, |uploads, _| uploads.retrying(&note)));
                visual.update(|_, cx| {
                    crate::application::lock::note_lock_changed(note.clone(), false, cx)
                });
                wait_until(&mut visual, |cx| {
                    cx.read(|cx| !crate::application::lock::recovering(&note, cx))
                });
                assert_eq!(requests.load(Ordering::SeqCst), 1);
                assert!(waiting());
                transcribe(&mut visual);
                wait_until(&mut visual, |_| requests.load(Ordering::SeqCst) == 2);
                retry(&mut visual);
            } else {
                wait_until(&mut visual, |cx| {
                    workspace.read_with(cx, |workspace, cx| {
                        workspace.visible_session(cx).as_ref() == Some(&note)
                    })
                });
                transcribe(&mut visual);
                assert!(uploads.read_with(&visual, |uploads, _| uploads.retrying(&note)));
                stopped.add_permits(1);
            }
            answers.add_permits(2);
            wait_until(&mut visual, |_| {
                transcribed.load(Ordering::SeqCst) == 1 && finished.load(Ordering::SeqCst) == 2
            });
            assert_eq!(
                requests.load(Ordering::SeqCst),
                if sent_before_delete { 2 } else { 1 }
            );
            assert!(!waiting());
            uploads.read_with(&visual, |uploads, _| {
                assert_eq!(uploads.job(&note), None);
                assert!(!uploads.retrying(&note));
            });

            visual.update(|window, _| window.remove_window());
            let _ = cx.update(|cx| {
                cx.update_window(fixture.detached_window, |_, window, _| {
                    window.remove_window()
                })
            });
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_note_that_locks_keeps_retry_until_it_is_pressed_again(cx: &mut gpui::TestAppContext) {
        use crate::{
            application::lock,
            meeting::{resend, upload::Uploads},
        };

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Locks {
            BeforeRetry,
            DuringRetry,
            StillLoading,
            BehindAnotherRecovery,
            AfterSending,
            AsFirstOfTwoSaves,
            DuringSecondOfTwo,
        }

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for (saved, locks) in [
            (false, Locks::BeforeRetry),
            (false, Locks::DuringRetry),
            (true, Locks::DuringRetry),
            (false, Locks::StillLoading),
            (false, Locks::BehindAnotherRecovery),
            (false, Locks::AfterSending),
            (false, Locks::AsFirstOfTwoSaves),
            (false, Locks::DuringSecondOfTwo),
        ] {
            let fixture = open_app_with_detached_note(cx);
            let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
            let provider = held_transcriber();
            let rows = |sql: &'static str, params: Vec<Value>| {
                futures::executor::block_on(
                    runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), params)
                                .await
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            for (key, value) in [
                ("current_stt_provider", json!("deepgram")),
                ("current_stt_model", json!("nova-3")),
                (
                    "ai_provider:stt:deepgram",
                    json!({ "base_url": provider.url }),
                ),
            ] {
                rows(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
                    vec![json!(key), json!(value.to_string())],
                );
            }
            install_capture(
                &fixture,
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                cx,
            );
            let uploads = cx.update(|cx| {
                cx.set_global(crate::meeting::config::ProviderServices {
                    runtime: runtime.clone(),
                    api_url: provider.url.clone(),
                    cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                    local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                    on_device: Arc::new(|| Box::pin(async { Default::default() })),
                    secret: Arc::new(|_, _| Box::pin(async { Ok(Some("fixture-key".into())) })),
                    secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                    subscription_coordinator: Default::default(),
                    antigravity: None,
                });
                Uploads::global(cx)
            });
            wait_until(cx, |cx| cx.read(lock::note_lock_known));
            let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
            let record = |session: &SessionId, name: &str| {
                let audio = crate::meeting::retention::session_directory(&vault, session)
                    .unwrap()
                    .join(name);
                std::fs::create_dir_all(audio.parent().unwrap()).unwrap();
                let mut wav = hound::WavWriter::create(
                    audio,
                    hound::WavSpec {
                        channels: 2,
                        sample_rate: 16_000,
                        bits_per_sample: 16,
                        sample_format: hound::SampleFormat::Int,
                    },
                )
                .unwrap();
                for sample in 0..32_000 {
                    wav.write_sample((sample % 64 - 32) as i16 * 256).unwrap();
                }
                wav.finalize().unwrap();
            };
            let interrupt = |session: &SessionId| {
                let transcript = uuid::Uuid::new_v4().to_string();
                rows(
                    "INSERT INTO app_settings (id, value_json) VALUES ('capture_lifecycle_pending:' || ?, ?)",
                    vec![
                        json!(session),
                        json!(
                            json!({
                                "version": 1,
                                "sessionId": session,
                                "transcriptId": transcript,
                                "retainAudio": true,
                                "startedAt": 1000,
                            })
                            .to_string()
                        ),
                    ],
                );
                rows(
                    "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, 1000)",
                    vec![json!(transcript), json!(session)],
                );
                record(session, "audio-recovery/1000-0-1000-0.mp3");
            };
            if saved {
                record(&note, "audio.wav");
                resend::sent(&note, resend::SAVED_AUDIO);
            } else {
                interrupt(&note);
                resend::sent(&note, "1000-0-1000-0.mp3");
            }
            let two_pieces = matches!(locks, Locks::AsFirstOfTwoSaves | Locks::DuringSecondOfTwo);
            if two_pieces {
                record(&note, "audio-recovery/1000-1000-2000-1000.mp3");
            }
            resend::hold(&runtime, &note);
            uploads.update(cx, |uploads, cx| {
                uploads.offer_retry(&runtime, note.clone(), cx)
            });
            let retry = format!("transcription-retry-{}", note.0);
            let offered = |cx: &mut gpui::TestAppContext| {
                cx.read(|cx| crate::application::toasts::is_showing(&retry, cx))
            };
            wait_until(cx, offered);
            let press = |cx: &mut gpui::TestAppContext| {
                cx.update(|cx| {
                    cx.update_window(fixture.main_window, |_, window, cx| {
                        crate::application::toasts::trigger_action(&retry, window, cx)
                    })
                    .unwrap()
                })
            };
            let set_locked = |locked: bool, cx: &mut gpui::TestAppContext| {
                rows(
                    "UPDATE sessions SET locked = ? WHERE id = ?",
                    vec![json!(i64::from(locked)), json!(note)],
                );
                cx.update(|cx| lock::note_lock_changed(note.clone(), locked, cx));
            };
            let requests = || provider.requests.load(Ordering::SeqCst);
            match locks {
                Locks::BeforeRetry => {
                    set_locked(true, cx);
                    assert!(press(cx));
                }
                Locks::DuringRetry | Locks::StillLoading => {
                    let (release, held) = tokio::sync::oneshot::channel::<()>();
                    let _ = runtime
                        .submit(move |_| async move {
                            let _ = held.await;
                            Ok(())
                        })
                        .unwrap();
                    if locks == Locks::StillLoading {
                        cx.update(|cx| cx.set_global(lock::AppLock::default()));
                    }
                    assert!(press(cx));
                    if locks == Locks::DuringRetry {
                        cx.update(|cx| lock::note_lock_changed(note.clone(), true, cx));
                    }
                    drop(release);
                }
                Locks::BehindAnotherRecovery => {
                    let other = futures::executor::block_on(
                        runtime.create_note("Earlier".into()).unwrap().receive(),
                    )
                    .unwrap()
                    .summary
                    .id;
                    interrupt(&other);
                    cx.update(|cx| lock::resume_deferred_recovery(other, cx));
                    wait_until(cx, |_| requests() == 1);
                    assert!(press(cx));
                    wait_until(cx, |cx| cx.read(|cx| lock::recovering(&note, cx)));
                    set_locked(true, cx);
                    provider.answer.store(true, Ordering::SeqCst);
                }
                Locks::AfterSending => {
                    assert!(press(cx));
                    wait_until(cx, |_| requests() == 1);
                    set_locked(true, cx);
                    provider.answer.store(true, Ordering::SeqCst);
                }
                Locks::AsFirstOfTwoSaves => {
                    rows(
                        "CREATE TRIGGER lock_note AFTER UPDATE OF words_json ON transcripts WHEN NEW.words_json LIKE '%transcribed%' BEGIN UPDATE sessions SET locked = 1 WHERE id = NEW.session_id; END",
                        Vec::new(),
                    );
                    assert!(press(cx));
                    wait_until(cx, |_| requests() == 1);
                    cx.update(|cx| lock::note_lock_changed(note.clone(), true, cx));
                    provider.answer.store(true, Ordering::SeqCst);
                }
                Locks::DuringSecondOfTwo => {
                    assert!(press(cx));
                    wait_until(cx, |_| requests() == 1);
                    provider.answer_one.store(true, Ordering::SeqCst);
                    wait_until(cx, |_| requests() == 2);
                    set_locked(true, cx);
                    provider.answer.store(true, Ordering::SeqCst);
                }
            }
            let waits_for_retry = |cx: &mut gpui::TestAppContext| {
                wait_until(cx, |cx| {
                    !cx.read(|cx| lock::recovering(&note, cx))
                        && !uploads.read_with(cx, |uploads, _| uploads.retrying(&note))
                });
                assert_eq!(
                    rows(
                        "SELECT id FROM app_settings WHERE id = 'capture_retry:' || ?",
                        vec![json!(note)]
                    )
                    .len(),
                    1,
                    "saved {saved}, {locks:?}"
                );
            };
            waits_for_retry(cx);
            wait_until(cx, offered);
            let sent = requests();
            assert_eq!(
                sent,
                match locks {
                    Locks::BeforeRetry | Locks::DuringRetry | Locks::StillLoading => 0,
                    Locks::BehindAnotherRecovery
                    | Locks::AfterSending
                    | Locks::AsFirstOfTwoSaves => 1,
                    Locks::DuringSecondOfTwo => 2,
                }
            );
            if two_pieces {
                rows("DROP TRIGGER IF EXISTS lock_note", Vec::new());
            }
            if locks == Locks::StillLoading {
                cx.update(|cx| lock::install_for_test(runtime.clone(), Default::default(), cx));
            }
            set_locked(false, cx);
            waits_for_retry(cx);
            assert_eq!(requests(), sent, "saved {saved}, {locks:?}");
            provider.answer.store(true, Ordering::SeqCst);
            assert!(press(cx), "saved {saved}, {locks:?}");
            wait_until(cx, |_| {
                rows(
                    "SELECT t.id FROM transcripts t, json_each(t.words_json) word WHERE t.session_id = ? AND t.deleted_at IS NULL AND word.value LIKE '%transcribed%'",
                    vec![json!(note)],
                )
                .len()
                    == 1 + usize::from(two_pieces)
            });
            wait_until(cx, |cx| {
                !cx.read(|cx| lock::recovering(&note, cx))
                    && !uploads.read_with(cx, |uploads, _| {
                        uploads.retrying(&note) || uploads.running(&note)
                    })
            });
            assert_eq!(requests(), sent + 1, "saved {saved}, {locks:?}");
            assert!(!futures::executor::block_on(resend::waiting(&runtime, &note)).unwrap());

            for window in [fixture.main_window, fixture.detached_window] {
                let _ =
                    cx.update(|cx| cx.update_window(window, |_, window, _| window.remove_window()));
            }
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn retry_stays_available_when_the_recording_service_has_stopped(cx: &mut gpui::TestAppContext) {
        use crate::meeting::{capture::CaptureService, resend, upload::Uploads};

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let fixture = open_app_with_detached_note(cx);
        let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
        let profile = tempfile::tempdir().unwrap();
        let (stopped, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: profile.path().join("stopped.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(stopped.shutdown()).unwrap();
        let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
        let capture = CaptureService::spawn(
            stopped,
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(super::super::ProfileStorage {
                root: profile.path().to_path_buf(),
                vault,
            }),
            Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
        )
        .unwrap();
        wait_until(cx, |_| {
            matches!(capture.audio_path(note.clone()), Err(ServiceError::Closed))
        });
        let uploads = cx.update(|cx| {
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture;
            Uploads::global(cx)
        });

        resend::sent(&note, resend::SAVED_AUDIO);
        resend::hold(&runtime, &note);
        uploads.update(cx, |uploads, cx| uploads.retry(&runtime, note.clone(), cx));
        assert!(uploads.read_with(cx, |uploads, _| uploads.retrying(&note)));
        let offered = format!("transcription-retry-{}", note.0);
        wait_until(cx, |cx| {
            !uploads.read_with(cx, |uploads, _| uploads.retrying(&note))
                && cx.read(|cx| crate::application::toasts::is_showing(&offered, cx))
        });
        assert!(uploads.read_with(cx, |uploads, _| uploads.job(&note).is_none()));
        resend::forget(&note);
        wait_until(cx, |_| {
            futures::executor::block_on(resend::waiting(&runtime, &note)).unwrap()
        });

        for window in [fixture.main_window, fixture.detached_window] {
            let _ = cx.update(|cx| cx.update_window(window, |_, window, _| window.remove_window()));
        }
        let _ = futures::executor::block_on(fixture.runtime.shutdown());
    }

    #[gpui::test]
    fn a_retry_that_fails_waits_to_be_pressed_again(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::AtomicBool;

        use crate::{
            application::lock,
            meeting::{resend, upload::Uploads},
        };

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for (keyed, two_pieces) in [(false, false), (true, false), (true, true)] {
            let fixture = open_app_with_detached_note(cx);
            let (note, runtime) = (fixture.session_id.clone(), fixture.runtime.clone());
            let provider = held_transcriber();
            provider.answer.store(!two_pieces, Ordering::SeqCst);
            provider
                .refuse
                .store(keyed && !two_pieces, Ordering::SeqCst);
            let rows = |sql: &'static str, params: Vec<Value>| {
                futures::executor::block_on(
                    runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), params)
                                .await
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            let transcript = uuid::Uuid::new_v4().to_string();
            for (key, value) in [
                ("current_stt_provider".to_owned(), json!("deepgram")),
                ("current_stt_model".to_owned(), json!("nova-3")),
                (
                    "ai_provider:stt:deepgram".to_owned(),
                    json!({ "base_url": provider.url }),
                ),
                (
                    format!("capture_lifecycle_pending:{}", note.0),
                    json!({
                        "version": 1,
                        "sessionId": note,
                        "transcriptId": transcript,
                        "retainAudio": true,
                        "startedAt": 1000,
                    }),
                ),
            ] {
                rows(
                    "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?, ?)",
                    vec![json!(key), json!(value.to_string())],
                );
            }
            rows(
                "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, 1000)",
                vec![json!(transcript), json!(note)],
            );
            install_capture(
                &fixture,
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                cx,
            );
            let has_key = Arc::new(AtomicBool::new(keyed));
            let stored = has_key.clone();
            let uploads = cx.update(|cx| {
                cx.set_global(crate::meeting::config::ProviderServices {
                    runtime: runtime.clone(),
                    api_url: provider.url.clone(),
                    cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
                    local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
                    on_device: Arc::new(|| Box::pin(async { Default::default() })),
                    secret: Arc::new(move |_, _| {
                        let key = stored.load(Ordering::SeqCst).then(|| "fixture-key".into());
                        Box::pin(async move { Ok(key) })
                    }),
                    secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                    subscription_coordinator: Default::default(),
                    antigravity: None,
                });
                Uploads::global(cx)
            });
            wait_until(cx, |cx| cx.read(lock::note_lock_known));
            let vault = cx.read(|cx| cx.global::<crate::meeting::MeetingServices>().vault.clone());
            let audio = crate::meeting::retention::session_directory(&vault, &note)
                .unwrap()
                .join("audio-recovery/1000-0-1000-0.mp3");
            std::fs::create_dir_all(audio.parent().unwrap()).unwrap();
            let mut wav = hound::WavWriter::create(
                &audio,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for sample in 0..32_000 {
                wav.write_sample((sample % 64 - 32) as i16 * 256).unwrap();
            }
            wav.finalize().unwrap();
            if two_pieces {
                std::fs::copy(&audio, audio.with_file_name("1000-1000-2000-1000.mp3")).unwrap();
            }

            resend::sent(&note, "1000-0-1000-0.mp3");
            resend::hold(&runtime, &note);
            let requests = || provider.requests.load(Ordering::SeqCst);
            let retry = |cx: &mut gpui::TestAppContext| {
                uploads.update(cx, |uploads, cx| uploads.retry(&runtime, note.clone(), cx));
                if !provider.answer.load(Ordering::SeqCst) {
                    wait_until(cx, |_| requests() == 1);
                    provider.answer_one.store(true, Ordering::SeqCst);
                    wait_until(cx, |_| requests() == 2);
                    provider.refuse.store(true, Ordering::SeqCst);
                    provider.answer.store(true, Ordering::SeqCst);
                }
                wait_until(cx, |cx| {
                    !cx.read(|cx| lock::recovering(&note, cx))
                        && !uploads.read_with(cx, |uploads, _| uploads.retrying(&note))
                });
            };
            retry(cx);
            let sent = requests();
            assert_eq!(sent, usize::from(keyed) + usize::from(two_pieces));
            assert_eq!(
                rows(
                    "SELECT id FROM app_settings WHERE id = 'capture_retry:' || ?",
                    vec![json!(note)]
                )
                .len(),
                1,
                "keyed {keyed}, two pieces {two_pieces}"
            );
            wait_until(cx, |cx| {
                cx.read(|cx| {
                    crate::application::toasts::is_showing(
                        &format!("transcription-retry-{}", note.0),
                        cx,
                    )
                })
            });

            assert!(
                !cx.read(|cx| {
                    crate::application::toasts::is_showing(
                        &crate::application::recovery_toast_id(&note),
                        cx,
                    )
                }),
                "a failed Retry must not promise to send the audio at the next launch"
            );
            wait_until(cx, |cx| {
                cx.read(|cx| {
                    crate::application::toasts::is_showing(
                        if keyed {
                            "Interrupted recording recovery failed: Authentication failed. Please check your API key in settings."
                        } else {
                            "Interrupted recording recovery failed: Your transcription provider needs an API key. Add it in Settings."
                        },
                        cx,
                    )
                })
            });

            has_key.store(true, Ordering::SeqCst);
            provider.refuse.store(false, Ordering::SeqCst);
            resend::forget(&note);
            cx.update(|cx| lock::resume_deferred_recovery(note.clone(), cx));
            wait_until(cx, |cx| !cx.read(|cx| lock::recovering(&note, cx)));
            assert_eq!(requests(), sent, "keyed {keyed}, two pieces {two_pieces}");

            retry(cx);
            assert_eq!(
                requests(),
                sent + 1,
                "keyed {keyed}, two pieces {two_pieces}"
            );
            assert_eq!(
                rows(
                    "SELECT t.id FROM transcripts t, json_each(t.words_json) word WHERE t.session_id = ? AND t.deleted_at IS NULL AND word.value LIKE '%transcribed%'",
                    vec![json!(note)],
                )
                .len(),
                1 + usize::from(two_pieces)
            );
            assert!(!futures::executor::block_on(resend::waiting(&runtime, &note)).unwrap());

            for window in [fixture.main_window, fixture.detached_window] {
                let _ =
                    cx.update(|cx| cx.update_window(window, |_, window, _| window.remove_window()));
            }
            let _ = futures::executor::block_on(fixture.runtime.shutdown());
        }
    }

    #[gpui::test]
    fn the_menu_bar_drops_events_that_home_leaves_out(cx: &mut gpui::TestAppContext) {
        use anlg_db_app::IgnoredCalendarItemKind::{Events, Series};

        let fixture = open_app_with_detached_note(cx);
        let execute = |sql: &'static str, params: Vec<Value>| {
            futures::executor::block_on(
                fixture
                    .runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };
        let shows = |expected: &[&str], cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_secs(1));
                let model = cx.read(|cx| fixture.app_entity.read(cx).tray_model(cx));
                let agenda = model
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        crate::platform::tray::TrayItem::Item { id, .. } => {
                            id.strip_prefix("anlg_tray_agenda_")
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let countdown = model
                    .title
                    .as_deref()
                    .and_then(|title| title.split(" • ").next());
                let next = expected.first().and_then(|id| id.split('-').next());
                agenda == expected && countdown == next
            });
        };
        let ignore = |kind, id: &'static str, cx: &mut gpui::TestAppContext| {
            fixture.app_entity.update(cx, |app, cx| {
                app.workspace.update(cx, |workspace, cx| {
                    workspace.handle_note(&crate::workspace::OpenNote::Ignore(kind, id.into()), cx)
                })
            });
        };

        for (id, series, minutes, link, attendance) in [
            ("Errand", "", 30, "", "accepted"),
            ("Invite", "", 40, "https://meet.example/invite", "pending"),
            (
                "Sync-1",
                "sync",
                50,
                "https://meet.example/sync",
                "accepted",
            ),
            (
                "Sync-2",
                "sync",
                60,
                "https://meet.example/sync",
                "accepted",
            ),
            ("Review", "", 70, "https://meet.example/review", "accepted"),
        ] {
            execute(
                "INSERT INTO events(id,title,tracking_id_event,recurrence_series_id,meeting_link,attendance_json,started_at,ended_at)
                 VALUES (?1,?2,?1,?3,?4,?5,strftime('%Y-%m-%dT%H:%M:%SZ','now',?6),
                     strftime('%Y-%m-%dT%H:%M:%SZ','now',?6,'+5 minutes'))",
                vec![
                    json!(id),
                    json!(id.split('-').next()),
                    json!(series),
                    json!(link),
                    json!(json!({ "self_status": attendance }).to_string()),
                    json!(format!("+{minutes} minutes")),
                ],
            );
        }
        shows(&["Sync-1", "Sync-2", "Review"], cx);

        ignore(Events, "Sync-1", cx);
        shows(&["Sync-2", "Review"], cx);
        ignore(Series, "sync", cx);
        shows(&["Review"], cx);
        ignore(Events, "Review", cx);
        shows(&[], cx);

        execute(
            "INSERT INTO app_settings(id,value_json) VALUES ('home_upcoming_meetings_only','false')",
            vec![],
        );
        shows(&["Errand"], cx);
        execute(
            "INSERT INTO sessions(id,title,event_id) VALUES ('invite-note','Invite','Invite')",
            vec![],
        );
        shows(&["Errand", "Invite"], cx);

        close(fixture, cx);
    }

    #[gpui::test]
    fn an_unreadable_event_title_does_not_freeze_the_menu_bar(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let execute = |sql: &str| {
            let reply = fixture.runtime.read_rows(sql.into(), vec![]).unwrap();
            futures::executor::block_on(reply.receive()).unwrap()
        };
        let shows = |expected: &[&str], cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_secs(1));
                let model = cx.read(|cx| fixture.app_entity.read(cx).tray_model(cx));
                let countdown = model
                    .title
                    .as_deref()
                    .and_then(|title| title.split(" • ").next());
                let agenda = model.items.iter().filter_map(|item| match item {
                    crate::platform::tray::TrayItem::Item { id, label, .. } => id
                        .starts_with("anlg_tray_agenda_")
                        .then(|| label.split(" · ").next().unwrap()),
                    _ => None,
                });
                agenda.eq(expected.iter().copied()) && countdown == expected.first().copied()
            });
        };
        execute(
            "INSERT INTO events(id,title,meeting_link,started_at,ended_at)
             SELECT value,value,'https://meet.example/'||value,
                 strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+1)||' hours'),
                 strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+2)||' hours')
             FROM json_each('[\"Standup\",\"Planning\",\"Review\"]')",
        );
        shows(&["Standup", "Planning", "Review"], cx);
        execute(
            "UPDATE events SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id='Planning'",
        );
        shows(&["Standup", "Planning \u{fffd}", "Review"], cx);
        execute("DELETE FROM events WHERE id='Review'");
        for title in (1..=10).map(|n| format!("회의 {n}")) {
            execute(&format!(
                "UPDATE events SET title='{title}' WHERE id='Standup'"
            ));
            shows(&[&title, "Planning \u{fffd}"], cx);
        }

        close(fixture, cx);
    }

    #[gpui::test]
    fn unreadable_event_people_or_link_do_not_freeze_the_menu_bar(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        let execute = |sql: &str| {
            let reply = fixture.runtime.read_rows(sql.into(), vec![]).unwrap();
            futures::executor::block_on(reply.receive()).unwrap()
        };
        let shows = |expected: &[&str], cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_secs(1));
                let model = cx.read(|cx| fixture.app_entity.read(cx).tray_model(cx));
                let countdown = model
                    .title
                    .as_deref()
                    .and_then(|title| title.split(" • ").next());
                let agenda = model.items.iter().filter_map(|item| match item {
                    crate::platform::tray::TrayItem::Item { id, label, .. } => id
                        .starts_with("anlg_tray_agenda_")
                        .then(|| label.split(" · ").next().unwrap()),
                    _ => None,
                });
                agenda.eq(expected.iter().copied()) && countdown == expected.first().copied()
            });
        };
        execute(
            r#"INSERT INTO events(id,title,meeting_link,participants_json,started_at,ended_at)
               SELECT value,value,iif(key=0,'','https://meet.example/'||value),
                   '[{"email":"sam@example.test"}]',
                   strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+1)||' hours'),
                   strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+2)||' hours')
               FROM json_each('["Planning","Review","Standup"]')"#,
        );
        shows(&["Planning", "Review", "Standup"], cx);
        execute("UPDATE events SET participants_json=CAST(x'5bff5d' AS TEXT) WHERE id='Planning'");
        execute(
            "UPDATE events SET meeting_link=CAST(CAST(meeting_link AS BLOB) || x'ff' AS TEXT) WHERE id='Review'",
        );
        for rename in 0..10 {
            let title = format!("Daily {rename}");
            execute(&format!(
                "UPDATE events SET title='{title}' WHERE id='Standup'"
            ));
            shows(&["Planning", "Review", &title], cx);
        }
        cx.update_window(fixture.main_window, |_, window, cx| {
            fixture.app_entity.update(cx, |app, cx| {
                app.lifecycle_action(TrayAction::Agenda("Review".into()), window, cx)
            })
        })
        .unwrap();
        assert_eq!(cx.opened_url(), None);

        close(fixture, cx);
    }

    #[gpui::test]
    fn a_solo_event_joins_the_menu_bar_only_while_its_people_are_unreadable(
        cx: &mut gpui::TestAppContext,
    ) {
        let fixture = open_app_with_detached_note(cx);
        let execute = |sql: &str| run_sql(&fixture.runtime, sql.into());
        let shows = |expected: &[&str], cx: &mut gpui::TestAppContext| {
            wait_until(cx, |cx| {
                cx.executor().advance_clock(Duration::from_secs(1));
                cx.read(|cx| {
                    let schedule = &fixture.app_entity.read(cx).lifecycle.schedule;
                    schedule
                        .iter()
                        .map(|event| &*event.title)
                        .eq(expected.iter().copied())
                })
            });
        };
        execute(
            r#"INSERT INTO events(id,title,participants_json,started_at,ended_at)
               SELECT key,key,value,strftime('%Y-%m-%dT%H:%M:%SZ','now','+1 hour'),
                   strftime('%Y-%m-%dT%H:%M:%SZ','now','+2 hours')
               FROM json_each('{"Focus":[{"email":"me@example.test","is_current_user":true}],
                   "Team":[{"email":"sam@example.test"}]}')"#,
        );
        shows(&["Team"], cx);
        execute(
            "UPDATE events SET participants_json=CAST(CAST(participants_json AS BLOB) || x'ff' AS TEXT) WHERE id='Focus'",
        );
        shows(&["Focus", "Team"], cx);
        execute("UPDATE events SET participants_json='[]' WHERE id='Focus'");
        shows(&["Team"], cx);

        close(fixture, cx);
    }

    #[gpui::test]
    fn a_link_with_a_capital_scheme_opens_from_either_window(cx: &mut gpui::TestAppContext) {
        let fixture = open_app_with_detached_note(cx);
        for (editor, link, opened) in [
            (
                &fixture.main_memo,
                "HTTPS://Example.test/Memo?Page=Two#Top",
                "https://Example.test/Memo?Page=Two#Top",
            ),
            (
                &fixture.main_summary,
                "Http://Example.test/Summary?Page=Two#Top",
                "http://Example.test/Summary?Page=Two#Top",
            ),
            (
                &fixture.detached_memo,
                "HTTPS://Example.test/Window?Page=Two#Top",
                "https://Example.test/Window?Page=Two#Top",
            ),
        ] {
            editor.update(cx, |_, cx| {
                cx.emit(crate::contracts::EditorEvent::OpenLink(link.into()))
            });
            cx.run_until_parked();
            assert_eq!(cx.opened_url().as_deref(), Some(opened));
        }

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
        change_title_elsewhere(&fixture, "Renamed elsewhere");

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
