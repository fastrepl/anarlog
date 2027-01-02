pub mod apps;
pub mod detect;
pub mod notify;

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anlg_notification_interface::{
    Notification, NotificationAction, NotificationContext, NotificationSource,
};
use chrono::Utc;
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, AppContext, Context, EventEmitter, Global, Subscription, Task, WeakEntity, Window,
};
use serde_json::{Value, json};

use self::{
    apps::{MicApp, NearbyEvent},
    detect::Detection,
    notify::{Prefs, ReminderEvent, Reminders, Step},
};
use crate::{
    meeting::{
        MeetingServices,
        capture::Phase,
        live::{LiveState, SessionMode},
        schedule::{
            apps::TEAMS_CALL_ASSERTION,
            auto_stop::{CALL_POLL, CallWatch},
        },
    },
    platform::notifications::{Action, NotificationAdapter, Notifications},
    product::settings::{self, Snapshot},
};

const REMINDER_INTERVAL: Duration = Duration::from_secs(30);
const SYNC_POLL: Duration = Duration::from_secs(2);
const TEAMS: &str = "com.microsoft.teams2";

#[derive(Clone, Debug)]
pub enum Signal {
    MicStarted(Vec<MicApp>),
    MicStopped(Vec<MicApp>),
    Sleep(bool),
    Notification(String, Action),
}

pub type Sink = Arc<dyn Fn(Signal) + Send + Sync>;

pub trait Platform: Send + Sync {
    fn start(&self, sink: Sink);
    fn show(&self, notification: &Notification) -> Result<()>;
    fn clear(&self);
    fn do_not_disturb(&self) -> bool;
    fn play(&self, sound: &'static str);
    fn request_attention(&self);
    fn open_url(&self, url: &str) -> Result<()>;
    fn installed_apps(&self) -> Vec<MicApp>;
    fn screen_unlocked(&self) -> bool {
        crate::platform::os::screen_unlocked()
    }
    fn using_mic(&self, id: &str) -> bool {
        !id.is_empty()
            && id != format!("pid:{}", std::process::id())
            && !std::env::current_exe().is_ok_and(|path| path.as_os_str() == id)
            && anlg_detect::list_mic_using_apps()
                .is_ok_and(|apps| apps.iter().any(|app| app.id == id))
    }
    fn reports_teams_calls(&self) -> bool {
        cfg!(target_os = "macos")
    }
    fn on_teams_call(&self) -> Option<bool> {
        let apps = anlg_detect::list_apps_holding_power_assertion(TEAMS_CALL_ASSERTION).ok()?;
        Some(apps.iter().any(|app| app.id == TEAMS))
    }
}

pub struct Installed(pub Arc<dyn Platform>);
impl Global for Installed {}

struct Handle(WeakEntity<MeetingAutomation>);
impl Global for Handle {}

struct Shown(Arc<dyn Platform>);

impl NotificationAdapter for Shown {
    fn show(&mut self, notification: &Notification) -> Result<()> {
        self.0.show(notification)
    }
}

#[derive(Clone, Debug)]
pub enum Observed {
    MicDetected {
        key: String,
        apps: Vec<MicApp>,
    },
    MicStopped(Vec<MicApp>),
    Sleep(bool),
    Notification {
        key: String,
        action: Action,
        context: Option<NotificationContext>,
    },
}

#[derive(Clone, Debug)]
pub enum Request {
    ShowMain,
    AskToRecord { key: String, app: MicApp },
    OpenSession { session: SessionId, listen: bool },
    StartMissedByLock,
    NewMeeting(Vec<String>),
    OpenSettings(&'static str),
    Stop(SessionId),
}

pub struct MeetingAutomation {
    runtime: RuntimeHandle,
    platform: Option<Arc<dyn Platform>>,
    notifications: Option<Notifications<Shown>>,
    preferences: Option<Arc<Snapshot>>,
    detection: Detection,
    detection_timer: Option<Task<()>>,
    teams_watch: Option<Task<()>>,
    new_teams_call_confirmed: bool,
    reminders: Reminders,
    prompting: bool,
    offered: bool,
    triggers: Vec<String>,
    triggers_for: Option<SessionId>,
    live: Option<SessionId>,
    window_active: bool,
    viewer: Option<Arc<str>>,
    cloudsync: Option<(Arc<str>, Task<()>)>,
    profile: Option<PathBuf>,
    installed: Option<Arc<[MicApp]>>,
    on_mic: Vec<MicApp>,
    recording: bool,
    held_mic: Vec<String>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Observed> for MeetingAutomation {}
impl EventEmitter<Request> for MeetingAutomation {}

impl MeetingAutomation {
    pub fn new(
        runtime: RuntimeHandle,
        profile: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let platform = cx
            .try_global::<Installed>()
            .map(|installed| installed.0.clone());
        let handle = Handle(cx.entity().downgrade());
        cx.set_global(handle);
        let mut subscriptions = vec![cx.observe_window_activation(window, |this, window, _| {
            this.window_active = window.is_window_active();
        })];
        if let Some(live) = LiveState::global(cx) {
            subscriptions.push(cx.observe(&live, |this, live, cx| {
                let live = live.read(cx).current().filter(|live| live.live());
                let recording = live.is_some_and(|live| live.mode == SessionMode::Active);
                if std::mem::replace(&mut this.recording, recording) && !recording {
                    this.held_mic = this.on_mic.iter().map(|app| app.id.clone()).collect();
                }
                let live = live.map(|live| live.session.clone());
                if live == this.live {
                    return;
                }
                if this.live.is_none()
                    && let Some(platform) = &this.platform
                {
                    platform.clear();
                }
                if live.is_none() && (this.triggers_for.is_none() || this.triggers_for == this.live)
                {
                    this.triggers.clear();
                    this.triggers_for = None;
                }
                this.own_triggers(live.clone());
                this.live = live;
            }));
        }
        let mut tasks = Vec::new();
        if let Some(platform) = &platform {
            let (send, mut signals) = mpsc::unbounded();
            platform.start(Arc::new(move |signal| {
                let _ = send.unbounded_send(signal);
            }));
            let apps = crate::meeting::schedule::apps::installed(cx);
            tasks.push(cx.spawn(async move |this, cx| {
                if let Some(apps) = apps {
                    match cx
                        .background_spawn(async move { apps.mic_apps().await })
                        .await
                    {
                        Ok(on_mic) => {
                            this.update(cx, |this, cx| {
                                this.held_mic = on_mic.iter().map(|app| app.id.clone()).collect();
                                this.add_on_mic(on_mic, cx)
                            })
                            .ok();
                        }
                        Err(error) => tracing::warn!(%error, "failed to read microphone usage"),
                    }
                }
                while let Some(signal) = signals.next().await {
                    if this.update(cx, |this, cx| this.signal(signal, cx)).is_err() {
                        break;
                    }
                }
            }));
            tasks.push(cx.spawn(async move |this, cx| {
                loop {
                    let reminders = this.update(cx, |this, _| this.reminder_query());
                    match reminders {
                        Ok(Some(reply)) => {
                            let events = async { reply?.receive().await }.await;
                            let _ = this.update(cx, |this, cx| match events {
                                Ok(events) => this.remind(&events, cx),
                                Err(error) => tracing::warn!(%error, "event reminders failed"),
                            });
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                    cx.background_executor().timer(REMINDER_INTERVAL).await;
                }
            }));
        }
        Self {
            runtime,
            notifications: platform
                .clone()
                .map(|platform| Notifications::new(Shown(platform))),
            platform,
            preferences: None,
            detection: Detection::default(),
            detection_timer: None,
            teams_watch: None,
            new_teams_call_confirmed: false,
            reminders: Reminders::default(),
            prompting: false,
            offered: false,
            triggers: Vec::new(),
            triggers_for: None,
            live: None,
            window_active: window.is_window_active(),
            viewer: None,
            cloudsync: None,
            profile,
            installed: None,
            on_mic: Vec::new(),
            recording: false,
            held_mic: Vec::new(),
            _tasks: tasks,
            _subscriptions: subscriptions,
        }
    }

    pub fn global(cx: &App) -> Option<gpui::Entity<Self>> {
        cx.try_global::<Handle>()?.0.upgrade()
    }

    pub fn set_preferences(&mut self, snapshot: Arc<Snapshot>) {
        self.preferences = Some(snapshot);
    }

    pub fn prefs(&self) -> Prefs<'_> {
        Prefs(self.preferences.as_deref())
    }

    fn add_on_mic(&mut self, apps: Vec<MicApp>, cx: &mut Context<Self>) {
        for app in apps {
            if !self.on_mic.iter().any(|on| on.id == app.id) {
                self.on_mic.push(app);
            }
        }
        cx.notify();
    }

    pub fn app_on_mic(&self) -> Option<&MicApp> {
        let policy = self.prefs().detection();
        self.on_mic
            .iter()
            .find(|app| policy.enabled && policy.tracks(&app.id))
    }

    pub(crate) fn watch_open_note(&mut self, cx: &mut Context<Self>) {
        if !self.offered && self.prefs().auto_start_open_note() && !self.on_mic.is_empty() {
            let policy = self.prefs().detection();
            self.detection
                .mic_started(&self.on_mic, &policy, cx.background_executor().now());
            if self.detection_timer.is_none() {
                self.schedule_detection(cx);
            }
        }
    }

    pub(crate) fn reminder_platform(&self, id: &str) -> Option<Arc<dyn Platform>> {
        let prefs = self.prefs();
        if prefs.auto_start_open_note()
            && prefs.detection().tracks(id)
            && self.on_mic.iter().any(|app| app.id == id)
        {
            self.platform.clone()
        } else {
            None
        }
    }

    pub(crate) fn held_mic_since_recording(&self, id: &str) -> bool {
        self.held_mic.iter().any(|held| held == id)
    }

    pub fn trigger_apps(&self) -> &[String] {
        &self.triggers
    }

    fn notification_source_kind(source: Option<&NotificationSource>) -> &'static str {
        match source {
            Some(NotificationSource::CalendarEvent { .. }) => "calendar_event",
            Some(NotificationSource::Session { .. }) => "session",
            Some(NotificationSource::MicDetected { .. }) => "mic_detected",
            None => "unknown",
        }
    }

    pub fn show(&mut self, notification: Notification) -> Result<bool> {
        let source_type = Self::notification_source_kind(notification.source.as_ref());
        let is_persistent = notification.is_persistent();
        let has_options = notification
            .options
            .as_ref()
            .is_some_and(|options| !options.is_empty());
        let notifications = self
            .notifications
            .as_mut()
            .ok_or_else(|| ServiceError::Unsupported("Notifications are not installed".into()))?;
        let shown = notifications.show(notification, Instant::now())?;
        if shown {
            crate::telemetry::track(
                "notification_shown",
                &[
                    ("source_type", json!(source_type)),
                    ("is_persistent", json!(is_persistent)),
                    ("has_options", json!(has_options)),
                ],
            );
        }
        Ok(shown)
    }

    pub fn play_completion_sound(&self) {
        if let (Some(platform), Some(sound)) = (&self.platform, self.prefs().completion_sound()) {
            platform.play(sound);
        }
    }

    fn post(&mut self, notification: Notification) {
        if let Err(error) = self.show(notification) {
            tracing::warn!(%error, "notification not shown");
        }
    }

    fn signal(&mut self, signal: Signal, cx: &mut Context<Self>) {
        match signal {
            Signal::MicStarted(apps) => {
                let policy = self.prefs().detection();
                self.detection
                    .mic_started(&apps, &policy, cx.background_executor().now());
                self.schedule_detection(cx);
                self.add_on_mic(apps, cx);
            }
            Signal::MicStopped(apps) => {
                self.on_mic
                    .retain(|on| apps.iter().all(|app| app.id != on.id));
                self.held_mic
                    .retain(|id| apps.iter().all(|app| app.id != *id));
                if self.app_on_mic().is_none() {
                    self.offered = false;
                }
                cx.notify();
                self.detection.mic_stopped(&apps);
                self.schedule_detection(cx);
                cx.emit(Observed::MicStopped(apps));
            }
            Signal::Sleep(asleep) => {
                cx.emit(Observed::Sleep(asleep));
                if asleep && let Some(session) = self.capturing(cx) {
                    cx.emit(Request::Stop(session));
                }
            }
            Signal::Notification(key, action) => self.notification_action(key, action, cx),
        }
    }

    fn schedule_detection(&mut self, cx: &mut Context<Self>) {
        let Some(deadline) = self.detection.next_deadline() else {
            self.detection_timer = None;
            return;
        };
        let platform = self.platform.clone();
        self.detection_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(deadline.saturating_duration_since(cx.background_executor().now()))
                .await;
            let respect = this
                .update(cx, |this, _| this.prefs().detection().respect_dnd)
                .unwrap_or(false);
            let dnd = match platform.filter(|_| respect) {
                Some(platform) => {
                    cx.background_spawn(async move { platform.do_not_disturb() })
                        .await
                }
                None => false,
            };
            let _ = this.update(cx, |this, cx| {
                let policy = this.prefs().detection();
                for app in this
                    .detection
                    .due(cx.background_executor().now(), &policy, || dnd)
                {
                    if app.id == TEAMS {
                        this.watch_teams_call(cx);
                    }
                    this.mic_detected(uuid::Uuid::new_v4().to_string(), vec![app], cx);
                }
                this.schedule_detection(cx);
            });
        }));
    }

    fn prompts_for_teams(&self) -> bool {
        self.prefs().allows("notification_detect") && self.prefs().detection().tracks(TEAMS)
    }

    fn watch_teams_call(&mut self, cx: &mut Context<Self>) {
        let platform = self.platform.clone();
        let Some(platform) = platform.filter(|platform| platform.reports_teams_calls()) else {
            return;
        };
        self.teams_watch = Some(cx.spawn(async move |this, cx| {
            let teams = [TEAMS.to_owned()];
            let mut watch = CallWatch::default();
            let mut ended = false;
            loop {
                if !this
                    .update(cx, |this, _| this.prompts_for_teams())
                    .unwrap_or(false)
                {
                    return;
                }
                let platform = platform.clone();
                let on_call = cx
                    .background_spawn(async move { platform.on_teams_call() })
                    .await;
                let now = cx.background_executor().now();
                if let Some(on_call) = on_call {
                    let calls = if on_call { &teams[..] } else { &[] };
                    let changes = watch.observe(calls, now);
                    if ended && !changes.started.is_empty() {
                        let _ = this.update(cx, |this, cx| this.new_teams_call(cx));
                        return;
                    }
                    ended |= !changes.ended.is_empty();
                } else if !ended {
                    watch = CallWatch::default();
                }
                if !this
                    .update(cx, |this, _| this.detection.cooling_down(TEAMS, now))
                    .unwrap_or(false)
                {
                    return;
                }
                cx.background_executor().timer(CALL_POLL).await;
            }
        }));
    }

    fn new_teams_call(&mut self, cx: &mut Context<Self>) {
        if !self.prompts_for_teams() {
            return;
        }
        let policy = self.prefs().detection();
        let (teams, others): (Vec<_>, Vec<_>) =
            self.on_mic.iter().cloned().partition(|app| app.id == TEAMS);
        if !others.iter().any(|app| policy.tracks(&app.id)) {
            self.offered = false;
        }
        self.held_mic.retain(|id| id != TEAMS);
        self.new_teams_call_confirmed = true;
        self.detection.end_cooldown(TEAMS);
        self.detection
            .mic_started(&teams, &policy, cx.background_executor().now());
        self.schedule_detection(cx);
    }

    fn capture(cx: &App) -> Option<(Phase, Option<SessionId>)> {
        let update = cx
            .try_global::<MeetingServices>()?
            .capture
            .take_update(u64::MAX);
        Some((update.phase, update.session))
    }

    fn capturing(&self, cx: &App) -> Option<SessionId> {
        match Self::capture(cx)? {
            (Phase::Listening | Phase::Loading, session) => session,
            _ => None,
        }
    }

    fn own_triggers(&mut self, session: Option<SessionId>) {
        if session.is_some() && self.triggers_for.is_some() && self.triggers_for != session {
            self.triggers.clear();
        }
        self.triggers_for = session.or(self.triggers_for.take());
    }

    fn capture_triggers(&mut self, apps: &[MicApp], cx: &App) {
        if apps.is_empty() {
            return;
        }
        let session = Self::capture(cx).and_then(|(_, session)| session);
        self.own_triggers(session.clone());
        for app in apps {
            if !self.triggers.contains(&app.id) {
                self.triggers.push(app.id.clone());
            }
        }
        if let Some(session) = session
            && let Err(error) = apps::record_source_apps(&self.runtime, session, apps.to_vec())
        {
            tracing::warn!(%error, "detected meeting apps not recorded");
        }
    }

    fn mic_detected(&mut self, key: String, detected: Vec<MicApp>, cx: &mut Context<Self>) {
        cx.emit(Observed::MicDetected {
            key: key.clone(),
            apps: detected.clone(),
        });
        if self.capturing(cx).is_some() {
            self.capture_triggers(&apps::ignorable(&detected), cx);
            return;
        }
        let automatic = self.prefs().auto_start_open_note();
        if !self.prefs().allows("notification_detect")
            || self.prompting
            || (automatic && self.offered)
        {
            return;
        }
        let Some(app) = detected
            .into_iter()
            .find(|app| self.prefs().detection().tracks(&app.id))
        else {
            return;
        };
        self.offered = true;
        if automatic {
            cx.emit(Request::AskToRecord { key, app });
        } else {
            self.ask_to_record(key, app, false, cx);
        }
    }

    pub(crate) fn ask_to_record(
        &mut self,
        key: String,
        app: MicApp,
        over_recorded_note: bool,
        cx: &mut Context<Self>,
    ) {
        let confirmed = app.id == TEAMS && std::mem::take(&mut self.new_teams_call_confirmed);
        let new_call = confirmed || over_recorded_note;
        let detected = vec![app];
        let ignorable = apps::ignorable(&detected);
        self.prompting = true;
        let nearby = (!new_call).then(|| nearby_event(&self.runtime));
        cx.spawn(async move |this, cx| {
            let nearby = async {
                match nearby {
                    Some(nearby) => nearby?.receive().await,
                    None => Ok(None),
                }
            };
            let nearby = match nearby.await {
                Ok(nearby) => nearby,
                Err(error) => {
                    tracing::warn!(%error, "nearby events unavailable");
                    None
                }
            };
            let notification = cx
                .background_spawn(async move {
                    notify::mic_detected(
                        key,
                        &detected,
                        nearby.as_ref(),
                        apps::notification_icons().as_deref(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.prompting = false;
                if this.capturing(cx).is_some() {
                    this.capture_triggers(&ignorable, cx);
                } else {
                    this.post(notification);
                }
            });
        })
        .detach();
    }

    fn reminder_query(&self) -> Option<Result<desktop_runtime::Reply<Vec<ReminderEvent>>>> {
        self.prefs()
            .allows("notification_event")
            .then(|| reminder_events(&self.runtime))
    }

    fn remind(&mut self, events: &[ReminderEvent], _: &mut Context<Self>) {
        if !self.prefs().allows("notification_event") {
            return;
        }
        for notification in self.reminders.due(events, Utc::now()) {
            self.post(notification);
        }
    }

    fn notification_action(&mut self, key: String, action: Action, cx: &mut Context<Self>) {
        let context = self
            .notifications
            .as_mut()
            .and_then(|notifications| notifications.action(&key, action, Instant::now()).ok());
        if let Some(ctx) = &context {
            let source_type = Self::notification_source_kind(ctx.source.as_ref());
            let action_name = |chosen: NotificationAction| match chosen {
                NotificationAction::JoinAndRecord => "join_and_record",
                NotificationAction::OpenMeeting => "open_meeting",
            };
            match (action, ctx.action) {
                (Action::Confirm, _) => {
                    crate::telemetry::track("collapsed_confirm", &[]);
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!("confirm")),
                        ],
                    );
                }
                (Action::Accept, Some(chosen)) => {
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!(action_name(chosen))),
                        ],
                    );
                }
                (Action::Accept, None) => {
                    crate::telemetry::track("expanded_accept", &[]);
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!("accept")),
                        ],
                    );
                }
                (Action::Option(_), Some(chosen)) => {
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!(action_name(chosen))),
                        ],
                    );
                }
                (Action::Option(option_index), None) => {
                    crate::telemetry::track("option_selected", &[]);
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!("option_selected")),
                            ("option_index", json!(option_index)),
                        ],
                    );
                }
                (Action::Dismiss, _) => {
                    crate::telemetry::track("dismiss", &[]);
                    crate::telemetry::track(
                        "notification_dismissed",
                        &[("source_type", json!(source_type))],
                    );
                }
                (Action::Timeout, _) => {
                    crate::telemetry::track("collapsed_timeout", &[]);
                    crate::telemetry::track(
                        "notification_timed_out",
                        &[("source_type", json!(source_type))],
                    );
                }
                (Action::Footer, _) => {
                    crate::telemetry::track("footer_action", &[]);
                    crate::telemetry::track(
                        "notification_actioned",
                        &[
                            ("source_type", json!(source_type)),
                            ("action", json!("footer_action")),
                        ],
                    );
                }
            }
        }
        cx.emit(Observed::Notification {
            key: key.clone(),
            action,
            context: context.clone(),
        });
        let context = context.unwrap_or(NotificationContext {
            key,
            source: None,
            action: None,
        });
        let (show_main, step) = notify::respond(action, &context);
        if show_main {
            cx.emit(Request::ShowMain);
        }
        match step {
            Step::Nothing => {}
            Step::OpenSession(session) => cx.emit(Request::OpenSession {
                session,
                listen: false,
            }),
            Step::TeamSettings => cx.emit(Request::OpenSettings("team")),
            Step::Ignore(ids) => self.ignore_apps(ids, cx),
            Step::OpenMeeting(event) => self.open_meeting(event, cx),
            Step::JoinAndRecord(event) => {
                self.listen(Some(event), Vec::new(), Some(true), true, cx)
            }
            Step::Listen {
                event,
                triggers,
                listen,
            } => self.listen(event, triggers, listen, false, cx),
        }
    }

    fn listen(
        &mut self,
        event: Option<String>,
        triggers: Vec<String>,
        listen: Option<bool>,
        join: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(event) = event else {
            cx.emit(Request::NewMeeting(triggers));
            return;
        };
        let runtime = self.runtime.clone();
        let viewer = self.viewer.clone();
        let times_gated = crate::application::lock::times_gated(cx);
        cx.spawn(async move |this, cx| {
            let result = async {
                let session = crate::workspace::calendar::open_event(
                    &runtime,
                    event.as_str().into(),
                    viewer,
                )?
                .receive()
                .await?;
                let listen = match listen {
                    Some(listen) => listen,
                    None => event_started(&runtime, event.clone())?.receive().await?,
                };
                Ok::<_, ServiceError>((session, listen))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((session, listen)) => {
                        this.bind_triggers(&session, triggers, cx);
                        let missed =
                            listen && crate::application::lock::times_gated(cx) != times_gated;
                        cx.emit(Request::OpenSession {
                            session,
                            listen: listen && !missed,
                        });
                        if missed {
                            cx.emit(Request::StartMissedByLock);
                        }
                    }
                    Err(error) => tracing::warn!(%error, "notification note not opened"),
                }
                if join {
                    this.open_meeting(event, cx);
                }
            });
        })
        .detach();
    }

    pub fn bind_triggers(&mut self, session: &SessionId, triggers: Vec<String>, cx: &App) {
        let capturing = match Self::capture(cx) {
            Some((Phase::Listening | Phase::Loading, capturing)) => capturing,
            _ => None,
        };
        let ours = capturing.as_ref() == Some(session);
        if !triggers.is_empty() && (capturing.is_none() || ours) {
            if !ours || self.triggers_for.as_ref() != Some(session) {
                self.triggers.clear();
            }
            self.triggers.retain(|app| !triggers.contains(app));
            self.triggers.extend(triggers);
            self.triggers_for = Some(session.clone());
        }
    }

    fn open_meeting(&self, event: String, cx: &mut Context<Self>) {
        let Some(platform) = self.platform.clone() else {
            return;
        };
        let reply = meeting_link(&self.runtime, event);
        cx.background_spawn(async move {
            let result = async {
                if let Some(link) = reply?.receive().await? {
                    platform.open_url(&link)?;
                }
                Ok::<_, ServiceError>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "meeting link not opened");
            }
        })
        .detach();
    }

    fn ignore_apps(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(base) = self
            .preferences
            .as_ref()
            .and_then(|snapshot| snapshot.get("ignored_platforms").cloned())
        else {
            return;
        };
        let mut ignored = self.prefs().ignored_apps();
        let before = ignored.len();
        for id in ids {
            if !ignored.contains(&id) {
                ignored.push(id);
            }
        }
        if ignored.len() == before {
            return;
        }
        let reply = settings::save(
            &self.runtime,
            "ignored_platforms".into(),
            base,
            json!(json!(ignored).to_string()),
        );
        cx.background_spawn(async move {
            if let Err(error) = async { reply?.receive().await }.await {
                tracing::warn!(%error, "ignored apps not saved");
            }
        })
        .detach();
    }

    pub fn summary_ready(&mut self, session: &SessionId, title: &str) {
        let prefs = self.prefs();
        let background = !self.window_active;
        let notification = (background && prefs.allows("notification_summary_complete"))
            .then(|| notify::summary_ready(session, title, &uuid::Uuid::new_v4().to_string()));
        let bounce = background && prefs.bounce();
        if let Some(notification) = notification {
            self.post(notification);
        }
        self.play_completion_sound();
        if let Some(platform) = self.platform.as_ref().filter(|_| bounce) {
            platform.request_attention();
        }
    }

    pub fn team_invitation(&mut self, id: &str, workspace: &str, invited_by: Option<&str>) {
        if self.window_active || self.prefs().flag("notification_disabled") {
            return;
        }
        self.post(notify::team_invitation(id, workspace, invited_by));
    }

    pub fn set_account(
        &mut self,
        account: Option<Arc<str>>,
        status: Option<Arc<dyn Fn() -> Option<u64> + Send + Sync>>,
        cx: &mut Context<Self>,
    ) {
        self.viewer = account.clone();
        let (Some(account), Some(status), Some(profile), Some(_)) =
            (account, status, self.profile.clone(), &self.platform)
        else {
            self.cloudsync = None;
            return;
        };
        if self
            .cloudsync
            .as_ref()
            .is_some_and(|(user, _)| *user == account)
            || cloudsync_announced(&profile, &account)
        {
            return;
        }
        let user = account.clone();
        let task = cx.spawn(async move |this, cx| {
            loop {
                if status().is_some() {
                    let _ = this.update(cx, |this, _| this.cloudsync_complete(&profile, &user));
                    break;
                }
                cx.background_executor().timer(SYNC_POLL).await;
            }
        });
        self.cloudsync = Some((account, task));
    }

    fn cloudsync_complete(&mut self, profile: &std::path::Path, user: &str) {
        if let Err(error) = mark_cloudsync_announced(profile, user) {
            tracing::warn!(%error, "initial cloud sync completion not recorded");
        }
        self.play_completion_sound();
        if self.prefs().allows("notification_cloudsync_complete") {
            self.post(notify::cloudsync_complete(user));
        }
    }
}

pub fn summary_ready(session: &SessionId, title: &str, cx: &mut App) {
    let title = if crate::application::lock::enforced(cx) {
        ""
    } else {
        title
    };
    if let Some(automation) = MeetingAutomation::global(cx) {
        automation.update(cx, |automation, _| automation.summary_ready(session, title));
    }
}

pub fn installed_apps(cx: &mut App) -> Arc<[MicApp]> {
    let Some(automation) = MeetingAutomation::global(cx) else {
        return Arc::from([]);
    };
    automation.update(cx, |automation, cx| {
        if let Some(installed) = &automation.installed {
            return installed.clone();
        }
        let empty: Arc<[MicApp]> = Arc::from([]);
        automation.installed = Some(empty.clone());
        if let Some(platform) = automation.platform.clone() {
            cx.spawn(async move |this, cx| {
                let apps = cx
                    .background_spawn(async move { platform.installed_apps() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.installed = Some(apps.into());
                    cx.refresh_windows();
                });
            })
            .detach();
        }
        empty
    })
}

pub fn capture_completed(cx: &mut App) {
    if let Some(automation) = MeetingAutomation::global(cx) {
        automation.read(cx).play_completion_sound();
    }
}

fn cloudsync_marker(profile: &std::path::Path) -> PathBuf {
    profile.join("cloudsync-initial-sync-completed.json")
}

pub(crate) fn cloudsync_announced(profile: &std::path::Path, user: &str) -> bool {
    std::fs::read(cloudsync_marker(profile))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .is_some_and(|users| users.iter().any(|known| known == user))
}

pub(crate) fn mark_cloudsync_announced(
    profile: &std::path::Path,
    user: &str,
) -> std::io::Result<()> {
    let path = cloudsync_marker(profile);
    let mut users: Vec<String> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if !users.iter().any(|known| known == user) {
        users.push(user.to_owned());
    }
    std::fs::write(path, serde_json::to_vec(&users)?)
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

fn text(row: &Value, key: &str) -> String {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

const NOT_IGNORED: &str = "NOT (e.tracking_id_event <> '' AND EXISTS(
        SELECT 1 FROM app_settings a,
            json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
        WHERE (a.id = 'ignored_events' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
            OR (a.id = 'ignored_recurring_series' AND e.recurrence_series_id <> '' AND json_extract(ignored.value,'$.id') = e.recurrence_series_id)))";

fn reminder_events(runtime: &RuntimeHandle) -> Result<desktop_runtime::Reply<Vec<ReminderEvent>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = sqlx::query_as::<_, (String, Vec<u8>, String, Vec<u8>)>(sqlx::AssertSqlSafe(
            format!(
                "SELECT CAST(e.id AS TEXT), CAST(substr(e.title,1,4096) AS BLOB),
                    CAST(e.started_at AS TEXT), CAST(substr(e.meeting_link,1,4096) AS BLOB)
                 FROM events e
                 WHERE e.deleted_at IS NULL AND e.started_at <> '' AND e.is_all_day = 0
                    AND julianday(e.started_at) BETWEEN julianday('now','-1 day') AND julianday('now','+1 day')
                    AND {NOT_IGNORED}
                 ORDER BY e.started_at, e.id LIMIT 512"
            ),
        ))
        .fetch_all(services.db.pool())
        .await
        .map_err(failure)?;
        let mut unreadable = false;
        let events = rows
            .into_iter()
            .filter_map(|(id, title, started_at, meeting_link)| {
                let (Ok(title), Ok(meeting_link)) =
                    (String::from_utf8(title), String::from_utf8(meeting_link))
                else {
                    unreadable = true;
                    return None;
                };
                Some(ReminderEvent {
                    id,
                    title,
                    start: crate::workspace::calendar::parse_instant(&started_at)?,
                    meeting_link,
                })
            })
            .collect();
        if unreadable {
            tracing::warn!("event reminders skipped: unreadable title or meeting link");
        }
        Ok(events)
    })
}

fn nearby_event(runtime: &RuntimeHandle) -> Result<desktop_runtime::Reply<Option<NearbyEvent>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let now = Utc::now().timestamp_millis();
        let rows = services
            .executor
            .execute(
                "SELECT id, substr(title,1,4096) AS title, substr(meeting_link,1,4096) AS meeting_link,
                    substr(location,1,4096) AS location, substr(description,1,16384) AS description,
                    substr(participants_json,1,65536) AS participants_json
                 FROM events
                 WHERE deleted_at IS NULL AND is_all_day = 0 AND started_at <> ''
                    AND abs(((julianday(started_at) - 2440587.5) * 86400000) - ?1) <= 900000
                 ORDER BY abs(((julianday(started_at) - 2440587.5) * 86400000) - ?1), julianday(started_at), id
                 LIMIT 1"
                    .into(),
                vec![json!(now)],
            )
            .await
            .map_err(failure)?;
        Ok(rows.first().map(|row| {
            let participants: Vec<Value> =
                serde_json::from_str(&text(row, "participants_json")).unwrap_or_default();
            let mut names = Vec::new();
            for participant in participants {
                if participant["is_current_user"] == true {
                    continue;
                }
                let name = participant["name"].as_str().unwrap_or_default().trim();
                if !name.is_empty() && !names.iter().any(|known| known == name) {
                    names.push(name.to_owned());
                }
            }
            let title = text(row, "title");
            NearbyEvent {
                id: text(row, "id"),
                title: if title.is_empty() {
                    "Untitled Event".into()
                } else {
                    title
                },
                meeting_link: text(row, "meeting_link"),
                location: text(row, "location"),
                description: text(row, "description"),
                participant_names: names,
            }
        }))
    })
}

fn event_started(runtime: &RuntimeHandle, event: String) -> Result<desktop_runtime::Reply<bool>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT started_at FROM events WHERE id = ? AND deleted_at IS NULL".into(),
                vec![json!(event)],
            )
            .await
            .map_err(failure)?;
        Ok(rows
            .first()
            .and_then(|row| crate::workspace::calendar::parse_instant(&text(row, "started_at")))
            .is_some_and(|start| start <= Utc::now()))
    })
}

fn meeting_link(
    runtime: &RuntimeHandle,
    event: String,
) -> Result<desktop_runtime::Reply<Option<String>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT meeting_link FROM events WHERE id = ? AND deleted_at IS NULL".into(),
                vec![json!(event)],
            )
            .await
            .map_err(failure)?;
        Ok(rows
            .first()
            .map(|row| text(row, "meeting_link").trim().to_owned())
            .filter(|link| !link.is_empty()))
    })
}

pub struct NativePlatform;

impl NativePlatform {
    pub fn install(cx: &mut App) {
        cx.set_global(Installed(Arc::new(Self)));
        cx.set_global(crate::meeting::schedule::InstalledNotices(Arc::new(
            AutomationNotices,
        )));
    }
}

struct AutomationNotices;

impl crate::meeting::schedule::Notices for AutomationNotices {
    fn trigger_apps(&self, cx: &App) -> Vec<String> {
        MeetingAutomation::global(cx)
            .map(|automation| automation.read(cx).trigger_apps().to_vec())
            .unwrap_or_default()
    }

    fn show(&self, notification: Notification, cx: &mut App) -> Result<bool> {
        MeetingAutomation::global(cx)
            .ok_or_else(|| ServiceError::Unsupported("Notifications are not installed".into()))?
            .update(cx, |automation, _| automation.show(notification))
    }
}

impl Platform for NativePlatform {
    fn start(&self, sink: Sink) {
        let actions = sink.clone();
        crate::platform::notifications::NativeNotifications::install_actions(Arc::new(
            move |key, action| actions(Signal::Notification(key, action)),
        ));
        let own_pid = format!("pid:{}", std::process::id());
        let own_exe = std::env::current_exe()
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let convert = move |apps: Vec<anlg_detect::InstalledApp>| -> Vec<MicApp> {
            apps.into_iter()
                .filter(|app| app.id != own_pid && Some(&app.id) != own_exe.as_ref())
                .map(|app| MicApp::new(app.id, app.name))
                .collect()
        };
        let mut detector = anlg_detect::Detector::default();
        detector.start(anlg_detect::new_callback(move |event| {
            let signal = match event {
                anlg_detect::DetectEvent::MicStarted(apps) => Signal::MicStarted(convert(apps)),
                anlg_detect::DetectEvent::MicStopped(apps) => Signal::MicStopped(convert(apps)),
                #[cfg(target_os = "macos")]
                anlg_detect::DetectEvent::SleepStateChanged { value } => Signal::Sleep(value),
            };
            sink(signal);
        }));
        std::mem::forget(detector);
    }

    fn show(&self, notification: &Notification) -> Result<()> {
        crate::platform::notifications::NativeNotifications.show(notification)
    }

    fn clear(&self) {
        crate::platform::notifications::dismiss_all();
    }

    fn do_not_disturb(&self) -> bool {
        crate::platform::notifications::do_not_disturb()
    }

    fn play(&self, sound: &'static str) {
        crate::platform::sounds::play_completion(sound);
    }

    fn request_attention(&self) {
        crate::platform::notifications::request_attention();
    }

    fn open_url(&self, url: &str) -> Result<()> {
        crate::platform::os::open(url).map_err(failure)
    }

    fn installed_apps(&self) -> Vec<MicApp> {
        anlg_detect::list_installed_apps()
            .into_iter()
            .map(|app| MicApp::new(app.id, app.name))
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub(crate) struct Recorder {
        pub shown: Mutex<Vec<Notification>>,
        pub opened: Mutex<Vec<String>>,
        pub installed: Vec<MicApp>,
        sink: Mutex<Option<Sink>>,
        pub locked: std::sync::atomic::AtomicBool,
        pub on_teams_call: Mutex<Option<bool>>,
    }

    impl Recorder {
        pub(crate) fn send(&self, signal: Signal) {
            self.sink.lock().unwrap().as_ref().unwrap()(signal);
        }
    }

    impl Platform for Recorder {
        fn start(&self, sink: Sink) {
            *self.sink.lock().unwrap() = Some(sink);
        }

        fn using_mic(&self, _: &str) -> bool {
            true
        }

        fn reports_teams_calls(&self) -> bool {
            true
        }

        fn on_teams_call(&self) -> Option<bool> {
            *self.on_teams_call.lock().unwrap()
        }

        fn screen_unlocked(&self) -> bool {
            !self.locked.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn show(&self, notification: &Notification) -> Result<()> {
            self.shown.lock().unwrap().push(notification.clone());
            Ok(())
        }

        fn clear(&self) {}

        fn do_not_disturb(&self) -> bool {
            false
        }

        fn play(&self, _: &'static str) {}

        fn request_attention(&self) {}

        fn open_url(&self, url: &str) -> Result<()> {
            self.opened.lock().unwrap().push(url.into());
            Ok(())
        }

        fn installed_apps(&self) -> Vec<MicApp> {
            self.installed.clone()
        }
    }

    #[gpui::test]
    fn the_app_lock_keeps_the_note_title_out_of_the_summary_notification(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let recorder = Arc::new(Recorder::default());
        cx.update(|cx| cx.set_global(Installed(recorder.clone())));
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        automation.update(cx, |automation, _| automation.window_active = false);
        let session = SessionId("s-summary".into());
        let ready = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| summary_ready(&session, "Board offsite", cx));
            recorder
                .shown
                .lock()
                .unwrap()
                .pop()
                .expect("a notification")
                .message
        };

        assert!(ready(cx).contains("Board offsite"));

        let approve = cx.update(|_, cx| crate::application::lock::lock_for_test(cx));
        cx.run_until_parked();
        assert!(!ready(cx).contains("Board offsite"));

        approve.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.update(|_, cx| crate::application::lock::unlock_app(cx).detach());
        cx.run_until_parked();
        assert!(cx.read(|cx| !crate::application::lock::is_gated(cx)));
        assert!(!ready(cx).contains("Board offsite"));

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_second_teams_call_prompts_only_after_teams_reports_the_first_one_over(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::product::settings::{Revision, Setting};
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let no_reminders = Setting {
            value: json!(false),
            revision: Revision::default(),
            source: "Database",
        };
        let preferences: Arc<Snapshot> =
            Arc::new([("notification_event".to_owned(), no_reminders)].into());
        let teams = MicApp::new(TEAMS, "Microsoft Teams");
        let mut prompts = |on_mic: fn(u64) -> bool, on_call: fn(u64) -> Option<bool>| {
            let recorder = Arc::new(Recorder::default());
            cx.update(|cx| cx.set_global(Installed(recorder.clone())));
            let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
            let automation = cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut automation = MeetingAutomation::new(runtime.clone(), None, window, cx);
                    automation.set_preferences(preferences.clone());
                    automation
                })
            });
            let offers = Arc::new(Mutex::new(0));
            let _offers = cx.update(|_, cx| {
                let offers = offers.clone();
                cx.subscribe(&automation, move |_, request: &Request, _| {
                    if matches!(request, Request::AskToRecord { .. }) {
                        *offers.lock().unwrap() += 1;
                    }
                })
            });
            for second in 0..300 {
                *recorder.on_teams_call.lock().unwrap() = on_call(second);
                if on_mic(second) != (second > 0 && on_mic(second - 1)) {
                    let apps = vec![teams.clone()];
                    recorder.send(if on_mic(second) {
                        Signal::MicStarted(apps)
                    } else {
                        Signal::MicStopped(apps)
                    });
                }
                cx.run_until_parked();
                cx.executor().advance_clock(Duration::from_secs(1));
            }
            *offers.lock().unwrap()
        };
        let gap = |second| !(60..100).contains(&second);

        assert_eq!(prompts(gap, |second| Some(!(60..100).contains(&second))), 2);
        assert_eq!(
            prompts(|_| true, |second| Some(!(60..100).contains(&second))),
            2,
            "Teams can keep the microphone between calls"
        );
        assert_eq!(prompts(gap, |_| Some(true)), 1, "the same call went quiet");
        assert_eq!(
            prompts(gap, |second| Some(!(60..75).contains(&second))),
            1,
            "a fast rejoin is the same call"
        );
        assert_eq!(
            prompts(gap, |second| Some(second >= 40)),
            1,
            "a start without a confirmed end is the same call"
        );
        assert_eq!(
            prompts(gap, |second| (!(60..100).contains(&second)).then_some(true)),
            1,
            "an unreadable call state is not an end"
        );

        block_on(runtime.shutdown()).unwrap();
    }

    fn insert_event(runtime: &RuntimeHandle, id: &'static str) {
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        format!(
                            "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json) \
                             VALUES ('{id}', '{id}', '2026-12-13T01:00:00Z', '2026-12-13T02:00:00Z', 0, '[]')"
                        ),
                        vec![],
                    )
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
    }

    fn answered(runtime: &RuntimeHandle, cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        let flushed = runtime.submit(|_| async { Ok(()) }).unwrap();
        futures::executor::block_on(flushed.receive()).unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn triggers_set_by_join_survive_the_previous_recordings_end(cx: &mut gpui::TestAppContext) {
        use crate::meeting::live::{LiveMeeting, SessionMode};
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        insert_event(&runtime, "ev-zoom");
        let next =
            crate::workspace::calendar::open_event(&runtime, "ev-zoom".into(), None).unwrap();
        let next = block_on(next.receive()).unwrap();
        let live = cx.update(LiveState::install);
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        let set =
            |session: &SessionId, mode: Option<SessionMode>, cx: &mut gpui::VisualTestContext| {
                let meeting = mode.map(|mode| LiveMeeting::new(session.clone(), mode));
                live.update(cx, |live, cx| live.set(meeting, cx));
                cx.run_until_parked();
            };
        let triggers = |cx: &mut gpui::VisualTestContext| {
            automation.read_with(cx, |automation, _| automation.trigger_apps().to_vec())
        };

        let last = SessionId("s-last".into());
        set(&last, Some(SessionMode::Active), cx);
        set(&last, Some(SessionMode::Finalizing), cx);
        automation.update(cx, |automation, cx| {
            automation.listen(
                Some("ev-zoom".into()),
                vec!["us.zoom.xos".into()],
                Some(true),
                false,
                cx,
            )
        });
        answered(&runtime, cx);
        set(&last, None, cx);
        assert_eq!(triggers(cx), ["us.zoom.xos"]);

        set(&next, Some(SessionMode::Active), cx);
        assert_eq!(triggers(cx), ["us.zoom.xos"]);
        set(&next, Some(SessionMode::Finalizing), cx);
        set(&next, None, cx);
        assert!(triggers(cx).is_empty());

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_notifications_triggers_never_reach_an_unrelated_recording(cx: &mut gpui::TestAppContext) {
        use crate::meeting::live::{LiveMeeting, SessionMode};
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        insert_event(&runtime, "ev-zoom");
        let saving =
            crate::workspace::calendar::open_event(&runtime, "ev-zoom".into(), None).unwrap();
        let saving = block_on(saving.receive()).unwrap();
        let live = cx.update(LiveState::install);
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        let opened = Arc::new(Mutex::new(Vec::new()));
        let _opened = cx.update(|_, cx| {
            let opened = opened.clone();
            cx.subscribe(&automation, move |_, request: &Request, _| {
                if let Request::OpenSession { session, listen } = request {
                    opened.lock().unwrap().push((session.clone(), *listen));
                }
            })
        });
        let set =
            |session: &SessionId, mode: Option<SessionMode>, cx: &mut gpui::VisualTestContext| {
                let meeting = mode.map(|mode| LiveMeeting::new(session.clone(), mode));
                live.update(cx, |live, cx| live.set(meeting, cx));
                cx.run_until_parked();
            };

        set(&saving, Some(SessionMode::Active), cx);
        set(&saving, Some(SessionMode::Finalizing), cx);
        automation.update(cx, |automation, cx| {
            automation.listen(
                Some("ev-zoom".into()),
                vec!["us.zoom.xos".into()],
                Some(true),
                false,
                cx,
            )
        });
        answered(&runtime, cx);
        assert_eq!(*opened.lock().unwrap(), [(saving.clone(), true)]);
        set(&saving, None, cx);

        let manual = SessionId("s-manual".into());
        set(&manual, Some(SessionMode::Active), cx);
        assert!(
            automation.read_with(cx, |automation, _| automation.trigger_apps().is_empty()),
            "an unrelated recording starts without the saving note's triggers"
        );

        set(&manual, Some(SessionMode::Finalizing), cx);
        automation.update(cx, |automation, cx| {
            automation.listen(
                Some("ev-deleted".into()),
                vec!["com.microsoft.teams2".into()],
                Some(true),
                false,
                cx,
            )
        });
        answered(&runtime, cx);
        set(&manual, None, cx);
        let later = SessionId("s-later".into());
        set(&later, Some(SessionMode::Active), cx);
        assert!(
            automation.read_with(cx, |automation, _| automation.trigger_apps().is_empty()),
            "a recording starts without the apps of a notification that never opened its note"
        );

        set(&later, Some(SessionMode::Finalizing), cx);
        automation.update(cx, |automation, cx| {
            automation.listen(None, vec!["us.zoom.xos".into()], Some(true), false, cx)
        });
        set(&later, None, cx);
        let after = SessionId("s-after".into());
        set(&after, Some(SessionMode::Active), cx);
        assert!(
            automation.read_with(cx, |automation, _| automation.trigger_apps().is_empty()),
            "a recording starts without the apps of a New meeting that never started"
        );

        set(&after, None, cx);
        for app in ["us.zoom.xos", "com.microsoft.teams2"] {
            automation.update(cx, |automation, cx| {
                automation.listen(
                    Some("ev-zoom".into()),
                    vec![app.into()],
                    Some(true),
                    false,
                    cx,
                )
            });
            answered(&runtime, cx);
        }
        assert_eq!(
            automation.read_with(cx, |automation, _| automation.trigger_apps().to_vec()),
            ["com.microsoft.teams2"]
        );

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn apps_detected_while_the_next_recording_loads_stay_with_it(cx: &mut gpui::TestAppContext) {
        use crate::meeting::{
            capture::{CaptureConfig, CaptureService, StartResolver},
            live::{LiveMeeting, SessionMode},
            playback::Playback,
        };
        use futures::{FutureExt as _, executor::block_on};

        struct Vault(PathBuf);
        impl anlg_storage::StorageRuntime for Vault {
            fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
            fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        insert_event(&runtime, "ev-zoom");
        insert_event(&runtime, "ev-webex");
        let next =
            crate::workspace::calendar::open_event(&runtime, "ev-zoom".into(), None).unwrap();
        let next = block_on(next.receive()).unwrap();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let held = held.shared();
        let resolver: StartResolver = Arc::new(move |_| {
            let held = held.clone();
            Box::pin(async move {
                let _ = held.await;
                Err::<CaptureConfig, _>(ServiceError::Closed)
            })
        });
        let capture = CaptureService::spawn(
            runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(Vault(directory.path().to_path_buf())),
            resolver,
        )
        .unwrap();
        let settled = |done: fn(Phase) -> bool| {
            for _ in 0..500 {
                if done(capture.take_update(u64::MAX).phase) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out waiting for the capture");
        };
        let _start = capture.start(next.clone()).unwrap();
        settled(|phase| phase == Phase::Loading);
        cx.update(|cx| {
            cx.set_global(MeetingServices {
                capture: capture.clone(),
                playback: Playback::spawn().unwrap(),
                vault: directory.path().to_path_buf(),
            })
        });
        let live = cx.update(LiveState::install);
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        let set = |session: &SessionId, mode: SessionMode, cx: &mut gpui::VisualTestContext| {
            let meeting = LiveMeeting::new(session.clone(), mode);
            live.update(cx, |live, cx| live.set(Some(meeting), cx));
            cx.run_until_parked();
        };
        let listen = |event: &str, app: &str, cx: &mut gpui::VisualTestContext| {
            automation.update(cx, |automation, cx| {
                automation.listen(Some(event.into()), vec![app.into()], Some(true), false, cx)
            })
        };

        set(&SessionId("s-last".into()), SessionMode::Finalizing, cx);
        listen("ev-webex", "Cisco-Systems.Spark", cx);
        listen("ev-zoom", "us.zoom.xos", cx);
        automation.update(cx, |automation, cx| {
            let teams = MicApp::new("com.microsoft.teams2", "Microsoft Teams");
            automation.mic_detected("k".into(), vec![teams], cx)
        });
        answered(&runtime, cx);
        set(&next, SessionMode::Active, cx);
        let mut triggers =
            automation.read_with(cx, |automation, _| automation.trigger_apps().to_vec());
        triggers.sort();
        assert_eq!(triggers, ["com.microsoft.teams2", "us.zoom.xos"]);

        release.send(()).unwrap();
        settled(|phase| matches!(phase, Phase::Idle | Phase::Failed));
        drop(cx.update(|_, cx| cx.remove_global::<MeetingServices>()));
        drop(capture);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_new_meeting_accepted_during_a_save_keeps_its_triggers_on_its_note(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::live::{LiveMeeting, SessionMode};
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let live = cx.update(LiveState::install);
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        let asked = Arc::new(Mutex::new(Vec::new()));
        let _asked = cx.update(|_, cx| {
            let asked = asked.clone();
            cx.subscribe(&automation, move |_, request: &Request, _| {
                if let Request::NewMeeting(triggers) = request {
                    asked.lock().unwrap().push(triggers.clone());
                }
            })
        });
        let created = |session: &SessionId, cx: &mut gpui::VisualTestContext| {
            let triggers = asked.lock().unwrap().pop().expect("a New meeting");
            automation.update(cx, |automation, cx| {
                automation.bind_triggers(session, triggers, cx)
            });
        };
        let new_meeting = |app: &str, cx: &mut gpui::VisualTestContext| {
            automation.update(cx, |automation, cx| {
                automation.listen(None, vec![app.into()], Some(true), false, cx)
            });
            cx.run_until_parked();
        };
        let set =
            |session: &SessionId, mode: Option<SessionMode>, cx: &mut gpui::VisualTestContext| {
                let meeting = mode.map(|mode| LiveMeeting::new(session.clone(), mode));
                live.update(cx, |live, cx| live.set(meeting, cx));
                cx.run_until_parked();
            };
        let triggers = |cx: &mut gpui::VisualTestContext| {
            automation.read_with(cx, |automation, _| automation.trigger_apps().to_vec())
        };

        let last = SessionId("s-last".into());
        set(&last, Some(SessionMode::Active), cx);
        set(&last, Some(SessionMode::Finalizing), cx);
        new_meeting("us.zoom.xos", cx);
        let next = SessionId("s-next".into());
        created(&next, cx);
        set(&last, None, cx);
        set(&next, Some(SessionMode::Active), cx);
        assert_eq!(triggers(cx), ["us.zoom.xos"]);

        set(&next, Some(SessionMode::Finalizing), cx);
        new_meeting("com.microsoft.teams2", cx);
        set(&next, None, cx);
        let after = SessionId("s-after".into());
        created(&after, cx);
        set(&after, Some(SessionMode::Active), cx);
        assert_eq!(triggers(cx), ["com.microsoft.teams2"]);
        set(&after, Some(SessionMode::Finalizing), cx);
        set(&after, None, cx);
        assert!(triggers(cx).is_empty());

        new_meeting("us.zoom.xos", cx);
        asked.lock().unwrap().clear();
        let manual = SessionId("s-manual".into());
        set(&manual, Some(SessionMode::Active), cx);
        assert!(
            triggers(cx).is_empty(),
            "a recording starts without the apps of a New meeting the host refused"
        );

        block_on(runtime.shutdown()).unwrap();
    }
}
