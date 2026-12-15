//! Behaviour ported from Char `char/apps/desktop/src/main/camera-watermark/auto-switch.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anlg_audio::meeting::{
    CallPlatform, CaptureAuthority, CaptureIdentity, ConfirmedCall, MeetingLifecycleEvent,
    MeetingLifecycleObserver,
};
use anlg_detect::meeting_camera::{
    BackgroundEffect, BackgroundOutcome, BackgroundReading, NativeMeetingApp, Outcome,
};
use serde::{Deserialize, Serialize};

use crate::prefs::{BackgroundRevision, CameraBackground, PrefsStore};

pub const CAMERA_NAME: &str = "Anarlog Camera";
pub const SETTLE: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraApp {
    Zoom,
    Teams,
    Webex,
    GoogleMeet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraGuidanceKind {
    PickCamera,
    CheckBackgroundFirst,
    TurnOffAppBackground,
    AppBackgroundLeftOn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraGuidance {
    pub session_id: String,
    pub kind: CameraGuidanceKind,
    pub app: CameraApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetCameraOutcome {
    Switched,
    AlreadyUsing,
    AlreadyTried,
    CameraMissing,
    PickerUnavailable,
    Unconfirmed,
    NotInCall,
    Cancelled,
}

impl MeetCameraOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(value.to_string())).ok()
    }

    fn uses_camera(self) -> bool {
        matches!(self, Self::Switched | Self::AlreadyUsing)
    }

    fn needs_notice(self) -> bool {
        matches!(
            self,
            Self::CameraMissing | Self::PickerUnavailable | Self::Unconfirmed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraState {
    pub installed: bool,
    pub can_show_camera: bool,
    pub consumers: Vec<String>,
}

pub trait SwitchHost: Send + Sync {
    fn camera_state(&self) -> Option<CameraState>;
    fn apply_background(&self, background: CameraBackground) -> String;
    fn current_request(&self) -> (CameraBackground, String);
    fn output_hides_room(
        &self,
        expected: CameraBackground,
        request_id: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> bool;
    fn set_recording(&self, recording: bool);
    fn select(
        &self,
        app: NativeMeetingApp,
        pid: i32,
        cancelled: &dyn Fn() -> bool,
    ) -> anlg_detect::meeting_camera::Result<Outcome>;
    fn read_background(
        &self,
        app: NativeMeetingApp,
        pid: i32,
    ) -> anlg_detect::meeting_camera::Result<BackgroundReading>;
    fn turn_off_background(
        &self,
        app: NativeMeetingApp,
        pid: i32,
        known: BackgroundEffect,
        cancelled: &dyn Fn() -> bool,
    ) -> anlg_detect::meeting_camera::Result<BackgroundOutcome>;
}

enum Route {
    Switch(NativeMeetingApp, CameraApp),
    Notice(CameraApp),
    Skip,
}

fn route(call: &ConfirmedCall) -> Route {
    let native = |app: NativeMeetingApp, camera: CameraApp| {
        if call.bundle_id == app.bundle_id() {
            Route::Switch(app, camera)
        } else {
            Route::Skip
        }
    };
    match call.platform {
        CallPlatform::Zoom => native(NativeMeetingApp::Zoom, CameraApp::Zoom),
        CallPlatform::MicrosoftTeams => native(NativeMeetingApp::Teams, CameraApp::Teams),
        CallPlatform::Webex => native(NativeMeetingApp::Webex, CameraApp::Webex),
        CallPlatform::GoogleMeet => Route::Notice(CameraApp::GoogleMeet),
    }
}

pub fn call_uses_camera(consumers: &[String], bundle_id: &str) -> bool {
    let family = if bundle_id.starts_with("us.zoom.") {
        "us.zoom.".to_string()
    } else if bundle_id.starts_with("com.microsoft.teams") {
        "com.microsoft.teams".to_string()
    } else {
        format!("{bundle_id}.")
    };
    consumers
        .iter()
        .any(|id| id == bundle_id || id.starts_with(&family))
}

#[derive(Default)]
struct State {
    tried: HashSet<String>,
    noticed: HashSet<String>,
    unreadable_noticed: HashSet<CameraApp>,
    pending: HashMap<String, Arc<AtomicBool>>,
    recording: HashSet<String>,
}

pub struct Switcher {
    prefs: Arc<PrefsStore>,
    host: Arc<dyn SwitchHost>,
    guide: Arc<dyn Fn(CameraGuidance) + Send + Sync>,
    settle: Duration,
    state: Mutex<State>,
}

impl Switcher {
    pub fn new(
        prefs: Arc<PrefsStore>,
        host: Arc<dyn SwitchHost>,
        guide: Arc<dyn Fn(CameraGuidance) + Send + Sync>,
        settle: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            prefs,
            host,
            guide,
            settle,
            state: Mutex::new(State::default()),
        })
    }

    pub fn meet_outcome(self: &Arc<Self>, capture: &CaptureIdentity, outcome: MeetCameraOutcome) {
        if outcome.needs_notice() {
            self.notice(
                &capture.session_id,
                CameraGuidanceKind::PickCamera,
                CameraApp::GoogleMeet,
            );
        } else if outcome.uses_camera() && self.prefs.get().switches() {
            let this = self.clone();
            let session = capture.session_id.clone();
            std::thread::spawn(move || {
                this.unreadable_notice(&session, CameraApp::GoogleMeet, &|| false)
            });
        }
    }

    pub fn camera_for_extension(&self, browser_bundle_id: &str) -> Option<&'static str> {
        if !self.prefs.get().switches() {
            return None;
        }
        let state = self.host.camera_state()?;
        (state.installed
            && state.can_show_camera
            && !call_uses_camera(&state.consumers, browser_bundle_id))
        .then_some(CAMERA_NAME)
    }

    pub fn set_background(&self, background: CameraBackground) -> crate::Result<()> {
        self.prefs
            .set_background(background, |background| {
                self.host.apply_background(background)
            })
            .map(drop)
    }

    fn update_badge(&self, capture: &CaptureIdentity, recording: bool) {
        let any = {
            let mut state = self.lock();
            if recording {
                state.recording.insert(capture.capture_id.clone());
            } else {
                state.recording.remove(&capture.capture_id);
            }
            !state.recording.is_empty()
        };
        self.host.set_recording(any);
    }

    fn start(self: &Arc<Self>, capture: &CaptureIdentity, authority: Arc<dyn CaptureAuthority>) {
        if !self.prefs.get().switches() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut state = self.lock();
            if state.tried.contains(&capture.session_id)
                || state.pending.contains_key(&capture.capture_id)
            {
                return;
            }
            state.tried.insert(capture.session_id.clone());
            state
                .pending
                .insert(capture.capture_id.clone(), cancel.clone());
        }
        let this = self.clone();
        let capture = capture.clone();
        std::thread::spawn(move || {
            let acted = this.run(&capture, authority.as_ref(), &cancel);
            let mut state = this.lock();
            state.pending.remove(&capture.capture_id);
            if !acted && cancel.load(Ordering::SeqCst) {
                state.tried.remove(&capture.session_id);
            }
        });
    }

    fn cancel(&self, capture: &CaptureIdentity) {
        if let Some(cancel) = self.lock().pending.get(&capture.capture_id) {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    fn run(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
        cancel: &AtomicBool,
    ) -> bool {
        let still_ours = || {
            !cancel.load(Ordering::SeqCst)
                && authority.is_current(capture)
                && !authority.extension_handles_actions(capture)
                && self.prefs.get().switches()
        };
        let interrupted = || !still_ours();
        if !sleep_unless(self.settle, cancel) || !still_ours() {
            return false;
        }
        let Some(call) = authority
            .confirmed_call(capture)
            .filter(|call| call.pid > 0)
        else {
            return false;
        };
        let Some(state) = self.host.camera_state() else {
            return false;
        };
        if !state.installed {
            return false;
        }
        if !state.can_show_camera {
            tracing::info!(
                reason = "camera_unavailable",
                "camera_watermark_switch_skipped"
            );
            return false;
        }
        if !still_ours() {
            return false;
        }
        let showing = call_uses_camera(&state.consumers, &call.bundle_id);
        let (app, camera_app) = match route(&call) {
            Route::Skip => return false,
            Route::Notice(camera_app) => {
                if !showing {
                    self.notice(
                        &capture.session_id,
                        CameraGuidanceKind::PickCamera,
                        camera_app,
                    );
                }
                return !showing;
            }
            Route::Switch(app, camera_app) => (app, camera_app),
        };
        if !showing {
            let outcome = self
                .host
                .select(app, call.pid, &interrupted)
                .unwrap_or(Outcome::Unconfirmed);
            tracing::info!(
                app = app.as_str(),
                outcome = outcome.as_str(),
                "camera_watermark_switch"
            );
            match outcome {
                Outcome::Switched => {}
                Outcome::Cancelled => return false,
                _ => {
                    self.notice(
                        &capture.session_id,
                        CameraGuidanceKind::PickCamera,
                        camera_app,
                    );
                    return true;
                }
            }
        }
        self.app_background(capture, app, camera_app, call.pid, &still_ours);
        true
    }

    fn app_background(
        &self,
        capture: &CaptureIdentity,
        app: NativeMeetingApp,
        camera_app: CameraApp,
        pid: i32,
        still_ours: &dyn Fn() -> bool,
    ) {
        if !still_ours() {
            return;
        }
        let reading = self
            .host
            .read_background(app, pid)
            .unwrap_or(BackgroundReading::Unavailable);
        let effect = match reading {
            BackgroundReading::On(effect) => effect,
            BackgroundReading::Off | BackgroundReading::NoCall => return,
            BackgroundReading::Unavailable | BackgroundReading::Unsupported => {
                tracing::info!(
                    app = app.as_str(),
                    reading = reading.as_str(),
                    "camera_watermark_app_background"
                );
                self.unreadable_notice(&capture.session_id, camera_app, &|| !still_ours());
                return;
            }
        };
        let Some(hidden) = self.hide_room(effect) else {
            tracing::info!(
                app = app.as_str(),
                char_background = "failed",
                "camera_watermark_app_background"
            );
            return;
        };
        let confirmed = self
            .host
            .output_hides_room(hidden.background, &hidden.request_id, &|| !still_ours());
        let intent = || still_ours() && self.prefs.background() == hidden.saved;
        if !intent() {
            hidden.undo(self);
            return;
        }
        if !confirmed {
            hidden.undo(self);
            self.notice(
                &capture.session_id,
                CameraGuidanceKind::AppBackgroundLeftOn,
                camera_app,
            );
            return;
        }
        let result = self
            .host
            .turn_off_background(app, pid, effect, &|| !intent())
            .unwrap_or(BackgroundOutcome::Unavailable);
        tracing::info!(
            app = app.as_str(),
            outcome = result.as_str(),
            "camera_watermark_app_background"
        );
        match result {
            BackgroundOutcome::Cancelled => hidden.undo(self),
            BackgroundOutcome::TurnedOff(_) | BackgroundOutcome::AlreadyOff => {}
            _ => self.notice(
                &capture.session_id,
                CameraGuidanceKind::TurnOffAppBackground,
                camera_app,
            ),
        }
    }

    fn hide_room(&self, effect: BackgroundEffect) -> Option<HiddenRoom> {
        let saved = self.prefs.background();
        if saved.background.hides_room() {
            let (background, request_id) = self.host.current_request();
            return (background == saved.background).then_some(HiddenRoom {
                background,
                request_id,
                saved,
                undo: None,
            });
        }
        let target = match effect {
            BackgroundEffect::Blur => CameraBackground::Blur,
            BackgroundEffect::Image => CameraBackground::DEFAULT_IMAGE,
        };
        let (written, request_id) = self
            .prefs
            .set_background_if(saved, target, |target| self.host.apply_background(target))
            .ok()??;
        Some(HiddenRoom {
            background: target,
            request_id,
            saved: written,
            undo: Some(saved.background),
        })
    }

    fn notice(&self, session_id: &str, kind: CameraGuidanceKind, app: CameraApp) {
        if !self.lock().noticed.insert(session_id.to_string()) {
            return;
        }
        (self.guide)(CameraGuidance {
            session_id: session_id.to_string(),
            kind,
            app,
        });
    }

    fn unreadable_notice(&self, session_id: &str, app: CameraApp, cancelled: &dyn Fn() -> bool) {
        if !self.lock().unreadable_noticed.insert(app) {
            return;
        }
        let (background, request_id) = self.host.current_request();
        let hidden = background.hides_room()
            && self.prefs.get().background == background
            && self
                .host
                .output_hides_room(background, &request_id, cancelled);
        let kind = if hidden {
            CameraGuidanceKind::TurnOffAppBackground
        } else {
            CameraGuidanceKind::CheckBackgroundFirst
        };
        self.notice(session_id, kind, app);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct HiddenRoom {
    background: CameraBackground,
    request_id: String,
    saved: BackgroundRevision,
    undo: Option<CameraBackground>,
}

impl HiddenRoom {
    fn undo(&self, switcher: &Switcher) {
        let Some(previous) = self.undo else {
            return;
        };
        let _ = switcher
            .prefs
            .set_background_if(self.saved, previous, |previous| {
                switcher.host.apply_background(previous)
            });
    }
}

pub struct SwitchObserver(pub Arc<Switcher>);

impl MeetingLifecycleObserver for SwitchObserver {
    fn on_lifecycle(&self, event: &MeetingLifecycleEvent, authority: Arc<dyn CaptureAuthority>) {
        self.0.on_lifecycle(event, authority);
    }
}

impl Switcher {
    pub fn on_lifecycle(
        self: &Arc<Self>,
        event: &MeetingLifecycleEvent,
        authority: Arc<dyn CaptureAuthority>,
    ) {
        match event {
            MeetingLifecycleEvent::Started { capture, .. } => {
                self.update_badge(capture, true);
                self.start(capture, authority);
            }
            MeetingLifecycleEvent::Resumed { capture } => self.update_badge(capture, true),
            MeetingLifecycleEvent::Paused { capture } => self.update_badge(capture, false),
            MeetingLifecycleEvent::Ended { capture, .. } => {
                self.cancel(capture);
                self.update_badge(capture, false);
            }
            MeetingLifecycleEvent::ExtensionAttached { capture } => self.cancel(capture),
            MeetingLifecycleEvent::ExtensionDetached { .. } => {}
        }
    }
}

fn sleep_unless(duration: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline - Instant::now()));
    }
    !cancel.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use anlg_audio::meeting::{CaptureEndReason, CaptureEngine, CaptureScope, LifecycleOwner};

    use super::*;
    use crate::prefs::CameraScene;

    const DUSK: CameraBackground = CameraBackground::Scene {
        scene: CameraScene::Dusk,
    };

    type Hook = Box<dyn FnOnce() + Send>;

    struct FakeHost {
        prefs: Arc<PrefsStore>,
        camera: Mutex<Option<CameraState>>,
        select: Mutex<Outcome>,
        reading: Mutex<Option<BackgroundReading>>,
        turn_off: Mutex<BackgroundOutcome>,
        hides: Mutex<Option<bool>>,
        during_receipt: Mutex<Option<Hook>>,
        before_apply: Mutex<Option<(u32, Hook)>>,
        request: Mutex<(CameraBackground, u32)>,
        steps: Mutex<Vec<String>>,
        badge: Mutex<Vec<bool>>,
    }

    impl FakeHost {
        fn new(prefs: Arc<PrefsStore>) -> Arc<Self> {
            Arc::new(Self {
                prefs,
                camera: Mutex::new(Some(CameraState {
                    installed: true,
                    can_show_camera: true,
                    consumers: vec![],
                })),
                select: Mutex::new(Outcome::Switched),
                reading: Mutex::new(Some(BackgroundReading::Off)),
                turn_off: Mutex::new(BackgroundOutcome::AlreadyOff),
                hides: Mutex::new(None),
                during_receipt: Mutex::new(None),
                before_apply: Mutex::new(None),
                request: Mutex::new((CameraBackground::None, 0)),
                steps: Mutex::new(vec![]),
                badge: Mutex::new(vec![]),
            })
        }

        fn step(&self, step: String) {
            self.steps.lock().unwrap().push(step);
        }

        fn steps(&self) -> Vec<String> {
            self.steps.lock().unwrap().clone()
        }
    }

    fn name(background: CameraBackground) -> &'static str {
        match background {
            CameraBackground::None => "none",
            CameraBackground::Blur => "blur",
            CameraBackground::Scene { .. } => "image",
        }
    }

    impl SwitchHost for FakeHost {
        fn camera_state(&self) -> Option<CameraState> {
            self.camera.lock().unwrap().clone()
        }
        fn apply_background(&self, background: CameraBackground) -> String {
            let next = self.request.lock().unwrap().1 + 1;
            let hook = {
                let mut hook = self.before_apply.lock().unwrap();
                match hook.take() {
                    Some((request, run)) if request == next => Some(run),
                    other => {
                        *hook = other;
                        None
                    }
                }
            };
            if let Some(run) = hook {
                run();
            }
            let mut request = self.request.lock().unwrap();
            *request = (background, request.1 + 1);
            self.step(format!("apply {}", name(background)));
            format!("r-{}", request.1)
        }
        fn current_request(&self) -> (CameraBackground, String) {
            let request = self.request.lock().unwrap();
            (request.0, format!("r-{}", request.1))
        }
        fn output_hides_room(
            &self,
            expected: CameraBackground,
            request_id: &str,
            cancelled: &dyn Fn() -> bool,
        ) -> bool {
            if let Some(hook) = self.during_receipt.lock().unwrap().take() {
                hook();
            }
            let current = self.current_request();
            let hidden =
                !cancelled()
                    && current == (expected, request_id.to_string())
                    && self.hides.lock().unwrap().unwrap_or(
                        expected.hides_room() && self.prefs.get().background == expected,
                    );
            self.step(format!("hides room: {hidden}"));
            hidden
        }
        fn set_recording(&self, recording: bool) {
            self.badge.lock().unwrap().push(recording);
        }
        fn select(
            &self,
            app: NativeMeetingApp,
            pid: i32,
            cancelled: &dyn Fn() -> bool,
        ) -> anlg_detect::meeting_camera::Result<Outcome> {
            if cancelled() {
                return Ok(Outcome::Cancelled);
            }
            self.step(format!("select {} {pid}", app.as_str()));
            Ok(*self.select.lock().unwrap())
        }
        fn read_background(
            &self,
            app: NativeMeetingApp,
            _pid: i32,
        ) -> anlg_detect::meeting_camera::Result<BackgroundReading> {
            self.step(format!("read {}", app.as_str()));
            self.reading
                .lock()
                .unwrap()
                .ok_or(anlg_detect::meeting_camera::Error::PermissionRequired)
        }
        fn turn_off_background(
            &self,
            app: NativeMeetingApp,
            _pid: i32,
            known: BackgroundEffect,
            cancelled: &dyn Fn() -> bool,
        ) -> anlg_detect::meeting_camera::Result<BackgroundOutcome> {
            if cancelled() {
                return Ok(BackgroundOutcome::Cancelled);
            }
            self.step(format!("turn off {} {}", app.as_str(), known.as_str()));
            Ok(*self.turn_off.lock().unwrap())
        }
    }

    struct FakeAuthority {
        current: AtomicBool,
        extension: AtomicBool,
        call: Mutex<Option<ConfirmedCall>>,
    }

    impl CaptureAuthority for FakeAuthority {
        fn is_current(&self, _capture: &CaptureIdentity) -> bool {
            self.current.load(Ordering::SeqCst)
        }
        fn confirmed_call(&self, _capture: &CaptureIdentity) -> Option<ConfirmedCall> {
            self.call.lock().unwrap().clone()
        }
        fn extension_handles_actions(&self, _capture: &CaptureIdentity) -> bool {
            self.extension.load(Ordering::SeqCst)
        }
    }

    fn call(platform: CallPlatform, pid: i32) -> ConfirmedCall {
        let bundle_id = match platform {
            CallPlatform::Zoom => "us.zoom.xos",
            CallPlatform::MicrosoftTeams => "com.microsoft.teams2",
            CallPlatform::Webex => "Cisco-Systems.Spark",
            CallPlatform::GoogleMeet => "com.google.Chrome",
        };
        ConfirmedCall {
            pid,
            bundle_id: bundle_id.into(),
            platform,
            call_url: None,
        }
    }

    struct Setup {
        prefs: Arc<PrefsStore>,
        host: Arc<FakeHost>,
        authority: Arc<FakeAuthority>,
        switcher: Arc<Switcher>,
        guidance: Arc<Mutex<Vec<CameraGuidance>>>,
        captures: Mutex<u32>,
    }

    impl Setup {
        fn new(call: Option<ConfirmedCall>) -> Self {
            Self::with_settle(call, Duration::ZERO)
        }

        fn with_settle(call: Option<ConfirmedCall>, settle: Duration) -> Self {
            let prefs = Arc::new(PrefsStore::load(None));
            prefs.set_enabled(true).unwrap();
            prefs.set_auto_switch(true).unwrap();
            let host = FakeHost::new(prefs.clone());
            let guidance = Arc::new(Mutex::new(vec![]));
            let sink = guidance.clone();
            let switcher = Switcher::new(
                prefs.clone(),
                host.clone(),
                Arc::new(move |g| sink.lock().unwrap().push(g)),
                settle,
            );
            Self {
                prefs,
                host,
                authority: Arc::new(FakeAuthority {
                    current: AtomicBool::new(true),
                    extension: AtomicBool::new(false),
                    call: Mutex::new(call),
                }),
                switcher,
                guidance,
                captures: Mutex::new(0),
            }
        }

        fn capture(&self, session: &str) -> CaptureIdentity {
            let mut count = self.captures.lock().unwrap();
            *count += 1;
            CaptureIdentity {
                account_id: "account".into(),
                session_id: session.into(),
                capture_id: format!("capture-{count}"),
            }
        }

        fn event(&self, event: MeetingLifecycleEvent) {
            self.switcher.on_lifecycle(&event, self.authority.clone());
        }

        fn begin(&self, capture: &CaptureIdentity) {
            self.event(MeetingLifecycleEvent::Started {
                capture: capture.clone(),
                scope: CaptureScope::System,
                owner: LifecycleOwner::App,
                engine: CaptureEngine::NativeMeeting,
            });
        }

        fn end(&self, capture: &CaptureIdentity) {
            self.event(MeetingLifecycleEvent::Ended {
                capture: capture.clone(),
                reason: CaptureEndReason::UserStopped,
            });
        }

        fn started(&self, session: &str) -> CaptureIdentity {
            let capture = self.capture(session);
            self.begin(&capture);
            self.settled();
            capture
        }

        fn settled(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.switcher.lock().pending.is_empty() {
                assert!(Instant::now() < deadline, "the switch never finished");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn guidance(&self) -> Vec<(CameraGuidanceKind, CameraApp)> {
            self.guidance
                .lock()
                .unwrap()
                .iter()
                .map(|g| (g.kind, g.app))
                .collect()
        }

        fn saved(&self) -> CameraBackground {
            self.prefs.get().background
        }

        fn reading(&self, reading: BackgroundReading) {
            *self.host.reading.lock().unwrap() = Some(reading);
        }

        fn during_receipt(&self, hook: impl FnOnce() + Send + 'static) {
            *self.host.during_receipt.lock().unwrap() = Some(Box::new(hook));
        }

        fn person_picks_during_apply(
            &self,
            request: u32,
            background: CameraBackground,
        ) -> Arc<Mutex<Option<std::thread::JoinHandle<()>>>> {
            let person = Arc::new(Mutex::new(None));
            let slot = person.clone();
            let switcher = self.switcher.clone();
            let pick: Hook = Box::new(move || {
                let (done, finished) = std::sync::mpsc::channel();
                *slot.lock().unwrap() = Some(std::thread::spawn(move || {
                    switcher.set_background(background).unwrap();
                    let _ = done.send(());
                }));
                let _ = finished.recv_timeout(Duration::from_millis(100));
            });
            *self.host.before_apply.lock().unwrap() = Some((request, pick));
            person
        }
    }

    #[test]
    fn does_nothing_with_automatic_switching_or_the_camera_off() {
        for (enabled, auto_switch) in [(true, false), (false, true)] {
            let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
            t.prefs.set_enabled(enabled).unwrap();
            t.prefs.set_auto_switch(auto_switch).unwrap();
            t.started("m1");
            assert_eq!(t.host.steps(), Vec::<String>::new());
            assert_eq!(t.guidance(), vec![]);
        }
    }

    #[test]
    fn switches_the_confirmed_call_once_per_meeting() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.started("m1");
        t.started("m1");
        assert_eq!(t.host.steps(), vec!["select zoom 11", "read zoom"]);
        t.started("m2");
        assert_eq!(
            t.host
                .steps()
                .iter()
                .filter(|s| s.starts_with("select"))
                .count(),
            2
        );
        assert_eq!(t.guidance(), vec![]);
    }

    #[test]
    fn routes_teams_and_webex_to_their_own_apps() {
        for (platform, expected) in [
            (CallPlatform::MicrosoftTeams, "select teams 12"),
            (CallPlatform::Webex, "select webex 15"),
        ] {
            let pid = if platform == CallPlatform::Webex {
                15
            } else {
                12
            };
            let t = Setup::new(Some(call(platform, pid)));
            t.started("m1");
            assert_eq!(t.host.steps()[0], expected);
        }
    }

    #[test]
    fn never_guesses_without_a_confirmed_call_or_with_a_mismatched_one() {
        let mut mismatched = call(CallPlatform::Zoom, 11);
        mismatched.bundle_id = "com.example.zoomish".into();
        for confirmed in [None, Some(call(CallPlatform::Zoom, 0)), Some(mismatched)] {
            let t = Setup::new(confirmed);
            t.started("m1");
            assert_eq!(t.host.steps(), Vec::<String>::new());
            assert_eq!(t.guidance(), vec![]);
        }
    }

    #[test]
    fn keeps_a_call_already_showing_the_camera_but_still_clears_its_background() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.host.camera.lock().unwrap().as_mut().unwrap().consumers = vec!["us.zoom.caphost".into()];
        t.reading(BackgroundReading::On(BackgroundEffect::Blur));
        *t.host.turn_off.lock().unwrap() = BackgroundOutcome::TurnedOff(BackgroundEffect::Blur);
        t.started("m1");
        assert!(!t.host.steps().iter().any(|s| s.starts_with("select")));
        assert!(t.host.steps().contains(&"turn off zoom blur".to_string()));
        assert_eq!(t.guidance(), vec![]);
    }

    #[test]
    fn hides_the_room_before_the_apps_effect_comes_off() {
        let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
        t.reading(BackgroundReading::On(BackgroundEffect::Blur));
        *t.host.turn_off.lock().unwrap() = BackgroundOutcome::TurnedOff(BackgroundEffect::Blur);
        t.started("m1");
        assert_eq!(
            t.host.steps(),
            vec![
                "select teams 12",
                "read teams",
                "apply blur",
                "hides room: true",
                "turn off teams blur"
            ]
        );
        assert_eq!(
            t.saved(),
            CameraBackground::Blur,
            "for every later call too"
        );
        assert_eq!(t.guidance(), vec![]);

        let image = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        image.reading(BackgroundReading::On(BackgroundEffect::Image));
        image.started("m1");
        assert_eq!(image.saved(), CameraBackground::DEFAULT_IMAGE);
    }

    #[test]
    fn keeps_a_background_the_person_chose() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.switcher.set_background(DUSK).unwrap();
        t.reading(BackgroundReading::On(BackgroundEffect::Blur));
        t.started("m1");
        assert_eq!(t.saved(), DUSK);
        assert_eq!(
            t.host
                .steps()
                .iter()
                .filter(|s| s.starts_with("apply"))
                .count(),
            1,
            "only the person's own"
        );
        assert!(t.host.steps().contains(&"turn off zoom blur".to_string()));
    }

    #[test]
    fn leaves_both_backgrounds_alone_when_the_app_showed_none() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.started("m1");
        assert_eq!(t.host.steps(), vec!["select zoom 11", "read zoom"]);
        assert_eq!(t.saved(), CameraBackground::None);
    }

    #[test]
    fn touches_no_background_when_the_camera_did_not_switch() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        *t.host.select.lock().unwrap() = Outcome::CameraMissing;
        t.started("m1");
        t.started("m1");
        assert_eq!(t.host.steps(), vec!["select zoom 11"], "and never again");
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::PickCamera, CameraApp::Zoom)]
        );
    }

    #[test]
    fn skips_when_the_camera_is_missing_unknown_or_cant_show_the_person() {
        for camera in [
            None,
            Some(CameraState {
                installed: false,
                can_show_camera: false,
                consumers: vec![],
            }),
            Some(CameraState {
                installed: true,
                can_show_camera: false,
                consumers: vec![],
            }),
        ] {
            let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
            *t.host.camera.lock().unwrap() = camera;
            t.started("m1");
            assert_eq!(t.host.steps(), Vec::<String>::new());
            assert_eq!(t.guidance(), vec![]);
        }
    }

    #[test]
    fn leaves_a_meeting_the_extension_handles_to_the_extension() {
        let t = Setup::new(Some(call(CallPlatform::GoogleMeet, 13)));
        t.authority.extension.store(true, Ordering::SeqCst);
        t.started("m1");
        assert_eq!(t.host.steps(), Vec::<String>::new());
        assert_eq!(t.guidance(), vec![]);
    }

    #[test]
    fn asks_the_person_in_meet_without_the_extension() {
        let t = Setup::new(Some(call(CallPlatform::GoogleMeet, 13)));
        t.started("m1");
        assert_eq!(t.host.steps(), Vec::<String>::new());
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::PickCamera, CameraApp::GoogleMeet)]
        );
    }

    #[test]
    fn a_recording_that_stops_while_the_call_settles_does_nothing_and_keeps_its_try() {
        let t = Setup::with_settle(
            Some(call(CallPlatform::Zoom, 11)),
            Duration::from_millis(300),
        );
        let capture = t.capture("m1");
        t.begin(&capture);
        t.end(&capture);
        t.settled();
        assert_eq!(t.host.steps(), Vec::<String>::new());
        t.started("m1");
        assert_eq!(t.host.steps()[0], "select zoom 11");
    }

    #[test]
    fn a_stale_capture_or_an_extension_that_attached_meanwhile_stops_native_actions() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.authority.current.store(false, Ordering::SeqCst);
        t.started("m1");
        let attached = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        attached.reading(BackgroundReading::On(BackgroundEffect::Blur));
        let authority = attached.authority.clone();
        attached.during_receipt(move || authority.extension.store(true, Ordering::SeqCst));
        attached.started("m1");
        assert_eq!(t.host.steps(), Vec::<String>::new());
        assert!(
            !attached
                .host
                .steps()
                .iter()
                .any(|s| s.starts_with("turn off"))
        );
        assert_eq!(
            attached.saved(),
            CameraBackground::None,
            "its Background put back"
        );
    }

    #[test]
    fn a_cancelled_camera_switch_changes_nothing_and_asks_nothing() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        *t.host.select.lock().unwrap() = Outcome::Cancelled;
        t.started("m1");
        assert_eq!(t.guidance(), vec![]);
        assert!(!t.host.steps().iter().any(|s| s.starts_with("read")));
    }

    #[test]
    fn keeps_the_apps_effect_and_the_persons_background_without_a_receipt() {
        let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
        t.reading(BackgroundReading::On(BackgroundEffect::Image));
        *t.host.hides.lock().unwrap() = Some(false);
        t.started("m1");
        assert!(!t.host.steps().iter().any(|s| s.starts_with("turn off")));
        assert_eq!(t.saved(), CameraBackground::None);
        assert_eq!(
            t.host.current_request().0,
            CameraBackground::None,
            "the agent too"
        );
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::AppBackgroundLeftOn, CameraApp::Teams)]
        );
    }

    #[test]
    fn never_removes_an_effect_it_couldnt_read_and_asks_once() {
        for reading in [Some(BackgroundReading::Unavailable), None] {
            let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
            *t.host.reading.lock().unwrap() = reading;
            t.started("m1");
            t.started("m2");
            assert!(!t.host.steps().iter().any(|s| s.starts_with("turn off")));
            assert_eq!(t.saved(), CameraBackground::None);
            assert_eq!(
                t.guidance(),
                vec![(CameraGuidanceKind::CheckBackgroundFirst, CameraApp::Teams)]
            );
        }
        let none = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
        none.reading(BackgroundReading::NoCall);
        none.started("m1");
        assert_eq!(none.guidance(), vec![]);
    }

    #[test]
    fn webex_effects_stay_manual_and_turning_them_off_is_suggested_only_on_a_receipt() {
        let t = Setup::new(Some(call(CallPlatform::Webex, 15)));
        t.reading(BackgroundReading::Unsupported);
        t.started("m1");
        t.started("m2");
        assert!(!t.host.steps().iter().any(|s| s.starts_with("turn off")));
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::CheckBackgroundFirst, CameraApp::Webex)]
        );

        let hidden = Setup::new(Some(call(CallPlatform::Webex, 15)));
        hidden
            .switcher
            .set_background(CameraBackground::Blur)
            .unwrap();
        hidden.reading(BackgroundReading::Unsupported);
        hidden.started("m1");
        assert_eq!(
            hidden.guidance(),
            vec![(CameraGuidanceKind::TurnOffAppBackground, CameraApp::Webex)]
        );

        let saved_only = Setup::new(Some(call(CallPlatform::Webex, 15)));
        saved_only
            .switcher
            .set_background(CameraBackground::Blur)
            .unwrap();
        *saved_only.host.hides.lock().unwrap() = Some(false);
        saved_only.reading(BackgroundReading::Unsupported);
        saved_only.started("m1");
        assert_eq!(
            saved_only.guidance(),
            vec![(CameraGuidanceKind::CheckBackgroundFirst, CameraApp::Webex)]
        );
    }

    #[test]
    fn meet_outcomes_ask_once_and_never_outside_a_call() {
        let t = Setup::new(None);
        let m2 = t.capture("m2");
        t.switcher.meet_outcome(&m2, MeetCameraOutcome::NotInCall);
        t.switcher
            .meet_outcome(&m2, MeetCameraOutcome::AlreadyTried);
        assert_eq!(t.guidance(), vec![]);
        let m3 = t.capture("m3");
        t.switcher
            .meet_outcome(&m3, MeetCameraOutcome::CameraMissing);
        t.switcher.meet_outcome(&m3, MeetCameraOutcome::Unconfirmed);
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::PickCamera, CameraApp::GoogleMeet)]
        );

        let switched = Setup::new(None);
        switched
            .switcher
            .meet_outcome(&switched.capture("m1"), MeetCameraOutcome::Switched);
        let deadline = Instant::now() + Duration::from_secs(5);
        while switched.guidance().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            switched.guidance(),
            vec![(
                CameraGuidanceKind::CheckBackgroundFirst,
                CameraApp::GoogleMeet
            )]
        );
        assert_eq!(
            MeetCameraOutcome::parse("already_using"),
            Some(MeetCameraOutcome::AlreadyUsing)
        );
        assert_eq!(MeetCameraOutcome::parse("exploded"), None);
    }

    #[test]
    fn keeps_anarlogs_background_and_asks_when_the_apps_wont_come_off() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.reading(BackgroundReading::On(BackgroundEffect::Blur));
        *t.host.turn_off.lock().unwrap() = BackgroundOutcome::Unavailable;
        t.started("m1");
        assert_eq!(t.saved(), CameraBackground::Blur);
        assert_eq!(
            t.guidance(),
            vec![(CameraGuidanceKind::TurnOffAppBackground, CameraApp::Zoom)]
        );
    }

    #[test]
    fn puts_the_persons_background_back_when_the_recording_stops_mid_transition() {
        let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
        t.reading(BackgroundReading::On(BackgroundEffect::Blur));
        let capture = t.capture("m1");
        let switcher = t.switcher.clone();
        let authority = t.authority.clone();
        let ended = capture.clone();
        t.during_receipt(move || {
            switcher.on_lifecycle(
                &MeetingLifecycleEvent::Ended {
                    capture: ended,
                    reason: CaptureEndReason::UserStopped,
                },
                authority,
            )
        });
        t.begin(&capture);
        t.settled();
        assert!(!t.host.steps().iter().any(|s| s.starts_with("turn off")));
        assert_eq!(t.saved(), CameraBackground::None);
        assert_eq!(t.host.current_request().0, CameraBackground::None);
    }

    #[test]
    fn keeps_the_apps_effect_when_the_person_changes_their_mind_during_the_wait() {
        type Change = fn(&Switcher);
        let changes: [(&str, Change, CameraBackground); 3] = [
            (
                "switching off",
                |s| drop(s.prefs.set_auto_switch(false)),
                CameraBackground::None,
            ),
            (
                "camera off",
                |s| drop(s.prefs.set_enabled(false)),
                CameraBackground::None,
            ),
            ("another background", |s| drop(s.set_background(DUSK)), DUSK),
        ];
        for (change, apply, saved) in changes {
            let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
            t.reading(BackgroundReading::On(BackgroundEffect::Blur));
            *t.host.hides.lock().unwrap() = Some(true);
            let switcher = t.switcher.clone();
            t.during_receipt(move || apply(&switcher));
            t.started("m1");
            assert!(
                !t.host.steps().iter().any(|s| s.starts_with("turn off")),
                "{change}"
            );
            assert_eq!(t.guidance(), vec![], "{change}");
            assert_eq!(t.saved(), saved, "{change}");
        }
    }

    #[test]
    fn a_background_the_person_picks_while_anarlog_sends_its_own_is_what_the_camera_draws() {
        for (request, receipt) in [(1, None), (2, Some(false))] {
            let t = Setup::new(Some(call(CallPlatform::MicrosoftTeams, 12)));
            t.reading(BackgroundReading::On(BackgroundEffect::Blur));
            *t.host.hides.lock().unwrap() = receipt;
            let person = t.person_picks_during_apply(request, DUSK);
            t.started("m1");
            let picked = person.lock().unwrap().take();
            picked.expect("the person picked").join().unwrap();
            assert_eq!(t.saved(), DUSK, "request {request}");
            assert_eq!(
                t.host.current_request().0,
                DUSK,
                "request {request}: the camera draws it too"
            );
        }
    }

    #[test]
    fn a_turn_off_refused_before_it_changed_anything_puts_the_background_back() {
        let t = Setup::new(Some(call(CallPlatform::Zoom, 11)));
        t.reading(BackgroundReading::On(BackgroundEffect::Image));
        *t.host.turn_off.lock().unwrap() = BackgroundOutcome::Cancelled;
        t.started("m1");
        assert_eq!(t.saved(), CameraBackground::None);
        assert_eq!(t.guidance(), vec![]);
    }

    #[test]
    fn the_badge_follows_every_recording_and_its_pauses() {
        let t = Setup::new(None);
        t.prefs.set_auto_switch(false).unwrap();
        let a = t.capture("m1");
        let b = t.capture("m2");
        t.begin(&a);
        t.begin(&b);
        t.event(MeetingLifecycleEvent::Paused { capture: a.clone() });
        t.end(&b);
        t.event(MeetingLifecycleEvent::Resumed { capture: a.clone() });
        t.end(&a);
        assert_eq!(
            *t.host.badge.lock().unwrap(),
            vec![true, true, true, false, true, false]
        );
    }

    #[test]
    fn asks_for_the_camera_with_a_meet_start_only_when_it_can_show_the_person() {
        let t = Setup::new(None);
        assert_eq!(
            t.switcher.camera_for_extension("com.google.Chrome"),
            Some(CAMERA_NAME)
        );
        t.host.camera.lock().unwrap().as_mut().unwrap().consumers =
            vec!["com.google.Chrome.helper".into()];
        assert_eq!(t.switcher.camera_for_extension("com.google.Chrome"), None);
        t.prefs.set_auto_switch(false).unwrap();
        t.host.camera.lock().unwrap().as_mut().unwrap().consumers = vec![];
        assert_eq!(t.switcher.camera_for_extension("com.google.Chrome"), None);
    }

    #[test]
    fn counts_an_apps_helper_processes_as_the_app() {
        assert!(call_uses_camera(&["us.zoom.caphost".into()], "us.zoom.xos"));
        assert!(call_uses_camera(
            &["com.google.Chrome.helper".into()],
            "com.google.Chrome"
        ));
        assert!(!call_uses_camera(
            &["com.google.Chrome".into()],
            "us.zoom.xos"
        ));
        assert!(call_uses_camera(
            &["Cisco-Systems.Spark".into()],
            "Cisco-Systems.Spark"
        ));
        assert!(!call_uses_camera(
            &["com.google.ChromeCanary".into()],
            "com.google.Chrome"
        ));
    }
}
