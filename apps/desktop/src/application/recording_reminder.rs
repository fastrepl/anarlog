use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use desktop_runtime::{Result, RuntimeHandle, SessionId};
use futures::{
    StreamExt,
    channel::mpsc,
    future::{Either, select},
};
use gpui::{App, AppContext, AsyncApp, Context, Task, WeakEntity, Window};
use serde_json::json;

use super::{ApplicationView, lock, startup, toasts};
use crate::{
    contracts::{MeetingIntent, ProductRoute},
    i18n,
    meeting::{
        automation::{Platform, apps::MicApp, notify::Prefs},
        model::failure,
        retention,
    },
    platform::context_menu::NativeMenu,
    product::settings,
};

const COUNTDOWN: Duration = Duration::from_secs(5);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

struct CountdownClock {
    wall: SystemTime,
    steady: Instant,
}

struct Verification {
    deadline: Instant,
    eligible: bool,
}

impl Verification {
    fn at_commit(&self, now: Instant) -> Option<bool> {
        (now < self.deadline).then_some(self.eligible)
    }
}

impl CountdownClock {
    fn start() -> Self {
        Self {
            wall: SystemTime::now(),
            steady: Instant::now(),
        }
    }

    fn uninterrupted(&self) -> bool {
        self.wall.elapsed().is_ok_and(|elapsed| {
            elapsed.abs_diff(self.steady.elapsed()) < Duration::from_millis(50)
        })
    }
}

#[derive(Default)]
pub(super) struct Reminder {
    pending: Option<Pending>,
    suppressed: HashSet<SessionId>,
    cancelled: HashSet<SessionId>,
    pub(super) ask: Option<Task<()>>,
}

#[cfg(test)]
impl Reminder {
    pub(super) fn key(&self) -> Option<String> {
        Some(self.pending.as_ref()?.target.key.clone())
    }
}

struct Pending {
    target: Arc<Target>,
    pressed: bool,
    _task: Task<()>,
}

struct Target {
    key: String,
    session: SessionId,
    app: String,
    platform: Arc<dyn Platform>,
    runtime: RuntimeHandle,
    vault: PathBuf,
}

fn dismissal_key(session: &SessionId) -> String {
    format!("dismissed_recording_reminder:{}", session.0)
}

impl Target {
    async fn eligible(self: Arc<Self>) -> Result<bool> {
        let Self {
            runtime,
            vault,
            session,
            ..
        } = &*self;
        let rows = runtime.read_rows(
            "SELECT 1 FROM sessions s
             WHERE s.id = ? AND s.deleted_at IS NULL AND s.locked = 0 AND s.status = 'active'
               AND s.kind IN ('note', 'meeting')
               AND (s.event_id <> '' OR (s.started_at = '' AND s.ended_at = ''))
               AND CASE WHEN json_valid(s.event_json) THEN json_extract(s.event_json, '$.tracking_id') END
                   IS NOT 'anarlog-onboarding-demo-v1'
               AND NOT EXISTS (SELECT 1 FROM transcripts WHERE session_id = s.id)
               AND NOT EXISTS (SELECT 1 FROM session_attachments WHERE session_id = s.id
                               AND (content_type LIKE 'audio/%' OR filename LIKE 'audio.%'))
               AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = ?)
               AND EXISTS (SELECT 1 FROM app_settings WHERE id = 'onboarding_needed' AND value_json = 'false')".into(),
            vec![json!(session), json!(dismissal_key(session))],
        )?.receive().await?;
        if rows.is_empty()
            || retention::directory_has_capture_audio(&retention::session_directory(
                vault, session,
            )?)
            .map_err(failure)?
        {
            return Ok(false);
        }
        self.on_call().await
    }

    async fn on_call(&self) -> Result<bool> {
        let Self {
            runtime,
            platform,
            app,
            ..
        } = self;
        let snapshot = settings::decode(&settings::read(runtime)?.receive().await?)?;
        let prefs = Prefs(Some(&snapshot));
        let policy = prefs.detection();
        Ok(prefs.auto_start_open_note()
            && policy.tracks(app)
            && !(policy.respect_dnd && platform.do_not_disturb())
            && platform.using_mic(app)
            && platform.screen_unlocked())
    }

    async fn already_recorded(self: Arc<Self>, recorded: bool) -> Result<bool> {
        let rows = self.runtime.read_rows(
            "SELECT EXISTS (SELECT 1 FROM transcripts WHERE session_id = s.id)
                 OR EXISTS (SELECT 1 FROM session_attachments WHERE session_id = s.id
                            AND (content_type LIKE 'audio/%' OR filename LIKE 'audio.%')) AS recorded
             FROM sessions s
             WHERE s.id = ? AND s.deleted_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = ?)
               AND EXISTS (SELECT 1 FROM app_settings WHERE id = 'onboarding_needed' AND value_json = 'false')".into(),
            vec![json!(self.session), json!(dismissal_key(&self.session))],
        )?.receive().await?;
        let Some(row) = rows.first() else {
            return Ok(false);
        };
        let recorded = recorded
            || row["recorded"].as_i64() == Some(1)
            || retention::directory_has_capture_audio(&retention::session_directory(
                &self.vault,
                &self.session,
            )?)
            .map_err(failure)?;
        Ok(recorded && self.on_call().await?)
    }

    async fn checked(self: &Arc<Self>, cx: &AsyncApp) -> bool {
        match cx.background_spawn(self.clone().eligible()).await {
            Ok(eligible) => eligible,
            Err(error) => {
                tracing::warn!(%error, "could not verify recording reminder");
                false
            }
        }
    }

    async fn countdown(
        &self,
        mut presses: mpsc::UnboundedReceiver<()>,
        clock: &CountdownClock,
        cx: &AsyncApp,
    ) -> bool {
        let limit = COUNTDOWN + Duration::from_secs(1);
        let deadline = cx.background_executor().now() + limit;
        let monitor = async {
            while clock.uninterrupted() {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let platform = self.platform.clone();
                if !cx
                    .background_spawn(async move { platform.screen_unlocked() })
                    .await
                {
                    break;
                }
            }
        };
        let monitor = std::pin::pin!(monitor);
        let stop = select(monitor, cx.background_executor().timer(limit));
        matches!(
            select(presses.next(), stop).await,
            Either::Left((Some(()), _))
        ) && clock.uninterrupted()
            && cx.background_executor().now() <= deadline
    }

    async fn verify(self: &Arc<Self>, cx: &AsyncApp) -> Verification {
        let deadline = cx.background_executor().now() + VERIFY_TIMEOUT;
        let timeout = cx.background_executor().timer(VERIFY_TIMEOUT);
        let eligible = matches!(
            select(std::pin::pin!(self.checked(cx)), timeout).await,
            Either::Left((true, _))
        );
        Verification { deadline, eligible }
    }
}

fn reminder_toast(
    key: String,
    start: mpsc::UnboundedSender<()>,
    cx: &mut Context<ApplicationView>,
) -> toasts::Toast {
    let view = cx.weak_entity();
    let pressed_view = view.clone();
    let locale = i18n::current_locale(cx);
    let title = i18n::t_resolved("Did you forget to record?", cx);
    toasts::Toast::info(title.text)
        .locale(title.locale)
        .id(key.clone())
        .automatic_countdown(
            COUNTDOWN,
            move |seconds| {
                i18n::tf_resolved_for(locale, "Recording in {0}s", &[("0", &seconds.to_string())])
            },
            move |pressed, cx| {
                _ = pressed_view.update(cx, |view, _| {
                    if let Some(pending) = &mut view.recording_reminder.pending {
                        pending.pressed = pressed;
                    }
                });
                _ = start.unbounded_send(());
            },
        )
        .dismiss_label(i18n::t_resolved("Cancel", cx))
        .on_dismiss(move |_, cx| {
            _ = view.update(cx, |view, cx| view.dismiss_recording_reminder(&key, cx));
        })
}

impl ApplicationView {
    fn visible_note(&self, cx: &App) -> Option<SessionId> {
        if !self.main_window_active
            || self.closing
            || self.writers_paused
            || self.drained
            || self.shutdown_begun()
            || self.product.is_some()
            || startup::is_active(cx)
            || lock::is_gated(cx)
            || self.instruction.read(cx).is_active()
        {
            return None;
        }
        let session = self.workspace.read(cx).visible_session(cx)?;
        (lock::note_access(&session, cx) == lock::NoteAccess::Open).then_some(session)
    }

    fn reminder_valid(&self, target: &Target, cx: &App) -> bool {
        !NativeMenu::active(cx)
            && self.visible_note(cx).as_ref() == Some(&target.session)
            && !self.recording_reminder.suppressed.contains(&target.session)
            && self
                .automation
                .read(cx)
                .reminder_platform(&target.app)
                .is_some()
            && self
                .services
                .as_ref()
                .is_some_and(|services| !(services.capture.active_probe())())
    }

    pub(super) fn sync_recording_reminder(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = &self.recording_reminder.pending {
            if !self.reminder_valid(&pending.target, cx) {
                self.cancel_recording_reminder(cx);
            }
        } else if self.automation.read(cx).prefs().auto_start_open_note()
            && self.visible_note(cx).is_some()
        {
            self.automation
                .update(cx, |automation, cx| automation.watch_open_note(cx));
        }
    }

    pub(super) fn remember_recording(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        self.recording_reminder.suppressed.insert(session.clone());
        self.cancel_recording_reminder(cx);
    }

    pub(super) fn recording_reminder_pressed(&self) -> bool {
        self.recording_reminder
            .pending
            .as_ref()
            .is_some_and(|pending| pending.pressed)
    }

    pub(super) fn cancel_recording_reminder(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.recording_reminder.pending.take() {
            toasts::dismiss(&pending.target.key, cx);
        }
    }

    fn dismiss_recording_reminder(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(pending) = self
            .recording_reminder
            .pending
            .as_ref()
            .filter(|p| p.target.key == key)
        else {
            return;
        };
        let session = pending.target.session.clone();
        self.recording_reminder.cancelled.insert(session.clone());
        self.remember_recording(&session, cx);
        let reply = self.runtime.submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT OR IGNORE INTO app_settings (id, value_json) VALUES (?, 'true')".into(),
                    vec![json!(dismissal_key(&session))],
                )
                .await
                .map_err(failure)
        });
        cx.spawn(async move |_, _| {
            crate::log_err!(async { reply?.receive().await }.await);
        })
        .detach();
    }

    async fn ask_about_new_call(
        this: &WeakEntity<Self>,
        target: &Arc<Target>,
        app: MicApp,
        recorded: bool,
        cx: &mut AsyncApp,
    ) {
        match cx
            .background_spawn(target.clone().already_recorded(recorded))
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(%error, "could not verify the open note's recording");
                return;
            }
        }
        _ = this.update(cx, |view, cx| {
            let automation = view.automation.read(cx);
            if NativeMenu::active(cx)
                || lock::is_gated(cx)
                || view.recording_reminder.cancelled.contains(&target.session)
                || automation.held_mic_since_recording(&app.id)
                || automation.reminder_platform(&app.id).is_none()
            {
                return;
            }
            view.automation.update(cx, |automation, cx| {
                automation.ask_to_record(target.key.clone(), app, true, cx)
            });
        });
    }

    pub(super) fn offer_recording(
        &mut self,
        key: &str,
        app: &MicApp,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let automation = self.automation.read(cx);
        if NativeMenu::active(cx)
            || lock::is_gated(cx)
            || startup::is_active(cx)
            || self
                .product
                .as_ref()
                .is_some_and(|product| matches!(product.read(cx).route, ProductRoute::Onboarding))
        {
            return;
        }
        let Some(platform) = automation.reminder_platform(&app.id) else {
            return;
        };
        let Some(session) = self.visible_note(cx).filter(|_| window.is_visible()) else {
            self.automation.update(cx, |automation, cx| {
                automation.ask_to_record(key.to_owned(), app.clone(), false, cx)
            });
            return;
        };
        let Some(services) = &self.services else {
            return;
        };
        let target = Arc::new(Target {
            key: key.to_owned(),
            session,
            app: app.id.clone(),
            platform,
            runtime: self.runtime.clone(),
            vault: services.vault.clone(),
        });
        if self.recording_reminder.pending.is_some() {
            return;
        }
        let app = app.clone();
        if self.recording_reminder.suppressed.contains(&target.session) {
            self.recording_reminder.ask = Some(cx.spawn(async move |this, cx| {
                Self::ask_about_new_call(&this, &target, app, true, cx).await;
            }));
            return;
        }
        if !self.reminder_valid(&target, cx) {
            return;
        }
        let window = self.window;
        let pending = target.clone();
        let task = cx.spawn(async move |this, cx| {
            let (start, presses) = mpsc::unbounded();
            let eligible = target.checked(cx).await;
            if !eligible {
                Self::ask_about_new_call(&this, &target, app, false, cx).await;
            }
            let shown = eligible
                && this
                    .update(cx, |view, cx| {
                        if !view.reminder_valid(&target, cx) {
                            return false;
                        }
                        toasts::show(reminder_toast(target.key.clone(), start, cx), cx);
                        true
                    })
                    .unwrap_or(false);
            let clock = CountdownClock::start();
            let verification = if shown && target.countdown(presses, &clock, cx).await {
                Some(target.verify(cx).await)
            } else {
                None
            };
            _ = cx.update_window(window, |_, window, cx| {
                this.update(cx, |view, cx| {
                    if !view
                        .recording_reminder
                        .pending
                        .as_ref()
                        .is_some_and(|pending| Arc::ptr_eq(&pending.target, &target))
                    {
                        return;
                    }
                    let actionable = view.toasts.read(cx).showing(&target.key)
                        && window.is_window_active()
                        && window.is_visible()
                        && clock.uninterrupted()
                        && view.reminder_valid(&target, cx);
                    let pressed = view.recording_reminder_pressed();
                    view.cancel_recording_reminder(cx);
                    let Some(verification) = verification.filter(|_| actionable) else {
                        return;
                    };
                    let record = verification.at_commit(cx.background_executor().now());
                    if record == Some(true) {
                        view.automation.update(cx, |automation, cx| {
                            automation.bind_triggers(&target.session, vec![target.app.clone()], cx)
                        });
                        let pending = view.pending_starts.len();
                        view.open_meeting(
                            MeetingIntent::Start {
                                session_id: target.session.clone(),
                            },
                            window,
                            cx,
                        );
                        if let Some((_, manual)) = view.pending_starts.get_mut(pending) {
                            *manual = pressed;
                        }
                    } else if record.is_none() {
                        view.status(
                            crate::i18n::t_resolved(
                                "Recording check timed out. Click Record to start manually.",
                                cx,
                            ),
                            cx,
                        );
                    }
                })
            });
        });
        self.recording_reminder.pending = Some(Pending {
            target: pending,
            pressed: false,
            _task: task,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::automation::tests::Recorder;
    use futures::executor::block_on;

    #[gpui::test]
    fn a_stalled_foreground_cannot_commit_an_expired_positive_check(cx: &mut gpui::TestAppContext) {
        let verified = Verification {
            deadline: cx.executor().now() + VERIFY_TIMEOUT,
            eligible: true,
        };
        assert_eq!(verified.at_commit(cx.executor().now()), Some(true));
        cx.executor().advance_clock(VERIFY_TIMEOUT);
        assert_eq!(verified.at_commit(cx.executor().now()), None);
    }

    #[test]
    fn suspend_invalidates_a_countdown_even_when_focus_and_mic_did_not_change() {
        let mut clock = CountdownClock::start();
        assert!(clock.uninterrupted());
        clock.wall -= Duration::from_secs(30);
        assert!(!clock.uninterrupted());
    }

    #[test]
    fn rechecking_before_recording_rejects_prior_audio_transcripts_and_persistent_dismissals() {
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let sql = |statement: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        sqlx::raw_sql(statement)
                            .execute(services.db.pool())
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };
        sql("INSERT INTO sessions (id) VALUES ('fresh'), ('audio'), ('transcript'), ('dismissed'), ('synced');
            INSERT INTO app_settings (id, value_json) VALUES ('dismissed_recording_reminder:dismissed', 'true');
            INSERT INTO transcripts (id, session_id) VALUES ('t', 'transcript');
            INSERT INTO session_attachments (id, session_id, content_type) VALUES ('a', 'synced', 'audio/mp4')");
        let directory = profile.path().join("sessions/audio");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("audio.mp3"), [0]).unwrap();
        let eligible = |id: &str| {
            block_on(
                Arc::new(Target {
                    key: "call".into(),
                    session: SessionId(id.into()),
                    app: "zoom".into(),
                    platform: Arc::new(Recorder::default()),
                    runtime: runtime.clone(),
                    vault: profile.path().to_owned(),
                })
                .eligible(),
            )
            .unwrap()
        };
        assert!(!eligible("fresh"));
        sql("INSERT INTO app_settings (id, value_json) VALUES ('onboarding_needed', 'false')");
        assert!(eligible("fresh"));
        sql("INSERT INTO app_settings (id, value_json) VALUES ('auto_start_open_note', 'false')");
        assert!(!eligible("fresh"));
        sql("UPDATE app_settings SET value_json = 'true' WHERE id = 'auto_start_open_note'");
        assert!(eligible("fresh"));
        for id in ["audio", "transcript", "dismissed", "synced", "missing"] {
            assert!(!eligible(id), "{id}");
        }
        sql("INSERT INTO transcripts (id, session_id) VALUES ('new', 'fresh')");
        assert!(!eligible("fresh"));
        block_on(runtime.shutdown()).unwrap();
    }
}
