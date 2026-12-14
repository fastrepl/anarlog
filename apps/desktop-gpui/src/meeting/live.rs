//! The live meeting as the note, its transcript and the floating bar see it: shipping's
//! listener store (`store/zustand/listener/general-shared.ts`) reduced to what they render.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::{cell::RefCell, rc::Rc};

use anlg_listener_core::{DegradedError, LiveTranscriptSegment};
use desktop_runtime::{CancellationToken, RuntimeHandle, SessionId};
use futures::{StreamExt as _, channel::mpsc::UnboundedReceiver, future::poll_fn};
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, SharedString, Task};
use serde_json::json;

use super::MeetingServices;
use super::capture::{CaptureEvent, CaptureUpdate, Health, Phase, Transcription};
use super::store::{SessionTranscript, TranscriptStore};

/// What the recording note's speaker names depend on: participants, the transcripts' words and
/// speaker assignments (each change bumps `content_revision` or `updated_at`, while live words
/// stay in the journal), microphone identities, contact names and the "This is me" contact.
const NOTE_SPEAKER_INPUTS_SQL: &str = "SELECT
    (SELECT json_group_array(json_array(p.human_id, p.display_name, p.source, h.name))
       FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
      WHERE p.session_id = ?1 AND p.deleted_at IS NULL) AS participants,
    (SELECT json_group_array(json_array(t.id, t.source, t.metadata_json, t.content_revision, t.updated_at))
       FROM transcripts t WHERE t.session_id = ?1 AND t.deleted_at IS NULL) AS transcripts,
    (SELECT value_json FROM app_settings WHERE id = 'self_human_id') AS self_human,
    (SELECT max(updated_at) FROM humans) AS contacts,
    (SELECT json_array(owner_user_id, metadata_json) FROM sessions WHERE id = ?1) AS session";

/// How the recording note names the voices live captions show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NoteSpeakers {
    /// The note's only other participant, whom unassigned remote voices show as.
    pub remote: Option<SharedString>,
    /// Hand-assigned words and the speaker the note shows for them, by word id, with whether
    /// that speaker is the user.
    pub assigned: HashMap<String, (SharedString, bool)>,
    /// Stored unassigned microphone words, by word id, with whether the note took the user to
    /// speak them.
    pub microphone_owner: HashMap<String, bool>,
    /// The "This is me" contact's name.
    pub self_name: Option<SharedString>,
    /// The captures' microphone evidence, deciding whether microphone voices are the user's.
    pub speaker_intervals: Vec<anlg_transcript::SpeakerContextInterval>,
    /// When the newest transcript, the one live words belong to, started (epoch ms).
    pub live_started_at: i64,
}

impl NoteSpeakers {
    /// `folded` is the transcript without live words still in the journal, when it has any: the
    /// note infers the microphone's owner from folded words alone.
    fn from_transcript(transcript: SessionTranscript, folded: Option<SessionTranscript>) -> Self {
        let mut assigned = HashMap::new();
        for segment in &transcript.segments {
            let Some(human_id) = segment.key.speaker_human_id.as_deref() else {
                continue;
            };
            let label = SharedString::from(segment.speaker_label.clone());
            let is_self = transcript.self_identity.human_id.as_deref() == Some(human_id);
            for id in segment.words.iter().filter_map(|word| word.id.as_ref()) {
                assigned.insert(id.clone(), (label.clone(), is_self));
            }
        }
        let mut microphone_owner = HashMap::new();
        let folded = folded.as_ref().unwrap_or(&transcript);
        for segment in folded.segments.iter().filter(|segment| {
            segment.key.channel == anlg_transcript::ChannelProfile::DirectMic
                && segment.key.speaker_human_id.is_none()
        }) {
            let owner = super::speaker::owns_microphone(segment);
            for id in segment.words.iter().filter_map(|word| word.id.as_ref()) {
                microphone_owner.insert(id.clone(), owner);
            }
        }
        Self {
            remote: transcript
                .sole_remote
                .map(|remote| SharedString::from(remote.name)),
            assigned,
            microphone_owner,
            self_name: transcript.self_identity.name.map(SharedString::from),
            speaker_intervals: transcript
                .speaker_context
                .map(|context| context.intervals)
                .unwrap_or_default(),
            live_started_at: transcript
                .transcripts
                .last()
                .map_or(0, |live| live.started_at),
        }
    }
}

/// Shipping's `SessionMode` for one session. Starting a capture stays `Inactive` until the
/// recorder reports it active, like shipping's `loading` flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionMode {
    #[default]
    Inactive,
    Active,
    Finalizing,
}

/// Shipping's `LiveCaptureUiMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    Live,
    /// Batch transcription by choice: audio is recorded and transcribed after stopping.
    RecordOnly,
    /// Live transcription was requested but fell back to recording only.
    FallbackRecordOnly,
    /// Transcription needs setup, so the audio is recorded to transcribe later.
    SetupRequired(super::config::Setup),
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveMeeting {
    pub session: SessionId,
    pub mode: SessionMode,
    /// `hypot(mic, speaker)` of the 0–1 channel levels, capped at 1.
    pub amplitude: f32,
    pub capture: CaptureMode,
    /// A capture-health warning such as "Microphone unavailable".
    pub warning: Option<SharedString>,
    /// Why the live transcript is paused, while audio keeps being saved.
    pub paused: Option<SharedString>,
    /// Live segments in time order, partial words included.
    pub segments: Arc<[Arc<LiveTranscriptSegment>]>,
    pub substituted: Option<super::config::Setup>,
}

impl LiveMeeting {
    pub fn new(session: SessionId, mode: SessionMode) -> Self {
        Self {
            session,
            mode,
            amplitude: 0.,
            capture: CaptureMode::Live,
            warning: None,
            paused: None,
            segments: Arc::from([]),
            substituted: None,
        }
    }

    pub fn live(&self) -> bool {
        matches!(self.mode, SessionMode::Active | SessionMode::Finalizing)
    }
}

/// The app's mirror of the capture, applying its reports in order for every surface.
#[derive(Default)]
pub struct LiveState {
    current: Option<LiveMeeting>,
    /// Earlier recordings still saving after a newer one started.
    saving: Vec<SessionId>,
    /// The live segments of the recording in front, whatever its phase.
    segments: BTreeMap<String, Arc<LiveTranscriptSegment>>,
    substituted: Option<super::config::Setup>,
    /// How the recording note names its voices, for live captions.
    note_speakers: Option<(SessionId, Arc<NoteSpeakers>)>,
    note_speakers_watch: Option<(SessionId, CancellationToken, Task<()>)>,
    /// The reports of the capture the meeting services hold, and the task applying them.
    capture: Option<(Reports, Task<()>)>,
}

type Reports = Rc<RefCell<UnboundedReceiver<CaptureEvent>>>;

struct LiveGlobal(Entity<LiveState>);
impl Global for LiveGlobal {}

impl EventEmitter<CaptureEvent> for LiveState {}

impl LiveState {
    pub fn install(cx: &mut App) -> Entity<Self> {
        let state = cx.new(|cx| {
            cx.observe_global::<MeetingServices>(Self::follow).detach();
            let mut state = Self::default();
            state.follow(cx);
            state
        });
        cx.set_global(LiveGlobal(state.clone()));
        state
    }

    /// Follows a capture the meeting services newly hold, once the last one's reports so far apply.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let services = cx.try_global::<MeetingServices>();
        let Some(events) = services.and_then(|services| services.capture.events()) else {
            return;
        };
        let events = Rc::new(RefCell::new(events));
        self.catch_up(cx);
        let reports = events.clone();
        let task = cx.spawn(async move |this, cx| {
            let next = || poll_fn(|task| reports.borrow_mut().poll_next_unpin(task));
            while let Some(event) = next().await
                && this.update(cx, |this, cx| this.receive(event, cx)).is_ok()
            {}
        });
        self.capture = Some((events, task));
    }

    /// Applies what the capture reported so far, ahead of the task that applies it as it comes.
    pub fn catch_up(&mut self, cx: &mut Context<Self>) {
        let events = self.capture.as_ref().map(|(events, _)| events.clone());
        while let Some(Ok(event)) = events.as_ref().map(|events| events.borrow_mut().try_recv()) {
            self.receive(event, cx);
        }
    }

    fn receive(&mut self, event: CaptureEvent, cx: &mut Context<Self>) {
        if self.record(&event) {
            cx.notify();
        }
        cx.emit(event);
    }

    /// Folds one capture report in; whether the live meeting changed.
    fn record(&mut self, event: &CaptureEvent) -> bool {
        match event {
            CaptureEvent::Changed(update, saving) => self.fold(update.clone(), saving.clone()),
            CaptureEvent::Started { substituted, .. } => {
                self.substituted = *substituted;
                self.segments.clear();
                false
            }
            CaptureEvent::Ended { .. } => false,
        }
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<LiveGlobal>().map(|global| global.0.clone())
    }

    pub fn current(&self) -> Option<&LiveMeeting> {
        self.current.as_ref()
    }

    pub fn session(&self, session: &SessionId) -> Option<&LiveMeeting> {
        self.current
            .as_ref()
            .filter(|live| &live.session == session)
    }

    /// How `session`'s note names its voices, while it records.
    pub fn note_speakers(&self, session: &SessionId) -> Option<&Arc<NoteSpeakers>> {
        self.note_speakers
            .as_ref()
            .filter(|(id, _)| id == session)
            .map(|(_, speakers)| speakers)
    }

    /// Keeps [`Self::note_speakers`] current for the recording `session`, re-deriving them with
    /// the note's renderer whenever their inputs change; `None` stops following.
    pub fn follow_note_speakers(
        &mut self,
        runtime: &RuntimeHandle,
        session: Option<SessionId>,
        cx: &mut Context<Self>,
    ) {
        if self.note_speakers_watch.as_ref().map(|(id, ..)| id) == session.as_ref() {
            return;
        }
        if let Some((_, cancel, _)) = self.note_speakers_watch.take() {
            cancel.cancel();
        }
        if self.note_speakers.take().is_some() {
            cx.notify();
        }
        let Some(session) = session else {
            return;
        };
        let reply = runtime.watch_query(NOTE_SPEAKER_INPUTS_SQL.into(), vec![json!(session)]);
        let store = TranscriptStore(runtime.clone());
        let cancel = CancellationToken::new();
        let followed = session.clone();
        let reads = cancel.clone();
        let task = cx.spawn(async move |this, cx| {
            let mut watch = match async { reply?.receive().await }.await {
                Ok(watch) => watch,
                Err(_) => {
                    let _ = this.update(cx, |this, cx| this.stop_following(&followed, cx));
                    return;
                }
            };
            loop {
                watch.snapshots.borrow_and_update();
                let transcript = match store.load(followed.clone(), reads.clone()) {
                    Ok(reply) => reply.receive().await.ok(),
                    Err(_) => None,
                };
                let speakers = match transcript {
                    Some(transcript) if transcript.transcripts.iter().all(|t| t.sequence == 0) => {
                        Some((transcript, None))
                    }
                    Some(transcript) => match store.load_folded(followed.clone(), reads.clone()) {
                        Ok(reply) => reply
                            .receive()
                            .await
                            .ok()
                            .map(|folded| (transcript, Some(folded))),
                        Err(_) => None,
                    },
                    None => None,
                }
                .map(|(transcript, folded)| {
                    (
                        followed.clone(),
                        Arc::new(NoteSpeakers::from_transcript(transcript, folded)),
                    )
                });
                if this
                    .update(cx, |this, cx| {
                        if this.note_speakers != speakers {
                            this.note_speakers = speakers;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if watch.terminal_error().is_some() || watch.snapshots.changed().await.is_err() {
                    let _ = this.update(cx, |this, cx| this.stop_following(&followed, cx));
                    break;
                }
            }
        });
        self.note_speakers_watch = Some((session, cancel, task));
    }

    /// Forgets a failed watch and its names, so captions number voices again and the next
    /// recording change follows `session` afresh.
    fn stop_following(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        if self.note_speakers_watch.as_ref().map(|(id, ..)| id) == Some(session) {
            self.note_speakers_watch = None;
        }
        if self.note_speakers.as_ref().map(|(id, _)| id) == Some(session) {
            self.note_speakers = None;
            cx.notify();
        }
    }

    /// The session's mode: `Finalizing` while it still saves after a newer recording started,
    /// `Inactive` when nothing is live for it or the state is not installed.
    pub fn mode(cx: &App, session: &SessionId) -> SessionMode {
        Self::global(cx)
            .map(|state| state.read(cx).session_mode(session))
            .unwrap_or_default()
    }

    pub(super) fn session_mode(&self, session: &SessionId) -> SessionMode {
        match self.session(session) {
            Some(live) => live.mode,
            None if self.saving.contains(session) => SessionMode::Finalizing,
            None => SessionMode::Inactive,
        }
    }

    /// Replaces the live meeting outright; the capture's reports use `record` instead.
    pub fn set(&mut self, live: Option<LiveMeeting>, cx: &mut Context<Self>) {
        self.segments.clear();
        self.current = live;
        cx.notify();
    }

    /// Folds the capture's status in as it is now, as its reports would.
    #[cfg(test)]
    pub(super) fn refresh(&mut self, capture: &super::capture::CaptureService) -> bool {
        self.fold(capture.take_update(0), capture.saving_in_background())
    }

    fn fold(&mut self, update: CaptureUpdate, saving: Vec<SessionId>) -> bool {
        let next = self.apply(update);
        if next == self.current && saving == self.saving {
            return false;
        }
        self.current = next;
        self.saving = saving;
        true
    }

    /// Keeps segment changes in any phase, so words heard while a capture starts show once it listens.
    fn apply(&mut self, update: CaptureUpdate) -> Option<LiveMeeting> {
        let changed = !update.changes.is_empty();
        for (id, segment) in update.changes {
            match segment {
                Some(segment) => self.segments.insert(id, segment),
                None => self.segments.remove(&id),
            };
        }
        let mode = match update.phase {
            Phase::Listening => SessionMode::Active,
            Phase::Finalizing => SessionMode::Finalizing,
            Phase::Idle | Phase::Failed => {
                self.segments.clear();
                SessionMode::Inactive
            }
            Phase::Loading => SessionMode::Inactive,
        };
        let session = update.session.filter(|_| mode != SessionMode::Inactive)?;
        let segments = match &self.current {
            Some(current) if !changed && current.session == session => current.segments.clone(),
            _ => {
                let mut segments: Vec<_> = self.segments.values().cloned().collect();
                segments.sort_by(|a, b| {
                    (a.start_ms, a.end_ms, &a.id).cmp(&(b.start_ms, b.end_ms, &b.id))
                });
                segments.into()
            }
        };
        let (mic, speaker) = update.amplitude;
        let level = |value: u16| (f32::from(value) / 1000.).clamp(0., 1.);
        let (capture, interrupted) = match &update.transcription {
            Transcription::AudioOnly { setup, .. } => (CaptureMode::SetupRequired(*setup), false),
            Transcription::Batch { by_choice, .. } if *by_choice => {
                (CaptureMode::RecordOnly, false)
            }
            Transcription::Batch { .. } => (CaptureMode::FallbackRecordOnly, true),
            Transcription::AwaitingListener => (CaptureMode::Live, false),
            Transcription::Live => (CaptureMode::Live, update.stalled),
        };
        Some(LiveMeeting {
            session,
            mode,
            amplitude: level(mic).hypot(level(speaker)).min(1.),
            capture,
            warning: capture_warning(&update.health, update.audio_interrupted).map(Into::into),
            paused: (mode == SessionMode::Active && interrupted).then(|| {
                paused_message(update.degraded.as_ref(), &update.provider, online()).into()
            }),
            segments,
            substituted: self.substituted,
        })
    }
}

/// Shipping's `getCaptureWarning`.
pub fn capture_warning(health: &Health, interrupted: bool) -> Option<&'static str> {
    let warning =
        if health.unavailable || (health.mic == Some(false) && health.speaker == Some(false)) {
            "No audio is being captured"
        } else if health.mic == Some(false) {
            if health.speaker == Some(true) {
                "Microphone unavailable. System audio continues"
            } else {
                "Microphone unavailable"
            }
        } else if health.speaker == Some(false) {
            if health.mic == Some(true) {
                "System audio unavailable. Microphone capture continues"
            } else {
                "System audio unavailable"
            }
        } else if interrupted {
            "Audio capture was interrupted"
        } else {
            return None;
        };
    Some(warning)
}

/// Why a recording is transcribed on this device: the setup its chosen provider still needs.
pub fn on_device_notice(setup: super::config::Setup, cx: &App) -> String {
    let device = crate::i18n::t("For now, this recording is transcribed on this device.", cx);
    format!("{} {device}", crate::i18n::t(setup.message(), cx))
}

const LOCAL_PROVIDERS: [&str; 3] = ["soniqo", "apple_speech", "local_file"];

/// Whether the system has a network route, like the webview's `navigator.onLine`. A UDP
/// `connect` only consults the routing table; nothing is sent.
pub fn online() -> bool {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| socket.connect("1.1.1.1:53"))
        .is_ok()
}

/// Shipping's `getLiveTranscriptPausedMessage`.
pub fn paused_message(degraded: Option<&DegradedError>, provider: &str, online: bool) -> String {
    let cloud = provider == "anarlog";
    let local = LOCAL_PROVIDERS.contains(&provider);
    let name = crate::product::provider_catalog::STT
        .iter()
        .find(|info| info.id == provider)
        .map(|info| info.name)
        .unwrap_or("the transcription service");
    let provider_side = |message: &str| {
        let lower = message.to_lowercase();
        lower.contains("provider error")
            || message.contains("code=Some(4")
            || message.split_once(": ").is_some_and(|(prefix, _)| {
                !prefix.is_empty()
                    && prefix
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
            })
    };
    let cause = match degraded {
        _ if !online && !local => "you're offline".to_owned(),
        Some(DegradedError::AuthenticationFailed { .. }) if cloud => {
            "Anarlog couldn't verify your account".to_owned()
        }
        Some(DegradedError::AuthenticationFailed { .. }) => format!("{name} rejected your API key"),
        Some(DegradedError::ProviderConfiguration { .. }) if cloud => {
            "our speech-to-text provider rejected the request".to_owned()
        }
        Some(DegradedError::ProviderConfiguration { .. }) => {
            format!("{name} rejected the transcription settings")
        }
        Some(DegradedError::StreamError { message }) if provider_side(message) => {
            if cloud {
                "our speech-to-text provider is having an outage".to_owned()
            } else {
                format!("{name} is having an outage")
            }
        }
        Some(_) if cloud => "Anarlog's transcription server is having issues".to_owned(),
        Some(_) if local => "the local transcription model stopped responding".to_owned(),
        Some(_) => format!("Anarlog can't reach {name}"),
        None if cloud => "Anarlog's transcription server stopped sending words".to_owned(),
        None => format!("{name} stopped sending words"),
    };
    format!(
        "Live transcript paused because {cause}. Your audio is still being saved, and the missing part will be filled in from the recording."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_transcript::{ChannelProfile, SegmentKey};

    fn update(phase: Phase) -> CaptureUpdate {
        CaptureUpdate {
            session: Some(SessionId("s".into())),
            phase,
            status: "".into(),
            error: None,
            amplitude: (0, 0),
            changes: Default::default(),
            revision: 1,
            health: Health::default(),
            audio_interrupted: false,
            transcription: Transcription::Live,
            degraded: None,
            stalled: false,
            provider: "deepgram".into(),
            audio_stopped_at_ms: None,
        }
    }

    fn segment(id: &str, start_ms: i64) -> Option<Arc<LiveTranscriptSegment>> {
        Some(Arc::new(LiveTranscriptSegment {
            id: id.into(),
            key: SegmentKey {
                channel: ChannelProfile::DirectMic,
                speaker_index: None,
                speaker_human_id: None,
            },
            start_ms,
            end_ms: start_ms + 100,
            text: String::new(),
            words: Vec::new(),
        }))
    }

    #[test]
    fn capture_updates_follow_shipping_session_modes_and_warnings() {
        let mut state = LiveState::default();
        assert_eq!(state.apply(update(Phase::Loading)), None);

        let mut listening = update(Phase::Listening);
        listening.amplitude = (600, 800);
        listening.changes = [
            ("b".into(), segment("b", 2000)),
            ("a".into(), segment("a", 0)),
        ]
        .into();
        listening.health = Health {
            mic: Some(false),
            speaker: Some(true),
            unavailable: false,
        };
        let live = state.apply(listening).unwrap();
        assert_eq!(live.mode, SessionMode::Active);
        assert!((live.amplitude - 1.).abs() < 1e-6);
        let order: Vec<_> = live
            .segments
            .iter()
            .map(|segment| segment.id.as_str())
            .collect();
        assert_eq!(order, ["a", "b"]);
        assert_eq!(
            live.warning.as_deref(),
            Some("Microphone unavailable. System audio continues")
        );
        assert_eq!(
            (live.capture, live.paused.clone()),
            (CaptureMode::Live, None)
        );
        state.current = Some(live);

        let mut stalled = update(Phase::Listening);
        stalled.transcription = Transcription::Batch {
            by_choice: false,
            degraded: None,
        };
        stalled.changes = [("a".into(), None)].into();
        let live = state.apply(stalled).unwrap();
        assert_eq!(live.capture, CaptureMode::FallbackRecordOnly);
        assert_eq!(live.segments.len(), 1);
        assert!(
            live.paused
                .as_deref()
                .unwrap_or_default()
                .starts_with("Live transcript paused because Deepgram stopped sending words.")
        );
        state.current = Some(live.clone());

        let finalizing = state.apply(update(Phase::Finalizing)).unwrap();
        assert_eq!(finalizing.mode, SessionMode::Finalizing);
        assert_eq!(finalizing.segments, live.segments);
        assert_eq!(state.apply(update(Phase::Idle)), None);
        assert!(state.segments.is_empty());
    }

    /// Capture's side of the reports: a start, and each word heard, in order. `None` is a start.
    #[derive(Default)]
    struct Capture(Vec<Option<String>>);

    impl Capture {
        fn start(&mut self) {
            self.0.push(None);
        }

        fn hear(&mut self, id: &str) {
            self.0.push(Some(id.into()));
        }

        /// What `session`'s live transcript shows once the reports up to the capture's status in
        /// `phase` land.
        fn poll(&mut self, state: &mut LiveState, session: &str, phase: Phase) -> Vec<String> {
            let session = SessionId(session.into());
            let status = CaptureUpdate {
                session: Some(session.clone()),
                ..update(phase)
            };
            for report in self.0.drain(..) {
                state.record(&match report {
                    None => CaptureEvent::Started {
                        session: session.clone(),
                        provider: "deepgram".into(),
                        setup: None,
                        substituted: None,
                    },
                    Some(id) => CaptureEvent::Changed(
                        CaptureUpdate {
                            changes: [(id.clone(), segment(&id, 0))].into(),
                            ..status.clone()
                        },
                        Vec::new(),
                    ),
                });
            }
            state.record(&CaptureEvent::Changed(status, Vec::new()));
            let segments = state.current.iter().flat_map(|live| live.segments.iter());
            segments.map(|segment| segment.id.clone()).collect()
        }
    }

    #[test]
    fn words_heard_while_a_capture_starts_show_once_it_listens_and_only_in_its_note() {
        let mut state = LiveState::default();
        let mut capture = Capture::default();
        capture.start();
        capture.hear("a");
        assert!(capture.poll(&mut state, "s", Phase::Loading).is_empty());
        assert_eq!(capture.poll(&mut state, "s", Phase::Listening), ["a"]);

        // The note's last words land after the last poll, and the next note's capture prepares,
        // then starts without them.
        assert_eq!(capture.poll(&mut state, "s", Phase::Finalizing), ["a"]);
        capture.hear("a-late");
        assert!(capture.poll(&mut state, "t", Phase::Loading).is_empty());
        capture.start();
        capture.hear("b");
        assert!(capture.poll(&mut state, "t", Phase::Loading).is_empty());
        assert_eq!(capture.poll(&mut state, "t", Phase::Listening), ["b"]);

        // The same note records again before a poll sees its last capture end.
        assert_eq!(capture.poll(&mut state, "t", Phase::Finalizing), ["b"]);
        capture.start();
        capture.hear("c");
        assert!(capture.poll(&mut state, "t", Phase::Loading).is_empty());
        assert_eq!(capture.poll(&mut state, "t", Phase::Listening), ["c"]);
    }

    /// A recording transcribed on this device instead of as chosen shows why for as long as it
    /// is in front, and the next recording, transcribed as chosen, doesn't inherit it.
    #[test]
    fn the_mirror_says_why_a_recording_is_transcribed_on_this_device() {
        let setup = super::super::config::Setup::ApiKey;
        let mut state = LiveState::default();
        let started = |session: &str, substituted| CaptureEvent::Started {
            session: SessionId(session.into()),
            provider: "local_file".into(),
            setup: None,
            substituted,
        };
        let status = |session: &str, phase| {
            let session = Some(SessionId(session.into()));
            CaptureEvent::Changed(
                CaptureUpdate {
                    session,
                    ..update(phase)
                },
                Vec::new(),
            )
        };
        let shown = |state: &LiveState| {
            let current = state.current();
            current.map(|live| (live.session.0.to_string(), live.substituted))
        };

        state.record(&started("s", Some(setup)));
        state.record(&status("s", Phase::Loading));
        assert_eq!(shown(&state), None);
        state.record(&status("s", Phase::Listening));
        assert_eq!(shown(&state), Some(("s".into(), Some(setup))));
        state.record(&status("s", Phase::Finalizing));
        assert_eq!(shown(&state), Some(("s".into(), Some(setup))));

        state.record(&started("t", None));
        state.record(&status("t", Phase::Listening));
        assert_eq!(shown(&state), Some(("t".into(), None)));
        state.record(&started("s", None));
        state.record(&status("s", Phase::Listening));
        assert_eq!(shown(&state), Some(("s".into(), None)));
    }

    /// The app's capture replaced while the mirror still shows the last one's recording: the
    /// mirror follows the new capture from its own status, while a nudge of the same services
    /// keeps what it shows.
    #[gpui::test]
    fn a_replaced_capture_clears_the_last_ones_recording_from_the_mirror(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::capture::{CaptureService, StartResolver};
        use super::super::playback::Playback;
        use futures::executor::block_on;
        use gpui::BorrowAppContext as _;

        struct Vault(std::path::PathBuf);
        impl anlg_storage::StorageRuntime for Vault {
            fn global_base(&self) -> std::result::Result<std::path::PathBuf, anlg_storage::Error> {
                Ok(self.0.clone())
            }
            fn vault_base(&self) -> std::result::Result<std::path::PathBuf, anlg_storage::Error> {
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
        let resolver: StartResolver =
            Arc::new(|_| Box::pin(async { Err(desktop_runtime::ServiceError::Closed) }));
        let spawn = || {
            CaptureService::spawn(
                runtime.clone(),
                Arc::new(anlg_audio_mock::MockAudio::new(1)),
                Arc::new(Vault(directory.path().to_path_buf())),
                resolver.clone(),
            )
            .unwrap()
        };
        let first = spawn();
        cx.update(|cx| {
            cx.set_global(MeetingServices {
                capture: first,
                playback: Playback::spawn().unwrap(),
                vault: directory.path().to_path_buf(),
            })
        });
        let live = cx.update(LiveState::install);
        cx.run_until_parked();
        let saving = SessionId("saving".into());
        live.update(cx, |live, cx| {
            live.set(
                Some(LiveMeeting::new(saving.clone(), SessionMode::Finalizing)),
                cx,
            )
        });

        cx.update(|cx| cx.update_global::<MeetingServices, _>(|_, _| {}));
        cx.run_until_parked();
        assert_eq!(
            cx.read(|cx| LiveState::mode(cx, &saving)),
            SessionMode::Finalizing
        );

        let replacement = spawn();
        cx.update(|cx| cx.global_mut::<MeetingServices>().capture = replacement);
        cx.run_until_parked();
        assert_eq!(
            cx.read(|cx| LiveState::mode(cx, &saving)),
            SessionMode::Inactive
        );
        assert!(live.read_with(cx, |live, _| live.current().is_none()));

        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn paused_message_names_what_failed() {
        let outage = DegradedError::StreamError {
            message: "deepgram: overloaded".into(),
        };
        assert!(
            paused_message(Some(&outage), "deepgram", true)
                .contains("because Deepgram is having an outage.")
        );
        let auth = DegradedError::AuthenticationFailed {
            provider: "anarlog".into(),
        };
        assert!(
            paused_message(Some(&auth), "anarlog", true)
                .contains("because Anarlog couldn't verify your account.")
        );
        assert!(
            paused_message(Some(&DegradedError::ConnectionTimeout), "soniqo", true)
                .contains("the local transcription model stopped responding")
        );
        // Offline names the cause for cloud providers; a local model needs no network.
        assert!(
            paused_message(Some(&outage), "deepgram", false)
                .starts_with("Live transcript paused because you're offline.")
        );
        assert!(paused_message(None, "soniqo", false).ends_with(
            "stopped sending words. Your audio is still being saved, and the missing part will be filled in from the recording."
        ));
    }
}
