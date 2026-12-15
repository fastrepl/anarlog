//! Hosts `meeting::schedule` in the application: the scheduled-meeting watch and timer, the
//! auto-stop confirmation and its prompt, and the disclosure and chat/screen capture that run
//! while a meeting is listening. Decisions live in `meeting::schedule`; this file only feeds
//! them the clock, the calendar, the capture phase and the meeting-app adapter.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use anlg_audio::meeting::{CaptureIdentity, NoticeOutcome};
use anlg_transcription_core::{
    browser_meeting::{ExtensionStarts, StartReply},
    meeting::MeetingRuntime,
};
use desktop_runtime::{
    CancellationToken, Result, RuntimeHandle, ServiceError, SessionId, ShutdownPhase,
};
use futures::{
    FutureExt, StreamExt,
    future::{Either, select},
};
use gpui::{Context, Task};
use serde_json::{Value, json};

use super::ApplicationView;
use crate::{
    meeting::{
        ai_view::AiViewServices,
        browser::{
            ExtensionStartCommand, GpuiStartHost, MeetingBrowserBridge, NativeClaimOutcome,
            NativeNoticeClaim, NativeYieldOutcome, NoticeCoordinator,
            check_extension_start_capability,
        },
        camera::{self, CameraService},
        capture::Phase,
        host,
        model::failure,
        playback,
        schedule::{
            apps::{self, MeetingApps, MicApp},
            auto_start::{self, Live, Meeting, Outcome, Scheduler, Step},
            auto_stop::{self, CallChanges, CallWatch, Effect, Event, MicCheck, Pending, Prompts},
            brief_schedule::{self, BriefAttemptOutcome, BriefScheduler},
            capture::{self, ChatState, Consent, Delivery},
            records,
        },
    },
    platform::notifications::Action,
    product::settings::Snapshot,
    workspace::{automation_runner, navigation::Route},
};

const MAX_DISCLOSED: usize = 256;
const CALENDAR_SYNC_EVERY: Duration = Duration::from_secs(60);
const READ_RETRY: Duration = Duration::from_millis(500);
const READ_RETRY_MAX: Duration = Duration::from_secs(30);

fn next_read_retry(previous: Option<Duration>) -> Duration {
    previous.map_or(READ_RETRY, |delay| (delay * 2).min(READ_RETRY_MAX))
}

fn spawn_schedule_watch<T: 'static>(
    runtime: &RuntimeHandle,
    watch_sql: &'static str,
    read_sql: &'static str,
    cx: &mut Context<T>,
    mut apply: impl FnMut(&mut T, Vec<Value>, &mut Context<T>) + 'static,
) -> Task<()> {
    let reply = runtime.watch_changes(watch_sql.into(), vec![]);
    let runtime = runtime.clone();
    cx.spawn(async move |this, cx| {
        let Ok(mut watch) = async { reply?.receive().await }.await else {
            return;
        };
        let mut retry: Option<Duration> = None;
        loop {
            // Drain transient errors without dropping the watch; terminal errors stop below.
            while watch.errors.try_recv().is_ok() {}
            watch.snapshots.borrow_and_update();
            let read = async { runtime.read_rows(read_sql.into(), vec![])?.receive().await };
            match read.await {
                Ok(rows) => {
                    retry = None;
                    let updated = this.update(cx, |this, cx| apply(this, rows, cx));
                    if updated.is_err() {
                        break;
                    }
                }
                // The change signal was already consumed; retry transient failures until a read succeeds.
                Err(error) => {
                    if matches!(error, desktop_runtime::ServiceError::Closed) {
                        break;
                    }
                    if matches!(
                        error,
                        desktop_runtime::ServiceError::Unsupported(_)
                            | desktop_runtime::ServiceError::Cancelled
                    ) {
                        retry = None;
                        tracing::warn!(%error, "scheduled meetings read unsupported or cancelled");
                    } else {
                        let delay = next_read_retry(retry);
                        retry = Some(delay);
                        tracing::warn!(%error, ?delay, "scheduled meetings could not be read");
                    }
                }
            }
            if watch.terminal_error().is_some() {
                break;
            }
            let changed = watch.snapshots.changed().boxed();
            let woke = match retry {
                Some(delay) => match select(changed, cx.background_executor().timer(delay)).await {
                    Either::Left((result, _)) => result,
                    Either::Right(_) => continue,
                },
                None => changed.await,
            };
            if woke.is_err() {
                break;
            }
        }
        let _ = watch.unsubscribe().await;
    })
}

#[derive(Default)]
pub(super) struct MeetingSchedule {
    preferences: Option<Arc<Snapshot>>,
    scheduler: Scheduler,
    timer: Option<Task<()>>,
    tasks: Vec<Task<()>>,
    started: bool,
    phase: Option<(Phase, Option<SessionId>)>,
    /// Apps found carrying the live call besides detection's own triggers.
    triggers: Vec<String>,
    prompts: Prompts,
    recording: Option<auto_stop::Recording>,
    /// The auto-stop confirmation or inspection under way.
    check: Option<Task<()>>,
    /// The listening session's disclosure and chat and screen capture.
    capture: Option<(SessionId, Vec<Task<()>>)>,
    disclosure: Option<Task<()>>,
    disclosed: VecDeque<SessionId>,
    notices: Option<NoticeCoordinator>,
    browser: Option<Arc<MeetingBrowserBridge>>,
    account: Option<Arc<str>>,
    brief_scheduler: BriefScheduler,
    brief_epoch: u64,
    brief_timer: Option<Task<()>>,
    brief_task: Option<Task<()>>,
    brief_cancel: Option<CancellationToken>,
    brief_run_access: Option<automation_runner::BriefAccess>,
    brief_schedule: Option<automation_runner::BriefAutomationSchedule>,
    brief_running: bool,
}

fn add<'a>(list: &mut Vec<String>, ids: impl IntoIterator<Item = &'a String>) {
    for id in ids {
        if !list.contains(id) {
            list.push(id.clone());
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl MeetingSchedule {
    fn flag(&self, key: &str, default: bool) -> bool {
        self.preferences
            .as_ref()
            .and_then(|snapshot| snapshot.get(key))
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(default)
    }

    /// Folds in the calls apps reported starting and ending. An app starting a call becomes a
    /// trigger, like one starting the microphone: one already on the microphone, as in a lobby,
    /// starts nothing else. A trigger back on a call invalidates a stop, or a countdown,
    /// scheduled after its last call ended.
    fn calls_changed(
        &mut self,
        session: &SessionId,
        triggers: &[String],
        started: &[String],
        ended: &[String],
    ) {
        let restarted = started.iter().any(|id| triggers.contains(id));
        if let Some(recording) = &mut self.recording {
            recording.ended_calls.retain(|id| !started.contains(id));
            add(&mut recording.ended_calls, ended);
            recording.stop.take_if(|_| restarted);
        }
        if restarted {
            self.prompts.cancel(session);
        }
        add(&mut self.triggers, started);
    }

    /// Every auto-stop transition; the recording follows the `live` capture, not the phase tick.
    fn apply_auto_stop(
        &mut self,
        live: Option<SessionId>,
        event: Event,
        detection: &[String],
    ) -> Option<Effect> {
        if self.recording.as_ref().map(|state| &state.session) != live.as_ref() {
            // Every "Did your meeting end?" countdown and trigger ends with its recording.
            self.prompts = Prompts::default();
            self.triggers.clear();
            self.recording = live.clone().map(|session| auto_stop::Recording {
                session,
                ended_calls: Vec::new(),
                stop: None,
                attempt: 0,
            });
        }
        let mut triggers = detection.to_vec();
        add(&mut triggers, &self.triggers);
        let current = |pending: &Pending| pending.candidates.iter().any(|id| triggers.contains(id));
        let effect = match (event, &mut self.recording) {
            (Event::Prompt(key, true), _) => self
                .prompts
                .consume(key)
                .filter(|session| live.as_ref() == Some(session))
                .map(Effect::Stop),
            (Event::Calls(session, changes, stops), _) if live.as_ref() == Some(session) => {
                // Calls a failed first read missed.
                add(&mut self.triggers, &changes.seed);
                let mut triggers = detection.to_vec();
                add(&mut triggers, &self.triggers);
                self.calls_changed(session, &triggers, &changes.started, &changes.ended);
                let pending = Pending::call_ended(session.clone(), &triggers, &changes.ended);
                let confirm = |pending| self.recording.as_mut()?.confirm(pending);
                pending.filter(|_| stops).and_then(confirm)
            }
            (Event::Checked(attempt, ..) | Event::Inspected(attempt, _), Some(recording))
                if attempt != recording.attempt
                    || !recording.stop.as_ref().is_some_and(current) =>
            {
                tracing::debug!(attempt, "dropped a stale auto-stop check");
                None
            }
            (Event::PhaseChanged | Event::Prompt(..) | Event::Calls(..), _) | (_, None) => None,
            (Event::MicStarted(apps), Some(recording)) => {
                if apps.iter().any(|app| triggers.contains(&app.id)) {
                    recording.stop = None;
                    self.prompts.cancel(&recording.session);
                }
                add(&mut self.triggers, apps.iter().map(|app| &app.id));
                None
            }
            (Event::MicStopped(apps), Some(recording)) => {
                let current = recording.stop.as_ref();
                Pending::after_stop(recording.session.clone(), &triggers, apps, current)
                    .and_then(|pending| recording.confirm(pending))
            }
            // The arm above answers a check without a stop pending.
            (Event::Checked(_, mic, calls), Some(recording)) => {
                let pending = recording.stop.clone()?;
                let (mic, calls) = (mic.as_deref().ok_or(()), calls.as_deref().ok_or(()));
                match pending.check_mic(&triggers, mic, calls, &recording.ended_calls) {
                    MicCheck::StillActive | MicCheck::Unconfirmed => None,
                    MicCheck::Recheck => recording.confirm(pending),
                    MicCheck::Inspect => Some(Effect::Inspect(recording.attempt)),
                    MicCheck::OnCall(on_call) => {
                        recording.stop = None;
                        self.prompts.cancel(&recording.session);
                        add(&mut self.triggers, on_call.iter().map(|app| &app.id));
                        None
                    }
                }
            }
            (Event::Inspected(_, inspections), Some(recording)) => {
                let pending = recording.stop.take()?;
                match pending.decide(&triggers, inspections.as_deref()) {
                    auto_stop::Verdict::Recheck => recording.confirm(pending),
                    auto_stop::Verdict::Prompt => Some(Effect::Prompt(pending)),
                    auto_stop::Verdict::Stop => Some(Effect::Stop(recording.session.clone())),
                }
            }
            (Event::Disabled, Some(recording)) => {
                recording.stop = None;
                self.prompts.cancel(&recording.session);
                None
            }
        };
        if let None | Some(auto_stop::Recording { stop: None, .. }) = self.recording {
            self.check = None;
        }
        effect
    }

    fn brief_access(&self, pro: bool) -> automation_runner::BriefAccess {
        automation_runner::brief_access(
            |key| {
                self.preferences
                    .as_ref()
                    .and_then(|snapshot| snapshot.get(key))
                    .map_or(Value::Null, |setting| setting.value.clone())
            },
            pro,
        )
    }

    fn prompts_enabled(&self) -> bool {
        self.flag("notification_recording", true) && !self.flag("notification_disabled", false)
    }

    fn reset_brief_attempts(&mut self) {
        self.brief_epoch = self.brief_epoch.wrapping_add(1);
        self.brief_scheduler.reset_attempts();
    }

    pub(super) fn reset_skipped_brief_attempts(&mut self) {
        self.brief_epoch = self.brief_epoch.wrapping_add(1);
        self.brief_scheduler.reset_skipped_attempts();
    }
}

impl ApplicationView {
    fn live_phase(&self) -> (Phase, Option<SessionId>) {
        self.services
            .as_ref()
            .map_or((Phase::Idle, None), |services| {
                let update = services.capture.take_update(u64::MAX);
                (update.phase, update.session)
            })
    }

    fn auto_start_enabled(&self, cx: &Context<Self>) -> bool {
        crate::product::account::is_pro(cx)
            && self.schedule.flag("auto_start_scheduled_meetings", true)
    }

    fn meeting_apps(&self, cx: &Context<Self>) -> Option<Arc<dyn MeetingApps>> {
        apps::installed(cx)
    }

    /// Once native services are up: watch scheduled meetings, poll microphone holds near
    /// them, and (only with the real meeting-app adapter) keep calendars fresh.
    pub(super) fn start_schedule(&mut self, cx: &mut Context<Self>) {
        if self.schedule.started {
            return;
        }
        self.schedule.started = true;
        self.start_meeting_integrations(cx);
        // Every meeting in the calendars' history outgrows a watch's 1,000 rows, so a small
        // watch signals changes and each change reads the meetings in full.
        self.schedule.tasks.push(spawn_schedule_watch(
            &self.runtime,
            "SELECT EXISTS(SELECT 1 FROM events) AS events, EXISTS(SELECT 1 FROM app_settings) AS settings",
            auto_start::MEETINGS_SQL,
            cx,
            |this, rows, cx| {
                let meetings = rows.iter().map(Meeting::from_row).collect();
                this.schedule.scheduler.replace(meetings);
                this.schedule_tick(cx);
            },
        ));
        self.schedule.tasks.push(spawn_schedule_watch(
            &self.runtime,
            "SELECT EXISTS(SELECT 1 FROM events) AS events, EXISTS(SELECT 1 FROM app_settings) AS settings",
            brief_schedule::UPCOMING_BRIEF_SQL,
            cx,
            |this, rows, cx| {
                let meetings = rows
                    .iter()
                    .map(brief_schedule::BriefMeeting::from_row)
                    .collect();
                if this.schedule.brief_scheduler.replace(meetings) {
                    this.schedule.brief_epoch = this.schedule.brief_epoch.wrapping_add(1);
                }
                this.refresh_brief_schedule(cx);
            },
        ));
        self.schedule.tasks.push(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(auto_start::MIC_HOLD_POLL)
                    .await;
                let Ok(apps) = this.update(cx, |this, cx| {
                    let watch = this
                        .schedule
                        .scheduler
                        .watches_mic(this.auto_start_enabled(cx), now_ms());
                    if !watch {
                        this.schedule.scheduler.clear_holds();
                    }
                    this.meeting_apps(cx).filter(|_| watch)
                }) else {
                    break;
                };
                let Some(apps) = apps else { continue };
                match apps.mic_apps().await {
                    Ok(mic) => {
                        let _ = this.update(cx, |this, _| {
                            this.schedule.scheduler.observe_mic(&mic, now_ms())
                        });
                    }
                    Err(error) => tracing::warn!(%error, "failed to read microphone usage"),
                }
            }
        }));
        if self.meeting_apps(cx).is_some() {
            // Shipping refreshes calendars every minute, which keeps the attendance snapshot
            // fresh enough to start on. Only the real app does: tests never read calendars.
            self.schedule.tasks.push(cx.spawn(async move |this, cx| {
                loop {
                    if this
                        .update(cx, |this, cx| {
                            this.workspace
                                .update(cx, |workspace, cx| workspace.sync_calendars(cx))
                        })
                        .is_err()
                    {
                        break;
                    }
                    cx.background_executor().timer(CALENDAR_SYNC_EVERY).await;
                }
            }));
        }
        self.schedule_tick(cx);
    }

    fn start_meeting_integrations(&mut self, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let viewer = self.viewer();
        self.schedule.account = viewer.clone();
        services
            .capture
            .set_account(viewer.map(|account| account.to_string()));

        let (camera, mut guidance_rx) = CameraService::new(
            crate::platform::package::channel(),
            self.storage_channel,
            Some(self.storage_root.as_path()),
        );
        CameraService::install(cx, camera.clone());
        let watermark = camera.watermark().clone();
        services.capture.register_observer(watermark.observer());
        watermark.launch();

        let close_watermark = watermark.clone();
        let _ = self.runtime.register_shutdown(
            ShutdownPhase::StopServices,
            Box::new(move || {
                Box::pin(async move {
                    let _ = tokio::task::spawn_blocking(move || close_watermark.close()).await;
                    Ok(())
                })
            }),
        );

        self.schedule.tasks.push(cx.spawn(async move |_, cx| {
            while let Some(guidance) = guidance_rx.next().await {
                cx.update(|cx| camera::show_guidance_toast(&guidance, cx));
            }
        }));

        let notices = NoticeCoordinator::new(self.runtime.clone());
        notices.set_enabled(self.schedule.flag("consent_auto_send_chat", false));
        self.schedule.notices = Some(notices.clone());

        let (bridge, start_rx) =
            MeetingBrowserBridge::new(services.capture.clone(), watermark, notices);
        self.schedule.browser = Some(bridge.clone());
        let starts = bridge.starts().clone();
        self.schedule
            .tasks
            .push(self.spawn_extension_start_handler(starts, start_rx, cx));

        let enable_bridge = bridge.clone();
        let _ = self.runtime.service(move |services| async move {
            let shutdown = services.shutdown_requested.clone();
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(ServiceError::Cancelled),
                result = enable_bridge.enable() => result,
            };
            if let Err(error) = result {
                tracing::info!(%error, "browser_meeting_bridge_off");
                enable_bridge.disable().await;
            }
            Ok(())
        });

        let disable_bridge = bridge;
        let _ = self.runtime.register_shutdown(
            ShutdownPhase::StopServices,
            Box::new(move || {
                Box::pin(async move {
                    disable_bridge.disable().await;
                    Ok(())
                })
            }),
        );
    }

    fn extension_start_blocked(&self) -> bool {
        self.closing || self.writers_paused || self.drained || self.shutdown_begun()
    }

    fn spawn_extension_start_handler(
        &self,
        starts: Arc<ExtensionStarts<GpuiStartHost>>,
        mut start_rx: futures::channel::mpsc::UnboundedReceiver<ExtensionStartCommand>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(command) = start_rx.next().await {
                match command {
                    ExtensionStartCommand::Request(request) => {
                        let starts = starts.clone();
                        let this = this.clone();
                        cx.spawn(async move |cx| {
                            let check = this.update(cx, |this, _| {
                                if this.extension_start_blocked() {
                                    return Err("Anarlog is busy. Try again shortly.".to_string());
                                }
                                if !matches!(this.live_phase().0, Phase::Idle | Phase::Failed) {
                                    return Err(
                                        "Anarlog is already recording a meeting. Stop it first."
                                            .to_string(),
                                    );
                                }
                                let Some(services) = this.services.as_ref() else {
                                    return Err(
                                        "Anarlog is still starting. Try again shortly.".to_string()
                                    );
                                };
                                Ok((this.runtime.clone(), services.capture.clone()))
                            });
                            let (runtime, capture) = match check {
                                Ok(Ok(ready)) => ready,
                                Ok(Err(message)) => {
                                    starts.reply(StartReply::Refused {
                                        request_id: request.request_id,
                                        message,
                                    });
                                    return;
                                }
                                Err(_) => {
                                    starts.reply(StartReply::Refused {
                                        request_id: request.request_id,
                                        message: "Open Anarlog, then click the extension again."
                                            .to_string(),
                                    });
                                    return;
                                }
                            };
                            // Resolve the same effective microphone `CaptureService` will use
                            // before creating a note so a legacy-only microphone refuses cleanly.
                            if let Err(message) =
                                check_extension_start_capability(&runtime, &capture).await
                            {
                                starts.reply(StartReply::Refused {
                                    request_id: request.request_id,
                                    message,
                                });
                                return;
                            }
                            let created_reply = this.update(cx, |this, _| {
                                if this.extension_start_blocked() {
                                    return Err("Anarlog is busy. Try again shortly.".to_string());
                                }
                                Ok(this.runtime.create_note("".into()))
                            });
                            let created = match created_reply {
                                Ok(Ok(Ok(reply))) => reply.receive().await,
                                Ok(Ok(Err(error))) => Err(error),
                                Ok(Err(message)) => {
                                    starts.reply(StartReply::Refused {
                                        request_id: request.request_id,
                                        message,
                                    });
                                    return;
                                }
                                Err(_) => {
                                    starts.reply(StartReply::Refused {
                                        request_id: request.request_id,
                                        message: "Open Anarlog, then click the extension again."
                                            .to_string(),
                                    });
                                    return;
                                }
                            };
                            match created {
                                Ok(session) => {
                                    let session_id = session.summary.id;
                                    let _ = this.update(cx, |this, cx| {
                                        this.workspace.update(cx, |workspace, cx| {
                                            workspace.open_route(
                                                Route::Session(session_id.clone()),
                                                true,
                                                cx,
                                            );
                                        });
                                    });
                                    starts.reply(StartReply::Session {
                                        request_id: request.request_id,
                                        session_id: session_id.0.to_string(),
                                    });
                                }
                                Err(error) => {
                                    starts.reply(StartReply::Refused {
                                        request_id: request.request_id,
                                        message: error.to_string(),
                                    });
                                }
                            }
                        })
                        .detach();
                    }
                    ExtensionStartCommand::Go(go) => {
                        if !go.go {
                            continue;
                        }
                        let Some(account_id) = go.account_id.filter(|account| !account.is_empty())
                        else {
                            starts.reply(StartReply::Done {
                                request_id: go.request_id,
                                session_id: go.session_id,
                                message: Some(
                                    "Anarlog couldn't verify the active account for this recording."
                                        .into(),
                                ),
                            });
                            continue;
                        };
                        let starts = starts.clone();
                        let this = this.clone();
                        cx.spawn(async move |cx| {
                            let start_reply = this.update(cx, |this, _| {
                                if this.extension_start_blocked() {
                                    return Err("Anarlog is busy. Try again shortly.".to_string());
                                }
                                let Some(services) = this.services.as_ref() else {
                                    return Err(desktop_runtime::ServiceError::Closed.to_string());
                                };
                                let _ = services.playback.send(playback::Command::Pause);
                                services
                                    .capture
                                    .start_extension(
                                        SessionId(go.session_id.as_str().into()),
                                        go.request_id.clone(),
                                        account_id,
                                    )
                                    .map_err(|error| error.to_string())
                            });
                            let message = match start_reply {
                                Ok(Ok(reply)) => host::acknowledged(Ok(reply))
                                    .await
                                    .err()
                                    .map(|error| error.to_string()),
                                Ok(Err(message)) => Some(message),
                                Err(_) => Some(desktop_runtime::ServiceError::Closed.to_string()),
                            };
                            starts.reply(StartReply::Done {
                                request_id: go.request_id,
                                session_id: go.session_id,
                                message,
                            });
                        })
                        .detach();
                    }
                }
            }
        })
    }

    pub(super) fn schedule_preferences(&mut self, snapshot: Arc<Snapshot>, cx: &mut Context<Self>) {
        self.schedule.preferences = Some(snapshot);
        if let Some(notices) = &self.schedule.notices {
            notices.set_enabled(self.schedule.flag("consent_auto_send_chat", false));
        }
        // Turning automatic stop off withdraws a stop it already has under way.
        if !self.schedule.flag("auto_stop_meetings", true) {
            self.auto_stop(Event::Disabled, cx);
        }
        if let Some(running) = self.schedule.brief_run_access {
            let now = self
                .schedule
                .brief_access(crate::product::account::is_pro(cx));
            if (running.auto && !now.auto) || (running.automations && !now.automations) {
                self.schedule.brief_epoch = self.schedule.brief_epoch.wrapping_add(1);
                if let Some(cancel) = self.schedule.brief_cancel.take() {
                    cancel.cancel();
                }
            }
        }
        if self.schedule.started {
            self.schedule_tick(cx);
            self.brief_tick(cx);
        }
    }

    pub(super) fn cancel_brief_schedule(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.schedule.brief_cancel.take() {
            cancel.cancel();
        }
        self.schedule.brief_task = None;
        self.schedule.brief_timer = None;
        self.schedule.brief_running = false;
        self.schedule.brief_run_access = None;
        automation_runner::PreparingBrief::set(None, cx);
    }

    pub(super) fn refresh_brief_after_account_or_client(
        &mut self,
        reset_attempts: bool,
        cx: &mut Context<Self>,
    ) {
        if reset_attempts {
            self.schedule.reset_brief_attempts();
        }
        if self.schedule.started {
            self.brief_tick(cx);
        }
    }

    pub(super) fn refresh_brief_after_integrations_changed(&mut self, cx: &mut Context<Self>) {
        self.schedule.reset_skipped_brief_attempts();
        if self.schedule.started {
            self.brief_tick(cx);
        }
    }

    fn refresh_brief_schedule(&mut self, cx: &mut Context<Self>) {
        let Ok(reply) = automation_runner::brief_automation_schedule(&self.runtime) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let Ok(schedule) = reply.receive().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.schedule.brief_schedule.as_ref() != Some(&schedule) {
                    this.schedule.reset_brief_attempts();
                    this.schedule.brief_schedule = Some(schedule);
                }
                this.brief_tick(cx);
            });
        })
        .detach();
    }

    fn brief_tick(&mut self, cx: &mut Context<Self>) {
        if self.schedule.brief_running || self.writers_paused || self.closing {
            return;
        }
        let Some(schedule) = self.schedule.brief_schedule.as_ref() else {
            self.schedule.brief_timer = None;
            return;
        };
        let access = self
            .schedule
            .brief_access(crate::product::account::is_pro(cx));
        let automations = schedule.max_lead_minutes.filter(|_| access.automations);
        let auto = access
            .auto
            .then_some(automation_runner::AUTO_BRIEF_LEAD_MINUTES);
        let Some(lead_minutes) = automations.max(auto) else {
            self.schedule.brief_timer = None;
            return;
        };
        let requires_crm = access.automations && schedule.crm_filter.requires_crm();
        let now = now_ms();
        let due = self.schedule.brief_scheduler.select_due(now, lead_minutes);
        if !due.is_empty() {
            let client = self.workspace.read(cx).automation_client();
            if requires_crm && client.is_none() {
                for meeting in &due {
                    self.schedule.brief_scheduler.mark_outcome(
                        &meeting.id,
                        BriefAttemptOutcome::RetryLater,
                        now,
                    );
                }
            } else if let Some(meeting) = due.into_iter().next() {
                let Some(ai_services) = cx.try_global::<AiViewServices>().cloned() else {
                    return;
                };
                let cancel = CancellationToken::new();
                let epoch = self.schedule.brief_epoch;
                self.schedule.brief_running = true;
                self.schedule.brief_timer = None;
                self.schedule.brief_cancel = Some(cancel.clone());
                self.schedule.brief_run_access = Some(access);
                let runtime = self.runtime.clone();
                let viewer = self.viewer();
                let minutes_until_start = meeting.minutes_until_start(now).unwrap_or(0);
                let start_ms = meeting.start_ms();
                let event_id = meeting.id.clone();
                automation_runner::PreparingBrief::set(Some(event_id.clone()), cx);
                self.schedule.brief_task = Some(cx.spawn(async move |this, cx| {
                    let result = async {
                        automation_runner::run_pre_meeting_briefs_for_event(
                            &runtime,
                            ai_services.ai,
                            event_id.clone(),
                            viewer,
                            client,
                            minutes_until_start,
                            start_ms,
                            access,
                            cancel,
                        )?
                        .receive()
                        .await
                    }
                    .await;
                    let _ = this.update(cx, |this, cx| {
                        this.schedule.brief_running = false;
                        this.schedule.brief_task = None;
                        this.schedule.brief_cancel = None;
                        this.schedule.brief_run_access = None;
                        automation_runner::PreparingBrief::set(None, cx);
                        let now = now_ms();
                        let stale = this.schedule.brief_epoch != epoch;
                        match result {
                            Ok(automation_runner::PreMeetingBriefRun::Written) => {
                                this.schedule.brief_scheduler.mark_outcome(
                                    &event_id,
                                    BriefAttemptOutcome::Written,
                                    now,
                                );
                            }
                            Ok(automation_runner::PreMeetingBriefRun::DoneNoOp) => {
                                if !stale {
                                    this.schedule.brief_scheduler.mark_outcome(
                                        &event_id,
                                        BriefAttemptOutcome::Skipped,
                                        now,
                                    );
                                }
                            }
                            Ok(automation_runner::PreMeetingBriefRun::RetryLater) => {
                                if !stale && !this.closing && !this.writers_paused {
                                    this.schedule.brief_scheduler.mark_outcome(
                                        &event_id,
                                        BriefAttemptOutcome::RetryLater,
                                        now,
                                    );
                                }
                            }
                            Err(error) => {
                                tracing::error!(%error, "pre-meeting brief failed");
                                if !stale && !this.closing && !this.writers_paused {
                                    this.schedule.brief_scheduler.mark_outcome(
                                        &event_id,
                                        BriefAttemptOutcome::Failed,
                                        now,
                                    );
                                }
                            }
                        }
                        this.brief_tick(cx);
                    });
                }));
                return;
            }
        }
        match self.schedule.brief_scheduler.next_wake(now, lead_minutes) {
            Some(delay) => {
                let delay = delay.max(Duration::from_millis(250));
                self.schedule.brief_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |this, cx| this.brief_tick(cx));
                }));
            }
            None => {
                self.schedule.brief_timer = None;
            }
        }
    }

    /// Called every native tick: reacts to capture phase changes like shipping's listener
    /// store subscriptions.
    pub(super) fn schedule_capture_phase(&mut self, cx: &mut Context<Self>) {
        if let Some(services) = &self.services {
            let viewer = self.viewer();
            if self.schedule.account != viewer {
                self.schedule.account = viewer.clone();
                services
                    .capture
                    .set_account(viewer.map(|account| account.to_string()));
            }
        }
        let current = self.live_phase();
        let previous = self.schedule.phase.replace(current.clone());
        if previous.as_ref() == Some(&current) {
            return;
        }
        let was_listening = previous
            .as_ref()
            .and_then(|(phase, session)| (*phase == Phase::Listening).then(|| session.clone()))
            .flatten();
        let listening = (current.0 == Phase::Listening)
            .then(|| current.1.clone())
            .flatten();
        if was_listening.is_some() && was_listening != listening {
            self.schedule.scheduler.recording_ended(now_ms());
            self.schedule.capture = None;
        }
        self.auto_stop(Event::PhaseChanged, cx);
        if let Some(session) = listening.filter(|session| was_listening.as_ref() != Some(session)) {
            self.start_meeting_capture(session, cx);
        }
        if self.schedule.started {
            self.schedule_tick(cx);
            self.brief_tick(cx);
        }
    }

    fn schedule_tick(&mut self, cx: &mut Context<Self>) {
        let enabled = self.auto_start_enabled(cx);
        let live = match self.live_phase().0 {
            Phase::Listening => Live::Recording,
            Phase::Loading | Phase::Finalizing => Live::Busy,
            Phase::Idle | Phase::Failed => Live::Idle,
        };
        let step = self.schedule.scheduler.tick(enabled, live, now_ms());
        self.schedule_step(step, cx);
    }

    fn schedule_step(&mut self, step: Step, cx: &mut Context<Self>) {
        match step {
            Step::Idle => {
                if !self.schedule.scheduler.starting() {
                    self.schedule.timer = None;
                }
            }
            Step::Wait(delay) => {
                self.schedule.timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |this, cx| this.schedule_tick(cx));
                }));
            }
            Step::Start(meeting) => {
                self.schedule.timer = None;
                cx.spawn(async move |this, cx| {
                    let outcome = Self::start_scheduled(this.clone(), meeting, cx).await;
                    let _ = this.update(cx, |this, cx| {
                        let outcome = outcome.unwrap_or_else(|error| {
                            tracing::error!(%error, "failed to auto-start scheduled meeting");
                            Outcome::Blocked
                        });
                        let step = this.schedule.scheduler.finished(outcome, now_ms());
                        this.schedule_step(step, cx);
                    });
                })
                .detach();
            }
        }
    }

    /// Shipping's `startScheduledMeeting` and `ScheduledSessionAutoStart`: every check is
    /// repeated right before the link opens and capture starts, so a last-second decline,
    /// cancellation or reschedule triggers neither.
    async fn start_scheduled(
        this: gpui::WeakEntity<Self>,
        meeting: Meeting,
        cx: &mut gpui::AsyncApp,
    ) -> Result<Outcome> {
        let closed = || desktop_runtime::ServiceError::Closed;
        let check = |this: &mut Self, cx: &mut Context<Self>| -> Option<Outcome> {
            // A storage move or quit holds writers paused; a new note would land in the old
            // profile.
            if !this.auto_start_enabled(cx)
                || this.services.is_none()
                || this.writers_paused
                || this.closing
            {
                return Some(Outcome::Blocked);
            }
            match this.live_phase().0 {
                Phase::Listening => Some(Outcome::Ignored),
                Phase::Loading | Phase::Finalizing => Some(Outcome::Blocked),
                _ => None,
            }
        };
        let (runtime, viewer) = match this.update(cx, |this, cx| {
            check(this, cx).map_or(Ok((this.runtime.clone(), this.viewer())), Err)
        }) {
            Ok(Ok(found)) => found,
            Ok(Err(outcome)) => return Ok(outcome),
            Err(_) => return Err(closed()),
        };
        let Some(current) = read_due(&runtime, &meeting.id).await? else {
            return Ok(Outcome::Ineligible);
        };
        if current.ignored {
            return Ok(Outcome::Ignored);
        }
        let session = crate::workspace::calendar::open_event(&runtime, current.id.clone(), viewer)?
            .receive()
            .await?;
        let Some(current) = read_due(&runtime, &current.id).await? else {
            return Ok(Outcome::Ineligible);
        };
        if current.ignored {
            return Ok(Outcome::Ignored);
        }
        if !session_eligible(&runtime, &session).await? {
            return Ok(Outcome::Ineligible);
        }
        this.update(cx, |this, cx| {
            if let Some(outcome) = check(this, cx) {
                return Ok(outcome);
            }
            if this.schedule.flag("auto_join_scheduled_meetings", false)
                && let Some(apps) = this.meeting_apps(cx)
                && let Err(error) = apps.open_url(&current.meeting_link)
            {
                tracing::warn!(%error, "failed to open the meeting link");
            }
            this.workspace.update(cx, |workspace, cx| {
                workspace.open_route(Route::Session(session.clone()), true, cx)
            });
            let Some(services) = this.services.clone() else {
                return Ok(Outcome::Blocked);
            };
            let reply = host::start(&services, session);
            cx.spawn(async move |this, cx| {
                if let Err(error) = host::acknowledged(reply).await {
                    let _ = this.update(cx, |this, cx| this.capture_failed(&error, cx));
                }
            })
            .detach();
            Ok(Outcome::Started)
        })
        .map_err(|_| closed())?
    }

    fn viewer(&self) -> Option<Arc<str>> {
        self.native
            .as_ref()
            .and_then(|native| native.cloud.service.as_ref())
            .and_then(|cloud| cloud.scope().account_id)
    }

    /// Entry point for meeting detection: apps that started using the microphone. While a
    /// meeting is listening they become its triggers (shipping's `captureTriggerApps`).
    pub fn meeting_mic_started(&mut self, apps: &[MicApp], cx: &mut Context<Self>) {
        self.auto_stop(Event::MicStarted(apps), cx);
        cx.notify();
    }

    /// Entry point for meeting detection: apps that stopped using the microphone.
    pub fn meeting_mic_stopped(&mut self, apps: &[MicApp], cx: &mut Context<Self>) {
        self.schedule.scheduler.mic_stopped(apps);
        if self.schedule.started {
            self.schedule_tick(cx);
        }
        if self.schedule.flag("auto_stop_meetings", true) && self.meeting_apps(cx).is_some() {
            self.auto_stop(Event::MicStopped(apps), cx);
        }
    }

    /// Applies one auto-stop event and carries out its effect; a check answers for its attempt.
    fn auto_stop(&mut self, event: Event, cx: &mut Context<Self>) {
        let detection = crate::meeting::schedule::notices(cx)
            .map(|notices| notices.trigger_apps(cx))
            .unwrap_or_default();
        let (phase, session) = self.live_phase();
        let live = session.filter(|_| phase == Phase::Listening);
        let effect = self.schedule.apply_auto_stop(live, event, &detection);
        match (effect, self.meeting_apps(cx)) {
            (Some(check @ (Effect::Confirm(attempt) | Effect::Inspect(attempt))), Some(apps)) => {
                self.schedule.check = Some(cx.spawn(async move |this, cx| {
                    let timer = |delay| cx.background_executor().timer(delay);
                    let event = if check == Effect::Inspect(attempt) {
                        let timeout = std::pin::pin!(timer(auto_stop::ACCESSIBILITY_TIMEOUT));
                        let inspections = match select(apps.inspect(), timeout).await {
                            Either::Left((Ok(inspections), _)) => Some(inspections),
                            _ => None,
                        };
                        Event::Inspected(attempt, inspections)
                    } else {
                        timer(auto_stop::CONFIRM_DELAY).await;
                        let mic = apps.mic_apps().await.ok();
                        Event::Checked(attempt, mic, calls(&apps, cx).await)
                    };
                    let _ = this.update(cx, |this, cx| this.auto_stop(event, cx));
                }));
            }
            // Both are for `live`, the session listening now.
            (Some(Effect::Prompt(pending)), _) => self.show_meeting_ended_prompt(&pending, cx),
            (Some(Effect::Stop(session)), _) => self.stop_capture(&session, cx),
            (Some(Effect::Confirm(_) | Effect::Inspect(_)), None) | (None, _) => {}
        }
    }

    fn show_meeting_ended_prompt(&mut self, pending: &Pending, cx: &mut Context<Self>) {
        let Some(notices) =
            crate::meeting::schedule::notices(cx).filter(|_| self.schedule.prompts_enabled())
        else {
            return;
        };
        let key = self.schedule.prompts.key(&pending.session);
        if let Err(error) = notices.show(auto_stop::prompt(key, pending), cx) {
            tracing::warn!(%error, "failed to show the meeting-ended prompt");
            self.schedule.prompts.cancel(&pending.session);
        }
    }

    /// Notification actions for keys this host posted. Returns whether the key was ours.
    pub fn schedule_notification_action(
        &mut self,
        key: &str,
        action: Action,
        cx: &mut Context<Self>,
    ) -> bool {
        if auto_stop::parse(key).is_none() {
            return false;
        }
        // Clicking the banner only opens the app; Stop and the countdown stop listening.
        // The countdown stops only while automatic stop is still on.
        let stops = match action {
            Action::Accept => true,
            Action::Timeout => self.schedule.flag("auto_stop_meetings", true),
            _ => false,
        };
        self.auto_stop(Event::Prompt(key, stops), cx);
        true
    }

    fn stop_capture(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let stopped = host::stop_session(&services, session);
        cx.spawn(async move |this, cx| {
            if let Err(error) = stopped.await {
                let _ = this.update(cx, |this, cx| this.status(&error.to_string(), cx));
            }
        })
        .detach();
    }

    /// Shipping's `useStartListening` tail: chat and screen capture run for the whole
    /// recording (each checks its setting every round), the disclosure is posted once.
    fn start_meeting_capture(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let Some(apps) = self.meeting_apps(cx) else {
            return;
        };
        let tasks = vec![
            self.capture_chat(session.clone(), apps.clone(), cx),
            self.capture_screens(session.clone(), apps.clone(), cx),
            self.watch_calls(session.clone(), apps.clone(), cx),
        ];
        self.schedule.capture = Some((session.clone(), tasks));
        if self.schedule.flag("consent_auto_send_chat", false)
            && !self.schedule.disclosed.contains(&session)
        {
            self.schedule.disclosure = Some(self.post_disclosure(session, apps, cx));
        }
    }

    fn listening(&self, session: &SessionId) -> bool {
        self.live_phase() == (Phase::Listening, Some(session.clone()))
    }

    /// Meeting apps already on a call when recording starts become triggers, so auto-stop sees
    /// them hang up. Afterwards, a call an app reported itself stops the recording once it ends.
    fn watch_calls(
        &mut self,
        session: SessionId,
        apps: Arc<dyn MeetingApps>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut watch = CallWatch::default();
            let first = calls(&apps, cx).await;
            if let Some(reported) = &first {
                watch.observe(reported, Instant::now());
            }
            let reported = first.as_deref().unwrap_or_default();
            let on_call = on_call_when_recording_starts(&apps, reported, cx).await;
            // Unlike a microphone start, these triggers leave a pending stop alone: a start
            // snapshot can be older than the event that scheduled it.
            let seed = on_call.into_iter().map(|app| app.id).collect();
            let mut changes = CallChanges {
                seed,
                ..CallChanges::default()
            };
            loop {
                let Ok(()) = this.update(cx, |this, cx| {
                    if changes != CallChanges::default() && this.listening(&session) {
                        let stops = this.schedule.flag("auto_stop_meetings", true);
                        this.auto_stop(Event::Calls(&session, changes, stops), cx);
                    }
                }) else {
                    return;
                };
                cx.background_executor().timer(auto_stop::CALL_POLL).await;
                let listening = this.update(cx, |this, _| this.listening(&session));
                if !listening.unwrap_or(false) {
                    return;
                }
                changes = calls(&apps, cx)
                    .await
                    .map(|reported| watch.observe(&reported, Instant::now()))
                    .unwrap_or_default();
            }
        })
    }

    fn capture_chat(
        &mut self,
        session: SessionId,
        apps: Arc<dyn MeetingApps>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let mut state = ChatState::default();
            loop {
                let enabled = |this: &Self| this.schedule.flag("capture_meeting_chat", false);
                let Ok(on) = this.update(cx, |this, _| enabled(this)) else {
                    return;
                };
                if !on {
                    state.reset();
                } else {
                    let result = apps.capture_chat().await;
                    let Ok(on) = this.update(cx, |this, _| enabled(this)) else {
                        return;
                    };
                    match result {
                        _ if !on => state.reset(),
                        Err(error) => tracing::warn!(%error, "failed to capture meeting chat"),
                        Ok(result) => {
                            let sample = state.observe(&result);
                            if let Some(warning) = sample.warning {
                                let id = "meeting-chat-capture-warning";
                                let _ = this.update(cx, |_, cx| match warning {
                                    // Settings > Permissions shows the missing permission.
                                    capture::Warning::AccessibilityPermission => {
                                        super::toasts::show(
                                            super::toasts::Toast::warning(warning.message()).id(id),
                                            cx,
                                        )
                                    }
                                    capture::Warning::AccessibilityBus => {
                                        warn(id, warning.message(), cx)
                                    }
                                });
                            }
                            if !sample.entries.is_empty() {
                                match persist_chat(&runtime, &session, &sample.entries).await {
                                    Ok(declined) => {
                                        for (_, signature) in sample.entries {
                                            state.remember(signature);
                                        }
                                        if declined {
                                            let _ = this.update(cx, |this, cx| {
                                                if this.listening(&session) {
                                                    // The note's chat keeps the decline, and
                                                    // listening visibly stops.
                                                    super::toasts::show(
                                                        super::toasts::Toast::warning(
                                                            capture::PARTICIPANT_DECLINED,
                                                        )
                                                        .id("meeting-consent-declined"),
                                                        cx,
                                                    );
                                                    this.stop_capture(&session, cx);
                                                }
                                            });
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "failed to persist meeting chat")
                                    }
                                }
                            }
                        }
                    }
                }
                cx.background_executor().timer(capture::CHAT_INTERVAL).await;
            }
        })
    }

    fn capture_screens(
        &mut self,
        session: SessionId,
        apps: Arc<dyn MeetingApps>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let runtime = self.runtime.clone();
        let attachments =
            crate::editor::AttachmentService::new(runtime.clone(), self.editor_vault.clone());
        cx.spawn(async move |this, cx| {
            let mut reset = true;
            let mut warned = false;
            loop {
                let enabled = |this: &Self| this.schedule.flag("capture_shared_screens", false);
                let Ok(on) = this.update(cx, |this, _| enabled(this)) else {
                    return;
                };
                if !on {
                    reset = true;
                } else if apps.screen_recording_denied() {
                    if !warned {
                        warned = true;
                        let _ = this.update(cx, |_, cx| {
                            warn(
                                "meeting-screen-capture-warning",
                                capture::SCREEN_PERMISSION,
                                cx,
                            )
                        });
                    }
                } else {
                    let result = apps.capture_screen(reset).await;
                    reset = false;
                    let Ok(on) = this.update(cx, |this, _| enabled(this)) else {
                        return;
                    };
                    match result {
                        _ if !on => reset = true,
                        Err(error) => tracing::warn!(%error, "failed to capture shared screen"),
                        Ok(share) => {
                            if let Some(jpeg) = share.jpeg {
                                let captured_at = now_iso();
                                let name = format!(
                                    "shared-screen-{}.jpg",
                                    captured_at.replace([':', '.'], "-")
                                );
                                let saved =
                                    attachments.import_bytes(session.clone(), name, jpeg).await;
                                let statement = saved.map(|saved| {
                                    records::screen_statement(
                                        &session.0,
                                        &saved.id,
                                        share.platform.as_ref(),
                                        share.width,
                                        share.height,
                                        &captured_at,
                                        now_ms(),
                                    )
                                });
                                let result = match statement {
                                    Ok(statement) => transact(&runtime, vec![statement])
                                        .await
                                        .map_err(|error| error.to_string()),
                                    Err(error) => Err(error),
                                };
                                if let Err(error) = result {
                                    reset = true;
                                    tracing::warn!(%error, "failed to persist shared screen");
                                }
                            }
                        }
                    }
                }
                cx.background_executor()
                    .timer(capture::SCREEN_INTERVAL)
                    .await;
            }
        })
    }

    /// Shipping's `sendMeetingRecordingDisclosure`: up to 30 attempts a second apart while
    /// the session keeps listening, each attempt recorded once and coordinated through
    /// `local_meeting_notice_claims` so the browser extension and native sender never double-post.
    fn post_disclosure(
        &mut self,
        session: SessionId,
        apps: Arc<dyn MeetingApps>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let runtime = self.runtime.clone();
        let notices = self.schedule.notices.clone();
        let authority = self
            .services
            .as_ref()
            .map(|services| services.capture.meeting_runtime().clone());
        let capture = self
            .services
            .as_ref()
            .and_then(|services| services.capture.active_capture())
            .filter(|capture| capture.session_id == session.0.as_ref());
        let this_listening = cx.weak_entity();
        let listening_session = session.clone();
        let this_sent = cx.weak_entity();
        let sent_session = session.clone();
        let this_failed = cx.weak_entity();
        spawn_post_disclosure(
            runtime,
            notices,
            authority,
            capture,
            session,
            apps,
            move |cx| {
                this_listening
                    .update(cx, |this, _| this.listening(&listening_session))
                    .unwrap_or(false)
            },
            move |cx| {
                let _ = this_sent.update(cx, |this, _| {
                    this.schedule.disclosed.push_back(sent_session.clone());
                    while this.schedule.disclosed.len() > MAX_DISCLOSED {
                        this.schedule.disclosed.pop_front();
                    }
                });
            },
            move |cx| {
                let _ = this_failed.update(cx, |_, cx| {
                    warn(
                        "meeting-disclosure-send-failed",
                        capture::DISCLOSURE_FAILED,
                        cx,
                    )
                });
            },
            cx,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_post_disclosure(
    runtime: RuntimeHandle,
    notices: Option<NoticeCoordinator>,
    authority: Option<Arc<MeetingRuntime>>,
    capture: Option<CaptureIdentity>,
    session: SessionId,
    apps: Arc<dyn MeetingApps>,
    is_listening: impl Fn(&mut gpui::AsyncApp) -> bool + 'static,
    on_sent: impl Fn(&mut gpui::AsyncApp) + 'static,
    on_failed: impl Fn(&mut gpui::AsyncApp) + 'static,
    cx: &mut gpui::App,
) -> Task<()> {
    cx.spawn(async move |cx| {
        let recording_ended = |cx: &mut gpui::AsyncApp| {
            !is_listening(cx)
                || capture
                    .as_ref()
                    .zip(authority.as_ref())
                    .is_some_and(|(capture, authority)| {
                        !anlg_audio::meeting::CaptureAuthority::is_current(
                            authority.as_ref(),
                            capture,
                        )
                    })
        };
        let mut claim: Option<NativeNoticeClaim> = None;
        let mut reclaiming = false;
        let mut target = ("unknown", "unknown");
        let mut reason = "meeting chat disclosure was not sent".to_owned();
        for attempt in 0..capture::DISCLOSURE_ATTEMPTS {
            if attempt > 0 {
                let retry_wait = cx.background_executor().timer(capture::DISCLOSURE_RETRY);
                if let Some(active_claim) = claim.as_ref() {
                    let handoff = active_claim.handoff_requested().boxed();
                    select(retry_wait, handoff).await;
                } else {
                    retry_wait.await;
                }
            }
            if recording_ended(cx) {
                let mut unconfirmed = false;
                if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                    unconfirmed = active_claim.may_have_dispatched();
                    let (outcome, ledger_reason) = if unconfirmed {
                        (NoticeOutcome::Unconfirmed, "unconfirmed")
                    } else {
                        (NoticeOutcome::CancelledBeforeDispatch, "cancelled")
                    };
                    active_claim
                        .settle(capture, outcome, target.0, ledger_reason)
                        .await;
                }
                if !unconfirmed {
                    record_disclosure(&runtime, &session, target, Delivery::Cancelled, "").await;
                }
                return;
            }
            if claim.is_none()
                && let (Some(notices), Some(capture), Some(authority)) =
                    (&notices, &capture, &authority)
            {
                let outcome = if reclaiming {
                    notices.reclaim_native(capture, authority.as_ref()).await
                } else {
                    notices.claim_native(capture, authority.as_ref()).await
                };
                match outcome {
                    NativeClaimOutcome::Claimed(acquired) => {
                        reclaiming = false;
                        claim = Some(*acquired);
                    }
                    NativeClaimOutcome::Skipped => return,
                    NativeClaimOutcome::Busy => {
                        reason = "meeting disclosure claim queue busy".into();
                        continue;
                    }
                    NativeClaimOutcome::Failed(ServiceError::Closed) => return,
                    NativeClaimOutcome::Failed(error) => {
                        reason = error.to_string();
                        break;
                    }
                }
            }
            // Hand off only when the Meet extension actively acquires and confirms takeover;
            // otherwise retain or reclaim ownership so takeover never drops the disclosure.
            if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                match active_claim.yield_if_requested(capture, target.0).await {
                    NativeYieldOutcome::Retained(kept) => claim = Some(*kept),
                    NativeYieldOutcome::TakenByExtension => {
                        record_disclosure(
                            &runtime,
                            &session,
                            target,
                            Delivery::Cancelled,
                            "extension_takeover",
                        )
                        .await;
                        return;
                    }
                    NativeYieldOutcome::AlreadyHeld => return,
                    NativeYieldOutcome::ReclaimBusy => {
                        reclaiming = true;
                        reason = "meeting disclosure claim queue busy".into();
                        continue;
                    }
                    NativeYieldOutcome::ReclaimFailed(ServiceError::Closed) => return,
                    NativeYieldOutcome::ReclaimFailed(error) => {
                        reason = error.to_string();
                        break;
                    }
                }
            }
            let cancel_reason = if recording_ended(cx) {
                Some("recording_ended")
            } else if notices.as_ref().is_some_and(|notices| !notices.is_enabled()) {
                Some("consent_disabled")
            } else {
                None
            };
            if let Some(cancel_reason) = cancel_reason {
                if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                    active_claim
                        .settle(
                            capture,
                            NoticeOutcome::CancelledBeforeDispatch,
                            target.0,
                            "cancelled",
                        )
                        .await;
                }
                record_disclosure(
                    &runtime,
                    &session,
                    target,
                    Delivery::Cancelled,
                    cancel_reason,
                )
                .await;
                return;
            }
            let sent = match apps.mic_apps().await {
                Err(error) => Err(apps::ChatSendError::BeforeSend(error)),
                Ok(mic) => {
                    let cancel_reason = if recording_ended(cx) {
                        Some("recording_ended")
                    } else if notices.as_ref().is_some_and(|notices| !notices.is_enabled()) {
                        Some("consent_disabled")
                    } else {
                        None
                    };
                    if let Some(cancel_reason) = cancel_reason {
                        if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                            active_claim
                                .settle(
                                    capture,
                                    NoticeOutcome::CancelledBeforeDispatch,
                                    target.0,
                                    "cancelled",
                                )
                                .await;
                        }
                        record_disclosure(
                            &runtime,
                            &session,
                            target,
                            Delivery::Cancelled,
                            cancel_reason,
                        )
                        .await;
                        return;
                    }
                    let mut ids: Vec<String> = mic
                        .into_iter()
                        .map(|app| app.id.trim().to_owned())
                        .filter(|id| !id.is_empty())
                        .collect();
                    ids.dedup();
                    if let Some(active_claim) = claim.as_mut() {
                        active_claim.begin_dispatch();
                    }
                    apps.send_chat(capture::DISCLOSURE_MESSAGE.into(), ids)
                        .await
                }
            };
            match sent {
                Ok(result) => {
                    target = capture::disclosure_target(&result.platform, &result.surface);
                    if result.sent {
                        if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                            active_claim
                                .settle(capture, NoticeOutcome::Sent, target.0, "")
                                .await;
                        }
                        record_disclosure(&runtime, &session, target, Delivery::Sent, "").await;
                        on_sent(cx);
                        return;
                    }
                    reason = Some(result.warnings.join("; "))
                        .filter(|warnings| !warnings.is_empty())
                        .unwrap_or_else(|| "meeting chat mutation was rejected".into());
                    if result.may_have_sent() {
                        if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                            active_claim
                                .settle(capture, NoticeOutcome::Unconfirmed, target.0, "unconfirmed")
                                .await;
                        }
                        tracing::warn!(%reason, platform = target.0, "meeting disclosure send unconfirmed");
                        on_failed(cx);
                        return;
                    }
                    if let Some(active_claim) = claim.as_mut() {
                        active_claim.mark_undispatched();
                    }
                }
                Err(apps::ChatSendError::BeforeSend(error)) => {
                    if let Some(active_claim) = claim.as_mut() {
                        active_claim.mark_undispatched();
                    }
                    target = ("unknown", "unknown");
                    reason = error;
                }
                Err(apps::ChatSendError::Lost(error)) => {
                    target = ("unknown", "unknown");
                    if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
                        active_claim
                            .settle(capture, NoticeOutcome::Unconfirmed, target.0, "no_answer")
                            .await;
                    }
                    tracing::warn!(reason = %error, "meeting disclosure send unconfirmed");
                    on_failed(cx);
                    return;
                }
            }
        }
        let mut unconfirmed = false;
        if let (Some(active_claim), Some(capture)) = (claim.take(), &capture) {
            unconfirmed = active_claim.may_have_dispatched();
            let (outcome, ledger_reason) = if unconfirmed {
                (NoticeOutcome::Unconfirmed, "unconfirmed")
            } else {
                (NoticeOutcome::NotSent, "not_sent")
            };
            active_claim
                .settle(capture, outcome, target.0, ledger_reason)
                .await;
        }
        if unconfirmed {
            tracing::warn!(%reason, "meeting disclosure send unconfirmed");
        } else {
            record_disclosure(&runtime, &session, target, Delivery::NotSent, &reason).await;
            tracing::warn!(%reason, "meeting disclosure was not sent");
        }
        on_failed(cx);
    })
}

/// Shipping's capture warnings: a `toast.warning` that stays until dismissed. Each is posted
/// once, and nothing else in the app says why chat or screens weren't captured or that the
/// participants weren't told.
fn warn(id: &'static str, message: &'static str, cx: &mut gpui::App) {
    super::toasts::show(super::toasts::Toast::warning(message).id(id).sticky(), cx);
}

/// Apps reporting a call in progress themselves, read off the UI thread.
async fn calls(apps: &Arc<dyn MeetingApps>, cx: &gpui::AsyncApp) -> Option<Vec<String>> {
    let apps = apps.clone();
    let executor = cx.background_executor();
    let calls = executor.spawn(async move { apps.calls().await }).await;
    let warn = |error: &String| tracing::warn!(%error, "failed to read meeting calls");
    calls.inspect_err(warn).ok()
}

/// Meeting apps on a call as a recording starts. Only apps holding the microphone without
/// reporting their call send the meeting window through accessibility.
async fn on_call_when_recording_starts(
    apps: &Arc<dyn MeetingApps>,
    reported: &[String],
    cx: &gpui::AsyncApp,
) -> Vec<MicApp> {
    let mic = match apps.mic_apps().await {
        Ok(mic) => mic,
        Err(error) => {
            tracing::warn!(%error, "failed to read microphone usage");
            Vec::new()
        }
    };
    let mut inspections = Vec::new();
    if mic
        .iter()
        .any(|app| apps::is_meeting_capable(app) && !reported.contains(&app.id))
    {
        let timeout = cx
            .background_executor()
            .timer(auto_stop::ACCESSIBILITY_TIMEOUT);
        let timeout = std::pin::pin!(timeout);
        if let Either::Left((Ok(found), _)) = select(apps.inspect(), timeout).await {
            inspections = found;
        }
    }
    auto_stop::on_call_at_start(&mic, &inspections, reported)
}

async fn transact(
    runtime: &RuntimeHandle,
    statements: Vec<anlg_db_execute::TransactionStatement>,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute_transaction(statements)
                .await
                .map(|_| ())
                .map_err(failure)
        })?
        .receive()
        .await
}

/// Stores new chat and the consent replies among it; true when someone declined.
async fn persist_chat(
    runtime: &RuntimeHandle,
    session: &SessionId,
    entries: &[(apps::MeetingCapturedChatMessage, String)],
) -> Result<bool> {
    let captured_at = now_iso();
    transact(
        runtime,
        records::chat_statements(&session.0, entries, &captured_at, now_ms()),
    )
    .await?;
    let mut declined = false;
    for (message, _) in entries {
        let Some(consent) = capture::consent(&message.text) else {
            continue;
        };
        declined |= consent == Consent::Declined;
        let statement =
            capture::consent_statement(&session.0, message.sender.as_deref(), consent, &now_iso());
        if let Err(error) = transact(runtime, vec![statement]).await {
            tracing::error!(%error, "failed to persist participant consent");
        }
    }
    Ok(declined)
}

async fn record_disclosure(
    runtime: &RuntimeHandle,
    session: &SessionId,
    target: (&str, &str),
    delivery: Delivery,
    reason: &str,
) {
    let statement = capture::disclosure_statement(&session.0, &now_iso(), target, delivery, reason);
    if let Err(error) = transact(runtime, vec![statement]).await {
        tracing::error!(%error, "failed to persist disclosure attempt");
    }
}

/// Shipping's `readDueScheduledMeeting`: the event as stored now, if it is still due.
async fn read_due(runtime: &RuntimeHandle, event: &Arc<str>) -> Result<Option<Meeting>> {
    let event = event.clone();
    let rows = runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(
                    format!("{} AND e.id = ? LIMIT 1", auto_start::MEETINGS_SQL),
                    vec![json!(event)],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(rows
        .first()
        .map(Meeting::from_row)
        .filter(|meeting| meeting.due(now_ms())))
}

/// The note may record automatically: still there, and not locked unless revealed.
async fn session_eligible(runtime: &RuntimeHandle, session: &SessionId) -> Result<bool> {
    let session = session.clone();
    let rows = runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(
                    "SELECT 1 FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))"
                        .into(),
                    vec![json!(session), crate::meeting::access::param()],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(!rows.is_empty())
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;
    use futures::executor::block_on;
    use gpui::AppContext as _;

    use super::*;

    #[test]
    fn a_teams_call_starting_again_cancels_the_countdown_from_its_last_call() {
        let session = SessionId("s-1".into());
        let teams = vec!["com.microsoft.teams2".to_owned()];
        let mut schedule = MeetingSchedule::default();
        let countdown = schedule.prompts.key(&session);
        schedule.calls_changed(&session, &teams, &["us.zoom.xos".to_owned()], &[]);
        assert!(
            schedule.prompts.is_active(&countdown),
            "with Teams still off its call, the countdown stops the recording"
        );
        schedule.calls_changed(&session, &teams, &teams, &[]);
        assert_eq!(
            schedule.prompts.consume(&countdown),
            None,
            "the old countdown's timeout must not stop the new call"
        );
    }

    #[test]
    fn a_teams_call_joined_from_the_lobby_stops_the_recording_when_it_ends() {
        let session = SessionId("s-1".into());
        let teams = vec!["com.microsoft.teams2".to_owned()];
        let mut schedule = MeetingSchedule::default();
        schedule.calls_changed(&session, &[], &teams, &[]);
        assert!(
            Pending::call_ended(session, &schedule.triggers, &teams).is_some(),
            "Teams kept the microphone from its lobby, so its reported call is the only trigger"
        );
    }

    fn zoom() -> MicApp {
        MicApp::new("us.zoom.xos", "zoom.us")
    }

    fn zoom_window(active_call: bool) -> apps::Inspection {
        apps::Inspection {
            active_call,
            app: apps::MeetingApp {
                id: zoom().id,
                name: zoom().name,
            },
            pid: 1,
            platform: apps::MeetingPlatform::Zoom,
            surface: apps::MeetingSurface::Native,
            accessibility_trusted: true,
            window_title: Some("Zoom Meeting".into()),
            remote_screen_share: false,
            warnings: vec![],
        }
    }

    /// Applies one auto-stop event while `live` listens, with Zoom as detection's trigger, and
    /// checks its effect, then the recording's latest attempt and whether a stop is pending.
    #[track_caller]
    fn step(
        schedule: &mut MeetingSchedule,
        live: Option<&SessionId>,
        event: Event,
        effect: Option<Effect>,
        after: Option<(u64, bool)>,
    ) {
        assert_eq!(
            schedule.apply_auto_stop(live.cloned(), event, &[zoom().id]),
            effect
        );
        let state = schedule
            .recording
            .as_ref()
            .map(|recording| (recording.attempt, recording.stop.is_some()));
        assert_eq!(state, after);
    }

    fn nothing_on_the_mic(attempt: u64) -> Event<'static> {
        Event::Checked(attempt, Some(Vec::new()), Some(Vec::new()))
    }

    #[test]
    fn auto_stop_transitions_only_for_the_listening_recording() {
        let session = SessionId("s-1".into());
        let live = Some(&session);
        let quiet = [zoom()];
        let pending = Pending::after_stop(session.clone(), &[zoom().id], &quiet, None).unwrap();
        let window = |active| Some(vec![zoom_window(active)]);
        let ended = || CallChanges {
            ended: vec![zoom().id],
            ..CallChanges::default()
        };
        let s = &mut MeetingSchedule::default();

        step(s, None, Event::MicStopped(&quiet), None, None);
        step(s, live, Event::PhaseChanged, None, Some((0, false)));
        // Zoom left the microphone and is back on it: keep recording.
        let confirm = Some(Effect::Confirm(1));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((1, true)));
        let back = Event::Checked(1, Some(quiet.to_vec()), Some(Vec::new()));
        step(s, live, back, None, Some((1, true)));
        // The window still shows the call, so confirm again; then it shows none, so stop.
        let confirm = Some(Effect::Confirm(2));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((2, true)));
        let inspect = Some(Effect::Inspect(2));
        step(s, live, nothing_on_the_mic(2), inspect, Some((2, true)));
        let confirm = Some(Effect::Confirm(3));
        step(
            s,
            live,
            Event::Inspected(2, window(true)),
            confirm,
            Some((3, true)),
        );
        let inspect = Some(Effect::Inspect(3));
        step(s, live, nothing_on_the_mic(3), inspect, Some((3, true)));
        let stop = Some(Effect::Stop(session.clone()));
        step(
            s,
            live,
            Event::Inspected(3, window(false)),
            stop,
            Some((3, false)),
        );
        // An unreadable window asks first.
        let confirm = Some(Effect::Confirm(4));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((4, true)));
        let unreadable = Event::Checked(4, None, Some(Vec::new()));
        step(
            s,
            live,
            unreadable,
            Some(Effect::Inspect(4)),
            Some((4, true)),
        );
        let prompt = Some(Effect::Prompt(pending));
        step(s, live, Event::Inspected(4, None), prompt, Some((4, false)));
        // Zoom back on the microphone, or automatic stop turned off, withdraws a stop.
        let confirm = Some(Effect::Confirm(5));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((5, true)));
        step(s, live, Event::MicStarted(&quiet), None, Some((5, false)));
        let confirm = Some(Effect::Confirm(6));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((6, true)));
        step(s, live, Event::Disabled, None, Some((6, false)));
        // Zoom's reported call ends: confirm while automatic stop is on, for this session only.
        let other = SessionId("s-2".into());
        step(
            s,
            live,
            Event::Calls(&other, ended(), true),
            None,
            Some((6, false)),
        );
        step(
            s,
            live,
            Event::Calls(&session, ended(), false),
            None,
            Some((6, false)),
        );
        let confirm = Some(Effect::Confirm(7));
        step(
            s,
            live,
            Event::Calls(&session, ended(), true),
            confirm,
            Some((7, true)),
        );
        // A prompt stops its listening session when answered with Stop or its countdown.
        let key = s.prompts.key(&session);
        step(s, live, Event::Prompt(&key, false), None, Some((7, true)));
        let stop = Some(Effect::Stop(session.clone()));
        step(s, live, Event::Prompt(&key, true), stop, Some((7, true)));
        // The recording ends, and a check still under way is stale.
        step(s, None, Event::PhaseChanged, None, None);
        step(s, None, nothing_on_the_mic(7), None, None);
    }

    #[test]
    fn stale_confirm_attempt_is_ignored() {
        let session = SessionId("s-1".into());
        let live = Some(&session);
        let quiet = [zoom()];
        let s = &mut MeetingSchedule::default();
        let confirm = Some(Effect::Confirm(1));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((1, true)));
        let confirm = Some(Effect::Confirm(2));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((2, true)));
        step(s, live, nothing_on_the_mic(1), None, Some((2, true)));
        let inspect = Some(Effect::Inspect(2));
        step(s, live, nothing_on_the_mic(2), inspect, Some((2, true)));
    }

    #[test]
    fn disabling_auto_stop_mid_confirm_drops_the_late_result() {
        let session = SessionId("s-1".into());
        let live = Some(&session);
        let quiet = [zoom()];
        let s = &mut MeetingSchedule::default();
        let confirm = Some(Effect::Confirm(1));
        step(s, live, Event::MicStopped(&quiet), confirm, Some((1, true)));
        let inspect = Some(Effect::Inspect(1));
        step(s, live, nothing_on_the_mic(1), inspect, Some((1, true)));
        step(s, live, Event::Disabled, None, Some((1, false)));
        let no_call = Event::Inspected(1, Some(vec![zoom_window(false)]));
        step(s, live, no_call, None, Some((1, false)));
    }

    #[test]
    fn auto_stop_follows_the_capture_before_its_phase_tick() {
        let session = SessionId("s-1".into());
        let quiet = [zoom()];
        let s = &mut MeetingSchedule::default();
        step(s, None, Event::MicStopped(&quiet), None, None);
        // Capture listens before the tick registers it: the stop still confirms.
        let confirm = Some(Effect::Confirm(1));
        step(
            s,
            Some(&session),
            Event::MicStopped(&quiet),
            confirm,
            Some((1, true)),
        );
        // The user stopped before the next tick: the late check inspects no window.
        step(s, None, nothing_on_the_mic(1), None, None);
    }

    #[test]
    fn prompt_after_recording_end_stops_nothing() {
        let session = SessionId("s-1".into());
        let teams = [MicApp::new("com.microsoft.teams2", "Microsoft Teams")];
        let s = &mut MeetingSchedule::default();
        step(
            s,
            Some(&session),
            Event::MicStarted(&teams),
            None,
            Some((0, false)),
        );
        let key = s.prompts.key(&session);
        step(s, None, Event::PhaseChanged, None, None);
        assert!(
            s.triggers.is_empty(),
            "the next recording starts without this one's triggers"
        );
        assert!(
            !s.prompts.is_active(&key),
            "the countdown ends with its recording"
        );
        step(s, None, Event::Prompt(&key, true), None, None);
    }

    #[test]
    fn a_check_that_finds_the_call_elsewhere_leaves_no_check_running() {
        let session = SessionId("s-1".into());
        let recorder = MicApp::new("com.example.recorder", "Recorder");
        let detection = [recorder.id.clone()];
        let mut schedule = MeetingSchedule::default();
        let stopped = Event::MicStopped(std::slice::from_ref(&recorder));
        let confirm = schedule.apply_auto_stop(Some(session.clone()), stopped, &detection);
        assert_eq!(confirm, Some(Effect::Confirm(1)));
        schedule.check = Some(Task::ready(()));
        let zoom_on_call = Event::Checked(1, Some(vec![zoom()]), Some(Vec::new()));
        assert_eq!(
            schedule.apply_auto_stop(Some(session), zoom_on_call, &detection),
            None
        );
        assert!(
            schedule.triggers.contains(&zoom().id),
            "Zoom carries the call"
        );
        assert!(
            schedule.check.is_none(),
            "no stop is pending, so no check runs"
        );
    }

    #[gpui::test]
    fn schedule_watch_retries_failed_read_without_new_snapshot(cx: &mut gpui::TestAppContext) {
        struct Probe {
            _task: Task<()>,
            rows: Vec<Vec<Value>>,
        }

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        let probe = cx.new(|cx| Probe {
            _task: spawn_schedule_watch(
                &runtime,
                "SELECT EXISTS(SELECT 1 FROM events) AS events",
                "SELECT id FROM retry_probe",
                cx,
                |probe: &mut Probe, rows, _| probe.rows.push(rows),
            ),
            rows: Vec::new(),
        });

        // Initial read fails because `retry_probe` does not exist yet.
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(probe.read_with(cx, |probe, _| probe.rows.is_empty()));

        // Create and populate `retry_probe` without touching `events` (no snapshot signal).
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute("CREATE TABLE retry_probe (id TEXT)".into(), vec![])
                        .await
                        .map_err(failure)?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO retry_probe (id) VALUES ('recovered')".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        cx.run_until_parked();
        cx.executor().advance_clock(READ_RETRY);
        for step in 0..400 {
            cx.run_until_parked();
            if probe.read_with(cx, |probe, _| !probe.rows.is_empty()) {
                break;
            }
            if step % 20 == 19 {
                cx.executor().advance_clock(READ_RETRY);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        probe.read_with(cx, |probe, _| {
            assert_eq!(probe.rows.len(), 1);
            assert_eq!(probe.rows[0][0]["id"], "recovered");
        });
        drop(probe);
        block_on(runtime.shutdown()).unwrap();
    }

    #[derive(Clone)]
    enum StubSendOutcome {
        Sent,
        Unconfirmed {
            platform: apps::MeetingPlatform,
            surface: apps::MeetingSurface,
            warnings: Vec<String>,
        },
        PreSendError(String),
        Lost(String),
    }

    struct StubDisclosureApps {
        mic_calls: Arc<std::sync::atomic::AtomicUsize>,
        send_calls: Arc<std::sync::atomic::AtomicUsize>,
        mic_fail: bool,
        send_outcome: StubSendOutcome,
        send_gate: std::sync::Mutex<
            Option<(
                futures::channel::oneshot::Sender<()>,
                futures::channel::oneshot::Receiver<()>,
            )>,
        >,
        on_mic: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl StubDisclosureApps {
        fn succeeding() -> Self {
            Self {
                mic_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                send_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                mic_fail: false,
                send_outcome: StubSendOutcome::Sent,
                send_gate: std::sync::Mutex::new(None),
                on_mic: None,
            }
        }

        fn failing_mic() -> Self {
            Self {
                mic_fail: true,
                ..Self::succeeding()
            }
        }

        fn failing_send_before_dispatch(message: impl Into<String>) -> Self {
            Self {
                send_outcome: StubSendOutcome::PreSendError(message.into()),
                ..Self::succeeding()
            }
        }

        fn unconfirmed_send(
            platform: apps::MeetingPlatform,
            surface: apps::MeetingSurface,
            warnings: Vec<String>,
        ) -> Self {
            Self {
                send_outcome: StubSendOutcome::Unconfirmed {
                    platform,
                    surface,
                    warnings,
                },
                ..Self::succeeding()
            }
        }

        fn lost_send(message: impl Into<String>) -> Self {
            Self {
                send_outcome: StubSendOutcome::Lost(message.into()),
                ..Self::succeeding()
            }
        }

        fn blocking_send() -> (
            Self,
            futures::channel::oneshot::Receiver<()>,
            futures::channel::oneshot::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = futures::channel::oneshot::channel();
            let (release_tx, release_rx) = futures::channel::oneshot::channel();
            let apps = Self {
                send_gate: std::sync::Mutex::new(Some((entered_tx, release_rx))),
                ..Self::succeeding()
            };
            (apps, entered_rx, release_tx)
        }
    }

    impl MeetingApps for StubDisclosureApps {
        fn mic_apps(&self) -> apps::Reply<Vec<MicApp>> {
            self.mic_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(on_mic) = &self.on_mic {
                on_mic();
            }
            let result = if self.mic_fail {
                Err("microphone enumeration unavailable".into())
            } else {
                Ok(vec![MicApp::new("us.zoom.xos", "Zoom")])
            };
            futures::future::ready(result).boxed()
        }

        fn calls(&self) -> apps::Reply<Vec<String>> {
            futures::future::ready(Ok(Vec::new())).boxed()
        }

        fn inspect(&self) -> apps::Reply<Vec<apps::Inspection>> {
            futures::future::ready(Ok(Vec::new())).boxed()
        }

        fn send_chat(&self, _message: String, _mic_app_ids: Vec<String>) -> apps::ChatSendReply {
            self.send_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate = self.send_gate.lock().unwrap().take();
            let outcome = self.send_outcome.clone();
            async move {
                if let Some((entered, release)) = gate {
                    let _ = entered.send(());
                    let _ = release.await;
                }
                match outcome {
                    StubSendOutcome::Sent => Ok(apps::ChatSend {
                        sent: true,
                        app: None,
                        platform: apps::MeetingPlatform::Zoom,
                        surface: apps::MeetingSurface::Native,
                        input_label: None,
                        send_action: Some("sendButton".into()),
                        warnings: Vec::new(),
                    }),
                    StubSendOutcome::Unconfirmed {
                        platform,
                        surface,
                        warnings,
                    } => Ok(apps::ChatSend {
                        sent: false,
                        app: None,
                        platform,
                        surface,
                        input_label: None,
                        send_action: Some("sendButton".into()),
                        warnings,
                    }),
                    StubSendOutcome::PreSendError(error) => {
                        Err(apps::ChatSendError::BeforeSend(error))
                    }
                    StubSendOutcome::Lost(error) => Err(apps::ChatSendError::Lost(error)),
                }
            }
            .boxed()
        }

        fn capture_chat(&self) -> apps::Reply<apps::ChatCapture> {
            futures::future::ready(Err("unused in disclosure tests".into())).boxed()
        }

        fn capture_screen(&self, _reset: bool) -> apps::Reply<apps::ScreenShare> {
            futures::future::ready(Ok(apps::ScreenShare::default())).boxed()
        }

        fn screen_recording_denied(&self) -> bool {
            false
        }

        fn open_url(&self, _url: &str) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    fn count_notice_claims(runtime: &RuntimeHandle, account_id: &str, session_id: &str) -> i64 {
        let claim_key = anlg_db_app::meeting_notice_claim_key(account_id, session_id);
        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query_scalar(
                        "SELECT COUNT(*) FROM local_meeting_notice_claims WHERE claim_key = ?",
                    )
                    .bind(&claim_key)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn saturate_runtime_queue(
        runtime: &RuntimeHandle,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        desktop_runtime::Reply<()>,
        Vec<desktop_runtime::Reply<()>>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        block_on(entered_rx).unwrap();
        let mut fillers = Vec::new();
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            fillers.push(reply);
        }
        assert!(matches!(
            runtime.submit(|_| async { Ok(()) }),
            Err(ServiceError::Busy)
        ));
        (release_tx, blocker, fillers)
    }

    #[gpui::test]
    fn post_disclosure_retries_busy_claim_skips_held_and_warns_when_unavailable(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("disclosure-busy.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES ('s-busy', 'Busy'), ('s-held', 'Held'), ('s-unavail', 'Unavailable')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map(|_| ())
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let meeting = MeetingRuntime::new(dir.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        // 1. Transient `ServiceError::Busy`: retries while capture is current and sends once the
        // DB queue drains.
        let capture_busy = meeting.begin_recording("acct-1", "s-busy", None).unwrap();
        let (release_tx, blocker, fillers) = saturate_runtime_queue(&runtime);
        let apps = Arc::new(StubDisclosureApps::succeeding());
        let sent = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let sent_flag = sent.clone();
        let failed_flag = failed.clone();
        let done_flag = done.clone();
        let _task = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_busy.clone()),
                SessionId("s-busy".into()),
                apps.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                move |_| failed_flag.store(true, Ordering::SeqCst),
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });

        // Attempt 0 hits Busy and enters the retry wait without exiting or failing.
        cx.run_until_parked();
        assert!(!done.load(Ordering::SeqCst));
        assert_eq!(apps.send_calls.load(Ordering::SeqCst), 0);
        assert!(!failed.load(Ordering::SeqCst));

        // Drain the DB queue and advance the retry clock -> retry succeeds and sends disclosure.
        let _ = release_tx.send(());
        block_on(blocker.receive()).unwrap();
        for filler in fillers {
            block_on(filler.receive()).unwrap();
        }
        cx.executor().advance_clock(capture::DISCLOSURE_RETRY);
        for _ in 0..200 {
            cx.run_until_parked();
            if done.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done.load(Ordering::SeqCst));
        assert!(sent.load(Ordering::SeqCst));
        assert!(!failed.load(Ordering::SeqCst));
        assert_eq!(apps.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(count_notice_claims(&runtime, "acct-1", "s-busy"), 1);
        meeting.finish(
            &capture_busy,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Claim already held: exits early without sending or surfacing a failure warning.
        let capture_held = meeting.begin_recording("acct-1", "s-held", None).unwrap();
        assert!(block_on(notices.claim_extension(&capture_held, meeting.as_ref())).is_some());
        let apps_held = Arc::new(StubDisclosureApps::succeeding());
        let sent_held = Arc::new(AtomicBool::new(false));
        let failed_held = Arc::new(AtomicBool::new(false));
        let done_held = Arc::new(AtomicBool::new(false));
        let sent_flag = sent_held.clone();
        let failed_flag = failed_held.clone();
        let done_flag = done_held.clone();
        let _held_task = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_held.clone()),
                SessionId("s-held".into()),
                apps_held.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                move |_| failed_flag.store(true, Ordering::SeqCst),
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if done_held.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done_held.load(Ordering::SeqCst));
        assert_eq!(apps_held.send_calls.load(Ordering::SeqCst), 0);
        assert!(!sent_held.load(Ordering::SeqCst));
        assert!(!failed_held.load(Ordering::SeqCst));
        meeting.finish(
            &capture_held,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 3. Persistent `ServiceError::Busy`: after exhausting attempts, reports the failure warning.
        let capture_unavail = meeting
            .begin_recording("acct-1", "s-unavail", None)
            .unwrap();
        let (release_tx, blocker, fillers) = saturate_runtime_queue(&runtime);
        let apps_unavail = Arc::new(StubDisclosureApps::succeeding());
        let sent_unavail = Arc::new(AtomicBool::new(false));
        let failed_unavail = Arc::new(AtomicBool::new(false));
        let done_unavail = Arc::new(AtomicBool::new(false));
        let sent_flag = sent_unavail.clone();
        let failed_flag = failed_unavail.clone();
        let done_flag = done_unavail.clone();
        let _unavail_task = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_unavail.clone()),
                SessionId("s-unavail".into()),
                apps_unavail.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                move |_| failed_flag.store(true, Ordering::SeqCst),
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..(capture::DISCLOSURE_ATTEMPTS + 5) {
            cx.run_until_parked();
            if done_unavail.load(Ordering::SeqCst) {
                break;
            }
            cx.executor().advance_clock(capture::DISCLOSURE_RETRY);
        }
        assert!(done_unavail.load(Ordering::SeqCst));
        assert_eq!(apps_unavail.send_calls.load(Ordering::SeqCst), 0);
        assert!(!sent_unavail.load(Ordering::SeqCst));
        assert!(
            failed_unavail.load(Ordering::SeqCst),
            "persistent storage unavailability must surface the disclosure failure warning"
        );
        let _ = release_tx.send(());
        block_on(blocker.receive()).unwrap();
        for filler in fillers {
            block_on(filler.receive()).unwrap();
        }
        meeting.finish(
            &capture_unavail,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn cancelled_native_disclosure_releases_undispatched_claim_and_retains_in_flight_dispatch(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("disclosure-cancel.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES ('s-retry', 'Cancel retry'), ('s-inflight', 'Cancel in-flight')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map(|_| ())
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let meeting = MeetingRuntime::new(dir.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        // 1. Task cancelled during retry wait after `mic_apps()` failed (no `send_chat` dispatch):
        // the durable claim row must be released so re-recording the note can still disclose.
        let capture_a = meeting.begin_recording("acct-1", "s-retry", None).unwrap();
        let apps_a = Arc::new(StubDisclosureApps::failing_mic());
        let task_a = cx.update(|cx| {
            spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_a.clone()),
                SessionId("s-retry".into()),
                apps_a.clone(),
                |_| true,
                |_| {},
                |_| {},
                cx,
            )
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if apps_a.mic_calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(apps_a.mic_calls.load(Ordering::SeqCst), 1);
        assert_eq!(apps_a.send_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            count_notice_claims(&runtime, "acct-1", "s-retry"),
            1,
            "claim should be held while waiting to retry"
        );

        // Dropping the GPUI task cancels it before the retry timer fires.
        drop(task_a);
        cx.run_until_parked();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        assert_eq!(
            count_notice_claims(&runtime, "acct-1", "s-retry"),
            0,
            "cancelling before dispatch must release the durable claim row"
        );

        meeting.finish(
            &capture_a,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        let capture_a2 = meeting.begin_recording("acct-1", "s-retry", None).unwrap();
        let reclaimed = block_on(notices.claim_native(&capture_a2, meeting.as_ref()));
        assert!(
            matches!(reclaimed, NativeClaimOutcome::Claimed(_)),
            "recording the same note again must be able to claim disclosure"
        );
        drop(reclaimed);
        block_on(runtime.flush().unwrap().receive()).unwrap();
        meeting.finish(
            &capture_a2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Task cancelled while `send_chat` is in flight (dispatch may have occurred):
        // the durable claim row must be retained to prevent a duplicate notice.
        let capture_b = meeting
            .begin_recording("acct-1", "s-inflight", None)
            .unwrap();
        let (apps_b, mut entered_rx, release_tx) = StubDisclosureApps::blocking_send();
        let apps_b = Arc::new(apps_b);
        let task_b = cx.update(|cx| {
            spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_b.clone()),
                SessionId("s-inflight".into()),
                apps_b.clone(),
                |_| true,
                |_| {},
                |_| {},
                cx,
            )
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if entered_rx.try_recv().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(apps_b.send_calls.load(Ordering::SeqCst), 1);

        drop(task_b);
        cx.run_until_parked();
        assert!(
            release_tx.is_canceled(),
            "dropping task_b must drop the in-flight send_chat future"
        );
        block_on(runtime.flush().unwrap().receive()).unwrap();
        assert_eq!(
            count_notice_claims(&runtime, "acct-1", "s-inflight"),
            1,
            "cancelling while send_chat is in flight must retain the durable claim"
        );
        meeting.finish(
            &capture_b,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        let capture_b2 = meeting
            .begin_recording("acct-1", "s-inflight", None)
            .unwrap();
        assert!(matches!(
            block_on(notices.claim_native(&capture_b2, meeting.as_ref())),
            NativeClaimOutcome::Skipped
        ));
        meeting.finish(
            &capture_b2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        block_on(runtime.shutdown()).unwrap();
    }

    fn notice_claim_state(
        runtime: &RuntimeHandle,
        account_id: &str,
        session_id: &str,
    ) -> Option<String> {
        let claim_key = anlg_db_app::meeting_notice_claim_key(account_id, session_id);
        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query_scalar(
                        "SELECT state FROM local_meeting_notice_claims WHERE claim_key = ?",
                    )
                    .bind(&claim_key)
                    .fetch_optional(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn disclosure_deliveries(
        runtime: &RuntimeHandle,
        session_id: &str,
    ) -> Vec<(String, String, String)> {
        let session_id = session_id.to_owned();
        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query_as(
                        "SELECT platform, delivery, reason
                         FROM session_disclosure_deliveries
                         WHERE session_id = ?
                         ORDER BY attempted_at ASC",
                    )
                    .bind(&session_id)
                    .fetch_all(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn count_legacy_disclosure_attempts(runtime: &RuntimeHandle, session_id: &str) -> i64 {
        let session_id = session_id.to_owned();
        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query_scalar(
                        "SELECT COUNT(*) FROM session_disclosure_attempts WHERE session_id = ?",
                    )
                    .bind(&session_id)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    #[gpui::test]
    fn ambiguous_send_records_unconfirmed_without_not_sent_or_retry(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("disclosure-unconfirmed.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES ('s-slack-ambig', 'Slack ambiguous'), ('s-worker-lost', 'Worker lost')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map(|_| ())
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let meeting = MeetingRuntime::new(dir.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        // 1. Slack Send press error with combined warnings > 64 chars: must store `unconfirmed`
        // in the delivery ledger with a bounded reason code, skip writing legacy `not_sent`,
        // retain the claim, and stop retries without posting a second time.
        let long_warnings = vec![
            "meeting chat composer changed concurrently; its current value was left untouched"
                .to_owned(),
            "failed to press Slack Huddle Send now: AxError(-25204)".to_owned(),
        ];
        assert!(long_warnings.join("; ").chars().count() > 64);
        let capture_a = meeting
            .begin_recording("acct-1", "s-slack-ambig", None)
            .unwrap();
        let apps_a = Arc::new(StubDisclosureApps::unconfirmed_send(
            apps::MeetingPlatform::Slack,
            apps::MeetingSurface::Native,
            long_warnings,
        ));
        let sent_a = Arc::new(AtomicBool::new(false));
        let failed_a = Arc::new(AtomicBool::new(false));
        let done_a = Arc::new(AtomicBool::new(false));
        let sent_flag = sent_a.clone();
        let failed_flag = failed_a.clone();
        let done_flag = done_a.clone();
        let _task_a = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_a.clone()),
                SessionId("s-slack-ambig".into()),
                apps_a.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                move |_| failed_flag.store(true, Ordering::SeqCst),
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if done_a.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Advance past several retry windows to prove retries stopped immediately.
        for _ in 0..3 {
            cx.executor().advance_clock(capture::DISCLOSURE_RETRY);
            cx.run_until_parked();
        }
        assert!(done_a.load(Ordering::SeqCst));
        assert!(!sent_a.load(Ordering::SeqCst));
        assert!(failed_a.load(Ordering::SeqCst));
        assert_eq!(apps_a.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            notice_claim_state(&runtime, "acct-1", "s-slack-ambig").as_deref(),
            Some("unconfirmed")
        );
        assert_eq!(
            disclosure_deliveries(&runtime, "s-slack-ambig"),
            vec![(
                "slack_huddle".to_owned(),
                "unconfirmed".to_owned(),
                "unconfirmed".to_owned(),
            )]
        );
        assert_eq!(
            count_legacy_disclosure_attempts(&runtime, "s-slack-ambig"),
            0,
            "unconfirmed delivery must not insert a legacy not_sent attempt"
        );
        meeting.finish(
            &capture_a,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        let capture_a2 = meeting
            .begin_recording("acct-1", "s-slack-ambig", None)
            .unwrap();
        assert!(matches!(
            block_on(notices.claim_native(&capture_a2, meeting.as_ref())),
            NativeClaimOutcome::Skipped
        ));
        meeting.finish(
            &capture_a2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Lost worker reply after dispatch: retains claim as unconfirmed, records `no_answer`
        // in the delivery ledger (no legacy `not_sent`), and stops retries after one call.
        let capture_b = meeting
            .begin_recording("acct-1", "s-worker-lost", None)
            .unwrap();
        let apps_b = Arc::new(StubDisclosureApps::lost_send(
            "meeting accessibility worker stopped",
        ));
        let failed_b = Arc::new(AtomicBool::new(false));
        let done_b = Arc::new(AtomicBool::new(false));
        let failed_flag = failed_b.clone();
        let done_flag = done_b.clone();
        let _task_b = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_b.clone()),
                SessionId("s-worker-lost".into()),
                apps_b.clone(),
                |_| true,
                |_| {},
                move |_| failed_flag.store(true, Ordering::SeqCst),
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if done_b.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..3 {
            cx.executor().advance_clock(capture::DISCLOSURE_RETRY);
            cx.run_until_parked();
        }
        assert!(done_b.load(Ordering::SeqCst));
        assert!(failed_b.load(Ordering::SeqCst));
        assert_eq!(apps_b.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            notice_claim_state(&runtime, "acct-1", "s-worker-lost").as_deref(),
            Some("unconfirmed")
        );
        assert_eq!(
            disclosure_deliveries(&runtime, "s-worker-lost"),
            vec![(
                "unknown".to_owned(),
                "unconfirmed".to_owned(),
                "no_answer".to_owned(),
            )]
        );
        assert_eq!(
            count_legacy_disclosure_attempts(&runtime, "s-worker-lost"),
            0
        );
        meeting.finish(
            &capture_b,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn pre_send_error_releases_claim_on_stop_so_next_recording_can_claim(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: dir.path().join("disclosure-presend.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions (id, title) VALUES ('s-stop-presend', 'Stop pre-send'), ('s-drop-presend', 'Drop pre-send')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map(|_| ())
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let meeting = MeetingRuntime::new(dir.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        // 1. Recording stops (`is_listening` becomes false) during the retry wait after
        // `send_chat` failed its microphone recheck before dispatching: claim must be released.
        let capture_a = meeting
            .begin_recording("acct-1", "s-stop-presend", None)
            .unwrap();
        let apps_a = Arc::new(StubDisclosureApps::failing_send_before_dispatch(
            "microphone recheck failed before send",
        ));
        let listening = Arc::new(AtomicBool::new(true));
        let done_a = Arc::new(AtomicBool::new(false));
        let listening_check = listening.clone();
        let done_flag = done_a.clone();
        let _task_a = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_a.clone()),
                SessionId("s-stop-presend".into()),
                apps_a.clone(),
                move |_| listening_check.load(Ordering::SeqCst),
                |_| {},
                |_| {},
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if apps_a.send_calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(apps_a.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(count_notice_claims(&runtime, "acct-1", "s-stop-presend"), 1);

        listening.store(false, Ordering::SeqCst);
        cx.executor().advance_clock(capture::DISCLOSURE_RETRY);
        for _ in 0..200 {
            cx.run_until_parked();
            if done_a.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done_a.load(Ordering::SeqCst));
        assert_eq!(
            count_notice_claims(&runtime, "acct-1", "s-stop-presend"),
            0,
            "stopping recording after a pre-send error must release the durable claim"
        );
        meeting.finish(
            &capture_a,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        let capture_a2 = meeting
            .begin_recording("acct-1", "s-stop-presend", None)
            .unwrap();
        let reclaimed_a = block_on(notices.claim_native(&capture_a2, meeting.as_ref()));
        assert!(
            matches!(reclaimed_a, NativeClaimOutcome::Claimed(_)),
            "next recording on the same note must be able to claim the notice"
        );
        drop(reclaimed_a);
        block_on(runtime.flush().unwrap().receive()).unwrap();
        meeting.finish(
            &capture_a2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // 2. Dropping the disclosure task during retry wait after a pre-send error also releases
        // the durable claim so the next recording can claim the notice.
        let capture_b = meeting
            .begin_recording("acct-1", "s-drop-presend", None)
            .unwrap();
        let apps_b = Arc::new(StubDisclosureApps::failing_send_before_dispatch(
            "microphone recheck failed before send",
        ));
        let task_b = cx.update(|cx| {
            spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_b.clone()),
                SessionId("s-drop-presend".into()),
                apps_b.clone(),
                |_| true,
                |_| {},
                |_| {},
                cx,
            )
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if apps_b.send_calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(apps_b.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(count_notice_claims(&runtime, "acct-1", "s-drop-presend"), 1);

        drop(task_b);
        cx.run_until_parked();
        block_on(runtime.flush().unwrap().receive()).unwrap();
        assert_eq!(
            count_notice_claims(&runtime, "acct-1", "s-drop-presend"),
            0,
            "cancelling after a pre-send error must release the durable claim"
        );
        meeting.finish(
            &capture_b,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        let capture_b2 = meeting
            .begin_recording("acct-1", "s-drop-presend", None)
            .unwrap();
        let reclaimed_b = block_on(notices.claim_native(&capture_b2, meeting.as_ref()));
        assert!(
            matches!(reclaimed_b, NativeClaimOutcome::Claimed(_)),
            "next recording after cancellation must be able to claim the notice"
        );
        drop(reclaimed_b);
        block_on(runtime.flush().unwrap().receive()).unwrap();
        meeting.finish(
            &capture_b2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn extension_go_refuses_when_writers_paused_or_closing_and_starts_when_ready(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{path::PathBuf, sync::Mutex};

        use anlg_audio::{
            AudioProvider, CaptureConfig as AudioCaptureConfig, CaptureStream, Error as AudioError,
            meeting::{
                CallApp, CaptureEngine, CaptureProvenance, CaptureScope, ConfirmedCall,
                EngineAvailability, MeetingCapture, MeetingCaptureEngine, MeetingCaptureRequest,
                MicProcessing,
            },
        };
        use anlg_storage::StorageRuntime;
        use futures::channel::oneshot;

        use crate::test_support::wait_until;

        struct TempStorage(PathBuf);
        impl StorageRuntime for TempStorage {
            fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
            fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                Ok(self.0.join("vault"))
            }
        }

        struct NativeStubEngine;
        impl MeetingCaptureEngine for NativeStubEngine {
            fn availability(&self) -> EngineAvailability {
                EngineAvailability::Available {
                    selects_microphone: false,
                }
            }
            fn calls_in_progress(&self) -> std::result::Result<Vec<CallApp>, AudioError> {
                Ok(Vec::new())
            }
            fn open(
                &self,
                _request: MeetingCaptureRequest,
            ) -> std::result::Result<MeetingCapture, AudioError> {
                Err(AudioError::MeetingCaptureUnavailable("test stub".into()))
            }
        }

        struct NativeMockAudio(anlg_audio_mock::MockAudio);
        impl AudioProvider for NativeMockAudio {
            fn open_capture(
                &self,
                config: AudioCaptureConfig,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_capture(config)
            }
            fn open_speaker_capture(
                &self,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_speaker_capture(sample_rate, chunk_size)
            }
            fn open_mic_capture(
                &self,
                device: Option<String>,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_mic_capture(device, sample_rate, chunk_size)
            }
            fn default_device_name(&self) -> String {
                self.0.default_device_name()
            }
            fn list_mic_devices(&self) -> Vec<String> {
                self.0.list_mic_devices()
            }
            fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
                self.0.play_silence()
            }
            fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
                self.0.play_bytes(bytes)
            }
            fn probe_mic(&self, device: Option<String>) -> std::result::Result<(), AudioError> {
                self.0.probe_mic(device)
            }
            fn probe_speaker(&self) -> std::result::Result<(), AudioError> {
                self.0.probe_speaker()
            }
            fn meeting_engine(&self) -> Option<Arc<dyn MeetingCaptureEngine>> {
                Some(Arc::new(NativeStubEngine))
            }
        }

        let _capture_lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        crate::platform::os::go_headless();
        cx.executor().allow_parking();

        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(Profile {
            database: profile.path().join("extension-go.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            block_on(state.changed()).unwrap();
        }
        block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(failure)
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
        let app_entity = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait_until(
            cx.executor(),
            "the app's services and browser bridge",
            || {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| {
                    let app = app_entity.read(cx);
                    app.services.is_some() && app.schedule.started && app.schedule.browser.is_some()
                })
            },
        );

        let resolver: crate::meeting::capture::StartResolver = Arc::new(move |session| {
            Box::pin(async move {
                Ok(crate::meeting::capture::CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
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
        });
        let capture = crate::meeting::capture::CaptureService::spawn(
            runtime.clone(),
            Arc::new(NativeMockAudio(anlg_audio_mock::MockAudio::new(1))),
            Arc::new(TempStorage(profile.path().to_path_buf())),
            resolver,
        )
        .unwrap();
        capture.set_account(Some("acct-1".into()));
        let mut ready_rx = capture.devices().unwrap();
        wait_until(cx.executor(), "the capture devices", || {
            ready_rx.try_recv().is_ok()
        });

        let (playback, playback_rx) = playback::Playback::test_channel();
        let watermark = anlg_camera_watermark_core::CameraWatermark::new(
            None,
            None,
            profile.path().join("camera-agent"),
            Arc::new(|_| {}),
        );
        let notices = NoticeCoordinator::new(runtime.clone());
        let (bridge, mut bridge_rx) =
            MeetingBrowserBridge::new(capture.clone(), watermark, notices);
        let (handler_tx, handler_rx) = futures::channel::mpsc::unbounded();

        let _handler_task = cx.update(|cx| {
            let task = app_entity.update(cx, |app, cx| {
                let services = app.services.as_mut().unwrap();
                services.capture = capture.clone();
                services.playback = playback.clone();
                app.spawn_extension_start_handler(bridge.starts().clone(), handler_rx, cx)
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
            task
        });

        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let drive_to_go =
            |cx: &mut gpui::TestAppContext,
             bridge: &Arc<MeetingBrowserBridge>,
             bridge_rx: &mut futures::channel::mpsc::UnboundedReceiver<ExtensionStartCommand>,
             handler_tx: &futures::channel::mpsc::UnboundedSender<ExtensionStartCommand>,
             tokio_rt: &tokio::runtime::Runtime| {
                let starts = bridge.starts().clone();
                let result = Arc::new(Mutex::new(None));
                let result_slot = result.clone();
                let _start_task = tokio_rt.spawn(async move {
                    let outcome = starts.start_for_account("acct-1".into()).await;
                    *result_slot.lock().unwrap() = Some(outcome);
                });
                let mut req = None;
                wait_until(cx.executor(), "the start request", || {
                    tokio_rt.block_on(tokio::task::yield_now());
                    if let Ok(cmd) = bridge_rx.try_recv() {
                        req = Some(cmd);
                        true
                    } else {
                        false
                    }
                });
                let req = req.unwrap();
                assert!(matches!(req, ExtensionStartCommand::Request(_)));
                handler_tx.unbounded_send(req).unwrap();

                let mut go = None;
                wait_until(cx.executor(), "the Go answer", || {
                    tokio_rt.block_on(tokio::task::yield_now());
                    if let Ok(cmd) = bridge_rx.try_recv() {
                        go = Some(cmd);
                        true
                    } else {
                        false
                    }
                });
                let go = go.unwrap();
                assert!(matches!(go, ExtensionStartCommand::Go(ref g) if g.go));
                (go, result)
            };

        // 1. Writers paused AFTER Request passed and BEFORE Go is handled: Go must refuse via
        // StartReply::Done without touching playback or capture.
        let (go_paused, result_paused) =
            drive_to_go(cx, &bridge, &mut bridge_rx, &handler_tx, &tokio_rt);
        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_tx, mut pause_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_tx.send(pause.await);
        })
        .detach();
        wait_until(cx.executor(), "the writers pausing", || {
            pause_rx
                .try_recv()
                .ok()
                .flatten()
                .transpose()
                .unwrap()
                .is_some()
        });

        handler_tx.unbounded_send(go_paused).unwrap();
        wait_until(cx.executor(), "the start refused while paused", || {
            tokio_rt.block_on(tokio::task::yield_now());
            result_paused.lock().unwrap().is_some()
        });
        let err_paused = result_paused.lock().unwrap().take().unwrap().unwrap_err();
        assert!(
            err_paused.contains("busy"),
            "expected busy refusal, got: {err_paused}"
        );
        assert!(
            playback_rx.try_recv().is_err(),
            "refused Go while writers paused must not pause playback"
        );
        assert!(capture.active_capture().is_none());
        assert_eq!(capture.take_update(u64::MAX).phase, Phase::Idle);

        cx.update(|cx| app_entity.update(cx, |app, cx| app.resume_writers(cx)));

        // 2. Closing set AFTER Request passed and BEFORE Go is handled: Go must refuse via
        // StartReply::Done without touching playback or capture.
        let (go_closing, result_closing) =
            drive_to_go(cx, &bridge, &mut bridge_rx, &handler_tx, &tokio_rt);
        cx.update(|cx| app_entity.update(cx, |app, _| app.closing = true));

        handler_tx.unbounded_send(go_closing).unwrap();
        wait_until(cx.executor(), "the start refused while closing", || {
            tokio_rt.block_on(tokio::task::yield_now());
            result_closing.lock().unwrap().is_some()
        });
        let err_closing = result_closing.lock().unwrap().take().unwrap().unwrap_err();
        assert!(
            err_closing.contains("busy"),
            "expected busy refusal while closing, got: {err_closing}"
        );
        assert!(
            playback_rx.try_recv().is_err(),
            "refused Go while closing must not pause playback"
        );
        assert!(capture.active_capture().is_none());
        assert_eq!(capture.take_update(u64::MAX).phase, Phase::Idle);

        cx.update(|cx| app_entity.update(cx, |app, _| app.closing = false));

        // 3. Valid Go when writers are not paused and app is not closing proceeds: pauses playback
        // and starts extension capture.
        let (go_ok, result_ok) = drive_to_go(cx, &bridge, &mut bridge_rx, &handler_tx, &tokio_rt);
        handler_tx.unbounded_send(go_ok).unwrap();
        wait_until(cx.executor(), "the extension capture", || {
            tokio_rt.block_on(tokio::task::yield_now());
            capture.active_capture().is_some()
        });
        assert!(
            matches!(playback_rx.try_recv(), Ok(playback::Command::Pause)),
            "valid Go should pause playback"
        );
        let active = capture
            .active_capture()
            .expect("valid Go should start capture");
        assert_eq!(active.account_id, "acct-1");
        capture
            .meeting_runtime()
            .confirm(
                &active,
                CaptureScope::Call(ConfirmedCall {
                    pid: 42,
                    bundle_id: "com.google.Chrome".into(),
                    platform: anlg_audio::meeting::CallPlatform::GoogleMeet,
                    call_url: Some("https://meet.google.com/abc-defg-hij".into()),
                }),
                CaptureProvenance {
                    engine: CaptureEngine::NativeMeeting,
                    source_sample_rate: 48_000,
                    mic: MicProcessing::Raw,
                },
            )
            .unwrap();
        wait_until(cx.executor(), "the started capture", || {
            tokio_rt.block_on(tokio::task::yield_now());
            result_ok.lock().unwrap().is_some()
        });
        let started = result_ok.lock().unwrap().take().unwrap().unwrap();
        assert_eq!(started, active);

        tokio_rt.block_on(capture.stop_and_wait_settled_for_test());
        drop(_handler_task);
        drop(bridge);
        drop(capture);
        let _ = window.update(cx, |_, window, _| window.remove_window());
        cx.run_until_parked();
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn disabling_disclosure_consent_before_dispatch_cancels_and_releases_claim(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let meeting =
            anlg_transcription_core::meeting::MeetingRuntime::new(directory.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        let capture_1 = meeting
            .begin_recording("acct-1", "s-consent-off", None)
            .unwrap();
        let disable_notices = notices.clone();
        let apps = Arc::new(StubDisclosureApps {
            on_mic: Some(Arc::new(move || disable_notices.set_enabled(false))),
            ..StubDisclosureApps::succeeding()
        });
        let done = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        let sent_flag = sent.clone();
        let _task = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_1.clone()),
                SessionId("s-consent-off".into()),
                apps.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                |_| {},
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if done.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done.load(Ordering::SeqCst));
        assert!(!sent.load(Ordering::SeqCst));
        assert_eq!(apps.send_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            notice_claim_state(&runtime, "acct-1", "s-consent-off"),
            None
        );
        meeting.finish(
            &capture_1,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );

        // Re-enabling consent lets a subsequent recording claim the notice.
        notices.set_enabled(true);
        let capture_2 = meeting
            .begin_recording("acct-1", "s-consent-off", None)
            .unwrap();
        assert!(matches!(
            block_on(notices.claim_native(&capture_2, meeting.as_ref())),
            NativeClaimOutcome::Claimed(_)
        ));
        meeting.finish(
            &capture_2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stopping_capture_before_dispatch_cancels_without_sending_false_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let meeting =
            anlg_transcription_core::meeting::MeetingRuntime::new(directory.path().join("staging"));
        let notices = NoticeCoordinator::new(runtime.clone());
        notices.set_enabled(true);

        let capture_1 = meeting
            .begin_recording("acct-1", "s-stop-before-dispatch", None)
            .unwrap();
        // Finish capture in MeetingRuntime right before dispatch (simulating Stop during handoff
        // reclaim while `is_listening` has not yet observed the phase update).
        let stop_meeting = meeting.clone();
        let stop_capture = capture_1.clone();
        let apps = Arc::new(StubDisclosureApps {
            on_mic: Some(Arc::new(move || {
                stop_meeting.finish(
                    &stop_capture,
                    anlg_audio::meeting::CaptureEndReason::UserStopped,
                );
            })),
            ..StubDisclosureApps::succeeding()
        });
        let done = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        let sent_flag = sent.clone();
        let _task = cx.update(|cx| {
            let inner = spawn_post_disclosure(
                runtime.clone(),
                Some(notices.clone()),
                Some(meeting.clone()),
                Some(capture_1.clone()),
                SessionId("s-stop-before-dispatch".into()),
                apps.clone(),
                |_| true,
                move |_| sent_flag.store(true, Ordering::SeqCst),
                |_| {},
                cx,
            );
            cx.spawn(async move |_| {
                inner.await;
                done_flag.store(true, Ordering::SeqCst);
            })
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if done.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done.load(Ordering::SeqCst));
        assert!(!sent.load(Ordering::SeqCst));
        assert_eq!(apps.send_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            notice_claim_state(&runtime, "acct-1", "s-stop-before-dispatch"),
            None
        );

        let capture_2 = meeting
            .begin_recording("acct-1", "s-stop-before-dispatch", None)
            .unwrap();
        assert!(matches!(
            block_on(notices.claim_native(&capture_2, meeting.as_ref())),
            NativeClaimOutcome::Claimed(_)
        ));
        meeting.finish(
            &capture_2,
            anlg_audio::meeting::CaptureEndReason::UserStopped,
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn crm_reconnect_callback_revisits_previously_skipped_brief_and_keeps_written_deduplicated(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use futures::StreamExt as _;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        use crate::{
            meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request},
            native_events::NativeEvent,
            product::account::{Account, Claims, User},
        };

        struct CountingBriefProvider(Arc<AtomicUsize>);
        impl ProviderAdapter for CountingBriefProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
                >,
            > {
                self.0.fetch_add(1, Ordering::SeqCst);
                let reply = r#"{"opener":"Prepared brief after reconnect","bullets":["HubSpot deal active"]}"#;
                Box::pin(async move {
                    Ok(
                        futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))])
                            .boxed(),
                    )
                })
            }
        }

        fn wait_for(
            cx: &mut gpui::TestAppContext,
            mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            for _ in 0..400 {
                cx.run_until_parked();
                if ready(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("condition did not become true in time");
        }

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
            block_on(state.changed()).unwrap();
        }

        let now = chrono::Utc::now();
        let start_8m =
            (now + chrono::Duration::minutes(8)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_8m = (now + chrono::Duration::minutes(38))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_10m = (now + chrono::Duration::minutes(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_10m = (now + chrono::Duration::minutes(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let reconnected = Arc::new(AtomicBool::new(false));
        let reconnected_mock = reconnected.clone();
        let server = block_on(
            runtime
                .service(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT OR REPLACE INTO app_settings(id, value_json) VALUES
                                ('automation_pre_meeting_brief_enabled', 'true'),
                                ('automation_pre_meeting_brief_config', ?)"
                                .into(),
                            vec![json!(
                                json!(r#"{"leadMinutes":30,"crmProvider":"hubspot"}"#).to_string()
                            )],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    // Past note with Grace so `ev-written` generates a brief on the initial pass.
                    services
                        .executor
                        .execute(
                            "INSERT INTO humans(id, name, email) VALUES ('h-grace', 'Grace Hopper', 'grace@acme.com')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions(id, title, started_at, created_at) VALUES
                                ('sess-past-grace', 'Grace Sync', '2026-10-01T10:00:00Z', '2026-10-01T10:00:00Z')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents(id, session_id, kind, body_format, body) VALUES
                                ('doc-past-grace', 'sess-past-grace', 'summary', 'markdown', 'Reviewed deployment milestones')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_participants(id, session_id, human_id, display_name, email, source) VALUES
                                ('sp-past-grace', 'sess-past-grace', 'h-grace', 'Grace Hopper', 'grace@acme.com', 'auto')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json) VALUES
                                ('ev-written', 'Grace Follow-up', ?, ?, 0, ?),
                                ('ev-reconnect', 'Ada CRM Sync', ?, ?, 0, ?)"
                                .into(),
                            vec![
                                json!(start_8m),
                                json!(end_8m),
                                json!(r#"[{"name":"Grace Hopper","email":"grace@acme.com"}]"#),
                                json!(start_10m),
                                json!(end_10m),
                                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                            ],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;

                    let server = MockServer::start().await;
                    Mock::given(method("GET"))
                        .and(path("/nango/connections"))
                        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                            "connections": [{
                                "integration_id": "hubspot",
                                "connection_id": "hs-1",
                                "status": "connected"
                            }]
                        })))
                        .mount(&server)
                        .await;
                    Mock::given(method("POST"))
                        .and(path("/crm/contact-context"))
                        .respond_with(move |_: &wiremock::Request| {
                            if !reconnected_mock.load(Ordering::SeqCst) {
                                ResponseTemplate::new(424).set_body_json(json!({
                                    "error": {"code": "reconnect_required"}
                                }))
                            } else {
                                ResponseTemplate::new(200).set_body_json(json!({
                                    "contact": {
                                        "id": "101",
                                        "name": "Ada Lovelace",
                                        "email": "ada@acme.com",
                                        "companyName": "Acme"
                                    },
                                    "deals": [{
                                        "name": "Acme Renewal",
                                        "stage": "Negotiation"
                                    }],
                                    "notes": []
                                }))
                            }
                        })
                        .mount(&server)
                        .await;
                    Ok(server)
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
        let main_window: gpui::AnyWindowHandle = window.into();
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();

        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                app.schedule.started
                    && app.schedule.brief_schedule.is_some()
                    && app.schedule.brief_scheduler.select_due(now_ms(), 30).len() == 2
            })
        });

        let ai_calls = Arc::new(AtomicUsize::new(0));
        let ai_calls_provider = ai_calls.clone();
        let client = automation_runner::AutomationClient::new(
            &server.uri(),
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        cx.update(|cx| {
            let existing = cx.global::<AiViewServices>().clone();
            let ai = Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let adapter: Arc<dyn ProviderAdapter> =
                            Arc::new(CountingBriefProvider(ai_calls_provider.clone()));
                        Box::pin(async move { Ok(adapter) })
                    }),
                    existing.ai.execute.clone(),
                    Arc::new(|_| false),
                )
                .unwrap(),
            );
            cx.set_global(AiViewServices {
                ai,
                context: existing.context,
                approvals: existing.approvals,
            });
            app.update(cx, |app, cx| {
                app.workspace
                    .update(cx, |view, cx| view.set_automation_client(Some(client), cx));
            });
            crate::product::account::set(
                Account {
                    user: Some(User {
                        id: "user-1".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        subscription_status: Some("active".into()),
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            );
        });

        // Initial pass writes `ev-written` via past notes and skips `ev-reconnect` while HubSpot
        // returns 424 reconnect_required.
        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                !app.schedule.brief_running
                    && app
                        .schedule
                        .brief_scheduler
                        .select_due(now_ms(), 30)
                        .is_empty()
                    && ai_calls.load(Ordering::SeqCst) == 1
            })
        });

        let count_sessions = |event_id: &'static str| {
            block_on(
                runtime
                    .read_rows(
                        "SELECT id FROM sessions WHERE event_id = ? AND deleted_at IS NULL".into(),
                        vec![json!(event_id)],
                    )
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .len()
        };
        assert_eq!(count_sessions("ev-written"), 1);
        assert_eq!(count_sessions("ev-reconnect"), 0);

        // Reconnect HubSpot and deliver the successful integration callback deep link.
        reconnected.store(true, Ordering::SeqCst);
        let _ = cx.update(|cx| {
            cx.update_window(main_window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.native_event(
                        NativeEvent::DeepLink {
                            id: 1,
                            raw: format!(
                                "anarlog://integration/callback?integration_id=hubspot&status=success&state={}",
                                crate::product::cloud::begin_integration_flow()
                            ),
                        },
                        window,
                        cx,
                    );
                });
            })
        });

        // The previously skipped meeting is revisited and receives its brief; the already-written
        // meeting is not regenerated.
        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                !app.schedule.brief_running && ai_calls.load(Ordering::SeqCst) == 2
            })
        });
        assert_eq!(count_sessions("ev-reconnect"), 1);
        assert_eq!(ai_calls.load(Ordering::SeqCst), 2);
        let reconnect_note = block_on(
            runtime
                .read_rows(
                    "SELECT d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id
                     WHERE s.event_id = 'ev-reconnect' AND d.kind = 'note'"
                        .into(),
                    vec![],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(
            reconnect_note[0]["body"]
                .as_str()
                .unwrap()
                .contains("Prepared brief after reconnect")
        );

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        drop(server);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn crm_configured_brief_waits_for_automation_client_instead_of_writing_without_crm_context(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        use futures::StreamExt as _;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        use crate::{
            meeting::ai::{AiServices, Part, ProviderAdapter, ProviderEvent, Request},
            product::account::{Account, Claims, User},
        };

        struct PromptCapturingProvider {
            calls: Arc<AtomicUsize>,
            prompts: Arc<Mutex<Vec<String>>>,
        }
        impl ProviderAdapter for PromptCapturingProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::future::BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
                >,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let combined = request
                    .messages
                    .into_iter()
                    .flat_map(|message| message.parts)
                    .filter_map(|part| match part {
                        Part::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.prompts.lock().unwrap().push(combined);
                let reply = r#"{"opener":"Prepared CRM-enriched brief","bullets":["Enterprise expansion active"]}"#;
                Box::pin(async move {
                    Ok(
                        futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))])
                            .boxed(),
                    )
                })
            }
        }

        fn wait_for(
            cx: &mut gpui::TestAppContext,
            mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            for _ in 0..400 {
                cx.run_until_parked();
                if ready(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("condition did not become true in time");
        }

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
            block_on(state.changed()).unwrap();
        }

        let now = chrono::Utc::now();
        let start_10m = (now + chrono::Duration::minutes(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_10m = (now + chrono::Duration::minutes(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let server = block_on(
            runtime
                .service(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT OR REPLACE INTO app_settings(id, value_json) VALUES
                                ('automation_pre_meeting_brief_enabled', 'true'),
                                ('automation_pre_meeting_brief_config', ?)"
                                .into(),
                            vec![json!(
                                json!(r#"{"leadMinutes":30,"crmProvider":"hubspot"}"#).to_string()
                            )],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    // Seed past meeting notes with Ada so local context ALREADY exists.
                    services
                        .executor
                        .execute(
                            "INSERT INTO humans(id, name, email) VALUES ('h-ada', 'Ada Lovelace', 'ada@acme.com')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO sessions(id, title, started_at, created_at) VALUES
                                ('sess-past-ada', 'Ada Intro', '2026-10-01T10:00:00Z', '2026-10-01T10:00:00Z')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents(id, session_id, kind, body_format, body) VALUES
                                ('doc-past-ada', 'sess-past-ada', 'summary', 'markdown', 'Discussed security questionnaire')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_participants(id, session_id, human_id, display_name, email, source) VALUES
                                ('sp-past-ada', 'sess-past-ada', 'h-ada', 'Ada Lovelace', 'ada@acme.com', 'auto')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json) VALUES
                                ('ev-wait-client', 'Ada Enterprise Review', ?, ?, 0, ?)"
                                .into(),
                            vec![
                                json!(start_10m),
                                json!(end_10m),
                                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                            ],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;

                    let server = MockServer::start().await;
                    Mock::given(method("GET"))
                        .and(path("/nango/connections"))
                        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                            "connections": [{
                                "integration_id": "hubspot",
                                "connection_id": "hs-1",
                                "status": "connected"
                            }]
                        })))
                        .mount(&server)
                        .await;
                    Mock::given(method("POST"))
                        .and(path("/crm/contact-context"))
                        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                            "contact": {
                                "id": "101",
                                "name": "Ada Lovelace",
                                "email": "ada@acme.com",
                                "companyName": "Acme"
                            },
                            "deals": [{
                                "name": "Acme Enterprise Expansion",
                                "stage": "Negotiation"
                            }],
                            "notes": []
                        })))
                        .mount(&server)
                        .await;
                    Ok(server)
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
        let main_window: gpui::AnyWindowHandle = window.into();
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();

        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                app.schedule.started
                    && app.schedule.brief_schedule.is_some()
                    && app.schedule.brief_scheduler.select_due(now_ms(), 30).len() == 1
            })
        });

        let ai_calls = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let calls_provider = ai_calls.clone();
        let prompts_provider = prompts.clone();
        cx.update(|cx| {
            let existing = cx.global::<AiViewServices>().clone();
            let ai = Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let adapter: Arc<dyn ProviderAdapter> = Arc::new(PromptCapturingProvider {
                            calls: calls_provider.clone(),
                            prompts: prompts_provider.clone(),
                        });
                        Box::pin(async move { Ok(adapter) })
                    }),
                    existing.ai.execute.clone(),
                    Arc::new(|_| false),
                )
                .unwrap(),
            );
            cx.set_global(AiViewServices {
                ai,
                context: existing.context,
                approvals: existing.approvals,
            });
            // Simulate account/viewer transition: Pro is active while `automation_client` is None.
            crate::product::account::set(
                Account {
                    user: Some(User {
                        id: "user-1".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        subscription_status: Some("active".into()),
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            );
        });

        // `brief_tick` backs off via RetryLater instead of writing a CRM-less brief from past notes.
        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                !app.schedule.brief_running
                    && app
                        .schedule
                        .brief_scheduler
                        .select_due(now_ms(), 30)
                        .is_empty()
                    && app
                        .schedule
                        .brief_scheduler
                        .next_wake(now_ms(), 30)
                        .is_some_and(|delay| delay > Duration::ZERO)
            })
        });
        assert_eq!(ai_calls.load(Ordering::SeqCst), 0);
        let sessions_before = block_on(
            runtime
                .read_rows(
                    "SELECT id FROM sessions WHERE event_id = 'ev-wait-client'".into(),
                    vec![],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(sessions_before.is_empty());

        // Once the automation client arrives, `refresh_brief_after_account_or_client(true, cx)`
        // wakes immediately and writes the brief WITH HubSpot CRM context.
        let client = automation_runner::AutomationClient::new(
            &server.uri(),
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.workspace
                    .update(cx, |view, cx| view.set_automation_client(Some(client), cx));
                app.refresh_brief_after_account_or_client(true, cx);
            });
        });

        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                !app.schedule.brief_running && ai_calls.load(Ordering::SeqCst) == 1
            })
        });
        let captured = prompts.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains("Acme Enterprise Expansion"),
            "expected HubSpot CRM deal in brief prompt, got: {}",
            captured[0]
        );
        assert!(
            captured[0].contains("Discussed security questionnaire"),
            "expected past note in brief prompt"
        );
        let sessions_after = block_on(
            runtime
                .read_rows(
                    "SELECT d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id
                     WHERE s.event_id = 'ev-wait-client' AND d.kind = 'note'"
                        .into(),
                    vec![],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(sessions_after.len(), 1);
        assert!(
            sessions_after[0]["body"]
                .as_str()
                .unwrap()
                .contains("Prepared CRM-enriched brief")
        );

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        drop(server);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn crm_brief_recovers_after_offline_startup_token_refresh_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{
            sync::{
                Arc, Mutex,
                atomic::{AtomicUsize, Ordering},
            },
            time::{SystemTime, UNIX_EPOCH},
        };

        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use futures::{StreamExt, future::BoxFuture};
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header, method, path, query_param},
        };
        use zeroize::Zeroizing;

        use crate::{
            meeting::ai::{AiServices, Part, ProviderAdapter, ProviderEvent, Request},
            product::cloud::{
                CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore,
            },
        };

        #[derive(Default)]
        struct TestMemoryStore(Arc<Mutex<std::collections::HashMap<String, Zeroizing<String>>>>);
        impl SecureStore for TestMemoryStore {
            fn read(
                &self,
                key: String,
            ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>>
            {
                let value = self.0.lock().unwrap().get(&key).cloned();
                Box::pin(async move { Ok(value) })
            }
            fn write(
                &self,
                key: String,
                value: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                self.0.lock().unwrap().insert(key, value);
                Box::pin(async { Ok(()) })
            }
            fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                self.0.lock().unwrap().remove(&key);
                Box::pin(async { Ok(()) })
            }
        }

        struct PromptCapturingProvider {
            calls: Arc<AtomicUsize>,
            prompts: Arc<Mutex<Vec<String>>>,
        }
        impl ProviderAdapter for PromptCapturingProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
                >,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let combined = request
                    .messages
                    .into_iter()
                    .flat_map(|message| message.parts)
                    .filter_map(|part| match part {
                        Part::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.prompts.lock().unwrap().push(combined);
                let reply = r#"{"opener":"Recovered CRM brief","bullets":["Offline recovery deal active"]}"#;
                Box::pin(async move {
                    Ok(
                        futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))])
                            .boxed(),
                    )
                })
            }
        }

        struct NoopCloudHost;
        impl CloudHost for NoopCloudHost {
            fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn copy_text(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn export_recovery(
                &self,
                _: Zeroizing<String>,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn flush_editor(
                &self,
                _: SessionId,
            ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        fn wait_for(
            cx: &mut gpui::TestAppContext,
            mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            for _ in 0..600 {
                cx.run_until_parked();
                if ready(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("condition did not become true in time");
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());

        const ACCOUNT: &str = "11111111-1111-4111-8111-111111111111";
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let make_jwt = |tag: &str| {
            format!(
                "header.{}.sig-{tag}",
                URL_SAFE_NO_PAD.encode(
                    json!({
                        "sub": ACCOUNT,
                        "entitlements": ["hyprnote_pro"],
                        "subscription_status": "active"
                    })
                    .to_string(),
                )
            )
        };
        let expired_jwt = make_jwt("expired");
        let renewed_jwt = make_jwt("renewed");
        let session_payload = |expiry: u64, token: &str| {
            json!({
                "access_token": token,
                "refresh_token": "fixture-refresh",
                "token_type": "bearer",
                "expires_at": expiry,
                "expires_in": 3600,
                "user": {
                    "id": ACCOUNT,
                    "email": "pro@example.invalid",
                    "is_anonymous": false,
                    "aud": "authenticated",
                    "role": "authenticated",
                    "app_metadata": {},
                    "user_metadata": {},
                    "created_at": "2026-01-01T00:00:00Z"
                }
            })
        };

        // Simulate offline startup: token refresh fails with 503 while stored session is expired.
        let offline_attempts = Arc::new(AtomicUsize::new(0));
        let offline_counter = offline_attempts.clone();
        let offline_mock = rt.block_on(
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .respond_with(move |_: &wiremock::Request| {
                    offline_counter.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(503).set_body_string("offline")
                })
                .mount_as_scoped(&server),
        );

        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);

        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().to_path_buf();
        let (runtime, ready) = crate::runtime_bridge::start(desktop_runtime::Profile {
            database: dir.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            block_on(state.changed()).unwrap();
        }

        let store = Arc::new(TestMemoryStore::default());
        rt.block_on(store.write(
            "offline-brief:session".into(),
            Zeroizing::new(session_payload(now_secs.saturating_sub(300), &expired_jwt).to_string()),
        ))
        .unwrap();
        let cloud = rt
            .block_on(CloudServices::new(
                runtime.clone(),
                CloudConfig {
                    supabase: server.uri().parse().unwrap(),
                    api: server.uri().parse().unwrap(),
                    web: server.uri().parse().unwrap(),
                    anon_key: "fixture-anon".into(),
                    callback: "anarlog-dev://auth/callback".parse().unwrap(),
                    secrets: SecretNames::Sandbox("offline-brief".into()),
                    device_fingerprint: "fixture-device".into(),
                    device_name: "Fixture device".into(),
                },
                store,
                Arc::new(NoopCloudHost),
            ))
            .unwrap();

        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES
                                ('automation_pre_meeting_brief_enabled','true'),
                                ('automation_pre_meeting_brief_config',?)"
                                .into(),
                            vec![json!(
                                json!(r#"{"leadMinutes":30,"crmProvider":"hubspot"}"#).to_string()
                            )],
                        )
                        .await
                        .unwrap();
                    services
                        .executor
                        .execute(
                            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                                ('ev-offline-recovery','Recovery Sync',?,?,0,?)"
                                .into(),
                            vec![
                                json!(start_15m),
                                json!(end_15m),
                                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                            ],
                        )
                        .await
                        .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let view_runtime = runtime.clone();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                view_runtime,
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

        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                app.schedule.started
                    && app.schedule.brief_schedule.is_some()
                    && cx.has_global::<AiViewServices>()
            })
        });

        let ai_calls = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let calls_provider = ai_calls.clone();
        let prompts_provider = prompts.clone();
        cx.update(|cx| {
            let existing = cx.global::<AiViewServices>().clone();
            let ai = Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let adapter: Arc<dyn ProviderAdapter> = Arc::new(PromptCapturingProvider {
                            calls: calls_provider.clone(),
                            prompts: prompts_provider.clone(),
                        });
                        Box::pin(async move { Ok(adapter) })
                    }),
                    existing.ai.execute.clone(),
                    Arc::new(|_| false),
                )
                .unwrap(),
            );
            cx.set_global(AiViewServices {
                ai,
                context: existing.context,
                approvals: existing.approvals,
            });
            app.update(cx, |app, cx| app.watch_cloud(cloud.clone(), cx));
        });

        // Even with offline startup refresh failures, `watch_cloud` installs the account-bound
        // automation client immediately (instead of leaving it `None` until identity changes),
        // and no brief is written while credentials remain unrenewed.
        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                app.schedule.started
                    && app.schedule.brief_schedule.is_some()
                    && app.workspace.read(cx).automation_client().is_some()
                    && !app.schedule.brief_running
                    && offline_attempts.load(Ordering::SeqCst) >= 1
            })
        });
        assert_eq!(ai_calls.load(Ordering::SeqCst), 0);

        // Connectivity recovers: token refresh succeeds for the SAME account identity, and CRM
        // endpoints accept the renewed bearer token.
        drop(offline_mock);
        let bearer = format!("Bearer {renewed_jwt}");
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/auth/v1/token"))
                .and(query_param("grant_type", "refresh_token"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(session_payload(now_secs + 3600, &renewed_jwt)),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/nango/connections"))
                .and(header("authorization", bearer.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "connections": [{
                        "integration_id": "hubspot",
                        "connection_id": "hs-conn-1",
                        "status": "connected"
                    }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/crm/contact-context"))
                .and(header("authorization", bearer.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "contact": {
                        "id": "hs-ada",
                        "name": "Ada Lovelace",
                        "email": "ada@acme.com",
                        "company_name": "Acme"
                    },
                    "deals": [{
                        "name": "Offline Recovery Deal",
                        "stage": "Closing",
                        "amount": "$85,000"
                    }],
                    "notes": []
                })))
                .mount(&server)
                .await;
        });

        // Trigger account refresh without changing account identity; `account_refresh::watch`
        // renews credentials and immediately wakes `brief_tick`.
        cloud.notify_manual_refresh(true);

        wait_for(cx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.read(|cx| {
                let app = app.read(cx);
                !app.schedule.brief_running && ai_calls.load(Ordering::SeqCst) == 1
            })
        });
        let captured = prompts.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains("Offline Recovery Deal"),
            "expected CRM deal in brief prompt after credential recovery, got: {}",
            captured[0]
        );
        let sessions_after = block_on(
            runtime
                .read_rows(
                    "SELECT d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id
                     WHERE s.event_id = 'ev-offline-recovery' AND d.kind = 'note'"
                        .into(),
                    vec![],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(sessions_after.len(), 1);
        assert!(
            sessions_after[0]["body"]
                .as_str()
                .unwrap()
                .contains("Recovered CRM brief")
        );

        let _ =
            cx.update(|cx| cx.update_window(main_window, |_, window, _| window.remove_window()));
        drop(server);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_auto_stop_applied_after_the_next_recording_started_stops_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Mutex, mpsc};

        use anlg_audio::{
            AudioProvider, CaptureConfig as AudioConfig, CaptureStream, Error as AudioError,
        };

        use crate::meeting::capture::{CaptureConfig, CaptureService, StartResolver};

        /// Mock audio whose next microphone probe holds the capture worker until released.
        struct HeldAudio(
            anlg_audio_mock::MockAudio,
            Mutex<Option<mpsc::Receiver<()>>>,
        );
        impl AudioProvider for HeldAudio {
            fn open_capture(
                &self,
                config: AudioConfig,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_capture(config)
            }
            fn open_speaker_capture(
                &self,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_speaker_capture(sample_rate, chunk_size)
            }
            fn open_mic_capture(
                &self,
                device: Option<String>,
                sample_rate: u32,
                chunk_size: usize,
            ) -> std::result::Result<CaptureStream, AudioError> {
                self.0.open_mic_capture(device, sample_rate, chunk_size)
            }
            fn default_device_name(&self) -> String {
                self.0.default_device_name()
            }
            fn list_mic_devices(&self) -> Vec<String> {
                self.0.list_mic_devices()
            }
            fn play_silence(&self) -> std::sync::mpsc::Sender<()> {
                self.0.play_silence()
            }
            fn play_bytes(&self, bytes: &'static [u8]) -> std::sync::mpsc::Sender<()> {
                self.0.play_bytes(bytes)
            }
            fn probe_mic(&self, device: Option<String>) -> std::result::Result<(), AudioError> {
                let held = self.1.lock().unwrap().take();
                if let Some(release) = held {
                    let _ = release.recv();
                }
                self.0.probe_mic(device)
            }
            fn probe_speaker(&self) -> std::result::Result<(), AudioError> {
                self.0.probe_speaker()
            }
        }

        let _capture_lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(Profile {
            database: profile.path().join("auto-stop.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Starting
        ) {
            block_on(state.changed()).unwrap();
        }
        block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let note = |title: &str| {
            block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap()
                .summary
                .id
        };
        let (earlier, later) = (note("Earlier meeting"), note("Later meeting"));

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
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cx.read(|cx| app.read(cx).native_ready()) {
            assert!(Instant::now() < deadline, "native services did not start");
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        let resolver: StartResolver = Arc::new(|session| {
            Box::pin(async move {
                Ok(CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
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
        });
        let audio = Arc::new(HeldAudio(
            anlg_audio_mock::MockAudio::new(1),
            Mutex::new(None),
        ));
        let capture = CaptureService::spawn(
            runtime.clone(),
            audio.clone(),
            Arc::new(super::super::ProfileStorage {
                root: profile.path().to_path_buf(),
                vault: profile.path().join("vault"),
            }),
            resolver,
        )
        .unwrap();
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<crate::meeting::MeetingServices>().capture = capture.clone();
        });
        let settled = |session: &SessionId| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let update = capture.take_update(u64::MAX);
                if update.phase != Phase::Loading || Instant::now() >= deadline {
                    return (update.phase, update.session);
                }
                assert_eq!(update.session.as_ref(), Some(session));
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        block_on(capture.start(earlier.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&earlier), (Phase::Listening, Some(earlier.clone())));
        let countdown = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.auto_stop(Event::PhaseChanged, cx);
                app.schedule.prompts.key(&earlier)
            })
        });

        // The worker is held while the countdown for the earlier recording runs out, so its stop
        // is decided while that recording listens and reaches the worker only after the user
        // stopped it and started the next note.
        let (release, held) = mpsc::channel();
        *audio.1.lock().unwrap() = Some(held);
        let probe = capture.microphone(None).unwrap();
        let user_stop = capture.stop().unwrap();
        let next = capture.start(later.clone()).unwrap();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                assert!(app.schedule_notification_action(&countdown, Action::Timeout, cx));
            })
        });
        release.send(()).unwrap();
        block_on(probe).unwrap().unwrap();
        block_on(user_stop).unwrap().unwrap();
        block_on(next).unwrap().unwrap();
        block_on(capture.devices().unwrap()).unwrap().unwrap();
        cx.run_until_parked();

        assert_eq!(settled(&later), (Phase::Listening, Some(later.clone())));
        assert_eq!(
            capture.active_capture().map(|active| active.session_id),
            Some(later.0.to_string())
        );

        // The later recording's own countdown still stops it.
        let countdown = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.auto_stop(Event::PhaseChanged, cx);
                app.schedule.prompts.key(&later)
            })
        });
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                assert!(app.schedule_notification_action(&countdown, Action::Timeout, cx));
            })
        });
        cx.run_until_parked();
        block_on(capture.devices().unwrap()).unwrap().unwrap();
        assert_ne!(settled(&later).0, Phase::Listening);
        assert!(capture.active_capture().is_none());

        drop(capture);
        let _ = window.update(cx, |_, window, _| window.remove_window());
        cx.run_until_parked();
        block_on(runtime.shutdown()).unwrap();
    }
}
