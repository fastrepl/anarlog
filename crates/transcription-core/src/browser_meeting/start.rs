use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anlg_audio::meeting::{
    CaptureAuthority, CaptureIdentity, LifecycleOwner, MeetingLifecycleEvent,
    MeetingLifecycleObserver,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

pub const START_REQUEST_EVENT: &str = "anlg:browser-meeting-start";
pub const START_GO_EVENT: &str = "anlg:browser-meeting-start-go";
pub const START_REPLY_EVENT: &str = "anlg:browser-meeting-start-reply";

pub const WINDOW_TIMEOUT: Duration = Duration::from_secs(10);
pub const START_TIMEOUT: Duration = Duration::from_secs(60);

const NO_WINDOW: &str = "Open Anarlog, then click the extension again.";
const WINDOW_SILENT: &str =
    "Anarlog's window didn't answer. Open Anarlog, then click the extension again.";
const TOO_SLOW: &str = "Anarlog took too long to start recording. Start it in Anarlog instead.";
const DIDNT_START: &str = "Anarlog couldn't start recording this meeting.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRequest {
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartGo {
    pub request_id: String,
    pub session_id: String,
    pub go: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StartReply {
    Session {
        request_id: String,
        session_id: String,
    },
    Refused {
        request_id: String,
        message: String,
    },
    Done {
        request_id: String,
        session_id: String,
        message: Option<String>,
    },
}

pub trait StartHost: Send + Sync + 'static {
    fn request(&self, request: StartRequest) -> Result<(), String>;
    fn answer(&self, go: StartGo);
    fn reserve(&self, request_id: &str, session_id: &str) -> Result<String, String>;
    fn reserve_for_account(
        &self,
        request_id: &str,
        session_id: &str,
        _account_id: &str,
    ) -> Result<String, String> {
        self.reserve(request_id, session_id)
    }
    fn cancel(&self, request_id: &str) -> Option<CaptureIdentity>;
    fn stop(&self, capture: &CaptureIdentity);
}

enum Signal {
    Session(String),
    Refused(String),
    NotStarted(Option<String>),
    Started(CaptureIdentity),
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Attempt {
    NotAsked,
    Asked { capture_id: String },
    Began(CaptureIdentity),
    Over,
}

struct Pending {
    attempt: Attempt,
    signals: Option<mpsc::UnboundedSender<Signal>>,
}

pub struct ExtensionStarts<H: StartHost> {
    host: H,
    pending: Mutex<HashMap<String, Pending>>,
    window_timeout: Duration,
    start_timeout: Duration,
}

struct Cancel<'a, H: StartHost> {
    starts: &'a ExtensionStarts<H>,
    request_id: Option<String>,
}

impl<H: StartHost> Drop for Cancel<'_, H> {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            self.starts.cancel(&request_id);
        }
    }
}

impl<H: StartHost> ExtensionStarts<H> {
    pub fn new(host: H) -> Arc<Self> {
        Self::with_timeouts(host, WINDOW_TIMEOUT, START_TIMEOUT)
    }

    pub fn with_timeouts(host: H, window_timeout: Duration, start_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            host,
            pending: Mutex::default(),
            window_timeout,
            start_timeout,
        })
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub async fn start(&self) -> Result<CaptureIdentity, String> {
        self.start_inner(None).await
    }

    pub async fn start_for_account(&self, account_id: String) -> Result<CaptureIdentity, String> {
        self.start_inner(Some(account_id)).await
    }

    async fn start_inner(&self, account_id: Option<String>) -> Result<CaptureIdentity, String> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (signals, mut incoming) = mpsc::unbounded_channel();
        self.lock().insert(
            request_id.clone(),
            Pending {
                attempt: Attempt::NotAsked,
                signals: Some(signals),
            },
        );
        let mut cancel = Cancel {
            starts: self,
            request_id: Some(request_id.clone()),
        };
        self.host
            .request(StartRequest {
                request_id: request_id.clone(),
            })
            .map_err(|_| NO_WINDOW.to_string())?;

        let session_id = match tokio::time::timeout(self.window_timeout, incoming.recv()).await {
            Ok(Some(Signal::Session(session_id))) => session_id,
            Ok(Some(Signal::Refused(message))) => return Err(message),
            Err(_) => return Err(WINDOW_SILENT.into()),
            Ok(_) => return Err(DIDNT_START.into()),
        };
        let reserved = match account_id.as_deref() {
            Some(account_id) => self
                .host
                .reserve_for_account(&request_id, &session_id, account_id),
            None => self.host.reserve(&request_id, &session_id),
        };
        let capture_id = match reserved {
            Ok(capture_id) => capture_id,
            Err(message) => {
                self.host.answer(StartGo {
                    request_id,
                    session_id,
                    go: false,
                    account_id,
                });
                return Err(message);
            }
        };
        if let Some(pending) = self.lock().get_mut(&request_id) {
            pending.attempt = Attempt::Asked { capture_id };
        }
        self.host.answer(StartGo {
            request_id: request_id.clone(),
            session_id,
            go: true,
            account_id,
        });

        let waiting = async {
            loop {
                match incoming.recv().await {
                    Some(Signal::Started(capture)) => return Ok(capture),
                    Some(Signal::NotStarted(message)) => {
                        return Err(message.unwrap_or_else(|| DIDNT_START.into()));
                    }
                    Some(Signal::Session(_)) => continue,
                    Some(Signal::Refused(message)) => return Err(message),
                    Some(Signal::Ended) | None => return Err(DIDNT_START.into()),
                }
            }
        };
        let capture = tokio::time::timeout(self.start_timeout, waiting)
            .await
            .map_err(|_| TOO_SLOW.to_string())??;
        cancel.request_id = None;
        self.lock().remove(&request_id);
        Ok(capture)
    }

    fn cancel(&self, request_id: &str) {
        let stop = {
            let mut pending = self.lock();
            let Some(entry) = pending.get_mut(request_id) else {
                return;
            };
            entry.signals = None;
            let began = match &entry.attempt {
                Attempt::Asked { .. } => self.host.cancel(request_id),
                Attempt::Began(capture) => Some(capture.clone()),
                Attempt::NotAsked | Attempt::Over => None,
            };
            match began {
                Some(capture) => {
                    entry.attempt = Attempt::Began(capture.clone());
                    Some(capture)
                }
                None => {
                    pending.remove(request_id);
                    None
                }
            }
        };
        if let Some(capture) = stop {
            self.host.stop(&capture);
        }
    }

    pub fn reply(&self, reply: StartReply) {
        let mut answer = None;
        let mut stop = None;
        {
            let mut pending = self.lock();
            match reply {
                StartReply::Session {
                    request_id,
                    session_id,
                } => match pending
                    .get(&request_id)
                    .and_then(|entry| entry.signals.clone())
                {
                    Some(signals) => {
                        let _ = signals.send(Signal::Session(session_id));
                    }
                    None => {
                        answer = Some(StartGo {
                            request_id,
                            session_id,
                            go: false,
                            account_id: None,
                        });
                    }
                },
                StartReply::Refused {
                    request_id,
                    message,
                } => {
                    if let Some(signals) = pending
                        .get(&request_id)
                        .and_then(|entry| entry.signals.clone())
                    {
                        let _ = signals.send(Signal::Refused(message));
                    }
                }
                StartReply::Done {
                    request_id,
                    message,
                    ..
                } => {
                    let Some(entry) = pending.get_mut(&request_id) else {
                        return;
                    };
                    match (&entry.signals, &entry.attempt) {
                        (Some(signals), Attempt::Asked { .. }) => {
                            match self.host.cancel(&request_id) {
                                Some(capture) => entry.attempt = Attempt::Began(capture),
                                None => {
                                    let _ = signals.send(Signal::NotStarted(message));
                                }
                            }
                        }
                        (Some(_), _) => {}
                        (None, Attempt::Began(capture)) => stop = Some(capture.clone()),
                        (None, _) => {
                            pending.remove(&request_id);
                        }
                    }
                }
            }
        }
        if let Some(go) = answer {
            self.host.answer(go);
        }
        if let Some(capture) = stop {
            self.host.stop(&capture);
        }
    }

    pub fn lifecycle(&self, event: &MeetingLifecycleEvent) {
        let (capture, owner) = match event {
            MeetingLifecycleEvent::Started { capture, owner, .. } => (capture, Some(*owner)),
            MeetingLifecycleEvent::Ended { capture, .. } => (capture, None),
            _ => return,
        };
        let stop = {
            let mut pending = self.lock();
            let Some((request_id, entry)) =
                pending.iter_mut().find(|(_, entry)| match &entry.attempt {
                    Attempt::Asked { capture_id } => *capture_id == capture.capture_id,
                    Attempt::Began(began) => began == capture,
                    Attempt::NotAsked | Attempt::Over => false,
                })
            else {
                return;
            };
            let request_id = request_id.clone();
            entry.attempt = match owner {
                Some(_) => Attempt::Began(capture.clone()),
                None => Attempt::Over,
            };
            match (&entry.signals, owner) {
                (Some(signals), Some(LifecycleOwner::Extension)) => {
                    let _ = signals.send(Signal::Started(capture.clone()));
                    None
                }
                (Some(signals), _) => {
                    let _ = signals.send(Signal::Ended);
                    None
                }
                (None, Some(_)) => Some(capture.clone()),
                (None, None) => {
                    pending.remove(&request_id);
                    None
                }
            }
        };
        if let Some(capture) = stop {
            self.host.stop(&capture);
        }
    }
}

impl<H: StartHost> MeetingLifecycleObserver for ExtensionStarts<H> {
    fn on_lifecycle(&self, event: &MeetingLifecycleEvent, _authority: Arc<dyn CaptureAuthority>) {
        self.lifecycle(event);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use anlg_audio::meeting::{
        CallPlatform, CaptureEndReason, CaptureEngine, CaptureProvenance, CaptureScope,
        ConfirmedCall, MicProcessing,
    };

    use super::*;
    use crate::meeting::{MeetingError, MeetingRuntime};

    #[derive(Default)]
    struct Window {
        requests: Vec<String>,
        answers: Vec<StartGo>,
        stops: Vec<CaptureIdentity>,
        no_window: bool,
        recorder_idle: bool,
    }

    #[derive(Clone)]
    struct Host {
        runtime: Arc<MeetingRuntime>,
        window: Arc<Mutex<Window>>,
    }

    impl StartHost for Host {
        fn request(&self, request: StartRequest) -> Result<(), String> {
            let mut window = self.window.lock().unwrap();
            if window.no_window {
                return Err("no main window".into());
            }
            window.requests.push(request.request_id);
            Ok(())
        }

        fn answer(&self, go: StartGo) {
            self.window.lock().unwrap().answers.push(go);
        }

        fn reserve(&self, request_id: &str, session_id: &str) -> Result<String, String> {
            self.runtime
                .reserve_extension_start(request_id, session_id)
                .map_err(|error| error.to_string())
        }

        fn reserve_for_account(
            &self,
            request_id: &str,
            session_id: &str,
            account_id: &str,
        ) -> Result<String, String> {
            self.runtime
                .reserve_extension_start_for_account(request_id, session_id, account_id, "local")
                .map_err(|error| error.to_string())
        }

        fn cancel(&self, request_id: &str) -> Option<CaptureIdentity> {
            self.runtime.cancel_extension_start(request_id)
        }

        fn stop(&self, capture: &CaptureIdentity) {
            let idle = {
                let mut window = self.window.lock().unwrap();
                window.stops.push(capture.clone());
                window.recorder_idle
            };
            if !idle {
                self.runtime.finish(capture, CaptureEndReason::UserStopped);
            }
        }
    }

    fn setup() -> (Arc<ExtensionStarts<Host>>, Host) {
        let runtime = MeetingRuntime::new(PathBuf::from("/nonexistent"));
        let host = Host {
            runtime: runtime.clone(),
            window: Arc::default(),
        };
        let starts = ExtensionStarts::with_timeouts(
            host.clone(),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );
        runtime.register_observer(starts.clone());
        (starts, host)
    }

    fn meet_call() -> CaptureScope {
        CaptureScope::Call(ConfirmedCall {
            pid: 77,
            bundle_id: "com.google.Chrome".into(),
            platform: CallPlatform::GoogleMeet,
            call_url: Some("https://meet.google.com/abc-defg-hij".into()),
        })
    }

    fn native() -> CaptureProvenance {
        CaptureProvenance {
            engine: CaptureEngine::NativeMeeting,
            source_sample_rate: 48_000,
            mic: MicProcessing::Raw,
        }
    }

    fn record_with(
        host: &Host,
        session_id: &str,
        extension_start: Option<&str>,
    ) -> Result<CaptureIdentity, MeetingError> {
        let capture = host
            .runtime
            .begin_recording("account-1", session_id, extension_start)?;
        host.runtime
            .confirm(&capture, meet_call(), native())
            .unwrap();
        Ok(capture)
    }

    fn record(host: &Host, session_id: &str) -> CaptureIdentity {
        record_with(host, session_id, None).unwrap()
    }

    fn window_records(host: &Host, go: &StartGo) -> Result<CaptureIdentity, MeetingError> {
        assert!(go.go);
        record_with(host, &go.session_id, Some(&go.request_id))
    }

    fn done(starts: &ExtensionStarts<Host>, go: &StartGo) {
        starts.reply(StartReply::Done {
            request_id: go.request_id.clone(),
            session_id: go.session_id.clone(),
            message: None,
        });
    }

    async fn next_request(host: &Host) -> String {
        loop {
            {
                let mut window = host.window.lock().unwrap();
                if !window.requests.is_empty() {
                    return window.requests.remove(0);
                }
            }
            tokio::task::yield_now().await;
        }
    }

    async fn next_answer(host: &Host) -> StartGo {
        loop {
            if let Some(answer) = host.window.lock().unwrap().answers.last().cloned() {
                return answer;
            }
            tokio::task::yield_now().await;
        }
    }

    async fn asked(starts: &Arc<ExtensionStarts<Host>>, host: &Host, session_id: &str) -> StartGo {
        let request_id = next_request(host).await;
        starts.reply(StartReply::Session {
            request_id: request_id.clone(),
            session_id: session_id.into(),
        });
        loop {
            let go = next_answer(host).await;
            if go.request_id == request_id {
                assert!(go.go);
                return go;
            }
            tokio::task::yield_now().await;
        }
    }

    fn spawn_start(
        starts: &Arc<ExtensionStarts<Host>>,
    ) -> tokio::task::JoinHandle<Result<CaptureIdentity, String>> {
        let starts = starts.clone();
        tokio::spawn(async move { starts.start().await })
    }

    async fn cancel(start: tokio::task::JoinHandle<Result<CaptureIdentity, String>>) {
        start.abort();
        assert!(start.await.unwrap_err().is_cancelled());
    }

    fn owner(host: &Host) -> Option<LifecycleOwner> {
        host.runtime.active().map(|active| active.owner)
    }

    #[tokio::test]
    async fn the_window_records_a_new_note_that_the_extension_owns() {
        let (starts, host) = setup();
        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        assert_eq!(go.session_id, "note-1");
        let capture = window_records(&host, &go).unwrap();

        assert_eq!(start.await.unwrap(), Ok(capture.clone()));
        assert_eq!(owner(&host), Some(LifecycleOwner::Extension));
        done(&starts, &go);
        assert!(host.window.lock().unwrap().stops.is_empty());
        host.runtime.finish(&capture, CaptureEndReason::UserStopped);
        record(&host, "note-2");
        assert_eq!(owner(&host), Some(LifecycleOwner::App));
    }

    #[tokio::test]
    async fn refusals_and_failed_starts_reach_the_tab_without_recording() {
        let (starts, host) = setup();
        host.window.lock().unwrap().no_window = true;
        assert_eq!(starts.start().await, Err(NO_WINDOW.into()));
        host.window.lock().unwrap().no_window = false;

        let start = spawn_start(&starts);
        let request_id = next_request(&host).await;
        starts.reply(StartReply::Refused {
            request_id,
            message: "Anarlog is already recording.".into(),
        });
        assert_eq!(
            start.await.unwrap(),
            Err("Anarlog is already recording.".into())
        );

        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-3").await;
        starts.reply(StartReply::Done {
            request_id: go.request_id.clone(),
            session_id: go.session_id.clone(),
            message: Some("Microphone access is off.".into()),
        });
        assert_eq!(
            start.await.unwrap(),
            Err("Microphone access is off.".into())
        );
        assert_eq!(
            window_records(&host, &go),
            Err(MeetingError::StaleExtensionStart),
            "no reservation outlives its start"
        );
        record(&host, "note-3");
        assert_eq!(owner(&host), Some(LifecycleOwner::App));
    }

    #[tokio::test]
    async fn a_start_whose_window_died_after_go_never_touches_the_persons_recording_of_its_note() {
        use anlg_audio::meeting::CaptureAuthority;

        let (starts, host) = setup();
        let start = spawn_start(&starts);
        asked(&starts, &host, "note-1").await;
        cancel(start).await;

        let own = record(&host, "note-1");
        assert_eq!(owner(&host), Some(LifecycleOwner::App));
        assert!(host.runtime.is_current(&own));
        assert!(host.window.lock().unwrap().stops.is_empty());
    }

    #[tokio::test]
    async fn the_persons_own_start_of_a_reserved_note_stays_theirs() {
        use anlg_audio::meeting::CaptureAuthority;

        let (starts, host) = setup();
        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        let own = record(&host, "note-1");
        assert_eq!(owner(&host), Some(LifecycleOwner::App));
        assert_eq!(window_records(&host, &go), Err(MeetingError::CaptureActive));
        done(&starts, &go);

        assert_eq!(start.await.unwrap(), Err(DIDNT_START.into()));
        assert!(host.runtime.is_current(&own));
        assert!(host.window.lock().unwrap().stops.is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_starts_late_begin_is_refused_and_a_newer_start_still_records() {
        let (starts, host) = setup();
        let start = spawn_start(&starts);
        let stale = asked(&starts, &host, "note-1").await;
        cancel(start).await;

        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        assert_eq!(
            window_records(&host, &stale),
            Err(MeetingError::StaleExtensionStart)
        );
        assert!(host.runtime.active().is_none());
        let capture = window_records(&host, &go).unwrap();
        assert_eq!(start.await.unwrap(), Ok(capture));
        assert_eq!(owner(&host), Some(LifecycleOwner::Extension));
        done(&starts, &stale);
        assert!(host.window.lock().unwrap().stops.is_empty());

        let start = spawn_start(&starts);
        let request_id = next_request(&host).await;
        cancel(start).await;
        starts.reply(StartReply::Session {
            request_id: request_id.clone(),
            session_id: "note-4".into(),
        });
        let answer = next_answer(&host).await;
        assert_eq!(
            (answer.request_id, answer.session_id.as_str(), answer.go),
            (request_id, "note-4", false)
        );
    }

    #[tokio::test]
    async fn a_cancelled_start_stops_only_the_capture_its_own_begin_started() {
        use anlg_audio::meeting::CaptureAuthority;

        let (starts, host) = setup();
        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        let began = host
            .runtime
            .begin_recording("account-1", "note-1", Some(&go.request_id))
            .unwrap();
        host.window.lock().unwrap().recorder_idle = true;
        cancel(start).await;
        assert!(host.runtime.is_current(&began));
        host.window.lock().unwrap().recorder_idle = false;
        host.runtime.confirm(&began, meet_call(), native()).unwrap();
        assert_eq!(
            host.window.lock().unwrap().stops,
            vec![began.clone(), began.clone()]
        );
        assert!(!host.runtime.is_current(&began));

        let again = record(&host, "note-1");
        done(&starts, &go);
        assert!(host.runtime.is_current(&again));
        assert_eq!(host.window.lock().unwrap().stops.len(), 2);
        host.runtime.finish(&again, CaptureEndReason::UserStopped);
        assert_eq!(
            window_records(&host, &go),
            Err(MeetingError::StaleExtensionStart)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_window_or_a_stuck_record_path_times_out_and_cleans_up() {
        let (starts, host) = setup();
        assert_eq!(starts.start().await, Err(WINDOW_SILENT.into()));
        next_request(&host).await;

        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        assert_eq!(start.await.unwrap(), Err(TOO_SLOW.into()));
        assert_eq!(
            window_records(&host, &go),
            Err(MeetingError::StaleExtensionStart)
        );
        assert!(host.window.lock().unwrap().stops.is_empty());
        assert!(
            host.runtime
                .reserve_extension_start("next", "note-2")
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_account_change_before_the_windows_begin_refuses_it() {
        let (starts, host) = setup();
        host.runtime.set_account(Some("account-1".into()));
        let start = spawn_start(&starts);
        let go = asked(&starts, &host, "note-1").await;
        host.runtime.set_account(Some("account-2".into()));
        assert_eq!(
            window_records(&host, &go),
            Err(MeetingError::StaleExtensionStart)
        );
        done(&starts, &go);
        assert_eq!(start.await.unwrap(), Err(DIDNT_START.into()));
        assert!(host.runtime.active().is_none());
    }

    #[tokio::test]
    async fn start_for_account_rejects_switch_before_reservation_and_propagates_account_in_go() {
        let (starts, host) = setup();
        host.runtime.set_account(Some("account-a".into()));

        let starts_clone = starts.clone();
        let failed =
            tokio::spawn(async move { starts_clone.start_for_account("account-a".into()).await });
        let request_id = next_request(&host).await;
        host.runtime.set_account(Some("account-b".into()));
        starts.reply(StartReply::Session {
            request_id: request_id.clone(),
            session_id: "note-a".into(),
        });
        assert!(failed.await.unwrap().is_err());
        let answer = next_answer(&host).await;
        assert_eq!(answer.request_id, request_id);
        assert!(!answer.go);
        assert_eq!(answer.account_id.as_deref(), Some("account-a"));
        assert!(host.runtime.active().is_none());

        let starts_clone = starts.clone();
        let ok_start =
            tokio::spawn(async move { starts_clone.start_for_account("account-b".into()).await });
        let go = asked(&starts, &host, "note-b").await;
        assert_eq!(go.account_id.as_deref(), Some("account-b"));
        let capture = host
            .runtime
            .begin_recording_for_account("account-b", "local", &go.session_id, Some(&go.request_id))
            .unwrap();
        host.runtime
            .confirm(&capture, meet_call(), native())
            .unwrap();
        assert_eq!(ok_start.await.unwrap(), Ok(capture));
    }
}
