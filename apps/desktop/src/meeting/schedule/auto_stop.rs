use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anlg_notification_interface::{
    Notification, NotificationActionVariant, NotificationCountdown, NotificationIcon,
};
use desktop_runtime::SessionId;

use super::apps::{Inspection, MeetingPlatform, MicApp, is_browser, is_meeting_capable};

pub const CONFIRM_DELAY: Duration = Duration::from_secs(5);
pub const ACCESSIBILITY_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALL_POLL: Duration = Duration::from_secs(5);
pub const CALL_END_GRACE: Duration = Duration::from_secs(20);
pub const PROMPT_SECONDS: u64 = 30;
pub const PROMPT_PREFIX: &str = "auto-stop-ended:";
const PROMPT_SEPARATOR: &str = ":prompt:";

const UNRELIABLE_APP_IDS: &[&str] = &["com.kakao.KakaoTalkMac"];

pub fn candidates(triggers: &[String], stopped: &[MicApp]) -> Vec<String> {
    let quiet: Vec<&String> = triggers
        .iter()
        .filter(|id| stopped.iter().any(|app| &app.id == *id))
        .collect();
    let chosen: Vec<&String> = if quiet.is_empty() {
        triggers.iter().collect()
    } else {
        quiet
    };
    chosen
        .into_iter()
        .filter(|id| !UNRELIABLE_APP_IDS.contains(&id.as_str()))
        .cloned()
        .collect()
}

fn active_check(triggers: &[String], candidates: &[String]) -> Vec<String> {
    let mut ids = candidates.to_vec();
    for id in triggers {
        if UNRELIABLE_APP_IDS.contains(&id.as_str()) && !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

fn still_on_call(triggers: &[String], quiet: &[MicApp], mic: &[MicApp]) -> Vec<MicApp> {
    let meeting_app_went_quiet = quiet.iter().any(is_meeting_capable);
    mic.iter()
        .filter(|app| {
            !quiet.iter().any(|quiet| quiet.id == app.id)
                && is_meeting_capable(app)
                && (!meeting_app_went_quiet || triggers.contains(&app.id))
        })
        .cloned()
        .collect()
}

pub fn shows_active_meeting(inspections: &[Inspection], app_ids: &[String]) -> bool {
    inspections.iter().any(|inspection| {
        app_ids.contains(&inspection.app.id)
            && inspection.active_call
            && inspection.accessibility_trusted
            && inspection.platform != MeetingPlatform::Unknown
            && inspection
                .window_title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty())
            && !inspection.warnings.iter().any(|warning| {
                let warning = warning.to_lowercase();
                warning.contains("ambiguous")
                    || warning.contains("incomplete")
                    || warning.contains("no uniquely validated")
            })
    })
}

pub fn on_call_at_start(
    mic: &[MicApp],
    inspections: &[Inspection],
    calls: &[String],
) -> Vec<MicApp> {
    let mut on_call: Vec<MicApp> = calls
        .iter()
        .map(|id| {
            mic.iter()
                .find(|app| &app.id == id)
                .cloned()
                .unwrap_or_else(|| MicApp::new(id.clone(), ""))
        })
        .collect();
    for app in mic {
        if is_meeting_capable(app)
            && !calls.contains(&app.id)
            && shows_active_meeting(inspections, std::slice::from_ref(&app.id))
        {
            on_call.push(app.clone());
        }
    }
    on_call
}

#[derive(Default)]
pub struct CallWatch {
    seen: HashMap<String, Option<Instant>>,
    read: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct CallChanges {
    pub seed: Vec<String>,
    pub started: Vec<String>,
    pub ended: Vec<String>,
}

impl CallWatch {
    pub fn observe(&mut self, calls: &[String], now: Instant) -> CallChanges {
        let mut changes = CallChanges::default();
        let first = !std::mem::replace(&mut self.read, true);
        for id in calls {
            if self.seen.insert(id.clone(), None).is_none() {
                if first {
                    changes.seed.push(id.clone());
                } else {
                    changes.started.push(id.clone());
                }
            }
        }
        self.seen.retain(|id, missing| {
            if calls.contains(id) {
                return true;
            }
            let since = *missing.get_or_insert(now);
            if now.saturating_duration_since(since) < CALL_END_GRACE {
                return true;
            }
            changes.ended.push(id.clone());
            false
        });
        changes
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub session: SessionId,
    pub candidates: Vec<String>,
    pub stopped: Vec<MicApp>,
    pub require_mic_snapshot: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MicCheck {
    StillActive,
    OnCall(Vec<MicApp>),
    Unconfirmed,
    Inspect,
    Recheck,
}

impl Pending {
    pub fn after_stop(
        session: SessionId,
        triggers: &[String],
        stopped: &[MicApp],
        current: Option<&Pending>,
    ) -> Option<Self> {
        let candidates = candidates(triggers, stopped);
        if candidates.is_empty() {
            return None;
        }
        let require_mic_snapshot = !triggers
            .iter()
            .any(|id| stopped.iter().any(|app| &app.id == id));
        if current.is_some_and(|pending| !pending.require_mic_snapshot) && require_mic_snapshot {
            return None;
        }
        Some(Self {
            session,
            candidates,
            stopped: stopped.to_vec(),
            require_mic_snapshot,
        })
    }

    pub fn call_ended(session: SessionId, triggers: &[String], ended: &[String]) -> Option<Self> {
        let candidates: Vec<String> = triggers
            .iter()
            .filter(|id| ended.contains(id))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return None;
        }
        Some(Self {
            session,
            stopped: candidates
                .iter()
                .map(|id| MicApp::new(id.clone(), ""))
                .collect(),
            candidates,
            require_mic_snapshot: false,
        })
    }

    fn active_check(&self, triggers: &[String]) -> Vec<String> {
        active_check(triggers, &self.candidates)
    }

    pub fn check_mic(
        &self,
        triggers: &[String],
        mic: Result<&[MicApp], ()>,
        calls: Result<&[String], ()>,
        ended: &[String],
    ) -> MicCheck {
        let Ok(calls) = calls else {
            return MicCheck::Recheck;
        };
        if triggers.iter().any(|id| calls.contains(id)) {
            return MicCheck::StillActive;
        }
        let active_check = self.active_check(triggers);
        let mic = mic.map(|mic| {
            mic.iter()
                .filter(|app| !ended.contains(&app.id))
                .cloned()
                .collect::<Vec<_>>()
        });
        match mic.as_deref() {
            Ok(mic) => {
                if mic.iter().any(|app| active_check.contains(&app.id)) {
                    return MicCheck::StillActive;
                }
                let mut quiet = self.stopped.clone();
                for id in &self.candidates {
                    if !quiet.iter().any(|app| &app.id == id) {
                        quiet.push(MicApp::new(id.clone(), ""));
                    }
                }
                let on_call = still_on_call(triggers, &quiet, mic);
                if on_call.is_empty() {
                    MicCheck::Inspect
                } else {
                    MicCheck::OnCall(on_call)
                }
            }
            Err(()) => {
                let unreliable = active_check.len() > self.candidates.len();
                if self.require_mic_snapshot || unreliable {
                    MicCheck::Unconfirmed
                } else {
                    MicCheck::Inspect
                }
            }
        }
    }

    pub fn decide(&self, triggers: &[String], inspections: Option<&[Inspection]>) -> Verdict {
        match inspections {
            Some(inspections)
                if shows_active_meeting(inspections, &self.active_check(triggers)) =>
            {
                Verdict::Recheck
            }
            Some(_) if !self.candidates.iter().any(|id| is_browser(id)) => Verdict::Stop,
            _ => Verdict::Prompt,
        }
    }

    fn primary_app(&self) -> Option<&MicApp> {
        let stopped_candidate = |app: &&MicApp| self.candidates.contains(&app.id);
        self.stopped
            .iter()
            .filter(stopped_candidate)
            .find(|app| is_browser(&app.id))
            .or_else(|| self.stopped.iter().find(stopped_candidate))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Recheck,
    Prompt,
    Stop,
}

pub struct Recording {
    pub session: SessionId,
    pub ended_calls: Vec<String>,
    pub stop: Option<Pending>,
    pub attempt: u64,
}

pub enum Event<'a> {
    PhaseChanged,
    MicStarted(&'a [MicApp]),
    MicStopped(&'a [MicApp]),
    Calls(&'a SessionId, CallChanges, bool),
    Checked(u64, Option<Vec<MicApp>>, Option<Vec<String>>),
    Inspected(u64, Option<Vec<Inspection>>),
    Prompt(&'a str, bool),
    Disabled,
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Confirm(u64),
    Inspect(u64),
    Prompt(Pending),
    Stop(SessionId),
}

impl Recording {
    pub fn confirm(&mut self, pending: Pending) -> Option<Effect> {
        self.attempt += 1;
        self.stop = Some(pending);
        Some(Effect::Confirm(self.attempt))
    }
}

#[derive(Default)]
pub struct Prompts {
    active: HashMap<SessionId, String>,
}

impl Prompts {
    pub fn key(&mut self, session: &SessionId) -> String {
        if let Some(key) = self.active.get(session) {
            return key.clone();
        }
        let key = format!(
            "{PROMPT_PREFIX}{}{PROMPT_SEPARATOR}{}",
            session.0,
            uuid::Uuid::new_v4()
        );
        self.active.insert(session.clone(), key.clone());
        key
    }

    pub fn cancel(&mut self, session: &SessionId) -> bool {
        self.active.remove(session).is_some()
    }

    pub fn is_active(&self, key: &str) -> bool {
        parse(key).is_some_and(|session| self.active.get(&session).map(String::as_str) == Some(key))
    }

    pub fn consume(&mut self, key: &str) -> Option<SessionId> {
        let session = parse(key)?;
        if self.active.get(&session).map(String::as_str) != Some(key) {
            return None;
        }
        self.active.remove(&session);
        Some(session)
    }
}

pub fn parse(key: &str) -> Option<SessionId> {
    let value = key.strip_prefix(PROMPT_PREFIX)?;
    let session = value
        .rfind(PROMPT_SEPARATOR)
        .map_or(value, |index| &value[..index]);
    (!session.is_empty()).then(|| SessionId(session.into()))
}

pub fn prompt(key: String, pending: &Pending) -> Notification {
    let mut notification = Notification::builder()
        .key(key)
        .title(crate::i18n::t_static(
            crate::i18n::active_locale(),
            "Did your meeting end?",
        ))
        .message(crate::i18n::tf_for(
            crate::i18n::active_locale(),
            "Anarlog will stop listening in {seconds} seconds.",
            &[("seconds", &PROMPT_SECONDS.to_string())],
        ))
        .timeout(Duration::from_secs(PROMPT_SECONDS))
        .action_label(crate::i18n::t_static(crate::i18n::active_locale(), "Stop"))
        .action_variant(NotificationActionVariant::Destructive)
        .countdown(NotificationCountdown::StopListening);
    if let Some(app) = pending
        .primary_app()
        .filter(|app| !app.id.is_empty() && !app.id.starts_with("pid:"))
    {
        notification = notification.icon(if app.id.starts_with('/') || app.id.starts_with("~/") {
            NotificationIcon::Path {
                path: app.id.clone(),
            }
        } else {
            NotificationIcon::BundleId {
                bundle_id: app.id.clone(),
            }
        });
    }
    notification.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::schedule::apps::{MeetingApp, MeetingSurface};

    fn session() -> SessionId {
        SessionId("s-1".into())
    }

    fn zoom() -> MicApp {
        MicApp::new("us.zoom.xos", "zoom.us")
    }

    fn chrome() -> MicApp {
        MicApp::new("com.google.Chrome", "Google Chrome")
    }

    fn inspection(app: &MicApp, active: bool) -> Inspection {
        Inspection {
            active_call: active,
            app: MeetingApp {
                id: app.id.clone(),
                name: app.name.clone(),
            },
            pid: 1,
            platform: MeetingPlatform::Zoom,
            surface: MeetingSurface::Native,
            accessibility_trusted: true,
            window_title: Some("Zoom Meeting".into()),
            remote_screen_share: false,
            warnings: vec![],
        }
    }

    #[test]
    fn a_quiet_meeting_app_stops_when_its_window_shows_no_call() {
        let triggers = vec![zoom().id];
        let pending = Pending::after_stop(session(), &triggers, &[zoom()], None).unwrap();
        assert!(!pending.require_mic_snapshot);
        assert_eq!(
            pending.check_mic(&triggers, Ok(&[]), Ok(&[]), &[]),
            MicCheck::Inspect
        );
        assert_eq!(
            pending.decide(&triggers, Some(&[inspection(&zoom(), false)])),
            Verdict::Stop
        );
        assert_eq!(
            pending.decide(&triggers, Some(&[inspection(&zoom(), true)])),
            Verdict::Recheck
        );
        assert_eq!(pending.decide(&triggers, None), Verdict::Prompt);
    }

    #[test]
    fn the_stop_countdown_survives_a_translated_button() {
        let pending = Pending::after_stop(session(), &[zoom().id], &[zoom()], None).unwrap();
        let mut notification = prompt("key".into(), &pending);
        notification.action_label = Some("중지".into());
        assert!(notification.shows_stop_countdown());
        assert!(notification.is_destructive_action());
        assert_eq!(
            notification.timeout,
            Some(Duration::from_secs(PROMPT_SECONDS))
        );
    }

    #[test]
    fn a_teams_call_stops_the_recording_only_when_teams_reports_it_ended() {
        let teams = MicApp::new("com.microsoft.teams2", "Microsoft Teams");
        let blind = Inspection {
            platform: MeetingPlatform::MicrosoftTeams,
            window_title: None,
            ..inspection(&teams, false)
        };
        let held = std::slice::from_ref(&teams);
        let on_call = std::slice::from_ref(&teams.id);
        let window = std::slice::from_ref(&blind);
        assert!(
            on_call_at_start(held, window, &[]).is_empty(),
            "Teams holding the mic without a call must not stop a later recording"
        );

        let triggers: Vec<String> = on_call_at_start(held, window, on_call)
            .into_iter()
            .map(|app| app.id)
            .collect();
        assert_eq!(triggers, on_call);

        let dropped = Pending::after_stop(session(), &triggers, held, None).unwrap();
        assert_eq!(
            dropped.check_mic(&triggers, Ok(&[]), Ok(on_call), &[]),
            MicCheck::StillActive
        );
        assert_eq!(
            dropped.check_mic(&triggers, Ok(&[]), Err(()), &[]),
            MicCheck::Recheck,
            "an unreadable call report must not let the drop stop the call"
        );

        let start = Instant::now();
        let mut watch = CallWatch::default();
        assert_eq!(watch.observe(on_call, start).seed, on_call);
        assert_eq!(
            watch.observe(on_call, start + CALL_POLL),
            CallChanges::default()
        );

        assert_eq!(
            watch.observe(&[], start + CALL_POLL * 2),
            CallChanges::default()
        );
        let ended = watch
            .observe(&[], start + CALL_POLL * 2 + CALL_END_GRACE)
            .ended;
        assert_eq!(ended, on_call);
        let pending = Pending::call_ended(session(), &triggers, &ended).unwrap();
        assert_eq!(
            pending.check_mic(&triggers, Ok(held), Ok(&[]), &ended),
            MicCheck::Inspect
        );
        assert_eq!(pending.decide(&triggers, Some(window)), Verdict::Stop);

        let with_zoom = [triggers.clone(), vec![zoom().id]].concat();
        assert_eq!(
            pending.check_mic(&with_zoom, Ok(&[teams.clone(), zoom()]), Ok(&[]), &ended),
            MicCheck::OnCall(vec![zoom()])
        );
        let zoom_left = Pending::after_stop(session(), &with_zoom, &[zoom()], None).unwrap();
        assert_eq!(
            zoom_left.check_mic(&with_zoom, Ok(held), Ok(&[]), &ended),
            MicCheck::Inspect
        );
        assert_eq!(
            zoom_left.check_mic(&with_zoom, Ok(held), Ok(on_call), &ended),
            MicCheck::StillActive,
            "a Teams call that restarted before the next poll keeps recording"
        );

        assert_eq!(
            watch.observe(on_call, start + CALL_POLL * 8).started,
            on_call
        );
    }

    #[test]
    fn browsers_and_ongoing_calls_never_stop_without_asking() {
        let triggers = vec![chrome().id, zoom().id];
        let pending = Pending::after_stop(session(), &triggers, &[chrome()], None).unwrap();
        assert_eq!(
            pending.check_mic(&triggers, Ok(&[zoom()]), Ok(&[]), &[]),
            MicCheck::OnCall(vec![zoom()])
        );
        assert_eq!(
            pending.check_mic(&triggers, Ok(&[chrome()]), Ok(&[]), &[]),
            MicCheck::StillActive
        );
        assert_eq!(pending.decide(&triggers, Some(&[])), Verdict::Prompt);
        let weaker = Pending::after_stop(
            session(),
            &triggers,
            &[MicApp::new("x", "X")],
            Some(&pending),
        );
        assert_eq!(weaker, None);
    }

    #[test]
    fn a_prompt_stops_only_its_own_session_once() {
        let mut prompts = Prompts::default();
        let key = prompts.key(&session());
        assert_eq!(prompts.key(&session()), key);
        assert_eq!(parse(&key), Some(session()));
        assert_eq!(prompts.consume(&key), Some(session()));
        assert_eq!(prompts.consume(&key), None);
        let stale = prompts.key(&session());
        prompts.cancel(&session());
        assert!(!prompts.is_active(&stale));
        assert_eq!(parse("meeting-detected:1"), None);
    }
}
