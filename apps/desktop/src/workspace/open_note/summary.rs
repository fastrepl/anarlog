use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use desktop_runtime::{CancellationToken, DocumentId, Result, RuntimeHandle, SessionId};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, Focusable, FontWeight, HighlightStyle, Hsla,
    MouseButton, SharedString, StyledText, Window, div, prelude::*, px, rgb,
};
use serde_json::{Value, json};
use tokio_util::sync::DropGuard;

use super::{NoteEvent, NoteView, icon, neutral};
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant, floating};
use crate::{
    chat::note_width,
    contracts::{ProductRoute, WorkspaceEvent},
    editor::holds::{EditorRevisions, NoteHolds},
    meeting::{
        ai::StreamObserver,
        ai_view::AiViewServices,
        context,
        live::{CaptureMode, LiveState, SessionMode},
        model::failure,
        widgets::spinner,
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, inset, radius},
        wrapped_text::wrapped_text,
    },
    workspace::{
        resource_list::Glyph,
        templates::{Library, Template},
    },
};

const MIN_WORDS: usize = 5;
const MIN_CHARACTERS: usize = 160;
const MAX_FAILED_SUMMARIES: usize = 32;

pub(super) struct ActiveSummaryJob {
    generation: u64,
    pub(super) document: Option<DocumentId>,
    runtime: RuntimeHandle,
    trigger: SummaryTrigger,
    stream: Arc<Mutex<(String, String)>>,
    pub(super) text: String,
    pub(super) reasoning: bool,
    cancellation: CancellationToken,
    reservation: InFlightReservation,
    recheck: Option<bool>,
    short: bool,
}

impl ActiveSummaryJob {
    fn pull(&mut self) -> bool {
        let (text, reasoning) = self
            .stream
            .lock()
            .map(|stream| stream.clone())
            .unwrap_or_default();
        let reasoning = !reasoning.is_empty() && text.is_empty();
        let changed = text.len() != self.text.len() || reasoning != self.reasoning;
        self.text = text;
        self.reasoning = reasoning;
        changed
    }
}

impl Drop for ActiveSummaryJob {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.reservation.cancel_if_queued();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FailedSummary {
    pub(super) document: Option<DocumentId>,
    trigger: SummaryTrigger,
    pub(super) error: String,
    order: u64,
}

pub(super) enum Slot {
    Claiming {
        generation: u64,
        runtime: RuntimeHandle,
        if_empty: bool,
    },
    Deferred {
        runtime: RuntimeHandle,
        if_empty: bool,
    },
    Running(ActiveSummaryJob),
    Failed(FailedSummary),
    TooShort,
}

impl Slot {
    pub(super) fn running(&self) -> bool {
        matches!(self, Self::Running(_))
    }

    pub(super) fn shows(&self, document: &str) -> bool {
        let target = match self {
            Self::Running(job) => &job.document,
            Self::Failed(failed) => &failed.document,
            Self::Claiming { .. } | Self::Deferred { .. } | Self::TooShort => return false,
        };
        target
            .as_ref()
            .is_none_or(|target| target.0.as_ref() == document)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GenerateOutcome {
    Started { generation: u64 },
    AlreadyRunning,
    Paused,
    Held,
    Unavailable,
}

impl GenerateOutcome {
    pub(crate) fn is_started(self) -> bool {
        matches!(self, Self::Started { .. })
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct ModelState {
    pub(super) configured: bool,
    pub(super) hosted: bool,
    pub(super) local: bool,
}

pub(super) fn load_model(runtime: &RuntimeHandle) -> Result<desktop_runtime::Reply<ModelState>> {
    let runtime_for_read = runtime.clone();
    runtime.service(move |_| async move {
        let settings = crate::meeting::config::preferences(&runtime_for_read).await?;
        Ok(model_state(&settings))
    })
}

fn model_state(settings: &crate::meeting::config::Preferences) -> ModelState {
    let provider = settings.text("current_llm_provider");
    let hosted = matches!(provider.as_str(), "anarlog" | "hyprnote");
    let base_url =
        settings.provider(crate::meeting::config::ProviderKind::Llm, &provider)["base_url"]
            .as_str()
            .unwrap_or_default();
    ModelState {
        configured: settings.value("intelligence_disabled") != &Value::Bool(true)
            && !provider.is_empty()
            && !settings.text("current_llm_model").is_empty(),
        hosted,
        local: crate::meeting::provider::is_local_provider(&provider, base_url),
    }
}

fn eligible(words: usize, characters: usize) -> std::result::Result<(), &'static str> {
    if words == 0 {
        Err("No transcript recorded")
    } else if words < MIN_WORDS || characters < MIN_CHARACTERS {
        Err("Not enough transcript recorded to summarize.")
    } else {
        Ok(())
    }
}

async fn transcript_counts(
    runtime: &RuntimeHandle,
    session: SessionId,
) -> Result<(usize, usize, usize)> {
    let rows = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "SELECT words_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    let words: Vec<String> = rows
        .iter()
        .filter_map(|row| serde_json::from_str::<Vec<Value>>(row["words_json"].as_str()?).ok())
        .flatten()
        .filter_map(|word| word["text"].as_str().map(str::to_owned))
        .filter(|text| !text.is_empty())
        .collect();
    let joined = words.join(" ");
    let characters = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok((rows.len(), words.len(), characters.chars().count()))
}

async fn check_eligible(runtime: &RuntimeHandle, session: SessionId, brief: bool) -> Result<()> {
    let (_, words, characters) = transcript_counts(runtime, session).await?;
    if brief && characters > 0 {
        return Ok(());
    }
    eligible(words, characters).map_err(failure)
}

#[derive(Debug, PartialEq)]
pub(super) enum AutoSummary {
    Generate,
    Skip,
    TooShort(Shortfall),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Shortfall {
    Words(usize),
    Characters(usize),
}

impl Shortfall {
    fn description(self, locale: &str) -> String {
        match self {
            Self::Words(words) => crate::i18n::tf_for(
                locale,
                "Not enough words recorded ({words}/{minimum} minimum)",
                &[
                    ("words", &words.to_string()),
                    ("minimum", &MIN_WORDS.to_string()),
                ],
            ),
            Self::Characters(characters) => crate::i18n::tf_for(
                locale,
                "Transcript too short to summarize ({characters}/{minimum} characters minimum)",
                &[
                    ("characters", &characters.to_string()),
                    ("minimum", &MIN_CHARACTERS.to_string()),
                ],
            ),
        }
    }
}

pub(super) async fn auto_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    if_empty: bool,
    pro: bool,
) -> Result<AutoSummary> {
    let settings = crate::meeting::config::preferences(runtime).await?;
    if settings.value("auto_summarize_meetings") == &Value::Bool(false) {
        return Ok(AutoSummary::Skip);
    }
    let model = model_state(&settings);
    if !model.configured || (model.hosted && !pro) {
        return Ok(AutoSummary::Skip);
    }
    let id = session.clone();
    let exists = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "SELECT 1 FROM sessions WHERE id = ? AND deleted_at IS NULL".into(),
                    vec![json!(id)],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    if exists.is_empty() {
        return Ok(AutoSummary::Skip);
    }
    if if_empty {
        let id = session.clone();
        let rows = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "SELECT s.title, d.body FROM session_documents d JOIN sessions s ON s.id = d.session_id
                         WHERE d.session_id = ? AND d.kind IN ('summary', 'template_output') AND d.deleted_at IS NULL"
                            .into(),
                        vec![json!(id)],
                    )
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        let text = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().to_owned();
        if rows
            .iter()
            .any(|row| super::summary_has_content(&text(row, "body"), &text(row, "title")))
        {
            return Ok(AutoSummary::Skip);
        }
    }
    let (transcripts, words, characters) = transcript_counts(runtime, session).await?;
    Ok(if transcripts == 0 || words == 0 || characters == 0 {
        AutoSummary::Skip
    } else if words < MIN_WORDS {
        AutoSummary::TooShort(Shortfall::Words(words))
    } else if characters < MIN_CHARACTERS {
        AutoSummary::TooShort(Shortfall::Characters(characters))
    } else {
        AutoSummary::Generate
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn tab_title(raw: &str, template: Option<&Template>, template_id: &str) -> SharedString {
    tab_title_for_locale(raw, template, template_id, crate::i18n::SOURCE_LOCALE)
}

pub(super) fn tab_title_for_locale(
    raw: &str,
    template: Option<&Template>,
    template_id: &str,
    locale: &str,
) -> SharedString {
    if let Some(title) = template
        .map(|template| template.title.trim())
        .filter(|title| !title.is_empty())
    {
        return title.to_owned().into();
    }
    let title = raw.trim();
    let generated = title.is_empty()
        || title == "Summary"
        || title == template_id
        || uuid::Uuid::parse_str(title).is_ok()
        || chrono::DateTime::parse_from_rfc3339(title).is_ok();
    if generated {
        crate::i18n::t_for_shared(locale, "Summary")
    } else {
        title.to_owned().into()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PickerItem {
    pub(super) id: Option<Arc<str>>,
    pub(super) title: Arc<str>,
    pub(super) glyph: Glyph,
    pub(super) favorite: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn picker_items(library: &Library, query: &str) -> Vec<PickerItem> {
    picker_items_for_locale(library, query, crate::i18n::SOURCE_LOCALE)
}

pub(super) fn picker_items_for_locale(
    library: &Library,
    query: &str,
    locale: &str,
) -> Vec<PickerItem> {
    let query = query.trim().to_lowercase();
    let untitled: Arc<str> = crate::i18n::t_static(locale, "Untitled").into();
    let matches = |template: &Template| {
        query.is_empty()
            || [&template.title, &template.description, &template.category]
                .iter()
                .any(|text| text.to_lowercase().contains(&query))
            || template
                .targets
                .iter()
                .any(|target| target.to_lowercase().contains(&query))
    };
    let item = |template: &Template| PickerItem {
        id: Some(template.id.clone()),
        title: if template.title.is_empty() {
            untitled.clone()
        } else {
            template.title.clone()
        },
        glyph: template.icon.clone(),
        favorite: template.pinned,
    };
    let mut favorites: Vec<&Template> = library
        .templates
        .iter()
        .filter(|template| template.pinned && matches(template))
        .collect();
    favorites.sort_by(|a, b| {
        a.pin_order
            .unwrap_or(i64::MAX)
            .cmp(&b.pin_order.unwrap_or(i64::MAX))
            .then_with(|| a.title.cmp(&b.title))
    });
    let mut others: Vec<PickerItem> = library
        .templates
        .iter()
        .filter(|template| !template.pinned && matches(template))
        .map(item)
        .collect();
    others.sort_by_key(|item| item.title.to_lowercase());
    std::iter::once(PickerItem {
        id: None,
        title: "Auto".into(),
        glyph: Glyph::Icon {
            key: "sparkles".into(),
            color: 0x9ca3af,
        },
        favorite: false,
    })
    .chain(favorites.into_iter().map(item))
    .chain(others)
    .collect()
}

pub(super) struct TemplatePicker {
    pub(super) search: gpui::Entity<TextInput>,
    _subscription: gpui::Subscription,
}

fn markdown_blocks(text: &str) -> Vec<(u8, usize, String)> {
    let mut blocks: Vec<(u8, usize, String)> = Vec::new();
    for block in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let indent = line.len() - line.trim_start().len();
            let line = line.trim();
            for (prefix, level) in [("### ", 3), ("## ", 2), ("# ", 1)] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return (level, 0, rest.to_owned());
                }
            }
            for prefix in ["- ", "* ", "+ "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return (0, indent / 2 + 1, rest.to_owned());
                }
            }
            (0, 0, line.to_owned())
        })
    {
        if block.0 > 0 && blocks.last().is_some_and(|(level, _, _)| *level == 0) {
            blocks.push((0, 0, String::new()));
        }
        blocks.push(block);
    }
    blocks
}

fn inline_bold(text: &str) -> StyledText {
    let mut plain = String::new();
    let mut highlights = Vec::new();
    for (index, part) in text.split("**").enumerate() {
        let start = plain.len();
        plain.push_str(part);
        if index % 2 == 1 && !part.is_empty() {
            highlights.push((
                start..plain.len(),
                HighlightStyle {
                    font_weight: Some(FontWeight::SEMIBOLD),
                    ..Default::default()
                },
            ));
        }
    }
    StyledText::new(plain).with_highlights(highlights)
}

pub(super) fn pulse(element: impl IntoElement + 'static, id: &'static str) -> impl IntoElement {
    div().child(element).with_animation(
        id,
        Animation::new(Duration::from_secs(2)).repeat(),
        |view, delta| view.opacity(0.5 + 0.5 * (delta * std::f32::consts::TAU).cos().abs()),
    )
}

struct SummaryJobsGlobal(gpui::Entity<SummaryJobs>);
impl gpui::Global for SummaryJobsGlobal {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryEvent {
    AutoStarted(SessionId),
    Completed {
        session: SessionId,
        document: DocumentId,
        title: String,
        named_title: Option<Arc<str>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryTrigger {
    Manual,
    ManualIfUnwritten,
    Brief,
    Auto { if_empty: bool },
}

enum SummaryOutcome {
    Completed {
        document: DocumentId,
        title: String,
        named_title: Option<Arc<str>>,
    },
    Skipped,
}

struct InFlightCounter {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for InFlightCounter {
    fn default() -> Self {
        let (tx, _) = tokio::sync::watch::channel(0);
        Self { tx: Arc::new(tx) }
    }
}

struct InFlightGuard {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.tx
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

impl InFlightCounter {
    fn enter(&self) -> InFlightGuard {
        self.tx.send_modify(|count| *count += 1);
        InFlightGuard {
            tx: self.tx.clone(),
        }
    }

    fn wait_idle(&self) -> futures::future::BoxFuture<'static, ()> {
        let mut rx = self.tx.subscribe();
        Box::pin(async move {
            loop {
                if *rx.borrow_and_update() == 0 {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
    }
}

enum ReservationState {
    Queued(InFlightGuard),
    Started,
    Cancelled,
}

#[derive(Clone)]
struct InFlightReservation(Arc<Mutex<ReservationState>>);

impl InFlightReservation {
    fn new(guard: InFlightGuard) -> Self {
        Self(Arc::new(Mutex::new(ReservationState::Queued(guard))))
    }

    fn cancel_if_queued(&self) -> bool {
        let dropped = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, ReservationState::Queued(_)) {
                match std::mem::replace(&mut *state, ReservationState::Cancelled) {
                    ReservationState::Queued(guard) => Some(guard),
                    _ => None,
                }
            } else {
                None
            }
        };
        let was_queued = dropped.is_some();
        drop(dropped);
        was_queued
    }

    fn start(&self) -> Option<InFlightGuard> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*state, ReservationState::Queued(_)) {
            match std::mem::replace(&mut *state, ReservationState::Started) {
                ReservationState::Queued(guard) => Some(guard),
                _ => None,
            }
        } else {
            None
        }
    }
}

struct PendingCompletion {
    document: DocumentId,
    title: String,
    named_title: Option<Arc<str>>,
    runtime: RuntimeHandle,
}

enum Retained {
    PausedInFlight {
        generation: u64,
        runtime: RuntimeHandle,
        trigger: SummaryTrigger,
    },
    Pending(PendingCompletion),
    Delivering {
        generation: u64,
        completion: PendingCompletion,
        _cancel: DropGuard,
    },
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Mode {
    #[default]
    Active,
    Paused,
}

enum Event {
    Generate {
        session: SessionId,
        runtime: RuntimeHandle,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        trigger: SummaryTrigger,
    },
    Claim(SessionId, RuntimeHandle, bool),
    Decided(SessionId, u64, AutoSummary),
    Finished(SessionId, u64, Result<SummaryOutcome>),
    Delivered(SessionId, u64, Option<String>),
    Retry(SessionId),
    Cancel(Vec<SessionId>),
    Pause,
    Resume,
    CancelAll,
}

enum Effect {
    Refused(GenerateOutcome),
    Run(SessionId, Option<Option<String>>),
    Claim(SessionId),
    Deliver(SessionId, u64, CancellationToken),
    AutoGenerate(SessionId, RuntimeHandle, bool),
    Retry(Option<DocumentId>, SummaryTrigger),
    Emit(SummaryEvent),
    Toast(SessionId, Shortfall),
}

#[derive(Default)]
pub struct SummaryJobs {
    next_generation: u64,
    mode: Mode,
    in_flight: InFlightCounter,
    slots: HashMap<SessionId, Slot>,
    retained: Vec<(SessionId, Retained)>,
    poll: Option<gpui::Task<()>>,
    _holds_subscription: Option<gpui::Subscription>,
}

impl gpui::EventEmitter<SummaryEvent> for SummaryJobs {}

impl SummaryJobs {
    fn new(cx: &mut Context<Self>) -> Self {
        let holds = cx.observe_global::<NoteHolds>(|this, cx| {
            this.cancel_held_sessions(cx);
        });
        Self {
            _holds_subscription: Some(holds),
            ..Self::default()
        }
    }

    pub fn global(cx: &mut gpui::App) -> gpui::Entity<Self> {
        if let Some(global) = cx.try_global::<SummaryJobsGlobal>() {
            return global.0.clone();
        }
        let jobs = cx.new(Self::new);
        cx.set_global(SummaryJobsGlobal(jobs.clone()));
        jobs
    }

    pub fn try_global(cx: &gpui::App) -> Option<gpui::Entity<Self>> {
        cx.try_global::<SummaryJobsGlobal>()
            .map(|global| global.0.clone())
    }

    pub(super) fn job(&self, session: &SessionId) -> Option<&Slot> {
        self.slots
            .get(session)
            .filter(|slot| matches!(slot, Slot::Running(_) | Slot::Failed(_)))
    }

    #[cfg(test)]
    pub(crate) fn has_job(&self, session: &SessionId) -> bool {
        matches!(self.slots.get(session), Some(Slot::Running(_)))
    }

    #[cfg(test)]
    fn failed(&self, session: &SessionId) -> Option<&FailedSummary> {
        match self.slots.get(session) {
            Some(Slot::Failed(failed)) => Some(failed),
            _ => None,
        }
    }

    pub(super) fn claiming(&self, session: &SessionId) -> bool {
        matches!(
            self.slots.get(session),
            Some(Slot::Claiming { .. } | Slot::Deferred { .. })
        )
    }

    pub(super) fn too_short(&self, session: &SessionId) -> bool {
        matches!(self.slots.get(session), Some(Slot::TooShort))
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.mode == Mode::Paused
    }

    fn next(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    fn apply(&mut self, event: Event, cx: &gpui::App) -> Vec<Effect> {
        match event {
            Event::Generate {
                session,
                runtime,
                target,
                template,
                trigger,
            } => {
                let refused = match (self.mode, self.slots.get(&session)) {
                    (Mode::Paused, _) => Some(GenerateOutcome::Paused),
                    _ if NoteHolds::held(cx, &session) => Some(GenerateOutcome::Held),
                    (Mode::Active, Some(Slot::Running(_))) => Some(GenerateOutcome::AlreadyRunning),
                    (Mode::Active, None | Some(Slot::Claiming { .. })) => None,
                    (
                        Mode::Active,
                        Some(Slot::Deferred { .. } | Slot::Failed(_) | Slot::TooShort),
                    ) => None,
                };
                if let Some(outcome) = refused {
                    return vec![Effect::Refused(outcome)];
                }
                let short = trigger != SummaryTrigger::Brief
                    && matches!(self.slots.get(&session), Some(Slot::TooShort));
                let job = ActiveSummaryJob {
                    generation: self.next(),
                    document: target,
                    runtime,
                    trigger,
                    stream: Arc::default(),
                    text: String::new(),
                    reasoning: false,
                    cancellation: CancellationToken::new(),
                    reservation: InFlightReservation::new(self.in_flight.enter()),
                    recheck: None,
                    short,
                };
                self.slots.insert(session.clone(), Slot::Running(job));
                vec![Effect::Run(session, template)]
            }
            Event::Claim(session, runtime, if_empty) => {
                let if_empty = match self.slots.get_mut(&session) {
                    Some(Slot::Running(job)) => {
                        job.recheck = Some(job.recheck.unwrap_or(true) && if_empty);
                        return Vec::new();
                    }
                    Some(
                        Slot::Claiming { if_empty: kept, .. }
                        | Slot::Deferred { if_empty: kept, .. },
                    ) => *kept && if_empty,
                    None | Some(Slot::Failed(_) | Slot::TooShort) => if_empty,
                };
                if self.mode == Mode::Paused {
                    self.slots
                        .insert(session, Slot::Deferred { runtime, if_empty });
                    return Vec::new();
                }
                let generation = self.next();
                let claim = Slot::Claiming {
                    generation,
                    runtime,
                    if_empty,
                };
                self.slots.insert(session.clone(), claim);
                vec![Effect::Claim(session)]
            }
            Event::Decided(session, generation, decision) => {
                let Some(Slot::Claiming {
                    runtime, if_empty, ..
                }) = self.take(&session, generation)
                else {
                    return Vec::new();
                };
                match decision {
                    _ if NoteHolds::held(cx, &session) => Vec::new(),
                    AutoSummary::Generate => vec![Effect::AutoGenerate(session, runtime, if_empty)],
                    AutoSummary::TooShort(shortfall) => {
                        self.slots.insert(session.clone(), Slot::TooShort);
                        vec![Effect::Toast(session, shortfall)]
                    }
                    AutoSummary::Skip => Vec::new(),
                }
            }
            Event::Finished(session, generation, result) => {
                let held = NoteHolds::held(cx, &session);
                if let Some(Slot::Running(job)) = self.take(&session, generation) {
                    let recheck = job.recheck.filter(|_| !held);
                    let mut effects = Vec::new();
                    match result {
                        _ if held => {}
                        Ok(SummaryOutcome::Completed {
                            document,
                            title,
                            named_title,
                        }) => effects.push(Effect::Emit(SummaryEvent::Completed {
                            session: session.clone(),
                            document,
                            title,
                            named_title,
                        })),
                        Ok(SummaryOutcome::Skipped) | Err(_) if job.short && recheck.is_none() => {
                            self.slots.insert(session, Slot::TooShort);
                            return Vec::new();
                        }
                        Ok(SummaryOutcome::Skipped)
                        | Err(desktop_runtime::ServiceError::Cancelled) => {}
                        Err(_) if recheck == Some(false) => {}
                        Err(error) => {
                            let failure = FailedSummary {
                                document: job.document.clone(),
                                trigger: job.trigger,
                                error: error.to_string(),
                                order: self.next(),
                            };
                            self.slots.insert(session, Slot::Failed(failure));
                            let failed: Vec<(u64, SessionId)> = self
                                .slots
                                .iter()
                                .filter_map(|(id, slot)| match slot {
                                    Slot::Failed(failed) => Some((failed.order, id.clone())),
                                    _ => None,
                                })
                                .collect();
                            if failed.len() > MAX_FAILED_SUMMARIES
                                && let Some((_, oldest)) =
                                    failed.into_iter().min_by_key(|(order, _)| *order)
                            {
                                self.slots.remove(&oldest);
                            }
                            return Vec::new();
                        }
                    }
                    if let Some(if_empty) = recheck {
                        let claim = Event::Claim(session, job.runtime.clone(), if_empty);
                        effects.extend(self.apply(claim, cx));
                    }
                    return effects;
                }
                let Some(Retained::PausedInFlight {
                    runtime, trigger, ..
                }) = self.take_retained(&session, generation)
                else {
                    return Vec::new();
                };
                match (result, trigger) {
                    _ if held => Vec::new(),
                    (
                        Ok(SummaryOutcome::Completed {
                            document,
                            title,
                            named_title,
                        }),
                        _,
                    ) => {
                        let completion = PendingCompletion {
                            document,
                            title,
                            named_title,
                            runtime,
                        };
                        self.deliver(session, completion)
                    }
                    (
                        Err(desktop_runtime::ServiceError::Cancelled),
                        SummaryTrigger::Auto { if_empty },
                    ) => match self.slots.get(&session) {
                        Some(Slot::Running(_)) => Vec::new(),
                        Some(Slot::Claiming {
                            if_empty: claimed, ..
                        }) if !claimed || if_empty => Vec::new(),
                        _ => self.apply(Event::Claim(session, runtime, if_empty), cx),
                    },
                    _ => Vec::new(),
                }
            }
            Event::Delivered(session, generation, title) => {
                let Some(Retained::Delivering { mut completion, .. }) =
                    self.take_retained(&session, generation)
                else {
                    return Vec::new();
                };
                match title {
                    _ if NoteHolds::held(cx, &session) => Vec::new(),
                    None => Vec::new(),
                    Some(title) if self.mode == Mode::Paused => {
                        completion.title = title;
                        self.deliver(session, completion)
                    }
                    Some(title) => vec![Effect::Emit(SummaryEvent::Completed {
                        session,
                        document: completion.document,
                        title,
                        named_title: completion.named_title,
                    })],
                }
            }
            Event::Retry(session) => match self.slots.remove(&session) {
                Some(Slot::Failed(failed)) => vec![Effect::Retry(failed.document, failed.trigger)],
                Some(slot) => {
                    self.slots.insert(session, slot);
                    Vec::new()
                }
                None => Vec::new(),
            },
            Event::Cancel(sessions) => {
                for session in &sessions {
                    self.slots.remove(session);
                }
                self.retained
                    .retain(|(session, _)| !sessions.contains(session));
                Vec::new()
            }
            Event::Pause => {
                self.mode = Mode::Paused;
                for (session, slot) in std::mem::take(&mut self.slots) {
                    let kept = match slot {
                        Slot::Claiming { .. } | Slot::Running(_)
                            if NoteHolds::held(cx, &session) =>
                        {
                            None
                        }
                        Slot::Claiming {
                            runtime, if_empty, ..
                        } => Some(Slot::Deferred { runtime, if_empty }),
                        Slot::Running(job) => {
                            let runtime = job.runtime.clone();
                            let replay = match (job.reservation.cancel_if_queued(), job.trigger) {
                                (true, SummaryTrigger::Auto { if_empty }) => Some(if_empty),
                                (true, _) => None,
                                (false, trigger) => {
                                    let retained = Retained::PausedInFlight {
                                        generation: job.generation,
                                        runtime: runtime.clone(),
                                        trigger,
                                    };
                                    self.retained.push((session.clone(), retained));
                                    None
                                }
                            };
                            let claims = [replay, job.recheck].into_iter().flatten();
                            let if_empty = claims.reduce(|kept, claimed| kept && claimed);
                            if_empty.map(|if_empty| Slot::Deferred { runtime, if_empty })
                        }
                        slot @ (Slot::Deferred { .. } | Slot::Failed(_) | Slot::TooShort) => {
                            Some(slot)
                        }
                    };
                    if let Some(slot) = kept {
                        self.slots.insert(session, slot);
                    }
                }
                Vec::new()
            }
            Event::Resume => {
                if self.mode == Mode::Active {
                    return Vec::new();
                }
                self.mode = Mode::Active;
                let mut effects = Vec::new();
                for (session, retained) in std::mem::take(&mut self.retained) {
                    match retained {
                        Retained::Pending(completion) => {
                            if !NoteHolds::held(cx, &session) {
                                effects.extend(self.deliver(session, completion));
                            }
                        }
                        retained => self.retained.push((session, retained)),
                    }
                }
                let deferred: Vec<SessionId> = self
                    .slots
                    .iter()
                    .filter(|(_, slot)| matches!(slot, Slot::Deferred { .. }))
                    .map(|(session, _)| session.clone())
                    .collect();
                for session in deferred {
                    if let Some(Slot::Deferred { runtime, if_empty }) = self.slots.remove(&session)
                        && !NoteHolds::held(cx, &session)
                    {
                        effects.extend(self.apply(Event::Claim(session, runtime, if_empty), cx));
                    }
                }
                effects
            }
            Event::CancelAll => {
                let paused = self.mode == Mode::Paused;
                self.slots.retain(|_, slot| match slot {
                    Slot::Failed(_) | Slot::TooShort => true,
                    Slot::Deferred { .. } => paused,
                    Slot::Claiming { .. } | Slot::Running(_) => false,
                });
                if !paused {
                    self.retained.clear();
                }
                Vec::new()
            }
        }
    }

    fn take(&mut self, session: &SessionId, generation: u64) -> Option<Slot> {
        let current = match self.slots.get(session)? {
            Slot::Claiming {
                generation: claim, ..
            } => *claim,
            Slot::Running(job) => job.generation,
            Slot::Deferred { .. } | Slot::Failed(_) | Slot::TooShort => return None,
        };
        (current == generation)
            .then(|| self.slots.remove(session))
            .flatten()
    }

    fn take_retained(&mut self, session: &SessionId, generation: u64) -> Option<Retained> {
        let index = self.retained.iter().position(|(id, retained)| {
            id == session
                && match retained {
                    Retained::PausedInFlight { generation: g, .. }
                    | Retained::Delivering { generation: g, .. } => *g == generation,
                    Retained::Pending(_) => false,
                }
        })?;
        Some(self.retained.remove(index).1)
    }

    fn deliver(&mut self, session: SessionId, completion: PendingCompletion) -> Vec<Effect> {
        let document = completion.document.clone();
        let same = |id: &SessionId, queued: &PendingCompletion| {
            id == &session && queued.document == document
        };
        if self.mode == Mode::Paused {
            let queued = self.retained.iter_mut().find(
                |(id, retained)| matches!(retained, Retained::Pending(queued) if same(id, queued)),
            );
            match queued {
                Some((_, queued)) => *queued = Retained::Pending(completion),
                None => self.retained.push((session, Retained::Pending(completion))),
            }
            return Vec::new();
        }
        self.retained.retain(|(id, retained)| {
            !matches!(retained, Retained::Delivering { completion: queued, .. } if same(id, queued))
        });
        let generation = self.next();
        let cancel = CancellationToken::new();
        let delivering = Retained::Delivering {
            generation,
            completion,
            _cancel: cancel.clone().drop_guard(),
        };
        self.retained.push((session.clone(), delivering));
        vec![Effect::Deliver(session, generation, cancel)]
    }

    fn dispatch(&mut self, event: Event, cx: &mut Context<Self>) -> GenerateOutcome {
        let effects = self.apply(event, cx);
        self.run(effects, cx)
    }

    fn run(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) -> GenerateOutcome {
        let mut outcome = GenerateOutcome::Unavailable;
        for effect in effects {
            match effect {
                Effect::Refused(refused) => outcome = refused,
                Effect::Run(session, template) => {
                    let Some(Slot::Running(job)) = self.slots.get(&session) else {
                        continue;
                    };
                    let generation = job.generation;
                    outcome = match self.start(session.clone(), generation, template, cx) {
                        Ok(()) => GenerateOutcome::Started { generation },
                        Err(error) => {
                            self.dispatch(Event::Finished(session, generation, Err(error)), cx);
                            GenerateOutcome::Unavailable
                        }
                    }
                }
                Effect::Claim(session) => {
                    let Some(Slot::Claiming {
                        generation,
                        runtime,
                        if_empty,
                    }) = self.slots.get(&session)
                    else {
                        continue;
                    };
                    let (generation, runtime, if_empty) = (*generation, runtime.clone(), *if_empty);
                    let pro = crate::product::account::is_pro(cx);
                    cx.spawn(async move |this, cx| {
                        let decision = auto_summary(&runtime, session.clone(), if_empty, pro)
                            .await
                            .unwrap_or(AutoSummary::Skip);
                        let decided = Event::Decided(session, generation, decision);
                        let _ = this.update(cx, |this, cx| this.dispatch(decided, cx));
                    })
                    .detach();
                }
                Effect::Deliver(session, generation, token) => {
                    self.validate(session, generation, token, cx)
                }
                Effect::AutoGenerate(session, runtime, if_empty) => {
                    let trigger = SummaryTrigger::Auto { if_empty };
                    if self
                        .generate(runtime, session.clone(), None, None, trigger, cx)
                        .is_started()
                    {
                        cx.emit(SummaryEvent::AutoStarted(session));
                    }
                }
                Effect::Retry(..) => {}
                Effect::Emit(event) => cx.emit(event),
                Effect::Toast(session, shortfall) => {
                    let locale = crate::i18n::current_locale(cx);
                    let title = crate::i18n::t_resolved_for(locale, "Summary wasn't generated");
                    crate::application::toasts::show(
                        crate::application::toasts::Toast::warning(title.text)
                            .id(format!("auto-summary-too-short-{}", session.0))
                            .locale(title.locale)
                            .description(shortfall.description(locale)),
                        cx,
                    )
                }
            }
        }
        self.sync_poll(cx);
        cx.notify();
        outcome
    }

    fn validate(
        &self,
        session: SessionId,
        generation: u64,
        token: CancellationToken,
        cx: &mut Context<Self>,
    ) {
        let delivering = self
            .retained
            .iter()
            .find_map(|(_, retained)| match retained {
                Retained::Delivering {
                    generation: g,
                    completion,
                    ..
                } if *g == generation => Some(completion),
                _ => None,
            });
        let Some(completion) = delivering else {
            return;
        };
        let (runtime, document) = (completion.runtime.clone(), completion.document.clone());
        let fallback_title = completion.title.clone();
        cx.spawn(async move |this, cx| {
            let title = loop {
                if token.is_cancelled() {
                    break None;
                }
                let read = runtime.read(token.clone(), {
                    let session = session.clone();
                    let document = document.clone();
                    move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT s.title FROM sessions s JOIN session_documents d ON d.session_id = s.id WHERE s.id = ? AND s.deleted_at IS NULL AND d.id = ? AND d.deleted_at IS NULL"
                                    .into(),
                                vec![json!(session), json!(document)],
                            )
                            .await
                            .map_err(failure)
                    }
                });
                let outcome = match read {
                    Ok(reply) => reply.receive().await,
                    Err(error) => Err(error),
                };
                match outcome {
                    Ok(rows) => {
                        break rows.first().map(|row| {
                            row["title"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| fallback_title.clone())
                        });
                    }
                    Err(desktop_runtime::ServiceError::Busy) => {
                        let backoff = std::pin::pin!(
                            cx.background_executor().timer(Duration::from_millis(50))
                        );
                        let cancelled = std::pin::pin!(token.cancelled());
                        if matches!(
                            futures::future::select(cancelled, backoff).await,
                            futures::future::Either::Left(_)
                        ) {
                            break None;
                        }
                    }
                    Err(_) => break None,
                }
            };
            let delivered = Event::Delivered(session, generation, title);
            let _ = this.update(cx, |this, cx| this.dispatch(delivered, cx));
        })
        .detach();
    }

    fn start(
        &mut self,
        session: SessionId,
        generation: u64,
        template: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(Slot::Running(job)) = self.slots.get(&session) else {
            return Err(desktop_runtime::ServiceError::Cancelled);
        };
        let (runtime, target, trigger) = (job.runtime.clone(), job.document.clone(), job.trigger);
        let (stream, cancellation) = (job.stream.clone(), job.cancellation.clone());
        let task_reservation = job.reservation.clone();
        let services = cx
            .try_global::<AiViewServices>()
            .cloned()
            .ok_or_else(|| failure("Summary generation is not ready yet."))?;
        let is_auto = matches!(trigger, SummaryTrigger::Auto { .. });
        let brief = matches!(trigger, SummaryTrigger::Brief);
        let if_empty = brief || matches!(trigger, SummaryTrigger::Auto { if_empty: true });
        let if_unwritten = matches!(
            trigger,
            SummaryTrigger::ManualIfUnwritten | SummaryTrigger::Brief
        );
        let observer: StreamObserver = Arc::new(move |update| {
            if let Ok(mut stream) = stream.lock() {
                stream.0.push_str(&update.text);
                stream.1.push_str(&update.reasoning);
            }
        });
        let ai = services.ai.clone();
        let id = session.clone();
        let revisions = cx.default_global::<EditorRevisions>().clone();
        let revision = revisions.current(&session);
        let reply = services.ai.enqueue(Box::pin(async move {
            let Some(_in_flight) = task_reservation.start() else {
                return Err(desktop_runtime::ServiceError::Cancelled);
            };
            if cancellation.is_cancelled() {
                return Err(desktop_runtime::ServiceError::Cancelled);
            }
            check_eligible(&runtime, id.clone(), brief).await?;
            if cancellation.is_cancelled() {
                return Err(desktop_runtime::ServiceError::Cancelled);
            }
            let loaded = match target {
                Some(target) if if_unwritten => {
                    context::load_unwritten_summary(&runtime, id.clone(), target).await?
                }
                target => {
                    context::load_summary(&runtime, id.clone(), target, template, if_empty).await?
                }
            };
            let Some((base, mut context)) = loaded else {
                return Ok(SummaryOutcome::Skipped);
            };
            context.system.brief = brief;
            if cancellation.is_cancelled() {
                return Err(desktop_runtime::ServiceError::Cancelled);
            }
            let used_template = context.user.template.is_some();
            let prefs = crate::meeting::config::preferences(&runtime).await.ok();
            let provider = prefs
                .as_ref()
                .map(|p| p.text("current_llm_provider"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            let model = prefs
                .as_ref()
                .map(|p| p.text("current_llm_model"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            let language = context.system.language.clone();
            let started = std::time::Instant::now();
            let result = ai
                .summarize_with_provider(base, context, cancellation.clone(), observer)
                .await;
            crate::meeting::ai::record_enhancement_result(
                is_auto,
                &provider,
                &model,
                used_template,
                started.elapsed(),
                &result,
            );
            let (saved, llm) = result?;
            let named_title = super::auto_title::name_untitled(
                &runtime,
                llm.as_ref(),
                &saved,
                language,
                || revisions.current(&id) != revision,
                cancellation,
            )
            .await
            .unwrap_or_else(|error| {
                super::auto_title::record_failure(is_auto, &provider, &error);
                None
            });
            let title = match runtime.read(CancellationToken::new(), move |services| async move {
                services
                    .executor
                    .execute(
                        "SELECT title FROM sessions WHERE id = ?".into(),
                        vec![json!(id)],
                    )
                    .await
                    .map_err(failure)
            }) {
                Ok(reply) => reply
                    .receive()
                    .await
                    .ok()
                    .and_then(|rows| {
                        rows.first()
                            .and_then(|row| row["title"].as_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            Ok(SummaryOutcome::Completed {
                document: saved.id,
                title,
                named_title,
            })
        }))?;
        cx.spawn(async move |this, cx| {
            let result = reply.await.map_err(failure).and_then(|result| result);
            let finished = Event::Finished(session, generation, result);
            let _ = this.update(cx, |this, cx| this.dispatch(finished, cx));
        })
        .detach();
        Ok(())
    }

    fn sync_poll(&mut self, cx: &mut Context<Self>) {
        if !self.slots.values().any(Slot::running) {
            self.poll = None;
            return;
        }
        self.poll.get_or_insert_with(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(33))
                        .await;
                    let pulled = this.update(cx, |this, cx| {
                        let mut changed = false;
                        for slot in this.slots.values_mut() {
                            if let Slot::Running(job) = slot {
                                changed |= job.pull();
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    });
                    if pulled.is_err() {
                        break;
                    }
                }
            })
        });
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cancel_session(&mut self, session: &SessionId, cx: &mut Context<Self>) -> bool {
        let cancelled = !matches!(
            self.slots.get(session),
            None | Some(Slot::Failed(_) | Slot::TooShort)
        ) || self.retained.iter().any(|(id, _)| id == session);
        self.dispatch(Event::Cancel(vec![session.clone()]), cx);
        cancelled
    }

    pub(crate) fn cancel_sessions(&mut self, ids: &[SessionId], cx: &mut Context<Self>) {
        self.dispatch(Event::Cancel(ids.to_vec()), cx);
    }

    fn cancel_held_sessions(&mut self, cx: &mut Context<Self>) {
        let held: Vec<SessionId> = self
            .slots
            .keys()
            .chain(self.retained.iter().map(|(id, _)| id))
            .filter(|id| NoteHolds::held(cx, id))
            .cloned()
            .collect();
        if !held.is_empty() {
            self.cancel_sessions(&held, cx);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cancel_all(&mut self, cx: &mut Context<Self>) {
        self.dispatch(Event::CancelAll, cx);
    }

    pub(crate) fn pause_all(
        &mut self,
        cx: &mut Context<Self>,
    ) -> futures::future::BoxFuture<'static, ()> {
        self.dispatch(Event::Pause, cx);
        self.in_flight.wait_idle()
    }

    pub(crate) fn resume_all(&mut self, cx: &mut Context<Self>) {
        self.dispatch(Event::Resume, cx);
    }

    #[cfg(test)]
    pub(crate) fn start_manual_for_test(
        &mut self,
        runtime: RuntimeHandle,
        session: SessionId,
        target: Option<DocumentId>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.generate(runtime, session, target, None, SummaryTrigger::Manual, cx)
            .is_started()
    }

    fn take_error_target(
        &mut self,
        session: &SessionId,
        cx: &mut Context<Self>,
    ) -> Option<(Option<DocumentId>, SummaryTrigger)> {
        let effects = self.apply(Event::Retry(session.clone()), cx);
        cx.notify();
        effects.into_iter().find_map(|effect| match effect {
            Effect::Retry(document, trigger) => Some((document, trigger)),
            _ => None,
        })
    }

    fn generate(
        &mut self,
        runtime: RuntimeHandle,
        session: SessionId,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        trigger: SummaryTrigger,
        cx: &mut Context<Self>,
    ) -> GenerateOutcome {
        let event = Event::Generate {
            session,
            runtime,
            target,
            template,
            trigger,
        };
        self.dispatch(event, cx)
    }

    pub(crate) fn claim_auto_summary(
        &mut self,
        runtime: RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        if NoteHolds::held(cx, &session) {
            return;
        }
        let uploads = crate::meeting::upload::Uploads::global(cx);
        let Some(if_empty) = uploads.update(cx, |uploads, _| uploads.claim_summary(&session))
        else {
            return;
        };
        self.dispatch(Event::Claim(session, runtime, if_empty), cx);
    }
}

impl NoteView {
    pub(crate) fn generate_summary(
        &mut self,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self
            .current
            .as_ref()
            .map(|session| session.summary.id.clone())
        {
            self.generate_summary_for(session, target, template, cx);
        }
    }

    fn generate_summary_for(
        &mut self,
        session: SessionId,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        self.generate_summary_with_trigger(session, target, template, SummaryTrigger::Manual, cx);
    }

    fn generate_summary_with_trigger(
        &mut self,
        session: SessionId,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        trigger: SummaryTrigger,
        cx: &mut Context<Self>,
    ) {
        if self.is_writers_paused_or_closing() {
            return;
        }
        let runtime = self.runtime.clone();
        let outcome = SummaryJobs::global(cx).update(cx, |jobs, cx| {
            jobs.generate(runtime, session, target.clone(), template, trigger, cx)
        });
        if outcome.is_started()
            && let Some(target) = &target
            && self
                .summary_editors
                .get(target)
                .is_some_and(|summary| !summary.editor.read(cx).is_dirty())
        {
            self.summary_editors.remove(target);
        }
    }

    pub(super) fn transcribed(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        SummaryJobs::global(cx).update(cx, |jobs, cx| {
            jobs.claim_auto_summary(runtime, session, cx);
        });
    }

    pub(super) fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_several_summaries()
            && self
                .shown_summary()
                .is_some_and(|id| self.summary_unstored(&id, cx))
        {
            return;
        }
        self.removing_summary = None;
        let placeholder = if self.has_several_summaries() {
            crate::i18n::t("Search...", cx)
        } else {
            crate::i18n::t("Search templates...", cx)
        };
        let search = cx.new(|cx| TextInput::new(placeholder, cx).inline());
        let subscription = cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Submitted => {
                let query = this.picker_query(cx);
                if let Some((id, _)) = this.summary_choices(&query, cx).into_iter().next() {
                    this.choose_summary(id, cx);
                } else if !this.has_several_summaries()
                    && this.can_apply_template(cx)
                    && let Some(item) = picker_items_for_locale(
                        &this.templates,
                        &query,
                        crate::i18n::current_locale(cx),
                    )
                    .into_iter()
                    .next()
                {
                    this.choose_template(item.id, cx);
                }
            }
            _ => cx.notify(),
        });
        search.focus_handle(cx).focus(window, cx);
        self.picker = Some(TemplatePicker {
            search,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn picker_query(&self, cx: &gpui::App) -> String {
        self.picker
            .as_ref()
            .map(|picker| picker.search.read(cx).buffer.text.clone())
            .unwrap_or_default()
    }

    fn summary_choices(&self, query: &str, cx: &gpui::App) -> Vec<(Arc<str>, SharedString)> {
        let summaries = super::summary_tabs(&self.tabs());
        if summaries.len() < 2 {
            return Vec::new();
        }
        let query = query.trim().to_lowercase();
        summaries
            .into_iter()
            .map(|id| (id.clone(), self.summary_title(&id, cx)))
            .filter(|(_, title)| title.to_lowercase().contains(&query))
            .collect()
    }

    fn has_several_summaries(&self) -> bool {
        super::summary_tabs(&self.tabs()).len() > 1
    }

    fn can_apply_template(&self, cx: &gpui::App) -> bool {
        let shown_waits = self
            .shown_summary()
            .is_some_and(|id| self.summary_progress(&id, cx).0 || self.summary_unstored(&id, cx));
        let note_waits = || {
            self.mode == SessionMode::Finalizing
                || self
                    .session_id()
                    .zip(SummaryJobs::try_global(cx))
                    .is_some_and(|(session, jobs)| {
                        let jobs = jobs.read(cx);
                        jobs.claiming(session) || jobs.job(session).is_some_and(Slot::running)
                    })
        };
        !shown_waits && !(self.has_several_summaries() && note_waits())
    }

    fn choose_summary(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.picker = None;
        let tab = super::NoteTab::Summary(id);
        if self.tabs().contains(&tab) {
            self.select_tab(tab, cx);
        }
        cx.notify();
    }

    fn summary_detail(&self, id: &str, cx: &gpui::App) -> SharedString {
        let unsaved = self.summary_unstored(id, cx)
            || self
                .summary_editor_for(id)
                .is_some_and(|editor| editor.read(cx).has_failed_save());
        if unsaved {
            return crate::i18n::t_shared("Draft", cx);
        }
        let title = self
            .current
            .as_ref()
            .map(|session| session.summary.title.clone())
            .unwrap_or_default();
        self.details
            .summaries
            .iter()
            .find(|summary| &*summary.id.0 == id)
            .map(|summary| {
                let body = crate::editor::title::without_title_line(&summary.body, &title);
                let body = body.as_deref().unwrap_or(&summary.body);
                super::versions::preview(body, &summary.body_format).into()
            })
            .unwrap_or_default()
    }

    fn choose_template(&mut self, template: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.picker.take().is_some()
            && self.can_apply_template(cx)
            && let Some(NoteTabTarget(document)) = self.active_summary_document(cx)
        {
            self.generate_summary(document, Some(template.map(|id| id.to_string())), cx);
        }
        cx.notify();
    }

    fn active_summary_document(&self, cx: &gpui::App) -> Option<NoteTabTarget> {
        let tabs = self.tabs();
        match super::current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs) {
            super::NoteTab::Summary(id) if self.summary_unstored(&id, cx) => None,
            super::NoteTab::Summary(id) => Some(NoteTabTarget(
                self.details
                    .summaries
                    .iter()
                    .any(|summary| summary.id.0 == id)
                    .then_some(DocumentId(id)),
            )),
            _ => None,
        }
    }

    pub(super) fn regenerate(&mut self, cx: &mut Context<Self>) {
        self.picker = None;
        if let Some(NoteTabTarget(document)) = self.active_summary_document(cx) {
            self.generate_summary(document, None, cx);
        }
    }

    pub(super) fn summary_stage(&self, id: &str, cx: &gpui::App) -> Option<SummaryStage> {
        let session = self.session_id()?;
        let written = self
            .details
            .summaries
            .iter()
            .find(|summary| summary.id.0.as_ref() == id)
            .is_some_and(super::summary_written);
        if written || self.summary_editors.contains_key(&DocumentId(id.into())) {
            return None;
        }
        if self.mode == SessionMode::Finalizing {
            let capture = LiveState::global(cx)
                .and_then(|live| live.read(cx).session(session).map(|live| live.capture));
            return Some(match capture {
                Some(CaptureMode::SetupRequired(setup)) => SummaryStage::AudioOnly(setup),
                _ => SummaryStage::Transcript,
            });
        }
        SummaryJobs::try_global(cx)
            .is_some_and(|jobs| jobs.read(cx).claiming(session))
            .then_some(SummaryStage::Summary)
    }

    pub(super) fn summary_state(
        &mut self,
        id: &str,
        document: Option<&DocumentId>,
        has_content: bool,
        unwritten: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.current.as_ref()?.summary.id.clone();
        if let Some(jobs) = SummaryJobs::try_global(cx)
            && let Some(slot) = jobs
                .read(cx)
                .job(&session)
                .filter(|slot| document.is_none_or(|document| slot.shows(&document.0)))
        {
            match slot {
                Slot::Failed(failed) if self.mode != SessionMode::Finalizing => {
                    return Some(self.enhance_error(failed.error.clone(), colors, cx));
                }
                Slot::Running(job) => return Some(self.streaming(job, colors, cx)),
                Slot::Failed(_)
                | Slot::Claiming { .. }
                | Slot::Deferred { .. }
                | Slot::TooShort => {}
            }
        }
        if let Some(stage) = self.summary_stage(id, cx) {
            let (status, detail) = match stage {
                SummaryStage::Transcript => (
                    crate::i18n::t("Finalizing transcript...", cx),
                    Some(crate::i18n::t("Transcript is still being written.", cx).to_owned()),
                ),
                SummaryStage::AudioOnly(setup) => (
                    crate::i18n::t("Recording without a transcript", cx),
                    Some(setup.saved_audio_message(cx)),
                ),
                SummaryStage::Summary => (crate::i18n::t("Preparing summary...", cx), None),
            };
            return Some(self.progress(status, detail.as_deref(), colors));
        }
        if document.is_none() && self.stopped && !self.details.has_transcript {
            let empty = crate::i18n::t_resolved("No transcript available", cx);
            return Some(
                centered()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_6()
                    .child(
                        div()
                            .id("summary-no-transcript")
                            .debug_selector(|| "summary-no-transcript".into())
                            .a11y_text(empty.text)
                            .a11y_language(empty.locale)
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(empty.text),
                    )
                    .into_any_element(),
            );
        }
        let pro = crate::product::account::is_pro(cx);
        let config_error = self
            .model
            .is_some_and(|model| !model.configured || (model.hosted && !pro));
        let short = self.details.has_transcript
            && SummaryJobs::try_global(cx).is_some_and(|jobs| jobs.read(cx).too_short(&session));
        match document {
            None if config_error => Some(self.config_error(colors, cx)),
            None => Some(self.generate_screen(None, short, colors, cx)),
            Some(_) if config_error && !has_content => Some(self.config_error(colors, cx)),
            Some(document) if unwritten && !self.summary_editors.contains_key(document) => {
                Some(self.generate_screen(Some(document.clone()), short, colors, cx))
            }
            Some(_) => None,
        }
    }

    fn generate_screen(
        &self,
        target: Option<DocumentId>,
        short: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = crate::i18n::t_resolved(
            if short {
                "Summarize anyway"
            } else {
                "Generate summary"
            },
            cx,
        );
        let reason = short.then(|| {
            crate::i18n::t_resolved("This meeting was too short for an automatic summary.", cx)
        });
        centered()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .px_6()
            .when_some(reason, |screen, reason| {
                screen.child(
                    div()
                        .id("summary-too-short")
                        .a11y_text(reason.text)
                        .a11y_language(reason.locale)
                        .max_w(px(448.))
                        .text_center()
                        .text_sm()
                        .line_height(px(22.75))
                        .text_color(colors.muted_foreground)
                        .child(reason.text),
                )
            })
            .child(
                Button::new("generate-summary", ButtonVariant::Primary, &colors)
                    .large()
                    .label(label.text)
                    .debug_selector(|| "generate-summary".into())
                    .a11y_language(label.locale)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(session) = this
                            .current
                            .as_ref()
                            .map(|session| session.summary.id.clone())
                        else {
                            return;
                        };
                        let trigger = match (&target, short) {
                            (_, true) => SummaryTrigger::Brief,
                            (Some(_), false) => SummaryTrigger::ManualIfUnwritten,
                            (None, false) => SummaryTrigger::Manual,
                        };
                        this.generate_summary_with_trigger(
                            session,
                            target.clone(),
                            None,
                            trigger,
                            cx,
                        );
                    })),
            )
            .into_any_element()
    }

    fn config_error(&self, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let heading = crate::i18n::t_resolved("Set up AI summaries", cx);
        let description = crate::i18n::t_resolved(
            "Start a Pro trial or add your own LLM API key to generate a summary from this transcript.",
            cx,
        );
        let get_pro = crate::i18n::t_resolved("Get Pro", cx);
        let add_key = crate::i18n::t_resolved("Add API key", cx);
        centered()
            .min_h(px(504.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_6()
            .child(
                div()
                    .mb_6()
                    .max_w(px(448.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_center()
                    .child(
                        div()
                            .id("summary-setup-title")
                            .a11y_heading(heading.text, 2)
                            .a11y_language(heading.locale)
                            .text_base()
                            .line_height(px(24.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(heading.text),
                    )
                    .child(
                        div()
                            .id("summary-setup-description")
                            .a11y_text(description.text)
                            .a11y_language(description.locale)
                            .text_sm()
                            .line_height(px(22.75))
                            .text_color(colors.muted_foreground)
                            .child(description.text),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("summary-get-pro", ButtonVariant::Primary, &colors)
                            .large()
                            .label(get_pro.text)
                            .a11y_language(get_pro.locale)
                            .shadow_none()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(WorkspaceEvent::Product(ProductRoute::Billing))
                            })),
                    )
                    .child(
                        Button::new("summary-api-key", ButtonVariant::Outline, &colors)
                            .text_color(colors.foreground)
                            .large()
                            .label(add_key.text)
                            .a11y_language(add_key.locale)
                            .shadow_none()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(WorkspaceEvent::Product(ProductRoute::Intelligence))
                            })),
                    ),
            )
            .into_any_element()
    }

    fn enhance_error(&self, error: String, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let failed = crate::i18n::t_resolved("Summary generation failed", cx);
        let retry = crate::i18n::t_resolved("Retry", cx);
        let (detail, _) = crate::i18n::message_resolved(&error, cx);
        let reconnect = crate::meeting::subscription::asks_to_reconnect(&error)
            .then(|| crate::i18n::t_resolved("Open Settings", cx));
        centered()
            .min_h(px(504.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_6()
            .text_center()
            .child(div().mb_5().child(icon(
                "editor/AlertCircleIcon.svg",
                36.,
                colors.muted_foreground,
            )))
            .child(
                div()
                    .mb_6()
                    .max_w(px(448.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(crate::i18n::locale_scope(
                        "summary-failed-locale",
                        failed.locale,
                        div()
                            .id("summary-failed")
                            .a11y_status(failed.text, true)
                            .aria_description(detail.clone())
                            .text_base()
                            .line_height(px(24.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(failed.text),
                    ))
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(22.75))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when_some(reconnect, |row, reconnect| {
                        row.child(
                            Button::new("summary-reconnect", ButtonVariant::Outline, &colors)
                                .text_color(colors.foreground)
                                .label(reconnect.text)
                                .a11y_language(reconnect.locale)
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(WorkspaceEvent::Product(ProductRoute::Intelligence))
                                })),
                        )
                    })
                    .child(
                        Button::new("summary-retry", ButtonVariant::Primary, &colors)
                            .label(retry.text)
                            .a11y_language(retry.locale)
                            .child(icon(
                                "editor/RefreshIcon.svg",
                                16.,
                                colors.primary_foreground,
                            ))
                            .flex_row_reverse()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.is_writers_paused_or_closing()
                                    || SummaryJobs::global(cx).read(cx).is_paused()
                                {
                                    return;
                                }
                                let Some(session) = this
                                    .current
                                    .as_ref()
                                    .map(|session| session.summary.id.clone())
                                else {
                                    return;
                                };
                                let (target, trigger) = SummaryJobs::global(cx)
                                    .update(cx, |jobs, cx| jobs.take_error_target(&session, cx))
                                    .unwrap_or((None, SummaryTrigger::Manual));
                                this.generate_summary_with_trigger(
                                    session, target, None, trigger, cx,
                                );
                            })),
                    ),
            )
            .into_any_element()
    }

    fn progress(&self, status: &str, detail: Option<&str>, colors: Theme) -> AnyElement {
        let status = SharedString::from(status.to_owned());
        let frame = div()
            .id("summary-progress")
            .debug_selector(|| "summary-progress".into())
            .a11y_status(status.clone(), false)
            .when_some(detail, |frame, detail| {
                frame.aria_description(detail.to_owned())
            })
            .px_3()
            .pt_2()
            .pb_2()
            .flex()
            .flex_col()
            .gap(px(2.))
            .text_sm()
            .text_color(colors.muted_foreground)
            .child(pulse(
                div().line_height(px(20.)).child(status),
                "summary-status",
            ))
            .when_some(detail, |frame, detail| {
                frame.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.))
                        .pl_4()
                        .text_xs()
                        .line_height(px(20.))
                        .child(
                            div()
                                .mt(px(5.))
                                .size_2()
                                .flex_shrink_0()
                                .border_b_1()
                                .border_l_1()
                                .border_color(colors.muted_foreground.opacity(0.6)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(wrapped_text(detail.to_owned())),
                        ),
                )
            });
        note_width(frame, self.full_width)
    }

    fn streaming(&self, job: &ActiveSummaryJob, colors: Theme, cx: &gpui::App) -> AnyElement {
        let local = self.model.is_some_and(|model| model.local);
        if job.text.trim().is_empty() {
            let (status, tip) = if job.reasoning {
                (
                    crate::i18n::t("Model is thinking...", cx),
                    crate::i18n::t(
                        "Reasoning models think through the transcript before writing.",
                        cx,
                    ),
                )
            } else if local {
                (
                    crate::i18n::t("Analyzing structure...", cx),
                    crate::i18n::t(
                        "On-device models can take a few minutes to warm up before text appears.",
                        cx,
                    ),
                )
            } else {
                (
                    crate::i18n::t("Analyzing structure...", cx),
                    crate::i18n::t("Tip: The Anarlog team loves our users!", cx),
                )
            };
            return self.progress(status, Some(tip), colors);
        }
        let body = div()
            .px_3()
            .pt_2()
            .pb(px(96.))
            .debug_selector(|| "summary-streaming".into())
            .children(
                markdown_blocks(&job.text)
                    .into_iter()
                    .map(|(level, depth, text)| {
                        let (size, line, weight) = match level {
                            1 => (20., 28., FontWeight::BOLD),
                            2 => (18., 26., FontWeight::SEMIBOLD),
                            3 => (16., 24., FontWeight::SEMIBOLD),
                            _ => (16., 24., FontWeight::NORMAL),
                        };
                        div()
                            .relative()
                            .py(px(size * 0.125))
                            .pl(px(depth as f32 * 24.))
                            .text_size(px(size))
                            .line_height(px(line))
                            .font_weight(weight)
                            .text_color(colors.foreground)
                            .when(depth > 0, |view| {
                                view.child(
                                    div()
                                        .absolute()
                                        .left(px(depth as f32 * 24. - 16.))
                                        .top(px(size * 0.125 + 10.))
                                        .size(px(6.))
                                        .rounded(radius::FULL)
                                        .bg(colors.foreground.opacity(0.65)),
                                )
                            })
                            .child(inline_bold(&text))
                    }),
            );
        div()
            .id("summary-streaming")
            .size_full()
            .overflow_y_scroll()
            .child(note_width(body, self.full_width))
            .into_any_element()
    }

    pub(super) fn template_picker(
        &self,
        used: Option<Arc<str>>,
        generating: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let picker = self.picker.as_ref()?;
        let query = picker.search.read(cx).buffer.text.clone();
        let items =
            picker_items_for_locale(&self.templates, &query, crate::i18n::current_locale(cx));
        let searching = !query.trim().is_empty();
        let (auto, templates) = items.split_at(1);
        let regenerate = crate::i18n::t_resolved("Regenerate", cx);
        let row = |item: &PickerItem, index: usize, cx: &mut Context<Self>| {
            let id = item.id.clone();
            let is_used = item.id == used;
            div()
                .id(("summary-template", index))
                .debug_selector(move || format!("summary-template-{index}"))
                .a11y_menu_check(item.title.to_string(), is_used)
                .h_8()
                .flex_shrink_0()
                .w_full()
                .px_3()
                .rounded(floating::inner_radius(inset::MENU))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent))
                .on_click(cx.listener(move |this, _, _, cx| this.choose_template(id.clone(), cx)))
                .child(item.glyph.render(16.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(SharedString::from(item.title.to_string())),
                )
                .when(item.favorite, |row| {
                    row.child(icon("editor/HeartIcon.svg", 14., rgb(0xf43f5e).into()))
                })
                .child(div().flex_1())
                .when(is_used, |row| {
                    row.child(crate::i18n::locale_scope(
                        "summary-regenerate-locale",
                        regenerate.locale,
                        div()
                            .id("summary-regenerate")
                            .a11y_button(regenerate.text)
                            .a11y_disabled(generating)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py(px(2.))
                            .rounded(radius::FULL)
                            .text_size(px(11.))
                            .line_height(px(16.5))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.muted_foreground)
                            .when_else(
                                generating,
                                |button| button.opacity(0.7).cursor_not_allowed(),
                                |button| {
                                    button
                                        .cursor_pointer()
                                        .hover(move |style| style.text_color(colors.foreground))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.picker.is_some() && this.can_apply_template(cx)
                                            {
                                                this.regenerate(cx)
                                            }
                                        }))
                                },
                            )
                            .child(icon(
                                "editor/RotateClockwiseIcon.svg",
                                12.,
                                colors.muted_foreground,
                            ))
                            .child(regenerate.text),
                    ))
                })
                .into_any_element()
        };
        let shown = self.shown_summary();
        let can_generate = !self.has_several_summaries() || self.can_apply_template(cx);
        let choices = self.summary_choices(&query, cx);
        let summary_rows = choices.iter().enumerate().map(|(index, (id, title))| {
            let selected = shown.as_ref() == Some(id);
            let template_id = self.details.summary_meta.get(id).map(|(_, id)| id.clone());
            let template = template_id.and_then(|id| self.summary_template(&id));
            let detail = self.summary_detail(id, cx);
            let id = id.clone();
            div()
                .id(SharedString::from(format!("saved-summary-{id}")))
                .debug_selector(move || format!("saved-summary-{index}"))
                .a11y_menu_radio(title.clone(), selected)
                .aria_description(detail.clone())
                .h_8()
                .flex_shrink_0()
                .w_full()
                .px_3()
                .rounded(floating::inner_radius(inset::MENU))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent))
                .child(self.summary_glyph(
                    template,
                    self.summary_progress(&id, cx).0,
                    colors.muted_foreground,
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(160.))
                        .truncate()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(title.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(detail),
                )
                .when(selected, |row| {
                    row.child(icon("editor/CheckIcon.svg", 14., colors.foreground))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.choose_summary(id.clone(), cx)))
                .into_any_element()
        });
        let mono = crate::ui::theme::monospace_font(cx);
        let section_header = |label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .child(icon("editor/PlusIcon.svg", 14., rgb(0x3b82f6).into()))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .line_height(px(16.5))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.muted_foreground)
                        .child(label),
                )
        };
        let templates_label = crate::i18n::t_resolved("Templates", cx);
        let mut saved: Vec<AnyElement> = summary_rows.collect();
        if can_generate && !saved.is_empty() {
            saved.push(
                div()
                    .mt_1()
                    .pt_2()
                    .pb_1()
                    .px_3()
                    .border_t_1()
                    .border_color(colors.border)
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(templates_label.text)
                    .into_any_element(),
            );
        }
        let mut rows: Vec<AnyElement> = vec![row(&auto[0], 0, cx)];
        if searching {
            rows.push(section_header("Create new template").into_any_element());
            let title: SharedString = query.trim().to_owned().into();
            rows.push(
                div()
                    .id("summary-template-create")
                    .a11y_menu_item(format!("Create new template {title}"))
                    .h_8()
                    .flex_shrink_0()
                    .w_full()
                    .px_3()
                    .rounded(floating::inner_radius(inset::MENU))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker = None;
                        cx.emit(NoteEvent::OpenTemplates);
                    }))
                    .child(Glyph::template_default().render(16.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(title),
                    )
                    .into_any_element(),
            );
        }
        if templates.is_empty() && !searching {
            let no_templates = crate::i18n::t_resolved("No templates yet", cx);
            rows.push(
                div()
                    .id("summary-no-templates")
                    .a11y_text(no_templates.text)
                    .a11y_language(no_templates.locale)
                    .px_2()
                    .py_3()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(no_templates.text)
                    .into_any_element(),
            );
        }
        for (index, item) in templates.iter().enumerate() {
            rows.push(row(item, index + 1, cx));
        }
        let has_search = !query.is_empty();
        let clear_search = crate::i18n::t_resolved("Clear search", cx);
        let see_all = crate::i18n::t_resolved("See all templates", cx);
        Some(
            floating::ring(colors)
                .id("summary-template-picker")
                .a11y_group(gpui::Role::Menu, templates_label.text)
                .a11y_language(templates_label.locale)
                .w(px(320.))
                .occlude()
                .pb_0()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.picker = None;
                    cx.notify();
                }))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.picker = None;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .child(
                    floating::panel(colors)
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div().border_b_1().border_color(colors.border).py_1().child(
                                div()
                                    .h_8()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px(px(10.))
                                    .child(icon(
                                        "editor/Search01Icon.svg",
                                        16.,
                                        colors.muted_foreground,
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .child(picker.search.clone()),
                                    )
                                    .when(has_search, |view| {
                                        view.child(
                                            div()
                                                .id("summary-template-clear")
                                                .a11y_button(clear_search.text)
                                                .a11y_language(clear_search.locale)
                                                .p(px(2.))
                                                .rounded(radius::FULL)
                                                .cursor_pointer()
                                                .hover(move |style| style.bg(colors.accent))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(picker) = &this.picker {
                                                        picker.search.update(cx, |search, cx| {
                                                            search.set_text(String::new(), cx)
                                                        });
                                                    }
                                                }))
                                                .child(icon(
                                                    "editor/XIcon.svg",
                                                    12.,
                                                    colors.muted_foreground,
                                                )),
                                        )
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .id("summary-template-results")
                                .max_h(px(320.))
                                .overflow_y_scroll()
                                .p(inset::MENU)
                                .flex()
                                .flex_col()
                                .children(saved)
                                .when(can_generate, |view| view.children(rows)),
                        ),
                )
                .child(
                    div()
                        .id("summary-see-all")
                        .a11y_button(see_all.text)
                        .a11y_language(see_all.locale)
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .px_3()
                        .py(px(6.))
                        .rounded_b(floating::panel_radius())
                        .text_xs()
                        .line_height(px(16.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.muted_foreground)
                        .cursor_pointer()
                        .hover(move |style| style.bg(colors.accent).text_color(colors.foreground))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.picker = None;
                            cx.emit(NoteEvent::OpenTemplates);
                        }))
                        .child(see_all.text)
                        .child(icon(
                            "editor/ArrowRight01Icon.svg",
                            14.,
                            colors.muted_foreground,
                        )),
                )
                .into_any_element(),
        )
    }

    pub(super) fn summary_glyph(
        &self,
        template: Option<&Template>,
        generating: bool,
        color: Hsla,
    ) -> AnyElement {
        if generating {
            spinner("summary-tab-generating", 16., color).into_any_element()
        } else if let Some(template) = template {
            template.icon.render(16.)
        } else {
            icon("editor/SparklesIcon.svg", 16., color).into_any_element()
        }
    }

    pub(super) fn error_color(&self, colors: Theme) -> Hsla {
        neutral(colors, 0xdc2626, 0xf87171)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SummaryStage {
    Transcript,
    AudioOnly(crate::meeting::config::Setup),
    Summary,
}

struct NoteTabTarget(Option<DocumentId>);

fn centered() -> gpui::Div {
    div().size_full().pt_2().pb(px(96.))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn template(id: &str, title: &str, pinned: bool, pin_order: Option<i64>) -> Template {
        Template {
            id: id.into(),
            title: title.into(),
            description: "".into(),
            pinned,
            pin_order,
            category: "".into(),
            icon: Glyph::template_default(),
            sections: Vec::new(),
            targets: vec!["Sales".into()],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn picker_lists_auto_then_favorites_then_templates_by_title() {
        let library = Library {
            templates: vec![
                template("b", "beta", false, None),
                template("f2", "Zed", true, Some(2)),
                template("a", "Alpha", false, None),
                template("f1", "Yak", true, Some(1)),
            ],
            ..Library::default()
        };
        let ids: Vec<Option<String>> = picker_items(&library, "")
            .into_iter()
            .map(|item| item.id.map(|id| id.to_string()))
            .collect();
        let expected = [None, Some("f1"), Some("f2"), Some("a"), Some("b")];
        assert_eq!(ids, expected.map(|id| id.map(str::to_owned)));
        assert_eq!(picker_items(&library, "sales").len(), 5, "tags match too");
        assert_eq!(picker_items(&library, "alp").len(), 2);
    }

    #[test]
    fn summary_tab_titles_hide_generated_names() {
        assert_eq!(tab_title("Summary", None, "").as_ref(), "Summary");
        assert_eq!(tab_title("", None, "").as_ref(), "Summary");
        assert_eq!(tab_title("t-1", None, "t-1").as_ref(), "Summary");
        assert_eq!(tab_title("Board recap", None, "").as_ref(), "Board recap");
        let sync = template("t-1", "Weekly team sync", true, Some(1));
        assert_eq!(
            tab_title("Summary", Some(&sync), "t-1").as_ref(),
            "Weekly team sync"
        );
    }

    #[test]
    fn summaries_need_shipping_minimum_transcript() {
        assert!(eligible(0, 0).is_err());
        assert!(eligible(4, 400).is_err());
        assert!(eligible(40, 159).is_err());
        assert!(eligible(40, 160).is_ok());
    }

    #[tokio::test]
    async fn transcripts_from_files_summarize_like_shipping_enhancer() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        let words = |text: &str| {
            json!(
                text.split(' ')
                    .map(|word| json!({"text": word}))
                    .collect::<Vec<_>>()
            )
            .to_string()
        };
        sql(
            "INSERT INTO sessions(id,title) VALUES ('s','Sync'),('short','Short'),('blank','Blank')",
            vec![],
        )
        .await;
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES ('b','blank','[{\"text\":\" \"}]')",
            vec![],
        )
        .await;
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES ('t','s',?),('u','short',?)",
            vec![
                json!(words(
                    &"We agreed to ship the pricing page next week after legal review. ".repeat(4)
                )),
                json!(words("Hello there everyone")),
            ],
        )
        .await;
        let session = SessionId("s".into());
        let decide =
            |session: SessionId, if_empty: bool| auto_summary(&runtime, session, if_empty, false);
        assert_eq!(
            decide(session.clone(), true).await.unwrap(),
            AutoSummary::Skip
        );
        sql("INSERT INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')", vec![]).await;
        assert_eq!(
            decide(session.clone(), true).await.unwrap(),
            AutoSummary::Generate
        );
        assert_eq!(
            decide(SessionId("short".into()), true).await.unwrap(),
            AutoSummary::TooShort(Shortfall::Words(3))
        );
        assert_eq!(
            Shortfall::Words(3).description("en"),
            "Not enough words recorded (3/5 minimum)"
        );
        assert_eq!(
            Shortfall::Words(3).description("ko"),
            "녹음된 단어가 부족해요 (현재 3개, 최소 5개)"
        );
        assert_eq!(
            Shortfall::Characters(40).description("ko"),
            "요약하기에는 전사 내용이 너무 짧아요 (현재 40자, 최소 160자)"
        );
        for locale in [
            "ko", "ja", "es", "fr", "de", "zh", "pt", "it", "ru", "ar", "nl", "pl", "tr", "vi",
            "sv", "uk", "id", "th", "hi",
        ] {
            let title = crate::i18n::t_resolved_for(locale, "Summary wasn't generated");
            assert_eq!(title.locale, locale);
            for (description, numbers) in [
                (Shortfall::Words(3).description(locale), ["3", "5"]),
                (Shortfall::Characters(40).description(locale), ["40", "160"]),
            ] {
                assert!(
                    !description.contains('{')
                        && numbers.iter().all(|number| description.contains(number))
                        && !description.starts_with("Not enough")
                        && !description.starts_with("Transcript too"),
                    "{locale}: {description}"
                );
            }
        }
        assert_eq!(
            decide(SessionId("blank".into()), true).await.unwrap(),
            AutoSummary::Skip
        );
        sql("INSERT INTO session_documents(id,session_id,kind,body) VALUES ('d','s','summary','Shipped')", vec![]).await;
        assert_eq!(
            decide(session.clone(), true).await.unwrap(),
            AutoSummary::Skip
        );
        let attachment_only = json!({
            "type": "doc",
            "content": [
                {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "Sync"}]},
                {"type": "fileAttachment", "attrs": {"id": "att-1", "name": "slides.pdf"}}
            ]
        })
        .to_string();
        sql(
            "UPDATE session_documents SET body = ? WHERE id = 'd'",
            vec![json!(attachment_only)],
        )
        .await;
        assert_eq!(
            decide(session.clone(), true).await.unwrap(),
            AutoSummary::Skip
        );
        assert_eq!(decide(session, false).await.unwrap(), AutoSummary::Generate);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn streamed_markdown_reads_as_headings_bullets_and_paragraphs() {
        assert_eq!(
            markdown_blocks(
                "# Decisions\n## Pricing\n- Ship it\n  - Soon\n\nDone.\n## Next steps\n- Call legal"
            ),
            [
                (1, 0, "Decisions".into()),
                (2, 0, "Pricing".into()),
                (0, 1, "Ship it".into()),
                (0, 2, "Soon".into()),
                (0, 0, "Done.".into()),
                (0, 0, String::new()),
                (2, 0, "Next steps".into()),
                (0, 1, "Call legal".into())
            ]
        );
    }

    #[gpui::test]
    fn auto_summary_skips_when_user_saves_content_before_job_loads_base(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use desktop_runtime::{DocumentSnapshot, SaveDocument};
        use futures::StreamExt;
        use tokio::sync::oneshot;

        cx.executor().allow_parking();

        struct CountingProvider {
            calls: Arc<AtomicUsize>,
        }

        impl crate::meeting::ai::ProviderAdapter for CountingProvider {
            fn stream(
                &self,
                _request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<
                    futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>,
                >,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    Ok(futures::stream::once(async {
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "# Regenerated\n\n- Replacement summary".into(),
                        ))
                    })
                    .boxed())
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    let start_ms = index as i64 * 100;
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": start_ms,
                        "end_ms": start_ms + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        sql("INSERT INTO sessions(id,title) VALUES ('s','Sync')", vec![]);
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES ('t','s',?)",
            vec![json!(transcript)],
        );
        sql(
            "INSERT INTO templates(id,title,description,sections_json) VALUES ('tpl-1','Standup','Daily sync','[{\"title\":\"Notes\"}]')",
            vec![],
        );
        sql(
            "INSERT INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"'),('selected_template_id','\"tpl-1\"')",
            vec![],
        );
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        sql(
            "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES ('d','s','summary','','Summary','prosemirror_json',?)",
            vec![json!(empty_body)],
        );

        let initial_row = sql(
            "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE id = 'd'",
            vec![],
        )
        .into_iter()
        .next()
        .unwrap();
        let initial_base = DocumentSnapshot {
            id: DocumentId(initial_row["id"].as_str().unwrap().into()),
            session_id: SessionId(initial_row["session_id"].as_str().unwrap().into()),
            body_format: initial_row["body_format"].as_str().unwrap().into(),
            body: initial_row["body"].as_str().unwrap().into(),
            updated_at: initial_row["updated_at"].as_str().unwrap().into(),
            observed_seq: None,
        };

        let provider_calls = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(CountingProvider {
            calls: provider_calls.clone(),
        });
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        let gate_done = ai
            .enqueue(Box::pin(async move {
                let _ = gate_rx.await;
                Ok(())
            }))
            .unwrap();

        let events = Arc::new(Mutex::new(Vec::<SummaryEvent>::new()));
        let events_sub = events.clone();
        let toast_updates = Arc::new(AtomicUsize::new(0));
        let toast_updates_sub = toast_updates.clone();
        let (jobs, _subs) = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            let toasts = crate::application::toasts::install(cx);
            let toast_sub = cx.observe(&toasts, move |_, _| {
                toast_updates_sub.fetch_add(1, Ordering::SeqCst);
            });
            let jobs = SummaryJobs::global(cx);
            let event_sub = cx.subscribe(&jobs, move |_, event, _| {
                events_sub.lock().unwrap().push(event.clone());
            });
            (jobs, (toast_sub, event_sub))
        });

        let session = SessionId("s".into());
        cx.update(|cx| {
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(session.clone(), cx);
            });
            jobs.update(cx, |jobs, cx| {
                jobs.claim_auto_summary(runtime.clone(), session.clone(), cx);
            });
        });

        fn wait_until(
            cx: &mut gpui::TestAppContext,
            mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            for _ in 0..1000 {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                if ready(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("condition did not become true before timeout");
        }

        wait_until(cx, |cx| {
            cx.read(|cx| {
                jobs.read(cx)
                    .job(&session)
                    .is_some_and(|state| state.running())
            })
        });

        let user_body = json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": "User handwritten summary"}]
            }]
        })
        .to_string();
        let user_saved = futures::executor::block_on(
            runtime
                .save_document(SaveDocument {
                    base: initial_base,
                    body: user_body.into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let _ = gate_tx.send(());
        let _ = futures::executor::block_on(gate_done);

        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!("auto-summary skip failed unexpectedly: {}", failed.error);
                }
                !jobs.read(cx).has_job(&session)
            })
        });

        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        assert_eq!(toast_updates.load(Ordering::SeqCst), 0);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [SummaryEvent::AutoStarted(session.clone())]
        );
        let after_skip = sql(
            "SELECT kind, template_id, title, body, updated_at FROM session_documents WHERE id = 'd'",
            vec![],
        )
        .into_iter()
        .next()
        .unwrap();
        assert_eq!(after_skip["body"].as_str(), Some(user_saved.body.as_ref()));
        assert_eq!(after_skip["kind"].as_str(), Some("summary"));
        assert_eq!(after_skip["template_id"].as_str(), Some(""));
        assert_eq!(after_skip["title"].as_str(), Some("Summary"));
        assert_eq!(
            after_skip["updated_at"].as_str(),
            Some(user_saved.updated_at.as_ref())
        );

        let saved_services = cx.update(|cx| cx.remove_global::<AiViewServices>());
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert_eq!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        Some(DocumentId("d".into())),
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    ),
                    GenerateOutcome::Unavailable
                );
            });
        });
        assert!(cx.read(|cx| {
            !jobs.read(cx).has_job(&session) && jobs.read(cx).failed(&session).is_some()
        }));
        cx.update(|cx| {
            cx.set_global(saved_services);
            let (retry_target, retry_trigger) = jobs
                .update(cx, |jobs, cx| jobs.take_error_target(&session, cx))
                .expect("failed job should yield retry target and trigger");
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        retry_target,
                        None,
                        retry_trigger,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!(
                        "auto-summary retry skip failed unexpectedly: {}",
                        failed.error
                    );
                }
                !jobs.read(cx).has_job(&session)
            })
        });
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        let after_retry = sql("SELECT body FROM session_documents WHERE id = 'd'", vec![])
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(after_retry["body"].as_str(), Some(user_saved.body.as_ref()));

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        Some(DocumentId("d".into())),
                        None,
                        SummaryTrigger::ManualIfUnwritten,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!("generate skip failed unexpectedly: {}", failed.error);
                }
                !jobs.read(cx).has_job(&session)
            })
        });
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        let after_generate = sql("SELECT body FROM session_documents WHERE id = 'd'", vec![])
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            after_generate["body"].as_str(),
            Some(user_saved.body.as_ref())
        );
        let cleared = json!({"type": "doc", "content": [{"type": "paragraph"}]}).to_string();
        sql(
            "UPDATE session_documents SET body = ? WHERE id = 'd'",
            vec![json!(cleared)],
        );
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        Some(DocumentId("d".into())),
                        None,
                        SummaryTrigger::ManualIfUnwritten,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!("generate skip failed unexpectedly: {}", failed.error);
                }
                !jobs.read(cx).has_job(&session)
            })
        });
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        let after_cleared = sql(
            "SELECT kind, template_id, body FROM session_documents WHERE id = 'd'",
            vec![],
        )
        .into_iter()
        .next()
        .unwrap();
        assert_eq!(after_cleared["body"].as_str(), Some(cleared.as_str()));
        assert_eq!(after_cleared["kind"].as_str(), Some("summary"));
        assert_eq!(after_cleared["template_id"].as_str(), Some(""));

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        Some(DocumentId("d".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!(
                        "explicit regeneration failed unexpectedly: {}",
                        failed.error
                    );
                }
                !jobs.read(cx).has_job(&session)
            })
        });

        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(toast_updates.load(Ordering::SeqCst), 0);
        assert!(events.lock().unwrap().iter().any(|event| matches!(
            event,
            SummaryEvent::Completed {
                session: completed_session,
                document,
                ..
            } if completed_session == &session && document.0.as_ref() == "d"
        )));
        let after_regen = sql(
            "SELECT kind, template_id, body FROM session_documents WHERE id = 'd'",
            vec![],
        )
        .into_iter()
        .next()
        .unwrap();
        assert_eq!(after_regen["kind"].as_str(), Some("template_output"));
        assert_eq!(after_regen["template_id"].as_str(), Some("tpl-1"));
        assert!(
            after_regen["body"]
                .as_str()
                .is_some_and(|body| body.contains("Replacement summary"))
        );

        sql(
            "UPDATE session_documents SET kind = 'summary', template_id = '', title = 'Summary', body = ? WHERE id = 'd'",
            vec![json!(empty_body)],
        );
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        Some(DocumentId("d".into())),
                        None,
                        SummaryTrigger::ManualIfUnwritten,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(failed) = jobs.read(cx).failed(&session) {
                    panic!(
                        "generate into unwritten failed unexpectedly: {}",
                        failed.error
                    );
                }
                !jobs.read(cx).has_job(&session)
            })
        });
        assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
        let after_unwritten = sql(
            "SELECT kind, template_id, body FROM session_documents WHERE id = 'd'",
            vec![],
        )
        .into_iter()
        .next()
        .unwrap();
        assert_eq!(after_unwritten["kind"].as_str(), Some("summary"));
        assert_eq!(after_unwritten["template_id"].as_str(), Some(""));
        assert!(
            after_unwritten["body"]
                .as_str()
                .is_some_and(|body| body.contains("Replacement summary"))
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn summary_jobs_clean_up_failures_guard_auto_started_and_cancel_cleanly(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        use futures::StreamExt;

        cx.executor().allow_parking();

        struct ControlledProvider {
            fail_next: Arc<AtomicBool>,
            tokens: Arc<Mutex<HashMap<SessionId, CancellationToken>>>,
        }

        impl crate::meeting::ai::ProviderAdapter for ControlledProvider {
            fn stream(
                &self,
                request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<
                    futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>,
                >,
            > {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Box::pin(async { Err(failure("provider failed")) });
                }
                let cancel = request.cancellation.clone();
                self.tokens
                    .lock()
                    .unwrap()
                    .insert(request.session.clone().unwrap(), cancel.clone());
                Box::pin(async move {
                    let stream = futures::stream::once(async move {
                        cancel.cancelled().await;
                        Err(desktop_runtime::ServiceError::Cancelled)
                    })
                    .boxed();
                    Ok(stream)
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("summary-jobs.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        sql(
            "INSERT INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
            vec![],
        );
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        for (sid, tid, did) in [("s1", "t1", "d1"), ("s2", "t2", "d2"), ("s3", "t3", "d3")] {
            sql(
                "INSERT INTO sessions(id,title) VALUES (?, 'Sync')",
                vec![json!(sid)],
            );
            sql(
                "INSERT INTO transcripts(id,session_id,words_json) VALUES (?, ?, ?)",
                vec![json!(tid), json!(sid), json!(transcript)],
            );
            sql(
                "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES (?, ?, 'summary', '', 'Summary', 'prosemirror_json', ?)",
                vec![json!(did), json!(sid), json!(empty_body)],
            );
        }

        let fail_next = Arc::new(AtomicBool::new(true));
        let tokens = Arc::new(Mutex::new(HashMap::<SessionId, CancellationToken>::new()));
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(ControlledProvider {
            fail_next: fail_next.clone(),
            tokens: tokens.clone(),
        });
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        let events = Arc::new(Mutex::new(Vec::<SummaryEvent>::new()));
        let events_sub = events.clone();
        let (jobs, _sub) = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            let jobs = SummaryJobs::global(cx);
            let sub = cx.subscribe(&jobs, move |_, event, _| {
                events_sub.lock().unwrap().push(event.clone());
            });
            (jobs, sub)
        });

        let wait_until =
            |cx: &mut gpui::TestAppContext,
             mut ready: Box<dyn FnMut(&mut gpui::TestAppContext) -> bool>| {
                for _ in 0..1000 {
                    cx.executor().advance_clock(Duration::from_millis(5));
                    cx.run_until_parked();
                    if ready(cx) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("summary jobs condition did not settle");
            };

        let s1 = SessionId("s1".into());
        let s2 = SessionId("s2".into());
        let s3 = SessionId("s3".into());

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        s1.clone(),
                        Some(DocumentId("d1".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(
            cx,
            Box::new({
                let jobs = jobs.clone();
                let s1 = s1.clone();
                move |cx| cx.read(|cx| jobs.read(cx).failed(&s1).is_some())
            }),
        );
        cx.read(|cx| {
            assert!(
                !jobs.read(cx).has_job(&s1),
                "failed job must be removed from active jobs map"
            );
            assert!(jobs.read(cx).failed(&s1).is_some());
        });

        let saved_services = cx.update(|cx| cx.remove_global::<AiViewServices>());
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                for index in 0..(MAX_FAILED_SUMMARIES + 8) {
                    let id = SessionId(format!("fail-{index}").into());
                    assert_eq!(
                        jobs.generate(runtime.clone(), id, None, None, SummaryTrigger::Manual, cx,),
                        GenerateOutcome::Unavailable
                    );
                }
                assert!(!jobs.slots.values().any(Slot::running));
                let failed = jobs
                    .slots
                    .values()
                    .filter(|slot| matches!(slot, Slot::Failed(_)));
                assert_eq!(failed.count(), MAX_FAILED_SUMMARIES);
            });
        });

        cx.update(|cx| {
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(s1.clone(), cx);
            });
            jobs.update(cx, |jobs, cx| {
                jobs.claim_auto_summary(runtime.clone(), s1.clone(), cx);
            });
        });
        wait_until(
            cx,
            Box::new({
                let jobs = jobs.clone();
                let s1 = s1.clone();
                move |cx| cx.read(|cx| jobs.read(cx).failed(&s1).is_some())
            }),
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "AutoStarted must not emit when AiViewServices is unavailable"
        );

        cx.update(|cx| {
            cx.set_global(saved_services);
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        s1.clone(),
                        Some(DocumentId("d1".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(
            cx,
            Box::new({
                let tokens = tokens.clone();
                let s1 = s1.clone();
                move |_| tokens.lock().unwrap().contains_key(&s1)
            }),
        );
        cx.update(|cx| {
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(s1.clone(), cx);
            });
            jobs.update(cx, |jobs, cx| {
                jobs.claim_auto_summary(runtime.clone(), s1.clone(), cx);
            });
        });
        for _ in 0..30 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            events.lock().unwrap().is_empty(),
            "AutoStarted must not emit when a summary job is already running"
        );

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        s2.clone(),
                        Some(DocumentId("d2".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        let s1_token = tokens.lock().unwrap().get(&s1).unwrap().clone();
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(jobs.cancel_session(&s1, cx));
                assert!(!jobs.has_job(&s1));
                assert!(jobs.has_job(&s2));
            });
        });
        assert!(s1_token.is_cancelled());

        wait_until(
            cx,
            Box::new({
                let tokens = tokens.clone();
                let s2 = s2.clone();
                move |_| tokens.lock().unwrap().contains_key(&s2)
            }),
        );
        let s2_token = tokens.lock().unwrap().get(&s2).unwrap().clone();
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                jobs.cancel_all(cx);
                assert!(!jobs.has_job(&s2));
            });
        });
        assert!(s2_token.is_cancelled());

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        s3.clone(),
                        Some(DocumentId("d3".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        wait_until(
            cx,
            Box::new({
                let tokens = tokens.clone();
                let s3 = s3.clone();
                move |_| tokens.lock().unwrap().contains_key(&s3)
            }),
        );
        let s3_token = tokens.lock().unwrap().get(&s3).unwrap().clone();
        let hold = cx.update(|cx| NoteHolds::hold(vec![s3.clone()], cx));
        cx.run_until_parked();
        assert!(s3_token.is_cancelled());
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(!jobs.has_job(&s3));
                assert_eq!(
                    jobs.generate(
                        runtime.clone(),
                        s3.clone(),
                        Some(DocumentId("d3".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    ),
                    GenerateOutcome::Held
                );
            });
            hold.release(cx);
            jobs.update(cx, |jobs, cx| {
                let drain = jobs.pause_all(cx);
                futures::executor::block_on(drain);
                assert!(jobs.is_paused());
                assert_eq!(
                    jobs.generate(
                        runtime.clone(),
                        s3.clone(),
                        Some(DocumentId("d3".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    ),
                    GenerateOutcome::Paused
                );
                jobs.resume_all(cx);
                assert!(!jobs.is_paused());
            });
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn pause_all_releases_queued_summaries_drains_accepted_saves_and_resumes_deferred_claims(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::mpsc;

        use futures::StreamExt;

        enum ProviderMode {
            AcceptedSave {
                runtime: RuntimeHandle,
                gate_entered: mpsc::Sender<()>,
                gate_release: futures::channel::oneshot::Receiver<()>,
                stream_done: mpsc::Sender<()>,
            },
            Immediate(String),
        }

        struct ScriptedProvider(Mutex<VecDeque<ProviderMode>>);

        impl crate::meeting::ai::ProviderAdapter for ScriptedProvider {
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
                let mode = self
                    .0
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted provider mode");
                match mode {
                    ProviderMode::AcceptedSave {
                        runtime,
                        gate_entered,
                        gate_release,
                        stream_done,
                    } => {
                        let _ = runtime.submit(move |_| async move {
                            let _ = gate_entered.send(());
                            let _ = gate_release.await;
                            Ok(())
                        });
                        Box::pin(async move {
                            let stream = futures::stream::once(async move {
                                let _ = stream_done.send(());
                                Ok(crate::meeting::ai::ProviderEvent::Text(
                                    "# Accepted summary".into(),
                                ))
                            })
                            .boxed();
                            Ok(stream)
                        })
                    }
                    ProviderMode::Immediate(text) => Box::pin(async move {
                        let stream = futures::stream::once(async move {
                            Ok(crate::meeting::ai::ProviderEvent::Text(text))
                        })
                        .boxed();
                        Ok(stream)
                    }),
                }
            }
        }

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("summary-pause-lifecycle.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        let handwritten_body = json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Handwritten summary"}]}]
        })
        .to_string();
        sql(
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
            vec![],
        );
        for (sid, did, body) in [
            ("s-queue", "d-queue", &empty_body),
            ("s-queued-auto", "d-queued-auto", &empty_body),
            (
                "s-queued-handwritten",
                "d-queued-handwritten",
                &handwritten_body,
            ),
            ("s-queued-cancel", "d-queued-cancel", &empty_body),
            ("s-save", "d-save", &empty_body),
            ("s-auto", "d-auto", &empty_body),
            ("s-handwritten", "d-handwritten", &handwritten_body),
            ("s-deleted", "d-deleted", &empty_body),
        ] {
            sql(
                "INSERT INTO sessions(id,title) VALUES (?, 'Sync')",
                vec![json!(sid)],
            );
            sql(
                "INSERT INTO transcripts(id,session_id,words_json) VALUES (?, ?, ?)",
                vec![json!(format!("t-{sid}")), json!(sid), json!(transcript)],
            );
            sql(
                "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES (?, ?, 'summary', '', 'Summary', 'prosemirror_json', ?)",
                vec![json!(did), json!(sid), json!(body)],
            );
        }

        let (save_gate_entered_tx, save_gate_entered_rx) = mpsc::channel::<()>();
        let (save_gate_release_tx, save_gate_release_rx) = futures::channel::oneshot::channel();
        let (save_stream_done_tx, save_stream_done_rx) = mpsc::channel::<()>();
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
            Arc::new(ScriptedProvider(Mutex::new(VecDeque::from([
                ProviderMode::Immediate("# Resumed queued auto summary".into()),
                ProviderMode::AcceptedSave {
                    runtime: runtime.clone(),
                    gate_entered: save_gate_entered_tx,
                    gate_release: save_gate_release_rx,
                    stream_done: save_stream_done_tx,
                },
                ProviderMode::Immediate("# Resumed auto summary".into()),
            ]))));
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let jobs = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            SummaryJobs::global(cx)
        });
        let completed = Arc::new(Mutex::new(Vec::<SessionId>::new()));
        cx.update(|cx| {
            let completed = completed.clone();
            cx.subscribe(&jobs, move |_, event, _| {
                if let SummaryEvent::Completed { session, .. } = event {
                    completed.lock().unwrap().push(session.clone());
                }
            })
            .detach();
        });

        let (chat_entered_tx, chat_entered_rx) = mpsc::channel::<()>();
        let (chat_release_tx, chat_release_rx) = futures::channel::oneshot::channel::<()>();
        let _chat_reply = ai
            .enqueue(Box::pin(async move {
                let _ = chat_entered_tx.send(());
                let _ = chat_release_rx.await;
                Ok(())
            }))
            .unwrap();
        chat_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chat blocker should occupy the serial AI worker");
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-queue".into()),
                        Some(DocumentId("d-queue".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-queued-auto".into()),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    )
                    .is_started()
                );
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-queued-handwritten".into()),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    )
                    .is_started()
                );
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-queued-cancel".into()),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    )
                    .is_started()
                );
            });
        });
        let drain_queued = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        let (q_tx, mut q_rx) = futures::channel::oneshot::channel();
        cx.spawn(async move |_| {
            drain_queued.await;
            let _ = q_tx.send(());
        })
        .detach();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            cx.run_until_parked();
            if q_rx.try_recv().unwrap().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pause_all must not wait for a cancelled summary stuck behind an active chat task"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(jobs.cancel_session(&SessionId("s-queued-cancel".into()), cx));
            });
        });
        let _ = chat_release_tx.send(());
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-queued-auto")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "queued automatic summary cancelled during pause should replay on resume_all"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-queued-auto'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Resumed queued auto summary")
        );
        assert!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-queued-handwritten'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Handwritten summary"),
            "replayed queued auto-summary must preserve if_empty"
        );
        assert_eq!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-queued-cancel'",
                vec![],
            )[0]["body"]
                .as_str(),
            Some(empty_body.as_str()),
            "session cancellation while paused must drop a retained queued auto-summary"
        );
        assert_eq!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-queue'",
                vec![],
            )[0]["body"]
                .as_str(),
            Some(empty_body.as_str()),
            "manual summary cancelled while queued must never replay on resume"
        );
        assert!(
            !completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-queue"),
            "job cancelled before saving must never emit Completed"
        );

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-save".into()),
                        Some(DocumentId("d-save".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        save_gate_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("accepted summary save gate should enter");
        save_stream_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("accepted summary stream should finish");
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        let drain_save = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        let (s_tx, mut s_rx) = futures::channel::oneshot::channel();
        cx.spawn(async move |_| {
            drain_save.await;
            let _ = s_tx.send(());
        })
        .detach();
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            s_rx.try_recv().unwrap().is_none(),
            "SummaryJobs::pause_all must stay pending while an accepted summary save is in flight"
        );
        let _ = save_gate_release_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if s_rx.try_recv().unwrap().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "SummaryJobs::pause_all should resolve once the accepted summary save completes"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let rows = sql(
            "SELECT body FROM session_documents WHERE id = 'd-save'",
            vec![],
        );
        assert!(
            rows[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Accepted summary")
        );
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-save"),
            "Completed event must not emit while writers remain paused"
        );
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-save")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "summary saved during a temporary pause must deliver Completed after resume_all"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            completed
                .lock()
                .unwrap()
                .iter()
                .filter(|id| id.0.as_ref() == "s-save")
                .count(),
            1
        );

        let (elig_entered_tx, elig_entered_rx) = mpsc::channel::<()>();
        let (elig_release_tx, elig_release_rx) = futures::channel::oneshot::channel::<()>();
        let _elig_gate = runtime
            .submit(move |_| async move {
                let _ = elig_entered_tx.send(());
                let _ = elig_release_rx.await;
                Ok(())
            })
            .unwrap();
        elig_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("eligibility read gate should enter");
        cx.update(|cx| {
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(SessionId("s-auto".into()), cx);
                uploads.capture_transcribed(SessionId("s-handwritten".into()), cx);
                uploads.capture_transcribed(SessionId("s-deleted".into()), cx);
            });
            jobs.update(cx, |jobs, cx| {
                jobs.claim_auto_summary(runtime.clone(), SessionId("s-auto".into()), cx);
                jobs.claim_auto_summary(runtime.clone(), SessionId("s-handwritten".into()), cx);
                jobs.claim_auto_summary(runtime.clone(), SessionId("s-deleted".into()), cx);
            });
        });
        let drain_claims = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        futures::executor::block_on(drain_claims);
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(jobs.cancel_session(&SessionId("s-deleted".into()), cx));
            });
        });
        let _ = elig_release_tx.send(());
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-auto")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "deferred auto-summary claim for s-auto should resume and complete after resume_all"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-auto'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Resumed auto summary")
        );
        assert!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-handwritten'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Handwritten summary"),
            "deferred auto-summary must preserve if_empty and keep handwritten summaries"
        );
        assert_eq!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-deleted'",
                vec![],
            )[0]["body"]
                .as_str(),
            Some(empty_body.as_str()),
            "cancelled/removed session must not replay its deferred auto-summary claim"
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn auto_summary_uses_recurring_series_default_template_and_falls_back_when_deleted(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::StreamExt;

        cx.executor().allow_parking();

        struct StubProvider;

        impl crate::meeting::ai::ProviderAdapter for StubProvider {
            fn stream(
                &self,
                _request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<
                    futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>,
                >,
            > {
                Box::pin(async move {
                    Ok(futures::stream::once(async {
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "# Decisions\n\n- Shipped".into(),
                        ))
                    })
                    .boxed())
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("auto_summary_series.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        let transcript = json!(
            "We agreed to ship the recurring template update after reviewing all details. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    let start_ms = index as i64 * 100;
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": start_ms,
                        "end_ms": start_ms + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();

        sql(
            "INSERT INTO templates(id,title,description,sections_json) VALUES
             ('tpl-global','Global','Default','[{\"title\":\"Global\"}]'),
             ('tpl-series','Weekly Standup','Series','[{\"title\":\"Updates\"}]')",
            vec![],
        );
        sql(
            "INSERT INTO app_settings(id,value_json) VALUES
             ('current_llm_provider','\"openai\"'),
             ('current_llm_model','\"gpt-5\"'),
             ('selected_template_id','\"tpl-global\"'),
             ('recurring_series_templates','[{\"series_id\":\"weekly-sync\",\"template_id\":\"tpl-series\"}]')",
            vec![],
        );
        sql(
            "INSERT INTO sessions(id,title,series_id,event_json) VALUES
             ('s-series','Weekly 1','weekly-sync','{\"recurrence_series_id\":\"weekly-sync\"}'),
             ('s-deleted-tpl','Weekly 2','weekly-sync','{\"recurrence_series_id\":\"weekly-sync\"}')",
            vec![],
        );
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES
             ('t-1','s-series',?),
             ('t-2','s-deleted-tpl',?)",
            vec![json!(transcript), json!(transcript)],
        );

        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(StubProvider);
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        let jobs = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            crate::application::toasts::install(cx);
            SummaryJobs::global(cx)
        });

        let run_auto = |cx: &mut gpui::TestAppContext, session: &SessionId| {
            cx.update(|cx| {
                let uploads = crate::meeting::upload::Uploads::global(cx);
                uploads.update(cx, |uploads, cx| {
                    uploads.capture_transcribed(session.clone(), cx);
                });
                jobs.update(cx, |jobs, cx| {
                    jobs.claim_auto_summary(runtime.clone(), session.clone(), cx);
                });
            });
            for _ in 0..1000 {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                let done = cx.read(|cx| {
                    if let Some(error) = jobs
                        .read(cx)
                        .failed(session)
                        .map(|failed| failed.error.as_str())
                    {
                        panic!("auto-summary failed unexpectedly: {error}");
                    }
                    !jobs.read(cx).has_job(session)
                });
                let has_doc = !sql(
                    "SELECT id FROM session_documents WHERE session_id = ? AND kind IN ('summary','template_output')",
                    vec![json!(session.0)],
                )
                .is_empty();
                if done && has_doc {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("auto-summary did not finish for {}", session.0);
        };

        let first = SessionId("s-series".into());
        run_auto(cx, &first);
        let first_doc = &sql(
            "SELECT kind, template_id, title FROM session_documents WHERE session_id = 's-series' AND kind IN ('summary','template_output')",
            vec![],
        )[0];
        assert_eq!(first_doc["kind"], "template_output");
        assert_eq!(first_doc["template_id"], "tpl-series");
        assert_eq!(first_doc["title"], "Weekly Standup");

        sql("DELETE FROM templates WHERE id = 'tpl-series'", vec![]);
        let second = SessionId("s-deleted-tpl".into());
        run_auto(cx, &second);
        let second_doc = &sql(
            "SELECT kind, template_id, title FROM session_documents WHERE session_id = 's-deleted-tpl' AND kind IN ('summary','template_output')",
            vec![],
        )[0];
        assert_eq!(second_doc["kind"], "template_output");
        assert_eq!(second_doc["template_id"], "tpl-global");
        assert_eq!(second_doc["title"], "Global");

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn pause_all_replays_mid_stream_cancelled_auto_summary_and_retries_busy_completion_validation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::VecDeque;
        use std::sync::mpsc;

        use futures::StreamExt;

        enum Mode {
            HangStream {
                entered: mpsc::Sender<()>,
            },
            Immediate(String),
            AcceptedSave {
                runtime: RuntimeHandle,
                gate_entered: mpsc::Sender<()>,
                gate_release: futures::channel::oneshot::Receiver<()>,
                stream_done: mpsc::Sender<()>,
            },
        }

        struct ScriptedProvider(Mutex<VecDeque<Mode>>);

        impl crate::meeting::ai::ProviderAdapter for ScriptedProvider {
            fn stream(
                &self,
                _request: crate::meeting::ai::Request,
            ) -> futures::future::BoxFuture<
                'static,
                Result<
                    futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>,
                >,
            > {
                let mode = self
                    .0
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted provider mode");
                Box::pin(async move {
                    match mode {
                        Mode::HangStream { entered } => {
                            let _ = entered.send(());
                            let stream = futures::stream::pending().boxed();
                            Ok(stream)
                        }
                        Mode::Immediate(text) => {
                            let stream = futures::stream::once(async move {
                                Ok(crate::meeting::ai::ProviderEvent::Text(text))
                            })
                            .boxed();
                            Ok(stream)
                        }
                        Mode::AcceptedSave {
                            runtime,
                            gate_entered,
                            gate_release,
                            stream_done,
                        } => {
                            let _gate = runtime
                                .submit(move |_| async move {
                                    let _ = gate_entered.send(());
                                    let _ = gate_release.await;
                                    Ok(())
                                })
                                .unwrap();
                            let stream = futures::stream::once(async move {
                                let _ = stream_done.send(());
                                Ok(crate::meeting::ai::ProviderEvent::Text(
                                    "# Saved before busy resume".into(),
                                ))
                            })
                            .boxed();
                            Ok(stream)
                        }
                    }
                })
            }
        }

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("summary-midstream-busy.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        sql(
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
            vec![],
        );
        for (sid, did) in [
            ("s-stream-auto", "d-stream-auto"),
            ("s-stream-deleted", "d-stream-deleted"),
            ("s-stream-manual", "d-stream-manual"),
            ("s-busy-save", "d-busy-save"),
        ] {
            sql(
                "INSERT INTO sessions(id,title) VALUES (?, 'Sync')",
                vec![json!(sid)],
            );
            sql(
                "INSERT INTO transcripts(id,session_id,words_json) VALUES (?, ?, ?)",
                vec![json!(format!("t-{sid}")), json!(sid), json!(transcript)],
            );
            sql(
                "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES (?, ?, 'summary', '', 'Summary', 'prosemirror_json', ?)",
                vec![json!(did), json!(sid), json!(empty_body)],
            );
        }

        let (auto_entered_tx, auto_entered_rx) = mpsc::channel::<()>();
        let (deleted_entered_tx, deleted_entered_rx) = mpsc::channel::<()>();
        let (manual_entered_tx, manual_entered_rx) = mpsc::channel::<()>();
        let (save_gate_entered_tx, save_gate_entered_rx) = mpsc::channel::<()>();
        let (save_gate_release_tx, save_gate_release_rx) = futures::channel::oneshot::channel();
        let (save_stream_done_tx, save_stream_done_rx) = mpsc::channel::<()>();

        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
            Arc::new(ScriptedProvider(Mutex::new(VecDeque::from([
                Mode::HangStream {
                    entered: auto_entered_tx,
                },
                Mode::Immediate("# Replayed mid-stream auto".into()),
                Mode::HangStream {
                    entered: deleted_entered_tx,
                },
                Mode::HangStream {
                    entered: manual_entered_tx,
                },
                Mode::AcceptedSave {
                    runtime: runtime.clone(),
                    gate_entered: save_gate_entered_tx,
                    gate_release: save_gate_release_rx,
                    stream_done: save_stream_done_tx,
                },
            ]))));
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let jobs = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            SummaryJobs::global(cx)
        });
        let completed = Arc::new(Mutex::new(Vec::<SessionId>::new()));
        cx.update(|cx| {
            let completed = completed.clone();
            cx.subscribe(&jobs, move |_, event, _| {
                if let SummaryEvent::Completed { session, .. } = event {
                    completed.lock().unwrap().push(session.clone());
                }
            })
            .detach();
        });

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-stream-auto".into()),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    )
                    .is_started()
                );
            });
        });
        auto_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("auto summary should begin streaming");
        let drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        futures::executor::block_on(drain);
        cx.run_until_parked();
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-stream-auto")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "mid-stream pause-cancelled automatic summary must replay and complete on resume_all"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-stream-auto'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("Replayed mid-stream auto")
        );

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-stream-deleted".into()),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty: true },
                        cx,
                    )
                    .is_started()
                );
            });
        });
        deleted_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("deleted-note auto summary should begin streaming");
        let drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        futures::executor::block_on(drain);
        cx.run_until_parked();
        sql(
            "UPDATE sessions SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = 's-stream-deleted'",
            vec![],
        );
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cx.read(|cx| {
            jobs.read(cx)
                .failed(&SessionId("s-stream-deleted".into()))
                .is_none()
        }));
        assert_eq!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-stream-deleted'",
                vec![],
            )[0]["body"]
                .as_str(),
            Some(empty_body.as_str()),
            "deleted session must not replay a pause-cancelled automatic summary"
        );

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-stream-manual".into()),
                        Some(DocumentId("d-stream-manual".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        manual_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("manual summary should begin streaming");
        let drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        futures::executor::block_on(drain);
        cx.run_until_parked();
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-stream-manual")
        );
        assert_eq!(
            sql(
                "SELECT body FROM session_documents WHERE id = 'd-stream-manual'",
                vec![],
            )[0]["body"]
                .as_str(),
            Some(empty_body.as_str()),
            "manual summary cancelled mid-stream must not replay on resume_all"
        );

        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                assert!(
                    jobs.generate(
                        runtime.clone(),
                        SessionId("s-busy-save".into()),
                        Some(DocumentId("d-busy-save".into())),
                        None,
                        SummaryTrigger::Manual,
                        cx,
                    )
                    .is_started()
                );
            });
        });
        save_gate_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("busy-save gate should enter");
        save_stream_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("busy-save stream should finish");
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        let drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        let _ = save_gate_release_tx.send(());
        futures::executor::block_on(drain);
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        let (busy_entered_tx, busy_entered_rx) = mpsc::channel::<()>();
        let (busy_release_tx, busy_release_rx) = futures::channel::oneshot::channel::<()>();
        let _busy_head = runtime
            .submit(move |_| async move {
                let _ = busy_entered_tx.send(());
                let _ = busy_release_rx.await;
                Ok(())
            })
            .unwrap();
        busy_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("busy head blocker should occupy DB worker");
        let mut queue_fillers = Vec::new();
        loop {
            match runtime.submit(|_| async { Ok(()) }) {
                Ok(reply) => queue_fillers.push(reply),
                Err(desktop_runtime::ServiceError::Busy) => break,
                Err(other) => panic!("unexpected error saturating runtime queue: {other:?}"),
            }
        }
        assert!(
            !queue_fillers.is_empty(),
            "queue should hold pending tasks before returning Busy"
        );

        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(60));
        }
        assert!(
            !completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-busy-save"),
            "completion validation cannot succeed while runtime queue is saturated with Busy"
        );

        let _ = busy_release_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.executor().advance_clock(Duration::from_millis(60));
            cx.run_until_parked();
            if completed
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.0.as_ref() == "s-busy-save")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "saved completion must still deliver after transient Busy resolves"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    enum Script {
        Fail,
        Text(&'static str),
        Record(Arc<Mutex<Vec<String>>>, &'static str),
        Hang(std::sync::mpsc::Sender<()>),
        Gated {
            runtime: RuntimeHandle,
            entered: std::sync::mpsc::Sender<()>,
            release: futures::channel::oneshot::Receiver<()>,
        },
    }

    struct Scripted(Mutex<VecDeque<Script>>);

    impl crate::meeting::ai::ProviderAdapter for Scripted {
        fn stream(
            &self,
            request: crate::meeting::ai::Request,
        ) -> futures::future::BoxFuture<
            'static,
            Result<futures::stream::BoxStream<'static, Result<crate::meeting::ai::ProviderEvent>>>,
        > {
            use futures::StreamExt;

            let prompt: String = request
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .filter_map(|part| match part {
                    crate::meeting::ai::Part::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let script = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted provider");
            Box::pin(async move {
                match script {
                    Script::Fail => Err(failure("provider failed")),
                    Script::Text(text) => Ok(futures::stream::once(async move {
                        Ok(crate::meeting::ai::ProviderEvent::Text(text.into()))
                    })
                    .boxed()),
                    Script::Record(prompts, text) => {
                        prompts.lock().unwrap().push(prompt);
                        Ok(futures::stream::once(async move {
                            Ok(crate::meeting::ai::ProviderEvent::Text(text.into()))
                        })
                        .boxed())
                    }
                    Script::Hang(entered) => {
                        let _ = entered.send(());
                        Ok(futures::stream::pending().boxed())
                    }
                    Script::Gated {
                        runtime,
                        entered,
                        release,
                    } => {
                        let _gate = runtime
                            .submit(move |_| async move {
                                let _ = entered.send(());
                                let _ = release.await;
                                Ok(())
                            })
                            .unwrap();
                        Ok(futures::stream::once(async move {
                            Ok(crate::meeting::ai::ProviderEvent::Text(
                                "# Saved during the pause".into(),
                            ))
                        })
                        .boxed())
                    }
                }
            })
        }
    }

    fn summary_fixture(
        cx: &mut gpui::TestAppContext,
        scripts: impl FnOnce(&RuntimeHandle) -> Vec<Script>,
    ) -> (
        tempfile::TempDir,
        RuntimeHandle,
        gpui::Entity<SummaryJobs>,
        Arc<Mutex<Vec<SummaryEvent>>>,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("summary.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let words: Vec<Value> = "We agreed to ship the pricing page next week after legal review. "
            .repeat(4)
            .split_whitespace()
            .enumerate()
            .map(|(index, word)| {
                json!({
                    "id": format!("w-{index}"),
                    "text": word,
                    "start_ms": index as i64 * 100,
                    "end_ms": index as i64 * 100 + 80,
                    "channel": 0,
                })
            })
            .collect();
        for (query, params) in [
            (
                "INSERT INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
                vec![],
            ),
            (
                "INSERT INTO sessions(id,title) VALUES ('s1', 'Sync')",
                vec![],
            ),
            (
                "INSERT INTO transcripts(id,session_id,words_json) VALUES ('t1', 's1', ?)",
                vec![json!(json!(words).to_string())],
            ),
            (
                "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES ('d1', 's1', 'summary', '', 'Summary', 'prosemirror_json', ?)",
                vec![json!(json!({"type": "doc", "content": []}).to_string())],
            ),
        ] {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
            Arc::new(Scripted(Mutex::new(scripts(&runtime).into())));
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let jobs = cx.update(|cx| {
            cx.set_global(AiViewServices {
                ai,
                context: context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            let jobs = SummaryJobs::global(cx);
            let events = events.clone();
            cx.subscribe(&jobs, move |_, event, _| {
                events.lock().unwrap().push(event.clone());
            })
            .detach();
            jobs
        });
        (dir, runtime, jobs, events)
    }

    fn settle(
        cx: &mut gpui::TestAppContext,
        mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
    ) {
        for _ in 0..1000 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("summary jobs did not settle");
    }

    #[gpui::test]
    fn automatic_summary_preference_gates_recordings_and_imports_but_not_manual_runs(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::product::settings;
        use futures::executor::block_on;

        for enabled in [true, false] {
            let (_dir, runtime, jobs, events) = summary_fixture(cx, |_| {
                vec![
                    Script::Text("# First summary"),
                    Script::Text("# Imported summary"),
                    Script::Text("# Manual summary"),
                ]
            });
            let session = SessionId("s1".into());
            let key = "auto_summarize_meetings";
            let rows = block_on(settings::read(&runtime).unwrap().receive()).unwrap();
            let base = settings::decode(&rows).unwrap().remove(key).unwrap();
            assert_eq!(base.value, json!(true));
            if !enabled {
                block_on(
                    settings::save(&runtime, key.into(), base, json!(false))
                        .unwrap()
                        .receive(),
                )
                .unwrap();
            }

            for if_empty in [true, false] {
                cx.update(|cx| {
                    if if_empty {
                        let uploads = crate::meeting::upload::Uploads::global(cx);
                        uploads.update(cx, |uploads, cx| {
                            uploads.capture_transcribed(session.clone(), cx)
                        });
                        jobs.update(cx, |jobs, cx| {
                            jobs.claim_auto_summary(runtime.clone(), session.clone(), cx)
                        });
                    } else {
                        jobs.update(cx, |jobs, cx| {
                            jobs.dispatch(
                                Event::Claim(session.clone(), runtime.clone(), false),
                                cx,
                            );
                        });
                    }
                });
                settle(cx, |cx| {
                    cx.read(|cx| !jobs.read(cx).slots.contains_key(&session))
                });
                let mut events = events.lock().unwrap();
                if enabled {
                    assert!(matches!(
                        events.as_slice(),
                        [SummaryEvent::AutoStarted(_), SummaryEvent::Completed { .. }]
                    ));
                } else {
                    assert!(events.is_empty());
                }
                events.clear();
            }

            cx.update(|cx| {
                jobs.update(cx, |jobs, cx| {
                    let target = Some(DocumentId("d1".into()));
                    assert!(jobs.start_manual_for_test(
                        runtime.clone(),
                        session.clone(),
                        target,
                        cx
                    ));
                })
            });
            settle(cx, |_| {
                matches!(
                    events.lock().unwrap().as_slice(),
                    [SummaryEvent::Completed { .. }]
                )
            });
            block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn retry_of_failed_auto_keeps_trigger(cx: &mut gpui::TestAppContext) {
        let (_dir, runtime, jobs, _events) = summary_fixture(cx, |_| vec![Script::Fail]);
        let session = SessionId("s1".into());
        let auto = SummaryTrigger::Auto { if_empty: true };
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                let outcome = jobs.generate(runtime.clone(), session.clone(), None, None, auto, cx);
                assert!(outcome.is_started());
            });
        });
        settle(cx, |cx| {
            cx.read(|cx| jobs.read(cx).failed(&session).is_some())
        });

        let retry =
            cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.take_error_target(&session, cx)));
        assert_eq!(retry, Some((None, auto)));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn summarizing_a_short_transcript_anyway_asks_for_a_brief_grounded_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let (_dir, runtime, jobs, events) = summary_fixture(cx, |_| {
            vec![Script::Record(
                prompts.clone(),
                "- Ship the pricing page Friday.",
            )]
        });
        let session = SessionId("s1".into());
        let set_words = |words: &'static str| {
            let words: Vec<Value> = words
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "UPDATE transcripts SET words_json = ? WHERE id = 't1'".into(),
                                vec![json!(json!(words).to_string())],
                            )
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };
        let generate = |trigger, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                jobs.update(cx, |jobs, cx| {
                    jobs.generate(runtime.clone(), session.clone(), None, None, trigger, cx)
                })
            })
        };
        let failure_text = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| {
                jobs.read(cx)
                    .failed(&session)
                    .map(|failed| failed.error.clone())
            })
        };

        set_words("Ship pricing Friday");
        assert!(generate(SummaryTrigger::Manual, cx).is_started());
        settle(cx, |cx| failure_text(cx).is_some());
        assert!(
            failure_text(cx)
                .unwrap()
                .contains("Not enough transcript recorded")
        );

        assert!(generate(SummaryTrigger::Brief, cx).is_started());
        settle(cx, |cx| {
            cx.read(|cx| !jobs.read(cx).slots.contains_key(&session))
        });
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [SummaryEvent::Completed { .. }]
        ));
        let prompts = std::mem::take(&mut *prompts.lock().unwrap());
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("Write one to three bullet points without headings."));
        assert!(!prompts[0].contains("at least 3 detailed bullet points"));
        assert!(prompts[0].contains("Ship pricing Friday"));

        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            r#"UPDATE transcripts SET words_json = '[{"id":"w-0","text":" ","start_ms":0,"end_ms":80,"channel":0}]' WHERE id = 't1'"#.into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(generate(SummaryTrigger::Brief, cx).is_started());
        settle(cx, |cx| failure_text(cx).is_some());
        assert!(
            failure_text(cx)
                .unwrap()
                .contains("Not enough transcript recorded")
        );

        set_words("");
        assert!(generate(SummaryTrigger::Brief, cx).is_started());
        settle(cx, |cx| failure_text(cx).is_some());
        assert!(failure_text(cx).unwrap().contains("No transcript recorded"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn paused_generation_completion_emits_once(cx: &mut gpui::TestAppContext) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = futures::channel::oneshot::channel();
        let (_dir, runtime, jobs, events) = summary_fixture(cx, |runtime| {
            vec![Script::Gated {
                runtime: runtime.clone(),
                entered: entered_tx,
                release: release_rx,
            }]
        });
        let session = SessionId("s1".into());
        let document = Some(DocumentId("d1".into()));
        let generate = |trigger, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                jobs.update(cx, |jobs, cx| {
                    jobs.generate(
                        runtime.clone(),
                        session.clone(),
                        document.clone(),
                        None,
                        trigger,
                        cx,
                    )
                })
            })
        };
        assert!(generate(SummaryTrigger::Manual, cx).is_started());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        settle(cx, |_| runtime.metrics().queued > 0);

        let _drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        assert!(generate(SummaryTrigger::ManualIfUnwritten, cx).is_started());
        let _ = release_tx.send(());

        let completions = || {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, SummaryEvent::Completed { session: id, .. } if id == &session))
                .count()
        };
        settle(cx, |cx| {
            completions() > 0 && cx.read(|cx| !jobs.read(cx).has_job(&session))
        });
        for _ in 0..20 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(completions(), 1);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn poll_runs_only_while_a_job_runs(cx: &mut gpui::TestAppContext) {
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (_dir, runtime, jobs, _events) = summary_fixture(cx, |_| {
            vec![
                Script::Hang(first_tx),
                Script::Text("# Finished summary"),
                Script::Hang(paused_tx),
            ]
        });
        let session = SessionId("s1".into());
        let state = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| {
                let jobs = jobs.read(cx);
                (jobs.has_job(&session), jobs.poll.is_some())
            })
        };
        let start = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                jobs.update(cx, |jobs, cx| {
                    let target = Some(DocumentId("d1".into()));
                    jobs.start_manual_for_test(runtime.clone(), session.clone(), target, cx)
                })
            })
        };

        assert!(start(cx));
        first_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(state(cx), (true, true));
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.cancel_session(&session, cx)));
        assert_eq!(state(cx), (false, false));

        assert!(start(cx));
        assert_eq!(state(cx), (true, true));
        settle(cx, |cx| !state(cx).0);
        assert_eq!(state(cx), (false, false));

        assert!(start(cx));
        paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let drain = cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        assert_eq!(state(cx), (false, false));
        futures::executor::block_on(drain);
        cx.update(|cx| jobs.update(cx, |jobs, cx| jobs.resume_all(cx)));
        cx.run_until_parked();
        assert_eq!(state(cx), (false, false));

        cx.update(|cx| cx.remove_global::<AiViewServices>());
        assert!(!start(cx));
        assert_eq!(state(cx), (false, false));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_import_during_a_summary_is_rechecked_once_it_ends(cx: &mut gpui::TestAppContext) {
        let (_dir, runtime, jobs, events) = summary_fixture(cx, |_| {
            vec![
                Script::Text("# Before the import"),
                Script::Text("# After the import"),
            ]
        });
        let session = SessionId("s1".into());
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                let target = Some(DocumentId("d1".into()));
                assert!(jobs.start_manual_for_test(runtime.clone(), session.clone(), target, cx));
                jobs.dispatch(Event::Claim(session.clone(), runtime.clone(), false), cx);
            });
            let uploads = crate::meeting::upload::Uploads::global(cx);
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(session.clone(), cx)
            });
            jobs.update(cx, |jobs, cx| {
                jobs.claim_auto_summary(runtime.clone(), session.clone(), cx);
            });
        });
        let completions = || {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, SummaryEvent::Completed { .. }))
                .count()
        };
        settle(cx, |cx| {
            completions() > 0 && cx.read(|cx| !jobs.read(cx).slots.contains_key(&session))
        });
        assert_eq!(completions(), 2);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_transcript_during_an_import_check_keeps_the_import(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("claims.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let session = SessionId("s".into());
        let claim = |if_empty| Event::Claim(session.clone(), runtime.clone(), if_empty);
        cx.update(|cx| {
            let mut jobs = SummaryJobs::default();
            let generate = Event::Generate {
                session: session.clone(),
                runtime: runtime.clone(),
                target: None,
                template: None,
                trigger: SummaryTrigger::Manual,
            };
            jobs.apply(generate, cx);
            jobs.apply(claim(false), cx);
            let skipped = Ok(SummaryOutcome::Skipped);
            jobs.apply(Event::Finished(session.clone(), 1, skipped), cx);
            jobs.apply(claim(true), cx);
            assert!(matches!(
                jobs.slots.get(&session),
                Some(Slot::Claiming {
                    if_empty: false,
                    ..
                })
            ));
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn summary_slot_transitions(cx: &mut gpui::TestAppContext) {
        enum Step {
            Generate(SummaryTrigger),
            Claim,
            Import,
            Decide(AutoSummary),
            StaleDecide,
            Finish(Result<SummaryOutcome>),
            FinishPaused(Result<SummaryOutcome>),
            StaleFinish,
            Validate,
            WorkerStarts,
            Retry,
            Cancel,
            Pause,
            Resume,
            CancelAll,
        }
        use Step::*;

        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("slots.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let session = SessionId("s".into());
        let manual = SummaryTrigger::Manual;
        let auto = SummaryTrigger::Auto { if_empty: true };
        let completed = || {
            Ok(SummaryOutcome::Completed {
                document: DocumentId("d".into()),
                title: "Sync".into(),
                named_title: None,
            })
        };
        let failed = || Err(failure("provider failed"));
        let cancelled = || Err(desktop_runtime::ServiceError::Cancelled);
        let slot = |jobs: &SummaryJobs| match jobs.slots.get(&session) {
            None => ("idle", 0),
            Some(Slot::Claiming { generation, .. }) => ("claiming", *generation),
            Some(Slot::Deferred { .. }) => ("deferred", 0),
            Some(Slot::Running(job)) => ("running", job.generation),
            Some(Slot::Failed(_)) => ("failed", 0),
            Some(Slot::TooShort) => ("too short", 0),
        };
        let retained = |jobs: &SummaryJobs| -> Vec<(&'static str, u64)> {
            jobs.retained
                .iter()
                .map(|(_, retained)| match retained {
                    Retained::PausedInFlight { generation, .. } => ("paused", *generation),
                    Retained::Pending(_) => ("pending", 0),
                    Retained::Delivering { generation, .. } => ("delivering", *generation),
                })
                .collect()
        };
        let apply = |jobs: &mut SummaryJobs, step: Step, cx: &gpui::App| -> Vec<&'static str> {
            let kept = retained(jobs)
                .last()
                .map_or(0, |(_, generation)| *generation);
            let event = match step {
                Generate(trigger) => Event::Generate {
                    session: session.clone(),
                    runtime: runtime.clone(),
                    target: None,
                    template: None,
                    trigger,
                },
                Claim => Event::Claim(session.clone(), runtime.clone(), true),
                Import => Event::Claim(session.clone(), runtime.clone(), false),
                Decide(decision) => Event::Decided(session.clone(), slot(jobs).1, decision),
                StaleDecide => Event::Decided(session.clone(), 0, AutoSummary::Generate),
                Finish(result) => Event::Finished(session.clone(), slot(jobs).1, result),
                FinishPaused(result) => Event::Finished(session.clone(), kept, result),
                StaleFinish => Event::Finished(session.clone(), 0, completed()),
                Validate => Event::Delivered(session.clone(), kept, Some("Sync".into())),
                WorkerStarts => {
                    if let Some(Slot::Running(job)) = jobs.slots.get(&session) {
                        let _ = job.reservation.start();
                    }
                    return Vec::new();
                }
                Retry => Event::Retry(session.clone()),
                Cancel => Event::Cancel(vec![session.clone()]),
                Pause => Event::Pause,
                Resume => Event::Resume,
                CancelAll => Event::CancelAll,
            };
            jobs.apply(event, cx)
                .iter()
                .map(|effect| match effect {
                    Effect::Refused(_) => "refused",
                    Effect::Run(..) => "run",
                    Effect::Claim(_) => "claim",
                    Effect::Deliver(..) => "deliver",
                    Effect::AutoGenerate(..) => "auto",
                    Effect::Retry(..) => "retry",
                    Effect::Emit(_) => "emit",
                    Effect::Toast(..) => "toast",
                })
                .collect()
        };
        let after = |mut steps: Vec<Step>, more: Vec<Step>| {
            steps.extend(more);
            steps
        };
        let started = || vec![Generate(manual), WorkerStarts, Pause];
        let kept_completion = || after(started(), vec![FinishPaused(completed())]);
        let validating = || after(kept_completion(), vec![Resume]);
        let rows = vec![
            (
                "a transcript is checked",
                vec![],
                Claim,
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "a paused claim waits",
                vec![Pause],
                Claim,
                "deferred",
                vec![],
                vec![],
            ),
            (
                "a claim leaves a running job",
                vec![Generate(manual)],
                Claim,
                "running",
                vec![],
                vec![],
            ),
            (
                "a claim replaces a failure",
                vec![Generate(manual), Finish(failed())],
                Claim,
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "an eligible claim runs",
                vec![Claim],
                Decide(AutoSummary::Generate),
                "idle",
                vec![],
                vec!["auto"],
            ),
            (
                "a short transcript warns and is remembered",
                vec![Claim],
                Decide(AutoSummary::TooShort(Shortfall::Words(3))),
                "too short",
                vec![],
                vec!["toast"],
            ),
            (
                "summarizing a short transcript anyway runs",
                vec![Claim, Decide(AutoSummary::TooShort(Shortfall::Words(3)))],
                Generate(SummaryTrigger::Brief),
                "running",
                vec![],
                vec!["run"],
            ),
            (
                "a failed template run on a short note keeps the notice",
                vec![
                    Claim,
                    Decide(AutoSummary::TooShort(Shortfall::Words(3))),
                    Generate(manual),
                ],
                Finish(failed()),
                "too short",
                vec![],
                vec![],
            ),
            (
                "a failed brief run is kept for retry",
                vec![
                    Claim,
                    Decide(AutoSummary::TooShort(Shortfall::Words(3))),
                    Generate(SummaryTrigger::Brief),
                ],
                Finish(failed()),
                "failed",
                vec![],
                vec![],
            ),
            (
                "a new transcript rechecks a short note",
                vec![Claim, Decide(AutoSummary::TooShort(Shortfall::Words(3)))],
                Claim,
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "a short note stays short through a pause",
                vec![Claim, Decide(AutoSummary::TooShort(Shortfall::Words(3)))],
                Pause,
                "too short",
                vec![],
                vec![],
            ),
            (
                "cancel forgets a short note",
                vec![Claim, Decide(AutoSummary::TooShort(Shortfall::Words(3)))],
                Cancel,
                "idle",
                vec![],
                vec![],
            ),
            (
                "a skipped claim ends",
                vec![Claim],
                Decide(AutoSummary::Skip),
                "idle",
                vec![],
                vec![],
            ),
            (
                "a stale decision is dropped",
                vec![Claim],
                StaleDecide,
                "claiming",
                vec![],
                vec![],
            ),
            (
                "generate queues a job",
                vec![],
                Generate(manual),
                "running",
                vec![],
                vec!["run"],
            ),
            (
                "generate replaces a claim",
                vec![Claim],
                Generate(manual),
                "running",
                vec![],
                vec!["run"],
            ),
            (
                "generate refuses a running job",
                vec![Generate(manual)],
                Generate(manual),
                "running",
                vec![],
                vec!["refused"],
            ),
            (
                "generate refuses while paused",
                vec![Pause],
                Generate(manual),
                "idle",
                vec![],
                vec!["refused"],
            ),
            (
                "a completed job emits",
                vec![Generate(manual)],
                Finish(completed()),
                "idle",
                vec![],
                vec!["emit"],
            ),
            (
                "a failed job is kept",
                vec![Generate(auto)],
                Finish(failed()),
                "failed",
                vec![],
                vec![],
            ),
            (
                "a cancelled job ends",
                vec![Generate(manual)],
                Finish(cancelled()),
                "idle",
                vec![],
                vec![],
            ),
            (
                "a stale completion is dropped",
                vec![Generate(manual)],
                StaleFinish,
                "running",
                vec![],
                vec![],
            ),
            (
                "retry takes the failure",
                vec![Generate(auto), Finish(failed())],
                Retry,
                "idle",
                vec![],
                vec!["retry"],
            ),
            (
                "retry leaves a running job",
                vec![Generate(manual)],
                Retry,
                "running",
                vec![],
                vec![],
            ),
            (
                "pause defers a claim",
                vec![Claim],
                Pause,
                "deferred",
                vec![],
                vec![],
            ),
            (
                "pause defers a queued auto job",
                vec![Generate(auto)],
                Pause,
                "deferred",
                vec![],
                vec![],
            ),
            (
                "pause drops a queued manual job",
                vec![Generate(manual)],
                Pause,
                "idle",
                vec![],
                vec![],
            ),
            (
                "pause keeps a started job",
                vec![Generate(manual), WorkerStarts],
                Pause,
                "idle",
                vec!["paused"],
                vec![],
            ),
            (
                "pause keeps a failure",
                vec![Generate(manual), Finish(failed())],
                Pause,
                "failed",
                vec![],
                vec![],
            ),
            (
                "a paused save waits",
                started(),
                FinishPaused(completed()),
                "idle",
                vec!["pending"],
                vec![],
            ),
            (
                "a paused auto job replays",
                vec![Generate(auto), WorkerStarts, Pause],
                FinishPaused(cancelled()),
                "deferred",
                vec![],
                vec![],
            ),
            (
                "a paused manual job ends",
                started(),
                FinishPaused(cancelled()),
                "idle",
                vec![],
                vec![],
            ),
            (
                "resume validates a kept save",
                kept_completion(),
                Resume,
                "idle",
                vec!["delivering"],
                vec!["deliver"],
            ),
            (
                "resume restarts a claim",
                vec![Claim, Pause],
                Resume,
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "a validated save emits",
                validating(),
                Validate,
                "idle",
                vec![],
                vec!["emit"],
            ),
            (
                "a save validated while paused waits",
                after(validating(), vec![Pause]),
                Validate,
                "idle",
                vec!["pending"],
                vec![],
            ),
            (
                "a paused save behind a newer job delivers",
                after(started(), vec![Resume, Generate(manual)]),
                FinishPaused(completed()),
                "running",
                vec!["delivering"],
                vec!["deliver"],
            ),
            (
                "cancel clears the note",
                after(started(), vec![Claim]),
                Cancel,
                "idle",
                vec![],
                vec![],
            ),
            (
                "cancel all stops a job",
                vec![Generate(manual)],
                CancelAll,
                "idle",
                vec![],
                vec![],
            ),
            (
                "cancel all keeps a failure",
                vec![Generate(manual), Finish(failed())],
                CancelAll,
                "failed",
                vec![],
                vec![],
            ),
            (
                "cancel all while paused keeps a claim",
                vec![Claim, Pause],
                CancelAll,
                "deferred",
                vec![],
                vec![],
            ),
            (
                "a finished job re-checks a claim it carried",
                vec![Generate(manual), Claim],
                Finish(completed()),
                "claiming",
                vec![],
                vec!["emit", "claim"],
            ),
            (
                "a skipped job re-checks a carried claim",
                vec![Generate(manual), Claim],
                Finish(Ok(SummaryOutcome::Skipped)),
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "a failed job keeps its error over a carried claim",
                vec![Generate(auto), Claim],
                Finish(failed()),
                "failed",
                vec![],
                vec![],
            ),
            (
                "a failed job re-checks a carried import instead",
                vec![Generate(auto), Claim, Import],
                Finish(failed()),
                "claiming",
                vec![],
                vec!["claim"],
            ),
            (
                "a stale completion keeps a carried claim",
                vec![Generate(manual), Claim, StaleFinish],
                Finish(completed()),
                "claiming",
                vec![],
                vec!["emit", "claim"],
            ),
            (
                "pause defers a claim a queued job carried",
                vec![Generate(manual), Claim],
                Pause,
                "deferred",
                vec![],
                vec![],
            ),
            (
                "pause defers a claim a started job carried",
                vec![Generate(manual), WorkerStarts, Claim],
                Pause,
                "deferred",
                vec!["paused"],
                vec![],
            ),
            (
                "resume re-checks a claim a paused job carried",
                vec![Generate(manual), WorkerStarts, Claim, Pause],
                Resume,
                "claiming",
                vec!["paused"],
                vec!["claim"],
            ),
            (
                "cancel drops a carried claim",
                vec![Generate(manual), Claim, Cancel, Generate(manual)],
                Finish(completed()),
                "idle",
                vec![],
                vec!["emit"],
            ),
            (
                "cancel all drops a carried claim",
                vec![Generate(manual), Claim, CancelAll, Generate(manual)],
                Finish(completed()),
                "idle",
                vec![],
                vec!["emit"],
            ),
            (
                "a paused job's replay leaves a newer job alone",
                after(
                    vec![
                        Generate(auto),
                        WorkerStarts,
                        Pause,
                        Resume,
                        Generate(manual),
                    ],
                    vec![FinishPaused(cancelled())],
                ),
                Finish(completed()),
                "idle",
                vec![],
                vec!["emit"],
            ),
        ];
        cx.update(|cx| {
            for (name, setup, step, expected_slot, expected_retained, expected_effects) in rows {
                let mut jobs = SummaryJobs::default();
                for setup in setup {
                    apply(&mut jobs, setup, cx);
                }
                let effects = apply(&mut jobs, step, cx);
                let kept: Vec<&str> = retained(&jobs).into_iter().map(|(kind, _)| kind).collect();
                assert_eq!(
                    (slot(&jobs).0, kept, effects),
                    (expected_slot, expected_retained, expected_effects),
                    "{name}"
                );
            }
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
